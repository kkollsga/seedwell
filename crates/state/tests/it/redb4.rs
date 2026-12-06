//! Opening a `state.redb` written by Seedwell 0.1.1–0.1.25 (redb 4.4) with the current redb (5).
//!
//! redb 5 changed the encoding of `Option<&str>`, `Option<String>`, `Option<bool>` and `Option<char>`,
//! at any depth (inside a tuple, `Vec` or array). A table made by redb 4 that holds one fails to open
//! with `TableTypeMismatch`, and a `Value` of our own that encodes one is read wrongly without an
//! error. None of our tables holds one: keys are `&str`, `u32`, `[u8; 20]`, `&[u8]` and `(&str, u32)`,
//! values are `&[u8]` (our own codec, `src/codec.rs`) and `&str`, and there is no `Value` impl of ours.
//! These tests keep it that way: a table that a later redb reads differently from what redb 4 wrote,
//! or a new table left out of the check, fails here.

use crate::common;
use crate::legacy::{assert_seeded, seed};

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use common::{TempDir, open};
use redb::{ReadableDatabase, ReadableTable, TableHandle};

/// Every table of `state.redb`, with its key and value types as `src/store.rs` defines them.
macro_rules! state_tables {
    ($each:ident) => {
        $each!("meta", &str, &[u8]);
        $each!("torrents", [u8; 20], &[u8]);
        $each!("resume", [u8; 20], &[u8]);
        $each!("counters", [u8; 20], &[u8]);
        $each!("tracker_timing", &[u8], &[u8]);
        $each!("stats_daily", (&str, u32), &[u8]);
        $each!("stats_totals", &str, &[u8]);
        $each!("peers_cache", [u8; 20], &[u8]);
        $each!("dht_table", &str, &[u8]);
        $each!("save_roots", u32, &str);
    };
}

/// Every row of every table as the current redb reads it, by table name.
fn rows(path: &Path) -> BTreeMap<&'static str, Vec<String>> {
    let db = redb::Database::open(path).unwrap();
    let rtx = db.begin_read().unwrap();
    let mut out = BTreeMap::new();
    macro_rules! read {
        ($name:literal, $k:ty, $v:ty) => {{
            // A table whose type redb no longer matches fails here (`TableTypeMismatch`).
            let t = rtx.open_table(redb::TableDefinition::<$k, $v>::new($name)).unwrap_or_else(|e| panic!("{}: {e}", $name));
            let all: Vec<String> = t.iter().unwrap().map(|r| r.unwrap()).map(|(k, v)| format!("{:?} => {:?}", k.value(), v.value())).collect();
            out.insert($name, all);
        }};
    }
    state_tables!(read);
    out
}

/// Rewrite the current file at `dir/state.redb` as redb 4.4 (Seedwell 0.1.1–0.1.25) would have
/// written it, row for row. The rows were encoded by the store itself, so this is what those
/// versions left on disk.
fn downgrade_to_redb4(dir: &Path) {
    let path = dir.join("state.redb");
    let v4 = dir.join("state.redb.v4");
    {
        let src = redb::Database::open(&path).unwrap();
        let rtx = src.begin_read().unwrap();
        let dst = redb4::Database::create(&v4).unwrap();
        let w = dst.begin_write().unwrap();
        let mut copied = BTreeSet::new();
        macro_rules! copy {
            ($name:literal, $k:ty, $v:ty) => {{
                let s = rtx.open_table(redb::TableDefinition::<$k, $v>::new($name)).unwrap();
                let mut d = w.open_table(redb4::TableDefinition::<$k, $v>::new($name)).unwrap();
                for row in s.iter().unwrap() {
                    let (k, v) = row.unwrap();
                    d.insert(k.value(), v.value()).unwrap();
                }
                assert!(!redb4::ReadableTableMetadata::is_empty(&d).unwrap(), "seed() leaves a row in `{}`", $name);
                copied.insert($name);
            }};
        }
        state_tables!(copy);
        let all: BTreeSet<String> = rtx.list_tables().unwrap().map(|t| t.name().to_string()).collect();
        assert_eq!(all, copied.iter().map(|n| n.to_string()).collect(), "every table of the store is in `state_tables!`");
        w.commit().unwrap();
    }
    std::fs::rename(&v4, &path).unwrap();
}

/// The failure: after the upgrade, a database written by redb 4 does not open (`TableTypeMismatch`
/// on a table holding an `Option<&str>`, `Option<String>`, `Option<bool>` or `Option<char>`), or
/// opens and reads a row differently from what was written.
#[test]
fn a_redb4_database_opens_and_reads_the_same_rows() {
    let dir = TempDir::new("redb4");
    seed(dir.path());
    let written = rows(&dir.path().join("state.redb"));
    downgrade_to_redb4(dir.path());

    assert_eq!(rows(&dir.path().join("state.redb")), written, "every row reads back as it was written");

    let o = open(dir.path());
    assert!(
        !o.report.created && o.report.recovered.is_none() && o.report.converted.is_none() && o.report.migrated.is_none(),
        "opened as it is: {:?}",
        o.report
    );
    drop(o);
    assert_seeded(dir.path());
}

