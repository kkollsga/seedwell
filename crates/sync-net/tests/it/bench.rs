//! The pull benchmark (SPEC §7G.2): how fast a device pulls a folder of many files from another over loopback, the
//! whole stack (scan, index exchange, TLS, the puller, the disk). Ignored: `tools/bench-sync.sh` runs it optimised and
//! says how to pick a shape. It measures, it asserts only that every file arrived whole.
//!
//! What it is for: a folder of hundreds of thousands of files should pull at the link's speed with little overhead per
//! file. The report splits the time into A's scan, B learning the index (and when its first files were there), and the
//! pull itself, and gives the pull's rate in each tenth of the files: a rate that falls as the folder fills is work
//! that grows with the folder (a step that lists a directory or reads every need per file), not the link.
//!
//! Settings (environment):
//! - `SEEDWELL_BENCH_SHAPE`: `small` (default: files of 1 to 16 KB, 100 to a directory), `flat` (the same files, all in
//!   one directory), `large` (files of 256 MB), or the path of a shape file: one line per file, `<size> <path>`
//!   (`tools/bench-sync.sh --shape-of <folder>` writes one from a real folder, sizes and layout only).
//! - `SEEDWELL_BENCH_FILES`: how many files `small` and `flat` make (default 20000).
//! - `SEEDWELL_BENCH_MB`: how many MB `large` makes (default 2048).
//! - `SEEDWELL_BENCH_DIR`: where both devices' folders are made (temporary folders below it; default: the system's
//!   temporary folder). A disk's flushes decide much of a small file's cost: an external disk is measured there.
//! - `SEEDWELL_BENCH_RTT_MS`: each request A serves waits this long first, as over a link with that round trip
//!   (requests in flight together wait together). Default 0.

use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use seedwell_sync_net::secrets::FileSecrets;
use seedwell_sync_net::status::{FolderState, FolderStatus};
use seedwell_sync_net::{Options, SyncHandle};
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::members::Role;

struct Device {
    h: SyncHandle,
    _state: tempfile::TempDir,
}

async fn device(name: &str) -> Device {
    let state = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FileSecrets::new(state.path().join("secrets")));
    let mut opts = Options::new(state.path().to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = name.into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    Device { h: SyncHandle::start(opts).await.unwrap(), _state: state }
}

fn addr(d: &Device) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), d.h.port())
}

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// The files to make: (path below the folder, size).
fn shape() -> (String, Vec<(String, u64)>) {
    let which = std::env::var("SEEDWELL_BENCH_SHAPE").unwrap_or_else(|_| "small".into());
    let n: usize = env("SEEDWELL_BENCH_FILES", 20_000);
    // Sizes from 1 to 16 KB, the same for every run.
    let small = |i: usize| 1024 + (i as u64).wrapping_mul(2_654_435_761) % (15 * 1024);
    let files = match which.as_str() {
        "small" => (0..n).map(|i| (format!("d{:03}/d{:02}/f{i:06}.dat", i / 1000, (i / 100) % 10), small(i))).collect(),
        "flat" => (0..n).map(|i| (format!("all/f{i:06}.dat"), small(i))).collect(),
        "large" => {
            let mb: u64 = env("SEEDWELL_BENCH_MB", 2048);
            let each = 256u64 << 20;
            let count = (mb << 20).div_ceil(each).max(1);
            (0..count).map(|i| (format!("big/f{i:03}.dat"), each)).collect()
        }
        path => std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("SEEDWELL_BENCH_SHAPE: {path}: {e}"))
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(size, p)| (p.to_string(), size.parse().expect("a size")))
            .collect(),
    };
    (which, files)
}

/// Writes `size` bytes that no other file of the run has (so no chunk is found locally instead of fetched).
fn write_file(path: &Path, size: u64, seed: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(path).unwrap());
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut left = size;
    let mut buf = vec![0u8; 1 << 16];
    while left > 0 {
        let n = left.min(buf.len() as u64) as usize;
        for word in buf[..n].chunks_mut(8) {
            // xorshift64*
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
            word.copy_from_slice(&v[..word.len()]);
        }
        out.write_all(&buf[..n]).unwrap();
        left -= n as u64;
    }
    out.flush().unwrap();
}

/// The files below `dir` that are no temp file of a pull (`.seedwell.<name>.tmp`): the pull's progress on disk. (The
/// folder's own count is the core's, updated once per pull, which can take many seconds.)
fn on_disk(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        match e.file_type() {
            Ok(t) if t.is_dir() && name != ".seedwell" => n += on_disk(&e.path()),
            Ok(t) if t.is_file() && !name.starts_with(".seedwell") => n += 1,
            _ => {}
        }
    }
    n
}

fn folder(h: &SyncHandle) -> Option<FolderStatus> {
    h.snapshot().folders.into_iter().next()
}

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

fn mb(b: u64) -> f64 {
    b as f64 / 1_048_576.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a benchmark: tools/bench-sync.sh"]
async fn pull_bench() {
    let (which, files) = shape();
    let n = files.len() as u64;
    let total: u64 = files.iter().map(|(_, s)| s).sum();
    let rtt = Duration::from_millis(env("SEEDWELL_BENCH_RTT_MS", 0));
    eprintln!("\nbench: shape {which}, {n} files, {:.1} MB, round trip {} ms", mb(total), rtt.as_millis());

    let temp = || match std::env::var_os("SEEDWELL_BENCH_DIR") {
        Some(d) => tempfile::tempdir_in(d).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let (fa, fb) = (temp(), temp());
    eprintln!("bench: folders below {}", fa.path().parent().unwrap().display());
    let made = Instant::now();
    for (i, (p, size)) in files.iter().enumerate() {
        write_file(&fa.path().join(p), *size, i as u64 + 1);
    }
    eprintln!("bench: made the files in {:.1} s", secs(made.elapsed()));

    let (a, b) = (device("Alpha").await, device("Beta").await);
    a.h.test_serve_wait(rtt);

    // A's scan.
    let started = Instant::now();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let limit = Instant::now() + Duration::from_secs(3600);
    while !folder(&a.h).is_some_and(|f| f.files >= n && f.state == FolderState::UpToDate) {
        assert!(Instant::now() < limit, "A's scan took over an hour");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let scan = started.elapsed();

    // B joins; from its first address on, the pull.
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    let started = Instant::now();
    b.h.add_address(&id, addr(&a)).unwrap();
    let mut listed: Option<Duration> = None;
    // When the first files were on disk, looked for at every poll until then: how long the pull waited to start.
    let mut first: Option<Duration> = None;
    // (files there, time) at each tenth of the files.
    let mut tenths: Vec<(u64, Duration)> = Vec::new();
    let mut counted = Instant::now();
    let limit = Instant::now() + Duration::from_secs(4 * 3600);
    let done = loop {
        let f = folder(&b.h);
        let now = started.elapsed();
        if let Some(f) = &f {
            if listed.is_none() && f.files + f.need_files >= n {
                listed = Some(now);
            }
            if f.files >= n && f.need_files == 0 && f.state == FolderState::UpToDate {
                break now;
            }
        }
        if first.is_none() {
            let d = dest.clone();
            if tokio::task::spawn_blocking(move || on_disk(&d)).await.unwrap() > 0 {
                first = Some(now);
            }
        }
        if counted.elapsed() >= Duration::from_secs(1) {
            counted = Instant::now();
            let d = dest.clone();
            let have = tokio::task::spawn_blocking(move || on_disk(&d)).await.unwrap();
            while tenths.len() < 10 && have >= n * (tenths.len() as u64 + 1) / 10 {
                tenths.push((have, now));
            }
        }
        assert!(Instant::now() < limit, "the pull took over four hours: {f:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    while tenths.len() < 10 {
        tenths.push((n, done));
    }
    let listed = listed.unwrap_or(done);

    let rate = |files: u64, bytes: u64, d: Duration| {
        let s = secs(d).max(1e-9);
        format!("{:>8.0} files/s {:>8.1} MB/s", files as f64 / s, mb(bytes) / s)
    };
    eprintln!("bench: A scanned in       {:>7.1} s  {}", secs(scan), rate(n, total, scan));
    eprintln!("bench: B knew every file  {:>7.1} s after its first address", secs(listed));
    eprintln!("bench: first files there  {:>7.1} s after its first address", secs(first.unwrap_or(done)));
    eprintln!("bench: B had every file   {:>7.1} s  {}  ({:.2} ms a file)", secs(done), rate(n, total, done), secs(done) * 1000.0 / n as f64);
    eprintln!("bench: the pull by tenths of the files on disk, counted each second (a rate that falls is work that grows with the folder):");
    let mut before = (0u64, Duration::ZERO);
    for (k, &(have, at)) in tenths.iter().enumerate() {
        let span = at.saturating_sub(before.1);
        eprintln!("bench:   {:>3}%  {:>7.1} s  {:>8.0} files/s", (k + 1) * 10, secs(at), (have - before.0) as f64 / secs(span).max(1e-3));
        before = (have, at);
    }

    // Every file whole (its size; the puller checks every chunk's hash itself).
    for (p, size) in &files {
        let got = std::fs::metadata(dest.join(p)).map(|m| m.len()).ok();
        assert_eq!(got, Some(*size), "{p}");
    }
    a.h.shutdown().await;
    b.h.shutdown().await;
}
