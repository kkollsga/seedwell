# Seedwell — Spec Sheet (draft v0.1)

> Status: **draft for discussion**. Items marked **[DECIDE]** are open questions.
> Working name: Seedwell.

## 0. Concept images

Target look and feel. **Dark mode is the primary design**; light mode follows the system. Mockups live in `docs/concepts/src/*.html`; re-render with `docs/concepts/render.sh`.

| | |
|---|---|
| ![Menu](docs/concepts/01-menu.png) **1 · Menu bar menu** (§8.2) | ![Downloads](docs/concepts/02-main-window.png) **2 · Main window: Downloads** (§8.3) |
| ![Sharing](docs/concepts/03-sharing.png) **3 · Main window: Sharing** (§8.3) | ![Right-click](docs/concepts/04-right-click.png) **4 · Right-click menus** (§8.5) |
| ![Rules](docs/concepts/05-rules.png) **5 · Tracker rules** (§7) | ![Add](docs/concepts/06-add-and-icon.png) **6 · Add panel & icon states** (§7A, §8.1) |
| ![Folders](docs/concepts/07-organize.png) **7 · Settings: Folders** (§7A, §8.4) | ![Transfers](docs/concepts/08-transfers.png) **8 · Settings: Transfers** (§8.4) |
| ![Agents](docs/concepts/09-agents.png) **9 · Settings: Agents** (§9A) | ![Choose](docs/concepts/10-choose.png) **10 · Choose what to download** (§7A.6) |

## 1. Product statement

A macOS menu bar BitTorrent client that downloads fast, seeds hundreds of torrents
at near-zero cost, and decides what to do after a download finishes based on the
torrent's tracker. It does one thing: move torrent data well.

### Goals
1. **Mac native.** Menu bar app (no Dock icon), AppKit/SwiftUI UI, system notifications, launch at login, `.torrent` and `magnet:` handling.
2. **Fast to run.** Instant startup, ~0% CPU when idle, "Low" energy impact in Activity Monitor.
3. **Fast to download.** Saturate a gigabit line on Apple Silicon.
4. **Low memory.** 200 seeding torrents cost roughly the same as 2.
5. **Downloads clearly visible; seeding in its own area.**
6. **Tracker-based rules** decide seeding goals, priority and placement.
7. **Private-tracker compliant out of the box.** Honest identity, exact stats, gentle announces; one release channel, correctness enforced by tests (§7B).
8. **Agent-operable.** A local agent interface (the `seedwell` command line and an embedded Agent Skill) lets agents like Claude do anything the UI can, safely (§9A).
9. **Direct downloads.** Large HTTP/HTTPS files get the same pause/resume/throttle/queue treatment as torrents (§7D).
10. **Play while downloading.** A video can be watched in VLC, IINA or QuickTime before it finishes, with a working timeline; dragging it fetches that part first (§7F).
11. **Folder sync.** Folders kept the same on the user's devices and shared by invitation link, with roles (owner, admin, read & write, read only), peer to peer over the LAN and the Internet, with no account and no servers (§7G).

### Non-goals (deliberately excluded)
Spoofing another client's identity, stat/ratio manipulation, network-exposed remote control (agent access is local-only), RSS feeds, torrent search, a built-in media player (streaming to the user's own player is in scope, §7F), web UI, plugin system, built-in
browser, torrent creation, skins/themes, statistics dashboards. Adding any of these
needs a spec change.

## 2. Performance budgets

These are acceptance criteria. Every milestone is measured against them.

| Metric | Target | How measured |
|---|---|---|
| Cold start to menu icon, 200 torrents loaded | < 300 ms, **no rehash** | launch timing |
| Memory: 200 seeding, ~50 peers, window closed | **≤ 50 MB** total `phys_footprint` (engine ≤ 25 MB) | `footprint`, Activity Monitor |
| Memory: cost of one more idle seeding torrent | ≤ 4 KB resident | 2 vs 200 torrent diff |
| Memory: downloading at full speed | ≤ 150 MB incl. write cache (configurable) | `footprint` |
| Download throughput | ≥ 1 Gbit/s sustained on M-series, < 1 CPU core | local swarm benchmark |
| Idle CPU (seeding, no requests) | ~0%, ≤ 1 wakeup/s average | `powermetrics`, Activity Monitor |
| Main window, 1,000 torrents | 60 fps scroll, opens < 150 ms | Instruments |
| Main window closed | its memory is released | `footprint` before/after |
| 30-day soak, 200+ torrents | memory flat (±5%), zero crashes, zero lost counters | soak rig (§5A) |
| Cold → serving first block | < 50 ms | local swarm benchmark |

## 3. Architecture

```
┌─────────────────────────── Seedwell.app ───────────────────────────┐
│  Swift shell (AppKit + SwiftUI)                                     │
│   • NSStatusItem + menu   • Main window   • Settings window         │
│   • Notifications, login item, URL/file handlers                    │
│                 ▲ snapshots / events      │ commands                │
│                 │        (UniFFI bridge)  ▼                         │
│  Rust core (static lib)                                             │
│   session ─ torrents ─ peers ─ piece picker ─ choker                │
│   storage (disk I/O pool, write cache, fd cache)                    │
│   trackers (HTTP/UDP) ─ DHT ─ PEX ─ LSD ─ uTP ─ NAT-PMP/UPnP        │
│   rules engine ─ queue manager ─ persistence                        │
└─────────────────────────────────────────────────────────────────────┘
```

### 3.1 Rust core + thin Swift shell (recommended)
- **Core:** Rust, `tokio` runtime (kqueue). All torrent logic, state and persistence live here. The core has no UI knowledge.
- **Shell:** Swift. AppKit `NSStatusItem`/`NSMenu` for the menu bar; SwiftUI (with AppKit `NSTableView` where SwiftUI's `Table` is too slow) for the windows.
- **Bridge:** UniFFI, generating Swift bindings. The UI **pulls** compact snapshots only while something is visible (menu open, window open). When nothing is visible the UI costs nothing and the core sends only events (completed, error).
- **One process.** No separate daemon in v1: lower memory and simpler. The core API is kept clean enough to split into a `launchd` agent later if remote/CLI control is ever wanted.
- **One control API.** The menu, main window, `seedwell` CLI and agent interface (§9A) all use the same typed, versioned command API in the core. Anything one can do, the others can too. Nothing can change client identity or compliance behaviour (§7B).
- **`seedwell` CLI** ships inside the app bundle. It also runs the core headless for benchmarks and tests.

*Rejected alternatives:* Tauri/Electron (webview costs 50–150 MB and doesn't look native). Pure-Rust AppKit via `objc2` would work for the menu but makes the table window much harder for little gain.

### 3.2 Engine source **[DECIDE]**
- **A. Own engine from scratch** (recommended). We control the memory model ("parked" torrents, §5), the disk path and the scheduler. This is the most work. Small, well-defined crates (bencode, SHA, maybe DHT) are reused where they fit.
- **B. Build on `librqbit`.** Faster to a first download, but we inherit its architecture, and the parked-torrent memory model may need deep changes.
- Proposed: spend about a week in M1 reading librqbit's crates, then commit to A while borrowing pieces where they fit.

### 3.3 Workspace layout
```
crates/
  bencode/     zero-copy bencode
  proto/       metainfo (v1/v2/hybrid), peer wire, extensions, tracker codecs
  dht/         Kademlia DHT (BEP 5)
  utp/         uTP / LEDBAT (BEP 29)
  engine/      session, torrent, peer, picker, choker, storage, queue
  rules/       rule matching + evaluation (pure, unit-testable)
  ffi/         UniFFI surface
  cli/         dev/benchmark harness
app/           Xcode project (Swift shell)
bench/         local swarm + memory benchmarks
```

## 4. Protocol scope

**v1 (required):** BEP 3 (core), 5 (DHT), 6 (Fast), 7 (IPv6), 9 (magnet metadata),
10 (extension protocol), 11 (PEX), 12 (multitracker), 14 (LSD), 15 (UDP tracker),
23 (compact peers), 27 (private: DHT/PEX/LSD off), 29 (uTP), MSE/PE encryption
(prefer/require/off), UPnP-IGD + NAT-PMP/PCP port mapping.

**Folder sync (§7G):** Seedwell Sync v1, our own protocol with Syncthing's sync rules (index exchange by sequence, version vectors, content-defined chunks), over TLS 1.3 on TCP and uTP; discovery on the LAN, the Mainline DHT (rotating topics) and peer exchange. Not wire-compatible with Syncthing or Resilio.

**v1.x:** BEP 52 (v2 + hybrid torrents), BEP 47 (padding files), BEP 19 (web seeds).

**Never:** super-seeding, tracker scraping of unrelated torrents, torrent creation.

## 5. Low power mode for idle torrents

The key idea: a seeding torrent nobody is downloading from goes into **low power mode**. There it is a few hundred bytes of state plus an announce timer. Memory, CPU, sockets and upload slots go to the torrents peers are actually asking for.

### 5.1 Power tiers (demand-driven, automatic)
| Tier | What's resident | Enters when | Leaves when |
|---|---|---|---|
| **Cold** (low power) | info-hash, name, save path, size, counters, tracker URLs + next announce, rule id; the addresses it learned are seeds (at most 64 IPv4, 6 bytes each, only once it knows one; not persisted) | no peer interest for N min (default 10) | a peer connects and sends `interested`; a tracker response that names leechers |
| **Warm** | + file table (piece → file mapping), fds via shared LRU, a few peer connections (8) | a peer is interested | interest stops → back to Cold after N min |
| **Hot** | + piece bitfield, piece hashes, picker, full peer set | downloading, verifying, or high demand | done / demand falls |

- A cold torrent still **announces at the tracker's required interval**. Skipping announces would drop it from the swarm, and private trackers would stop crediting seed time. Each announce is one small request, so this is cheap.
- For public torrents, a cold torrent announces to the DHT on a slower cycle.
- **Promotion is fast.** Cold → Warm happens in milliseconds, because it only loads the file table from the stored `.torrent`. A peer never notices that a torrent was asleep.
- **Upload slots and bandwidth follow demand.** The choker spends upload capacity across the torrents with the most interested peers and real throughput, weighted by rule priority (§7.3). A popular torrent gets served first; 190 cold ones cost nothing.
- Seeding torrents don't need piece hashes or a bitfield (they're complete), so neither is held outside the Hot tier.

### 5.2 Memory mechanics
- **Peer connections** are capped globally (default 200) and per torrent (default 50). Each peer has small fixed buffers; 16 KiB blocks come from a shared slab pool.
- **Reads while seeding** go through `pread` and the OS unified buffer cache, which doesn't count against our footprint. There is no app-level read cache.
- **Writes while downloading** go to a bounded write cache (default 32 MB) and are flushed per completed piece after hash verification.
- **Worker threads exist only while there is work.** The disk I/O, hashing and maintenance pools start a thread when a job finds more queued work than idle workers (up to 4, one per performance core, and 3) and a thread that waits 30 s for a job exits; the three document watchers (config, rules, trackers) share one polling thread. A seeding engine nobody is reading from has none of them (each is about 30 KiB of resident stack). The write-cache default is 32 MB: with the 64 MB it had in the settings file, a full-speed local download peaked at about 88 MB; with 32 MB at about 55 MB and 16 MB at about 37 MB, at the same throughput. Existing settings files keep their value.
- **The status item and the menu pop-up window are pinned to sRGB** like every other window: on a wide-gamut display macOS otherwise builds a set of ColorSync tone-curve tables (272 KB each, 15 at launch, 33 with the menu open) for them. Measured: 3 and 9. A bare AppKit status item app is itself about 10 MB; the engine adds almost nothing at idle (5.3 MB headless with 1 or 300 resumed torrents), and an opened-then-closed main window leaves about 12 MB of SwiftUI/AppKit framework state behind that no allocator call returns.
- **File descriptors:** shared LRU cache (default 512). `RLIMIT_NOFILE` is raised at startup, because the macOS default of 256 is too low.
- **Announces** are spread out, with jitter, so 200 torrents don't wake up at once. Timers use one hierarchical wheel and macOS timer coalescing.

## 5A. Long-term stability: seed for years

It must be safe to leave a torrent seeding for years, across app updates, reboots, sleeps, network changes and tracker outages.

**No unbounded growth**
- Every in-memory collection is size-capped: peer lists, the DHT table, the fd cache, logs and per-torrent history.
- There are no caches without an eviction policy. A 30-day soak test must show a flat memory curve (§2).
- Counters are 64-bit and persisted, so a ratio is never lost or overflows.

**Crash safety and self-healing**
- State lives in a transactional store (§10). A crash or power loss loses only seconds of counters, never torrents or seed time.
- Each torrent runs in isolation: one malformed peer, bad tracker reply or I/O error stops that torrent's task, not the session. Errors are captured, the torrent goes to `Errors` with a readable reason, and it is retried with backoff.
- If the app crashes, it relaunches itself (helper login item / `launchd` KeepAlive) and resumes without a rehash.

**Outside conditions**
- **Tracker down for days or months:** exponential backoff capped at e.g. 1 h. The torrent keeps seeding to known peers and via DHT/PEX where allowed. It never gives up permanently or removes itself.
- **Files moved, deleted or the external drive unplugged:** the torrent goes to `Missing data`. Nothing is re-downloaded or overwritten. The app tells the engine whenever a volume is mounted or unmounted (`NSWorkspace` notifications → `volumes_changed`); the engine then looks at each distinct folder torrents save to, once, and in one pass marks every torrent on a missing one "Drive not connected" (finished Cold torrents included: no actor is started to find out, and their trackers get `stopped`) or, for a folder that came back, resumes them: finished ones simply return to Cold, unfinished ones come up through the start queue, and only what must be verified is, two torrents at a time (§10, verification gate). Without a notification (the headless daemon) a torrent with missing data is retried at 1, 5, 15, then every 60 minutes; a finished one only after its folder is there again. The user can also "Locate…" the files. A network volume that cannot be reached (on Windows a mapped drive that is "Disconnected", or a share whose server is off: it answers with network errors such as "The user name or password is incorrect", not "not found") counts as an unplugged drive, at every step including the move of the finished files out of the incomplete folder; it never counts as deleted files. An unfinished download whose incomplete folder's drive is away waits the same way, and its row names that folder and the way out ("the incomplete folder <path> is not available: connect its drive";
with no incomplete folder set, the save folder that holds it); a finished download whose save folder is missing when
its files move names it too ("the save folder <path> is not available: connect its drive, or create the folder
again": it holds nothing of the torrent yet), and so does an unfinished one that saves there directly; Move to… is refused for it while its partial files cannot be reached (it keeps waiting), and Remove works as for any torrent (what is on the drive stays there). A finished download whose files have not all moved yet waits the same way when the drive of its incomplete folder is away, and downloads nothing meanwhile; when its folders are back, the move resumes where it stopped (files already moved stay, the rest follow) without a recheck. A start trusts a file only at its full length, in the incomplete folder or at the final place the move's journal says the move put it, and serves each file from where it is; anything else (a file cut short, a file at the final place no journal accounts for) is rechecked where it is, as is every file in the user's Recheck, and only what fails is downloaded again. A file at the final place that fails is someone else's: it is never served, written over or taken over by the move.
- **Disk full, read-only volume, permission denied:** a write that fails like that does not fail the torrent for good. The torrent stops asking for blocks, keeps serving the pieces it has verified (libtorrent's "upload mode"), keeps announcing, and the row says why: "Disk full — retrying in 10 min" ("Disk is read-only", "Not allowed to write"). It tries again by itself at 10, 20, 40, then every 60 minutes: for a full disk only once what it still needs fits by the space rule (§7.3, *Disk space*), otherwise the check just waits for the next step; a restart that fails again moves to the next step, one that holds for five minutes forgets the trouble. While it waits the torrent does not use up a download slot (§7.3). The space rule keeps downloads from reaching a full disk in the first place: one that does not fit waits for room before it starts, and one whose disk runs down to the 1 GB kept free stops asking for blocks before a write fails (§7.3). The move of the finished files out of the incomplete folder checks first that what it still has to copy (a move within one volume copies nothing) fits with the 1 GB kept free, counting a copy an earlier run left unfinished as free (it is discarded before the copy starts again, and removed at once when the move does not fit even so); when it does not, the torrent waits the same way ("Disk full"), keeps serving from where its files are, and tries the move again at those steps without a recheck. Other storage errors stay errors until the user acts.
- **Files modified on disk:** detected by size/mtime check when a cold torrent wakes. That torrent is rechecked before it serves any data, so we never upload corrupt pieces.
- **Bit rot:** an optional background **scrub** re-verifies cold torrents slowly (e.g. one torrent per day, I/O-throttled, only on AC power).
- **Sleep/wake, network changes and outages:** the engine knows when the network is gone (the OS path monitor, wake notifications, or failures it sees on several trackers at once) and then sends almost nothing: no failure counts toward any backoff, and one useful announce per few minutes tests the network (§7C.4c). When the network is back, only the announces that came due are sent, spread over about a minute through the same host gate. Sockets and port mappings are refreshed once. A seed never stays silent for hours because the network was down.

**Upgrades**
- The state schema is versioned with forward migrations. Updating the app never loses torrents, counters or seed time.
- Before each migration the previous state is backed up automatically.

**Verification**
- Fuzzing (`cargo fuzz`) for bencode, metainfo, peer wire, tracker and DHT parsers, since these handle untrusted input.
- Fault-injection tests: kill -9 during writes, full disk, unplugged volume, tracker returning garbage.
- A soak rig seeds 200+ torrents against a synthetic swarm for 30 days per release candidate.

## 6. Download speed

- Rarest-first picker with sequential-within-piece requests, endgame mode, and fast resume of partial pieces.
- Request pipelining sized to each peer's bandwidth-delay product (adaptive queue depth).
- Choker: tit-for-tat plus optimistic unchoke; upload slots auto-sized to the upload limit.
- Redundant connections (libtorrent's `close_redundant_connections`): a torrent that wants nothing more (complete, or a partial seed holding every wanted piece) closes any peer that can never want anything from it (it has every piece, or every piece we have; also when a HAVE completes it, and right after we finish), as a plain local close with no strike that first sends what is queued and then, over TCP, reads what the peer still sends until it closes too (bounded together: 4 KiB, 2 s; a socket closed with bytes unread resets the connection, and a reset makes the peer's system, Windows above all, discard what it has received and not yet read), and does not dial those addresses again while upload-only. They are candidates again the moment more files are ticked or a recheck finds pieces missing. Downloading torrents and tracker announces are never affected. Our extended handshake says `upload_only` (BEP 21) whenever the torrent wants nothing, complete or partial seed, and is sent again to connected peers when that changes either way: the peer we close learns from it that we want nothing, and does not dial us back. The handshake also lists libtorrent's `upload_only` message in `m` (our id 3; payload one byte, 1 or 0): libtorrent-family clients (qBittorrent, Deluge) only ever set a peer's upload-only state from its handshake and clear it only through that message, so it goes with every re-sent handshake to a peer that lists it (and once its id is known, if we cleared it before), and one received sets that peer's `upload_only`. A change a full command queue kept from a peer is told on the next tick. A peer's listen address (from its extended handshake) is not dialled while that peer is connected. Addresses have one form: an IPv4 peer is known by its IPv4 address also when a dual-stack socket reports it IPv4-mapped (`::ffff:a.b.c.d`), as trackers and PEX give it.
- Idle seeds (upload-only torrents): leechers find us, not the other way round. An incoming connection is never refused for want of a slot while the torrent is upload-only: at the per-torrent cap a redundant peer, else the longest-idle peer that is not interested in us (10 s or more) and has sent no HAVE for 5 minutes (a peer still downloading stays until it is done), is closed to admit it (a Cold torrent wakes for the handshake as before). Outgoing, an upload-only torrent dials nothing when the last tracker response reported zero leechers (`incomplete` = 0), and otherwise never dials an address remembered as a seed; with nothing to dial and no peers the actor sleeps. The seeds it knows outlive its actor: the Cold record keeps up to 64 of them (§5.1) and hands them to the next actor, whose cached peers are the others, so a wake does not dial the download's seeds again (libtorrent's `is_connect_candidate` skips seeds once finished). `numwant`, announce intervals, `left` and events are untouched (no scrapes, no extra announces).
- Seeds reach leechers promptly (libtorrent's `torrent_connect_boost`). The new addresses of a tracker response, a DHT lookup or a wake that are not known seeds earn a complete torrent a boost of up to 24 dials at once; after it, one more dial every 2 s (4 kept in hand). At most 8 of a seeding torrent's dials are connecting at once, each bounded by the 10 s connect and handshake timeouts. Over the whole client, seeding torrents' dials take at most half the half-open slots (downloads keep the rest) and start at no more than 10 a second (a burst of 20), so 200 seeds answered in the same minute never dial a storm; a dial that has not connected counts as connecting, never as a connection. Addresses handed over all at once that are no news (cached peers, peers added with the torrent) get no boost. A Cold torrent woken by a tracker response that names leechers gets that response as a live one would, and a Warm one goes Hot for the boost (its 8 connections are the resting size of a seed nobody asked for; for a complete torrent Hot holds nothing more than the larger peer cap, and it falls back to Warm and Cold on the usual idle times, counted from the last real demand). Failed addresses are retried after 30, 60 and 90 s and forgotten after the fourth failure, from the same pace. The global connection cap is not evicted against (redundant peers are dropped at once, their slot held at most 2 s while their last words are sent and the close drained, so it rarely fills with them).
- TCP and uTP in parallel; uTP yields to other traffic via LEDBAT.
- Hardware SHA-1/SHA-256 (ARMv8 crypto extensions). Hashing runs on a worker pool, off the network threads.
- Disk: sparse files by default (APFS), optional full preallocation. Writes are coalesced and `pwrite` runs on a dedicated I/O pool.
- Fast reconnects: peer list persisted per torrent; DHT routing table persisted.
- Watches network changes (`NWPathMonitor`) and sleep/wake: a new interface refreshes the port mapping and pulls failed announces in; a lost network holds all announces, dials and DHT traffic; a restored one releases what came due, spread (§7C.4c). Nothing is re-announced that is not due.

## 7. Tracker rules

Rules are the core of seeding control. The first matching rule wins and a default rule always applies. Rules are edited in Settings → Rules and stored in `rules.toml` (also hand-editable, hot-reloaded).

Settings → Rules has two sections, **Rules** and **Trackers** (§7E). The Rules section is two lists, each checked top to bottom, the first match winning:
- **Seeding**: the rules below (§7.1, §7.2) in their order, the Default rule apart under them.
- **Folders by content**: the user's own **content groups** (§7.1a) first, in their order (dragged to reorder), then the built-in content types (Movie, TV, Music, Audiobook, Book, App, Game, Other), fixed, each with its own Incomplete and Finished folder (`config.toml` `[folders.categories.<name>]`, the keys they always had; §7A.4). A content type applies to the torrents of its type that no group takes. Groups come first in the list because they are checked first: the list reads in the order of evaluation, like Seeding with the Default rule last. (This editor moved here from Settings → Folders on 2026-12-02, so there is one place for folders by content; nothing in the files moved.)

Every entry shows how many torrents it governs; its editor shows the first 50 of them by name with what else decides for them ("seeding from “TL”", "folders from “Reality”"), and a footer with what saving would change, Revert, Save and **Run on Existing…** (§7.6).

### 7.1 Matching
- `tracker`: hostname glob (`tracker-x.org`, `*.tracker-y.net`) matched against any of the torrent's announce URLs. Passkeys in the path are ignored.
- `private`: true/false (BEP 27 flag).
- `category`: detected content type (§7A.2): `movie`, `tv`, `music`, `audiobook`, `book`, `software`, `game`, `other`. Can be combined with `tracker`, e.g. "tracker Z **and** TV".
- Rules are evaluated on add and re-evaluated live when edited. The editor previews the effect ("affects 48 torrents").

### 7.1a Content groups (`[[content]]`)
The user's own kinds of content ("Reality", "Cooking"), in Settings → Rules → Folders by content, stored as `[[content]]` tables in `rules.toml` next to `[[rule]]`:
```toml
[[content]]
id = "reality"
name = "Reality"
icon = "reality"
terms = ["below deck", "the traitors"]
match = { private = true }          # optional: tracker / private / category, ANDed with the terms
incomplete_dir = "/Volumes/Media/.incomplete"
finished_dir = "/Volumes/Media/Reality"
goal = { kind = "ratio", ratio = 2.0 }   # optional seeding actions, as a rule has them
```
- **Name terms.** A torrent is in a group when one of its terms is found in the torrent's name. Both are reduced to a key first: lowercase, accents folded (`é` → `e`, `ß` → `ss`, `æ` → `ae`), every character that is not a letter or digit dropped (spaces, `.`, `_`, `-`, brackets). So "below deck" matches `Below.Deck.S11E02`, `below_deck`, `Below-Deck` and `BelowDeck`. A term is found inside longer words too ("deck" matches "Tdeckhand"): the editor warns about a term shorter than 3 characters after this, and its list of matches shows the false ones. A term with no letter or digit matches nothing (warned about); a group without a usable term matches nothing. One matcher (`seedwell_state::name_match`) serves the engine, the rows and the preview; a torrent's name is keyed once per evaluation.
- **The first enabled group that matches is the torrent's group.** Its folders come before every other folder but a path chosen at add (§7A.4). Its seeding fields are laid over the Seeding resolution (§7.2):
  - **On a public torrent whose Seeding rule is not a tracker's**, field by field: its goal, priority, action at goal, upload limit and inactive condition where it sets them, else the Seeding rules'.
  - **On a private torrent, or one whose Seeding rule its tracker chose** (matched by tracker, or linked from the tracker's profile), the group can only add obligations: the goal is reached when both the rule's and the group's are (where the two cannot be written as one goal, the larger ratio and the longer time together); the action at goal stays the rule's (a group never has a tracker's torrent removed or its files deleted); the inactive stop never comes sooner (the smaller threshold and the longer window; off when either is off); the upload limit and the priority never go lower than the rule's.
  - **The minimum seed time** is always the longer of the group's and the Seeding rules' (with the private floor).

  A group says what the content is, not where it came from, and cannot know a tracker's rules; the editor says so ("On private trackers, and where a tracker's own rule applies, this group can only seed longer…"). A rule forced on a torrent by hand keeps its seeding; the group then gives only its folders. New groups' folders apply to new torrents and to re-placement (§7A.5, §7.6); saving a group moves nothing by itself, as a rule's `finished_dir` never did.
- **Icons.** A group has one of 36 icons (`tv`, `movie`, `reality`, `documentary`, `comedy`, `crime`, `kids`, `anime`, `cooking`, `home`, `sport`, `fitness`, `cars`, `nature`, `animals`, `travel`, `news`, `science`, `space`, `history`, `education`, `music`, `concert`, `podcast`, `audiobook`, `book`, `comics`, `art`, `photo`, `home-video`, `games`, `apps`, `world`, `star`, `heart`, `tag`), picked in a grid. The core holds the id; each app draws it with a symbol of its own (the Mac: SF Symbols, `ContentIcon.symbol`). An unknown id in a hand-edited file is warned about and drawn as `tag`.
- **Where it shows.** A torrent in a group shows the group's name and icon where its category's label and symbol show: the row's pill, the notifier's pill, the chooser's card ("Reality · Below Deck", with "TV · 98% confident" under it), Get Info's subtitle and the menu's lines. The content type stays in view: in the pill's help ("Reality (TV). Show only TV"), on Get Info's *Category* line under a *Group* line, and in the chooser. A click on the pill still filters by the category, because the list's filter and the detection are by category; the help says so. The built-in content types keep their fixed symbols.
- **Files.** Ids are one space with the rules' (a duplicate is refused); old files without `[[content]]` load unchanged and are written without it; an older build keeps the tables as unknown keys. A bad icon or term is a warning, never a refused file; an over-long term (200 characters), more than 1000 terms, or a bad folder is refused like any invalid value.

### 7.2 Actions
| Field | Values | Meaning |
|---|---|---|
| `on_complete` | `seed` (default) / `stop` | `stop` = never seed (tracker X) |
| `stop_when` | `ratio`, `seed_time`, `mode = any\|all` | seeding goal (tracker Y: ratio 1.0) |
| `stop_when_idle` | `{ below = "1 GB", hours = 150 }` / `false` | stop seeding a torrent that uploaded less than `below` in the last `hours` of seeding (§7.5). Absent = the global setting, `false` = off for this rule |
| `min_seed_time` | duration | hard floor that overrides `stop_when` (hit-and-run protection). Unset = the global private floor below for private torrents |
| `at_goal` | `stop` (default) / `remove` | `remove` removes the torrent but keeps the files |
| `priority` | `high` / `normal` / `low` | see 7.3 (tracker Z) |
| `finished_dir` | folder | overrides the finished location (§7A.4) for this rule; a plain folder, the torrent's own layout goes below it (§7A.3) |
| `up_limit` / `down_limit` | rate | per-torrent caps. Only `up_limit` is enforced today (a torrent's upload); a download cap is set for a whole favorite tracker instead (§7E.4) |

**Ratio** = uploaded ÷ the larger of downloaded and the verified bytes held (qBittorrent's rule, and how trackers count it). *Uploaded* is the piece payload written to peers; *downloaded* is the size of the pieces that passed their hash check (§7B.2), so data that failed its hash never lowers a ratio. A partial selection is measured against its part (1.8 GB of 14 GB held, 3.7 GB up = 2.06), and a torrent added already complete (cross-seeding, downloaded = 0) against what it holds. Seeding goals use the same ratio.

**Resuming a torrent stopped at its goal** keeps it sharing: its goal becomes the user's own "Seed forever" (the rule's floor stays), shown in Get Info; *Rule default* hands it back to the rule. Without this the next goal check would stop it again within a minute.

**Global private floor.** `config.toml` `transfers.private_min_seed_secs` (seconds; default **10 days**, `0` = off; Settings ▸ Transfers ▸ Seeding ▸ "Private torrents") is a hit-and-run floor for every torrent with `info.private = 1`: its seeding goal cannot count as reached before it has seeded this long. It is resolved with the rule, in one place (`RuleSet::resolve_with_floor`), so the app and the CLI (`settings`) agree:
- a rule's own `min_seed_time` wins (set = use it, even a shorter one); unset = the global floor, or the Default rule's `min_seed_time` if that is longer;
- public torrents are unaffected (they keep the Default rule's floor, if any);
- it holds back goal-based stopping and removal only: pause, stop and remove by hand work at any time;
- it applies to private torrents that are already seeding as soon as the setting loads or changes (rules are re-evaluated); torrents already stopped at their goal stay as they are;
- goal text names it: "Ratio 1.0 or 7 days, at least 10 days (private)", "Then seeds until ratio 1.0 or 7 days, at least 10 days (private)", in Get Info too.
Config version 4 added the key; a version 3 file loads with the default and is rewritten once, with the usual backup, keeping all other settings and unknown keys.

### 7.3 What "priority" means **[DECIDE: confirm]**
`high` torrents:
1. jump the download queue;
2. get a larger bandwidth share when global limits are saturated (weights 4 : 2 : 1);
3. get upload slots first while seeding;
4. are never paused by "max active" queue limits.

**Stalled downloads do not hold a slot** (qBittorrent's "slow torrents do not count"). A running download that moves under 2 KiB/s for 60 s is *stalled*: it stops counting toward "max active downloads", so the next queued download starts, and the row says "Stalled — not counted in the queue" (a tracker problem, if there is one, is shown instead). It counts again after moving at least 2 KiB/s for 60 s; a rate that flickers around the threshold never flips (hysteresis both ways). A torrent that is verifying is never judged, and one whose disk refuses writes counts as stalled until it recovers. To bound memory, at most twice "max active downloads" downloads run at once (stalled ones included; `high` priority and torrents someone is streaming are never held back and may exceed it). Active downloads always get their slots first; stalled ones use what is left of the cap, earliest in the queue first. The thresholds are constants of the engine (`stall_rate` 2048 B/s, `stall_after` 60 s), not settings.

**Disk space: nothing downloads what does not fit.** A torrent starts downloading, or takes more wanted files, only
when the bytes it still has to download fit where it writes. *Still to download* is the bytes of its wanted pieces
that are not verified yet, padding aside (BEP 47 padding is never written), so a torrent that is 90 % there needs room
for the last 10 %. *Fit* means: the free space of the volume, less what every other running download drawing on the
same free space still needs, less 1 GB that always stays free (the margin a move keeps, §7A.5); a torrent staged on
another volume must fit on both. Volumes that share their free space count as one: on the Mac the volumes of one APFS
container. Free space that cannot be read (some network volumes), or that a volume does not report within 0.3 s, holds
nothing back; a volume that does not answer never holds up the engine for longer, and is not asked again until it
answers. There is no way around the rule:
no setting, flag or "start anyway".
- **One gate.** Every download starts without leave to download: it loads and verifies, then the engine admits it in
  queue order with the exact bytes it found missing. Every way a torrent starts ends there: an add (a file, a magnet
  once its metadata is in, a watch folder, an agent), Start in a chooser or the notifier, `seedwell start` (every
  file) and `--suggested`, agents' `choose_files`, the end of a countdown (§7A.7), resume and Resume All, the queue
  giving a slot, the launch, and files ticked later (Get Info ▸ Files, the file tree, a skipped file streamed).
- **Other downloads** are the downloads admitted to download (a slot, not paused, not waiting for room), with what
  they still need. Paused, queued and waiting ones hold nothing, nor do ones still verifying (they write nothing
  before they are admitted, in queue order, against what is admitted then), nor one in upload mode after a refused
  write (it downloads nothing until its retry, which checks the room again). So two downloads that each fit alone never fill the disk
  together: the second waits, and starts when the first is done, paused or removed.
- **Waiting for room.** A download that does not fit stays queued (no slot, no connections) and its row says why:
  "Not enough space: 3.0 GB still to download, 2.5 GB free (1 GB stays free)", or "(1.2 GB for other downloads, 1 GB
  stays free)" when others take the room. It starts by itself, in queue order, as soon as it fits. The engine looks
  at the free space every 5 s while anything downloads or waits for room (one `statvfs` per volume, shared by every
  torrent there); nothing is looked at while nothing downloads.
- **Space that runs out mid-download** (another app takes it): when a volume is down to the 1 GB, its running
  downloads stop asking for blocks before a write fails (blocks already asked for still arrive), keep serving what they
  have (upload mode, as below) and say why on the row; they go on by themselves once what they need fits again.
  **Notification**: the stop also sends one notification, "Downloads paused: disk almost full", whose body names the
  volume (a mounted volume's name, a drive letter, else the folder's), the free space and how many downloads wait:
  "3 downloads wait for room on Data (900 MB free). They continue by themselves when there is space." The engine raises
  it (`EngineEvent::SpaceLow`, the host's `on_space_low`) once per look and volume, not once per torrent, and again for
  a volume only when its downloads ran again and stopped again more than 30 min after the last notice
  (`space_notice_every`). It is not raised for a torrent refused or held at its start (the chooser and the row say
  why), a new torrent that waits for room, or files ticked that no longer fit; nothing is said when the downloads
  resume (the rows show it). It follows Settings › Notifications › Problems; a click opens the window on Downloads.
- **What can never fit is refused**, with the reason, and nothing changes: a choice for a held torrent that would not
  fit even with no other download running (it stays held: "…: pick what to download, or cancel the add"), and files
  ticked later on that would not ("…: the files stay as they were"). A held torrent never verified whose chosen files
  are at its destination already (cross-seeding; the 64 biggest are looked at) is let through: verifying writes
  nothing, and its admission decides with what it really misses. What fits once the other downloads are done is
  accepted and waits. A countdown on a torrent that could never fit does not start it: the torrent stays held for a
  choice (the chooser opens with nothing ticked, saying why), and its Start Now says why; one whose data is there
  already starts, as above.

### 7.3a Speed limits: which cap applies
Four caps can apply to the same bytes, each a token bucket charged with what a peer connection moved ("debt model": the connection pauses for as long as the debt takes to pay back), and the **strictest wins**, because a connection waits for the longest of the waits:
1. the **global** download and upload limit (Settings ▸ Transfers, or *Limit Speed (alt.)* while that is on), shared by torrents and direct downloads, split 4 : 2 : 1 between priorities (§7.3);
2. the favorite tracker's **shared** download / upload cap (§7E.4): one bucket for all of that tracker's torrents together;
3. the torrent's **own** upload cap from its rule (`up_limit`, above).
A cap that is not set costs nothing: a torrent with no limit anywhere makes no limiter call and takes no lock. Limits are bytes per second in the files (`0` or absent = unlimited); the app shows them as a number with a unit menu, **MB/s by default and KB/s optionally** (decimal, 1 MB/s = 1,000,000 B/s; an empty field is *Unlimited*; "2,5" and "2.5" both mean two and a half).

### 7.4 Example
```toml
[[rule]]
name = "X – download only"
match = { tracker = "tracker-x.org" }
on_complete = "stop"

[[rule]]
name = "Y – seed to 1.0"
match = { tracker = "*.tracker-y.net" }
stop_when = { ratio = 1.0 }

[[rule]]
name = "Z – priority, H&R safe"
match = { tracker = "tracker-z.cc" }
priority = "high"
stop_when = { ratio = 2.0 }
min_seed_time = "72h"

[[rule]]
name = "Public software – seed longer"
match = { private = false, category = "software" }
stop_when = { ratio = 3.0 }
finished_dir = "~/Software"

[default]
# no stop_when: seed forever (the shipped default)
```

**The Default rule seeds forever** (the user's decision of 2026-11-11), as qBittorrent and Transmission do: low power (§5) keeps an
idle seed cheap, and a goal is the user's to set. Until then it stopped at ratio 1.0 or 7 days, which stopped private torrents at
ratio 0.0–0.1 after their 10-day floor while peers kept asking for them. A `rules.toml` of version 1 that still holds that old default
written out (ratio 1.0 or 7 days, stop) is read as "seed forever" and rewritten once as version 2; any other goal or action there was
chosen and stays. A torrent stopped at its goal whose rule now seeds forever shares again, through the start queue, whether the rules
changed while running or it launches with them (the migration happens before the launch); one whose goal was only
raised stays stopped (resuming it is the user's, as with a changed private floor).

### 7.5 Inactive seeds (`stop_when_idle`)
A second, independent stop condition next to `stop_when`: **stop seeding a finished torrent that uploaded less than `below` during the last `hours` hours of seeding** (typical: 1 GB in 150 h). It makes cleaning up dead seeds automatic while busy ones keep going. Either condition may stop a torrent; off by default.
- **Settings.** Global default: `config.toml` `transfers.idle_min_upload_bytes` (decimal bytes, `0` = off) and `transfers.idle_window_hours` (default 150, 1..=8760); Settings ▸ Transfers ▸ Seeding ▸ "Inactive seeds": "Stop seeding when less than [ 1 ] [GB] uploaded in [ 150 ] hours" (empty = off; MB/GB/TB menu, like the speed limits). A rule overrides it in `rules.toml`: `stop_when_idle = { below = "500 MB", hours = 72 }` (`below` is `"1 GB"`, `"500 MB"`, `"2 TiB"` or a number of bytes; `hours` defaults to 150) or `stop_when_idle = false` to switch it off for that rule's torrents (Rules editor: Same as Settings / Off / Custom). CLI: `seedwell settings set transfers.idle_min_upload_bytes=1000000000`.
- **Hours of seeding, a running window.** Only time the torrent actually seeds counts (app running, torrent active and finished). A paused torrent, a closed app or a Mac that was off neither adds time nor ages old uploads out, so launching after a week away stops nothing. The window slides: at any moment it covers the last 150 hours of seeding.
- **Never too early.** It cannot fire before the torrent has seeded one full window since it finished, since the condition was switched on (or its numbers changed), or since the user last resumed it by hand (a resume restarts the window, so it is not undone an hour later). The private floor and a rule's `min_seed_time` win: nothing stops before them.
- **Stopping** is the same state as a reached goal (`Want::GoalReached`, Stopped group, `Stopped/` status folder, the rule's `at_goal` action). Words come from the engine: row "Ratio 0.4 · Stopped — 0.3 GB uploaded in the last 150 h"; goal text "Ratio 1.0 or 7 days, or less than 1 GB in 150 h" (or "Seed until less than 1 GB in 150 h"); Get Info "Inactive: Uploaded in the last 150 h: 0.3 GB (stops below 1 GB)"; CLI `info` prints the same.
- **Memory.** A finished torrent that has the condition keeps a ring of 25 `u32` KiB counters (24 slots of window/24 seeding time plus the one being filled, so the sum always covers at least a full window) and a few counters: 127 bytes serialised, about 150 bytes in memory including the box; torrents without the condition keep an 8-byte `None`. It is updated on the existing goal check (no timer per torrent), saved at most every 5 minutes (and when it is created, stopped or reset) to `state/idle/<info-hash>.bin`; losing that file only restarts the window. After a restart, uploads made since the last save count but the unobserved seeding time does not age the ring.

### 7.6 Run on Existing
Rules apply to torrents already in Seedwell as soon as they are saved, except where the user decided by hand: a goal or priority set on the torrent (Get Info), and where its files are (a saved folder change moves nothing by itself, §7A.5). **Run on Existing…**, in the footer of every entry's editor (a seeding rule, the Default rule, a content group, a content type), applies the entry as saved to the torrents it governs now:
- **Folders**: of its torrents, those whose Finished folder this entry decides (the group's folder, the rule's own, the Default rule's, the content type's, in the order of §7A.4; a tracker's folder belongs to no entry) and that sit elsewhere move there, through the ordinary relocation of §7A.5 with all its safety (never an overwrite, the free-space check of the largest move plus 1 GB, seeding goes on from the old place until the copy is verified, a failed move leaves the torrent seeding where it was). Torrents already in place are left out. A torrent whose files another torrent shares (cross-seeding) is left where it is, with the reason: moving one would take the files from under the other.
- **Seeding**: a goal or a priority set by hand goes back to the rules (`EngineHandle::follow_rules`, per value) only where this entry sets that value and it then applies: a group's not on a torrent with a rule forced by hand, a rule's not where a public torrent's group sets that value itself.
- **First it says what it will do**, in the core's words, as a question: "Run “Reality” on existing torrents? Moves 12 torrents (34 GB) to /Volumes/Media/Reality; seeding goes on meanwhile. Applies its seeding to 3 torrents whose goal or priority was set by hand. Leaves 1 torrent as it is: Below.Deck.S02: its files are missing." Torrents it cannot move now are named with the engine's reason (files missing, already moving, still finishing, waiting for a choice, files shared with another torrent, placed by hand: a folder chosen when it was added, or Move to…; a torrent placed by hand is named only when the rules would put it elsewhere). Reasons are grouped, each with its count and at most three names, so the question stays short. With nothing to do it asks nothing and says so.
- The plan (`Core::rule_run_plan`, off the UI thread: it plans each move without moving) is exactly what the run then hands to the engine (`Core::rule_run`); a save hands the saved rules to the engine at once, and `rules_run` does so before it plans, so a run right after a save plans with what was saved; the footer then reports what was queued and done and what was not, with the reasons. Moves show on the rows ("Moving… 42%") and the menu bar's move bar as every move does. An entry with unsaved edits saves first: the button waits for Save.

## 7A. Watch folders, content detection and locations

Pipeline for every new torrent, whether it came from a watch folder, a drop, a double-click or a magnet link:

```
 .torrent / magnet ─▶ parse ─▶ detect category ─▶ match rule ─▶ choose location ─▶ download ─▶ seed per rule
                                  (§7A.2)          (§7.1)        (§7A.3, §7A.4)
```

### 7A.1 Watch folders
- Default: `~/Downloads`. Users can add more folders.
- Folders are watched with **FSEvents**, with no polling and no idle wakeups.
- A file counts as ready when its size has been stable for 1 s. This avoids partial browser downloads (`.crdownload`/`.download`) and Safari's `.download` bundles.
- Duplicates (same info-hash) are ignored, with a notification. **Exception, public torrents only:** the announce URLs of the new `.torrent` or magnet (`tr=`) that the existing torrent does not have are merged into it (exact URL, its http/https twin and a second URL of a tracker profile it already has are skipped; each becomes a tier of its own; at most 8 added over the torrent's life, the ones it came with not counted) and the user is told "Added 2 trackers to <name>" instead of getting an error. The new trackers announce `started` through the normal per-host gate (§7B.3, §7C.2). Never when the existing torrent is private, or is a magnet whose metadata has not arrived yet (privacy unknown): that add keeps the plain "Already added" answer. The merged list is stored with the torrent. A duplicate of a torrent still held (counting down to its start, or waiting for a choice, §7A.7) says so ("Already in Seedwell — <name> is about to start", or "is waiting for you to choose what to download"), and a click opens the starting notifier on it (shown again if it was put away) or its chooser.
- Per-folder settings:
  - **Mode:** add automatically, or ask first (shows the add panel).
  - **After adding:** move the `.torrent` to Trash (default), move it to an archive folder, or leave it. The original is always kept internally in `torrents/<infohash>.torrent`.
  - **Optional forced category or rule:** e.g. `~/Torrents/Books` means "always book".
- Automatic adds post a notification, e.g. "Added *Night of the Living Dead (1968)* · Movie · tracker-y.net → ~/Media/Movies". Clicking it opens the torrent in the main window.

### 7A.2 Content detection
This runs **on-device, deterministic and fast** (< 1 ms per torrent), using only the metainfo:
1. **File profile:** extensions and size distribution.
   - Mostly `.mkv/.mp4/.avi` with one large file → movie candidate.
   - Many video files → TV.
   - `.flac/.mp3/.m4a` → music. `.m4b` → audiobook. `.epub/.pdf/.mobi/.azw3/.cbz` → book.
   - `.dmg/.pkg/.iso/.zip` with installers → software. In the UI `software` is called **App**; the engine id stays `software`.
   - **Games** (`game`, symbol `gamecontroller`) are decided *after* the rest and only out of a torrent that is Software or Other, so video, music and books are never turned into a game (a film called "The Game" stays a film). Evidence, one is enough: a bracketed repack tag (`[… Repack]`), or a `-GROUP` release suffix together with a game word (update, patch, DLC, GOTY, deluxe, campaign, early access) and no program words (macOS, x64, keygen, …), a console tag (`PS5`, `PS4`, `NSW`, `XBOX360`, `Wii U`, or `Switch` next to `NSP`/`XCI`), console files (`.nsp`, `.xci`, `eboot.bin`), `steam_api.dll`, a `setup.exe` with two or more `.bin` data discs, three or more engine archives (`.pak`, `.vpk`, `.bsa`, `.unity3d`, `.pck`), or a tracker category that says games. Words of ordinary programs (Adobe, Autodesk, Office, Ubuntu, VST, …) veto the weaker name evidence. Games have their own place in Settings ▸ Folders like every category (`[folders.categories.game]`).
2. **Name parsing:**
   - `S01E02` / `1x02` / `Season 1` → TV (show, season, episode).
   - A year in brackets with resolution or codec tags → movie (title, year).
   - Artist – Album (Year) with format tags → music.
   - Version strings or `x64`/`arm64` → software.
3. **Tracker hints:** a `source` field in the info dict that names a category (a bare tracker abbreviation is ignored), and any category mapping configured per tracker.

The result is a **category plus confidence**, and the parsed fields (title, year, show, season, episode, artist, album, name). They name things in the interface (titles, smart add, icons) and match rules; they never name a folder or a file on disk (§7A.3).
- Below the confidence threshold (default 80%), the torrent becomes `other` and the add panel asks, even in auto mode (setting).
- A plain video, with nothing that marks a film or a show (no year, no episode, no release tags in the torrent name or the main file's name, and no tracker category), is `other` and decided: it is not asked about (2026-10-13; e.g. Big Buck Bunny from webtorrent.io, a talk, a home video).
- Users can always change the category; this re-applies the rule and, where the category has a finished folder of its own, the location.
- Junk files are skipped by default: `sample`, `.nfo`, `.txt` ads, `.exe` in a video torrent. They show as unchecked in the file list.
- **Optional, off by default:** online metadata lookup (TMDB / MusicBrainz / Open Library) for canonical titles. This is network access beyond BitTorrent, so it's strictly opt-in. **[DECIDE]**

### 7A.3 Placement: flat, with optional status folders
*(User decision, 2026-10-14: "where a file goes based on its content is too complex; we don't want folders based on authors and titles. Keep a flat structure." This replaces the destination templates, "Place & rename" and "Hardlink" placement of earlier versions.)*

**Flat.** A torrent keeps its own layout, unchanged, directly inside its finished location (§7A.4): a multi-file torrent in its top folder, a single-file torrent as the file, with the names the torrent gives. Nothing is renamed, nothing is filed under authors, titles, shows or seasons, and the content category never decides a folder name. `<finished>/<torrent name>` is where it is, whether detection ran or not. There is one placement and no setting for it.

- **Write to a staging folder first:** files are downloaded to the incomplete location (`…/.incomplete/`, §7A.4) on the same volume and moved into place (an atomic `rename`) when complete, so nothing half-downloaded is ever visible in the finished location.
- Name collisions are never overwritten: a move that finds the name taken gives the file a suffix (`name (2)`, §7A.5); a download whose own name is already taken by another file stops with "destination already exists" and leaves that file alone.
- **Torrents placed by earlier versions** (destination templates, file-by-file placement) stay exactly where they are: their recorded paths are kept, nothing is moved automatically because of this change, and settings changes do not propose moving them.

**Organize by seed status (optional, off by default).** *Settings ▸ Folders ▸ Organize by seed status* (`folders.by_status`). When on, finished torrents live in a subfolder of their finished location named after their sharing state (§8.3):

| Folder | Torrents |
|---|---|
| `Active/` | Popular and Active |
| `Dormant/` | Dormant (no upload and no interested peer for 24 hours) |
| `Stopped/` | paused by the user, or stopped at the seeding goal |
| `Dead/` | the error has lasted over 24 hours, or the tracker says the torrent is unregistered |

- **Error** (a problem less than 24 hours old) is transient: a torrent in Error stays where it is.
- **No churn.** The folders are re-evaluated at most once an hour. A torrent moves to another folder only when two evaluations in a row agree (Stopped and Dead do not wait for the second), and never while it is uploading at that moment (it is tried again at the next evaluation).
- **Downloads in progress are never moved by this**: they are in the incomplete location, and a download that finishes lands in `Active/`. Torrents the user placed ("Move to…", a save path of their own) and torrents placed by earlier versions are left alone.
- **Moves are the ordinary relocation of §7A.5**: sibling folders on one volume, so `renamex_np` renames, journaled and crash-safe, never an overwrite (collision suffix), seeding pauses for milliseconds (measured: 40 files, 20 MB, 31 ms; state stays Seeding, peers stay connected). The folders a move (or a removal with its files) empties are removed up to the save location; Finder's own litter (`.DS_Store`, `._*`) does not count as content and goes with its folder, anything else keeps the folder untouched.
- **A move that cannot be done does not nag.** Before the first rename a preflight checks every source file for the lock flags (`uchg`/`schg`/append-only, Finder "Locked") and that the folders involved can be written. A failure is reported in words naming the file or folder: "“f22.bin” is locked (Finder › Get Info › Locked), so the torrent stays where it is", "No permission to change “Downloads”". The torrent keeps seeding where it is and gets no error state; the reason is remembered per torrent (`move_note` on its row, `seedwell debug health`). The automatic check re-runs only that preflight at each later evaluation, reports again only when the reason changes, and moves the torrent once the preflight passes. A move the user asked for ("Move to…", Move…) reports every failure.
- **Turning the switch on** asks "Move the N existing torrents to the new location?" (§7A.5) and files the finished torrents into the folders; **turning it off** asks the same and moves them back up. Declining leaves them where they are, and the hourly evaluation does not file them behind the user's back.
- The status folders sit inside the category, rule or app-default finished location, so a changed location moves a torrent with its status folder.

### 7A.4 Locations: incomplete and finished, per category
Every download has two locations:

- **Incomplete location**: where data is written while downloading (staging).
- **Finished location**: where the files live once complete. They are seeded from there; there is only ever one copy.

**App-level defaults** are set in Settings ▸ Folders. **Each category may override either one, or both** (plain folders; the category decides *which folder*, never a name inside it), in Settings ▸ Rules ▸ Folders by content (`[folders.categories.<name>]` of `config.toml`). A **content group** (§7.1a) may set both for the torrents whose names it matches. A rule may override the finished location for its torrents. A **favorite tracker** (§7E.6) may set its own Incomplete and Finished folders, and some per content type. **Precedence, finished location:** an explicit save path chosen at add > the content group's `finished_dir` > the matched rule's *own* `finished_dir` > the tracker's folder for the category > the tracker's folder > the Default rule's `finished_dir` > the app's category folder > the app default. **Incomplete location:** the content group's `incomplete_dir` > the tracker's folder for the category > the tracker's folder > the app's category folder > the app default. (A group is the most specific thing the user writes: a list of names. To keep a tracker's torrents out of it, the group takes a tracker condition.) A torrent held for a choice or a countdown shows the group's folder as its destination in the chooser and the notifier, as any other folder. (The Default rule's folder is an app-wide fallback, so a tracker's choice beats it; a rule the user wrote for a case stays stronger than the tracker.) With *Organize by seed status* (§7A.3) the status folder is added below whichever of the three applies.

**Different-disk warning.** When an incomplete location and the finished location it feeds are on different volumes (compared by device id of the nearest existing folder), Settings shows a warning next to the pair: "On different disks: finishing a download copies the files instead of an instant move." The pair is allowed; the warning only explains the cost. The same check runs when a disk is mounted or unmounted.

### 7A.5 Moving files after a location changes
When a finished location changes (app default, category override, a favorite tracker's folders, a torrent's category, "Move to…" on a torrent, or the *Organize by seed status* switch), Settings asks "Move the N existing torrents (X GB) to the new location?" and the files are relocated in the background:

| Case | Method | Cost | Interruption |
|---|---|---|---|
| Same volume | `renamex_np(RENAME_EXCL)` per file, directories created first | Microseconds per file, no data copied | Seeding pauses for milliseconds while that torrent's file handles close and reopen |
| Different volume | Stream copy with large unbuffered (`F_NOCACHE`) reads and writes, **hashing every piece as it passes** against the torrent's piece hashes; `fsync`; then switch the torrent to the new paths and delete the source | One sequential read and one write; the integrity check costs no extra I/O | **None for seeding**: seeding only reads, so it keeps serving from the source until the copy is verified, then switches over in milliseconds |
| Torrent still downloading | Only the finalize target changes; data in the incomplete location is moved when the download finishes | Zero | None |
| Incomplete location changes during a download | Same methods as above for the partial files; that torrent's writes pause while its files move (instant on the same volume) | As above | Download of that torrent pauses during a cross-volume copy |

- **Crash safety:** every move is journaled (the finalize journal of seedwell-storage). After a crash it is resumed or rolled back; the source is deleted only after the destination is verified and the torrent's record points at it.
- **Scheduling:** at most one cross-volume copy per destination volume at a time; the copy is unbuffered (`F_NOCACHE`), so seeding and the Mac stay responsive without a speed limit (`advanced.move_limit_mib`, default 0 = unlimited; settings before version 6 that still hold the old default 100 become 0). Measured, 1 GiB verified copy within one SSD: about 1.4 GB/s. Re-pointing a category with hundreds of torrents queues them; same-volume moves finish almost at once.
- **Safety:** never overwrite (collisions get a suffix, §7A.3); refuse when the destination lacks free space for the largest pending torrent plus 1 GB; a failed or cancelled move leaves the torrent seeding from its original location.
- **UI:** the row shows "Moving… 42%" in its grey status line; the menu bar icon shows the green move bar (§8.1).
- **Torrents inside a synced folder** (§7G): folder sync never moves files from under a torrent. Turning *Files on
  demand* on for a folder whose files are here leaves them where they are (§7G.11, *Modes*); freeing a folder's local
  copies (its files moved into Seedwell's cache), moving a full folder (`sync move`) and adding a folder with its copies
  freed are refused while a torrent's files are at or below the folder (or its folder holds it), naming the torrents
  ("a torrent uses files in this folder", "3 torrents use..."). What counts is every place a torrent has files: where
  they are, its staging folder while it downloads, and where a move puts them (a move queued to a place not planned yet
  counts everywhere until it is planned). Paths are compared as the disk names them (links resolved: a folder added as
  `~/Movies`, a link to `/Volumes/Media/Movies`, is the folder a torrent saves to) and without regard to case on a
  volume that finds names in any case (APFS and HFS+ by default, NTFS). The check runs before anything starts and again
  once the folder has stopped, right before the move (stopping can take a minute; a torrent added meanwhile counts).
  After any move of a folder's files (a switch back to full, a move, a removal that puts an on-demand folder's files at
  its place, also one a start finishes from its journal) every torrent folder is looked at once, as after a disk is
  mounted, so a torrent that went missing-data because its files were moved away finds them again at once, from its
  record (no recheck). *Verify* (`recheck`) on a
  torrent in missing-data looks for its files again too, at once, checks them and seeds.

### 7A.6 Smart add: choose what to download (concept 10)
Detection exists to remove decisions, so the app asks only when there is a real choice. A single movie, episode, album or book with a confident match starts silently with a notification. The chooser appears **before anything is downloaded or announced** when any of these holds:

| Trigger | Detected from | Preselection |
|---|---|---|
| **Several items** | season pack, several seasons, complete series; movie collection (≥ 2 movies); discography (≥ 2 albums); book or audiobook bundle (≥ 3 titles) | everything the library does not already have |
| **You have some** | an item's files already exist at their place in the torrent's own folder (§7A.3) with the same size (for example a torrent added again after "remove, keep files"), or the same episode/title identity is there at another quality | those items unticked, labelled "In library" |
| **Platform variants** | software with several OS / CPU builds (`arm64`, `x86_64`, `win`, `linux`, `.dmg`, `.exe`, `.AppImage`…) | the build for this Mac only |
| **Very large** | total over 50 GB (Settings ▸ Transfers), or more than the free space at the destination (less the 1 GB kept free, §7.3) | everything; nothing when the whole torrent is more than the free space (below) |
| **Unsure** | confidence below 80 % (§7A.2), or a watch folder set to Ask first | everything; the category picker is highlighted |

- **The torrent's own folders, with the structure on top.** The list is the torrent's folder tree at every depth, in Finder's order (folders first): every folder has a fold chevron and a tri-state box that ticks or unticks everything in it; a lone wrapper folder (`Show.S01/`) is stepped into, and a small tree (14 files and folders or fewer) starts with its folders open, a bigger one closed, as the menu's file list (§8.2). Indentation is one step per level down to the fifth and no further, so deep trees keep their names. A file name too long for its row first leaves out the start it shares with the files beside it ("…S01E02.1080p.WEB-DL.mkv" under "Night.Harbor.S01E01…", cut after a separator so the episode number stays whole; the core's `short_title`) and is cut in the middle only when even that does not fit. The classification (TV by season then episode, movie collections by title, music by album, books by title, software by variant; junk such as samples, `.nfo`, screenshots and ads as **Extras**) works on the files wherever they sit, not on the rows: it decides what starts ticked (Extras unticked), the quick picks, the "In library" / "Other quality" badges (on every row whose files are all in the library), the words of the totals ("1 season + 2 episodes") and a folder's detail when it holds exactly one season or item ("10 episodes", "1080p WEB-DL"). So "Latest season" ticks the last season's episodes in one folder or spread over several, and a torrent whose folders do not match its groups reads as its folders, with the picks by episode. The folders are what the user finds again on disk, and they hold every file, also those the classification left out. Padding files are never listed.
- **Filter.** A list of more than 20 files has the file lists' small filter field ("Filter files") in the list's header line. It shows the files whose name or path (below the list's top) holds the text, case and accents aside ("cafe" finds "Café", also when the accent is a separate combining mark as macOS writes names; Latin letters lose their marks and ß, æ, œ, þ are spelt out), with the folders above them open, and "No files match." for none. While it is on, "Select all / none" and a folder's box act on the matching files only and their help says so; the selected size still counts every tick. Clearing it brings the folds back as they were. While the field holds text it owns Return and Escape (the buttons carry no keys then: a button's key would reach AppKit before the field and remove the torrent behind the user's typing): Escape clears it, and a second Escape is Cancel. Typing on narrows the last matches, so a keystroke on 200 000 files answers in milliseconds.
- **Big torrents.** The core hands the hosts the list in windows of rows (`Chooser::page`, `Chooser::rows`) and the hosts draw a lazy list of fixed-height rows: a look, a tick, a fold, a scroll or a keystroke costs the rows on screen, not the torrent's files (measured with `app/qa/capture_bigchooser.sh`: a 50 000-file torrent's block is up 0.45 s after the add, a 200 000-file one's 0.85 s, the engine's plan included; a tick, fold, "Select all" or filter keystroke holds the main thread under 45 ms on 200 000 files). The chooser is read and built on a thread of its own, one load shared by every place that asks, and a chooser let go is freed off the UI thread.
- **Quick picks** for TV: All · What I don't have (default when something is in the library) · Latest season. For collections: All · What I don't have.
- **Footer:** selected count and size and the free space at the destination, less the 1 GB the space rule keeps free (§7.3) ("1 season · 2.0 MB · 69 GB free"), then **Pause**, **Cancel** and **Start** on the bottom line.
- **Not enough space.** A torrent waiting for a choice whose files (the bytes it writes: padding aside, BEP 47 padding is never written) are more than the free space at its destination (less the 1 GB kept free, §7.3) starts with **nothing ticked**: Start is disabled until something is ticked, and the orange space note says "Not enough space for all of it (69 GB free, not counting the 1 GB kept free): tick what to download". The engine's preselection follows the same rule with the same size, so `needs_choice` for agents and `seedwell start --suggested` (and `choose_files` with the default) never fill the disk by default: they are refused with "Not enough space for all of it (25 MB free, not counting the 1 GB kept free): pick what to download, or cancel the add", as is a row's or the menu's Start in the app ("Couldn't start"). A choice the user ticked that could never fit (plain `seedwell start` ticks every file) is refused by the engine with what it needs and the room ("Not enough space: … : pick what to download, or cancel the add"), and the torrent stays held (§7.3, *Disk space*). A choice of padding files alone is nothing selected. A category change (the free space may change with the place) applies the default again only to ticks the user never touched.
- **Engine:** a torrent that needs a choice is held in state **Awaiting choice**: a `.torrent` is not announced, not connected to peers and allocates nothing until confirmed; a magnet fetches metadata (that needs peers), then holds. Confirming sets file priorities (unticked = skip) and starts. Cancel removes it and leaves no files. There is no timeout: it waits for the user.
- **In the notifier.** The choice does not need the main window: the notifier popover (§8.6) slides out for every torrent that awaits a choice, and the choice is made right in it, **compact first**: the block shows the title, "Category · size · folder" and two buttons on the bottom line, right-aligned, **Cancel** then **Start** (Start takes **every file** unless the list was changed, and starts the torrent through the normal path; see "One pair of actions" below) and **Cancel** (removes the held torrent and moves the `.torrent` file it came from to the Trash, see "Cancel and the .torrent file" below; nothing was downloaded, so there is no prompt), and **Pause** at the leading edge (decide later, below). The **chevron** in front of the title (there is no Select Files… button; a 24 x 28 pt hit area) expands that block in place: the popover grows by a checklist of at most 220 pt that scrolls inside (same folder tree, filter, tri-state boxes and sizes as the chooser, "Select all / none", the selected size; everything but the Extras starts ticked), then **Pause**, **Cancel** and **Start**. The popover never opens the chooser window; the title and its line are one link that opens the main window on the torrent (§8.6). The popover and the main-window chooser ("Choose…" on the row, the menu, Get Info ▸ Files) show the same selection: one model per torrent, a tick in one is a tick in the other, and Start or Cancel in either resolves both. In either checklist a group's chevron only folds or unfolds it (a real 28 pt hit area; a click beside the glyph never ticks); a row's title and its checkbox tick it.
- **Watch folders and agents:** an auto-added torrent that needs a choice appears in the notifier, in Downloads and in the menu with an orange dot and "Choose what to download…". The notifier replaces the notification; only when it cannot be shown (no menu bar item) is there a notification that opens the chooser. Agents get `needs_choice` with the same structure and confirm through `choose_files` (Control level).
- **One pair of actions, everywhere, and Pause where it means something.** Whatever holds a torrent that is new or waiting (the notifier block, compact or expanded, an auto-start countdown block, the main window's row in selection mode, the chooser window, the context menu and the menu bar submenu of a held row) offers the same two actions: **Cancel** and **Start**, on the bottom line, right-aligned, Cancel first and Start (the prominent default) last; in a menu the items are *Start* and *Cancel*. **Pause** (decide later) is the third action where the torrent is shown by something that would otherwise stay in the way: the notifier's blocks (choice and countdown) and the chooser window of a held torrent, at the leading edge of the bottom line, no key. It leaves the torrent held: nothing downloads, announces or connects, a countdown stops (the engine's pause-countdown), and the block is put away (in the chooser window, the window closes and the notifier's block goes too); the torrent waits in Downloads and the menu with its orange dot and "Choose what to download…" (a stopped countdown with "Paused"), to be chosen later in the main window, the chooser window or the menu. **Putting the notifier away in any way is Pause for every block it shows** (its ×, a click elsewhere, Escape where no block owns it, the menu bar menu opening over it): one path in the core, `Starting::dismiss_all` calling `Starting::pause`. The main-window row and the menus have no Pause: they hold nothing open, so leaving the torrent alone is the same (a countdown row's check in the menu already stops its countdown). **Start** applies the current ticks and starts the torrent; a torrent that waits for a choice begins with **every file ticked except the Extras group** (samples, featurettes, `.nfo`), so Start without opening the list downloads everything but extras and the list always shows what Start will do; nothing else is excluded by default (no "already in library" rule; the chooser's quick picks "What I don't have" and "Latest season" are one click away); the chooser's quick picks ("What I don't have", "Latest season") are one click away. Start is disabled while nothing is ticked. On an auto-start countdown Start means start now. The word is Start for every held torrent, never Download or OK; only the chooser of a torrent that already runs (Get Info ▸ Files) says **Download** for the files it adds. The count of the choice is a line of text ("1 season · 2.0 MB · 69 GB free"), not in the button. **Cancel** removes the torrent and, see below, moves its `.torrent` file to the Trash. Keys, where the block owns them (an expanded checklist, or the only block): **Return = Start, Escape = Cancel, ⇧Escape = Cancel keeping the file.** Start Now is gone: a countdown's Start starts it now.
- **Selection mode in the main window.** A torrent that waits for a choice has a disclosure triangle in Downloads and, open, its file list under the row: the same folder tree, filter, checkboxes, sizes and ticks as the popover, on the **same model** (one per torrent): a tick in the window shows in the popover and the chooser window and back. The row's actions are **Cancel** and **Start**. Nothing downloads, announces or connects until Start; the torrent stays held and silent. The row's old "Choose…" button is gone (the context menu has *Choose Files…*).
- **Cancel and the .torrent file**. Cancel on a torrent that waits for a decision (a choice, or the countdown of §7A.7 turned into one by the chevron) removes the torrent **and moves its source `.torrent` file to the Trash** (the core's Trash seam, `move_to_trash`; never a permanent delete). **⇧-Cancel** removes the torrent and keeps the file where it is. The button always reads **Cancel**, a normal bordered button. While Shift is held a small caption, **Keep .torrent file** (11 pt, secondary), slides out just below it (0.18 s) and slides back when Shift is released; it hangs in the popover's own padding (a few points are reserved under the buttons of a block that has a file), so the popover never changes height. The hover text says both: "Remove this torrent and move its .torrent file to the Trash. Hold ⇧ to keep the file." With no file to trash there is no caption and no Shift variant: magnet links and web addresses (also a magnet link whose file list is being fetched), a file that is gone, or a file Seedwell does not own. Escape is Cancel and ⇧Escape is ⇧-Cancel wherever Escape cancels (the expanded block, the chooser window); the chooser window's Cancel for a held torrent asks "Remove …?" first and names what happens to the file.
  - *Where the file is.* The engine remembers the path **in memory, only for torrents that are still held** (`EngineHandle::held_source`): set when a torrent is added from a `.torrent` path (Finder open, drag and drop, File ▸ Open, the add panel, a watch folder, the "ask first" answer) and forgotten when the torrent is released (OK, Download, Start Now, the countdown ends) or removed. It is the file that is **left** after the folder's "after adding" action: the original path for "leave", the archive copy for "archive", nothing for "trash" or "delete". Nothing stores paths for every torrent, and a restart forgets it (a torrent held across a restart has a plain Cancel). Adds that carry the bytes only (the control socket and CLI) have no file.
  - *Safety.* Only a regular file (never a symlink or folder) whose name ends in `.torrent` and whose own info-hash is the cancelled torrent's is moved, and that is checked again, by reading the file, right before the move. Anything else is left alone and the torrent is still removed. If the Trash refuses, the torrent is still removed and a quiet notification says "Couldn't move <name>.torrent to the Trash".
  - *QA.* `SEEDWELL_QA_TRASH_DIR` (a folder under a temp root) makes the app move the file (and a synced folder removed with its files) there instead of to the real Trash; `starting cancel [name] keep` is ⇧-Cancel; `starting shift on|off` forces the Shift state of the button; `open-file <path>` opens a `.torrent` as Finder would.
- **One engine text.** Titles ("Sintel (2010)"), the line "Rule … · Saves to … · Then seeds until ratio …" and seeding goals in words come from the engine (`seedwell_classify::torrent_title`, `SeedGoal::describe`, `ChoicePreview::summary`), so the app and the CLI show the same text. The title is stored with the torrent and recomputed only when the category changes. A download whose remaining bytes do not fit waits for room, queued, with "Not enough space: …" on its row, instead of failing in the middle of a write (§7.3, *Disk space*).
- **Later changes:** Get Info ▸ Files reopens the same chooser for a running torrent, so more seasons can be added at any time; newly ticked items download into the same locations.
- **A finished torrent that gets more files is a download again**. The state is derived from the wanted pieces: a torrent whose wanted pieces are not all verified is downloading, whatever happened before. When files are ticked after it finished (Get Info ▸ Files, the file tree, the chooser, a skipped file streamed; files that could never fit are refused, §7.3 *Disk space*), or a recheck finds wanted pieces missing, the engine takes it out of Recent and Sharing (`finished_at` cleared and persisted, `seed_group` none), it takes a download slot like any download (queue rules apply) and shows progress over the wanted bytes, speed and time left. It keeps seeding the pieces it has. When the wanted pieces are complete again it is finished again with a new `finished_at` (Recently Finished for 15 h) and the "finished" notification is shown again. Seeding goals and the private floor never act on it while it downloads; the seed time it had earned stays counted.

  **Progress and time left of a download again**. A download measures *wanted* bytes only: the engine keeps the verified bytes of the wanted pieces (`wanted_done`, one `u64` in the shared counters; Cold torrents get it from the resume data) and the row's time left is `(wanted − wanted_done) / rate`, so a skipped file never lengthens it. The tracker's `left` is unchanged (whole torrent). When a finished torrent becomes a download again, the engine records `session_base = wanted_done` (persisted in `torrent-session.bin`, cleared when it finishes); the row's progress, the "2.2 of 9.8 MB" text and the menu's `NN%` count `(wanted_done − base) / (wanted − base)` (`session_done` / `session_size` on the row), so the new file starts at 0 % and ends at 100 %. Ticking more files while it is still downloading keeps the base; a fresh download has base 0. Sharing's "X of Y downloaded" still counts the whole torrent.

### 7A.7 A grace period before an auto-added torrent starts
A torrent that Seedwell would start without asking (the classifier is confident, ask mode is "never", or the watch folder is set to auto-add) does not start at once. It is added **held** for N seconds (Settings ▸ Transfers ▸ "Wait before starting", default 10, `0` = start at once, max 600) so that a wrong catch can be stopped before a single packet leaves the Mac.

- **Held, silent.** The same silent state as "awaiting a choice" (§7A.6) plus a countdown: no tracker announce, no DHT lookup or announce, no peer connection (incoming ones are turned away), no PEX, no metadata fetch for a magnet link, nothing allocated. The state is `pending`; the engine owns the deadline (a session job), so it holds with no window open, and the row, the FFI and the control layer report it with the deadline.
- **Applies to** `.torrent` files and magnet links from every source: watch folders, opening files, drag and drop, the CLI and agents. **Does not apply** when the chooser is shown already (unsure classification, Ask mode: the user is deciding), to paused adds, or when the caller chose the files. A magnet link has no file list yet, so it is held first and, once started, fetches its metadata and may still end in the chooser; ask mode "always" skips the wait for it.
- **Skip it.** `seedwell add --now` starts at once. The control layer's `add` answer carries `pending` (`starts_at_ms`, `starts_in_secs`, `paused`) and `list pending` finds the waiting torrents.
- **The user can:** **Start** (now), **Cancel** or **Pause** (§7A.6: the countdown stops, the block is put away and the torrent waits, held and silent, until the user starts it from the menu or the main window; putting the notifier away in any way is Pause too), or the **chevron** or the **title** (the countdown ends and the torrent stays held for the choice exactly as in §7A.6; the chevron expands the block inside the notifier (§8.6) with its checklist, the title opens the main window in selection mode (§8.3); **Start** starts the torrent with that selection at once, **Cancel** removes it and moves its `.torrent` file to the Trash, ⇧-Cancel keeps the file (§7A.6); for a magnet link the metadata is fetched first, the block reads "Fetching file list…" and the checklist follows).
- **Pause.** The user's pause of a torrent in its countdown (the menu's check, `seedwell pause`, an agent, Pause All) stops the countdown instead of pausing the torrent behind it; Resume (or Resume All) runs it on, with at least 3 s left.
- **Restart.** Quitting during the wait leaves the torrent held. On the next launch it is held again with a fresh countdown and the notifier comes back; a countdown the user stopped comes back stopped (with the fresh time left) and does not raise the notifier (it waits in the menu and the window like a choice), until the user resumes it (§10). Nothing ever starts without the countdown having run.
- **At the deadline** the torrent starts as the add would have, the notifier closes itself when nothing waits any more.
- **Notifications.** The notifier (§8.6) replaces the "Added …" notification of an auto-add that waits.

## 7B. Private tracker compliance (out of the box)

Private trackers ban clients that "report malformed stats" or "hammer our hardware". They also ban beta clients and forks or modified versions of mainstream clients. Seedwell has to be a model citizen with **no configuration**. Nothing below can be turned off in the UI.

### 7B.1 Honest identity
- A **unique peer-ID prefix** in Azureus style (`-XX1000-`), with a two-letter code nobody else uses (to be checked against the known client lists). The prefix carries the real version.
- `User-Agent: Seedwell/1.0.0`, with the real version.
- **Never spoof another client.** There is no option to change the peer ID or user agent. Pretending to be qBittorrent/Transmission is the "altered client" case trackers ban, and it would be deceptive. This is a hard non-goal.
- A **stable `key`** per torrent and session, and a peer ID that stays the same for the whole session.

### 7B.2 Correct stats: the #1 ban reason
- `uploaded` / `downloaded` are payload bytes only. Protocol overhead and re-sent data don't count. `downloaded` counts the size of each piece that passed its hash check and came from peers; data that fails its hash check, duplicate blocks and pieces still in progress are never in `downloaded`. Bytes of pieces that failed their hash check are reported separately as `corrupt=` on HTTP announces (sent only when non-zero, placed before `event`, as Transmission does; UDP has no such field), counted per tracker session like `uploaded`/`downloaded`. `uploaded` counts piece payload written to peers' sockets. All three restart at zero with each `started`; nothing from an earlier session, or lost in a crash, is ever replayed.
  - *How each is kept (Transmission's rule, checked against its source):* `downloaded` is credited when the piece passes its hash check (the same figure is the lifetime total behind the ratio and the statistics; the on-disk lifetime totals keep their format, but figures stored by earlier builds include hash-failed bytes and stay as they were). `corrupt` is credited with the piece size when the check fails and lives in memory for the session. `uploaded` is credited as the connection takes the bytes of a `piece` message (partial writes count their payload part; a block still queued when the connection ends is never counted). Download and upload speeds are a separate, block-based measure and do not read these counters.
  - *Crash loss:* a crash (no `stopped`) loses, as far as the tracker is concerned, the upload since the last announce: at most one announce interval of that session (the tracker's `interval`, 30 minutes on most private trackers, never less than its `min interval`; at 1 MB/s that is up to 1.8 GB, at 10 MB/s up to 18 GB per torrent at worst, usually far less because uploads are bursty). A restart starts a new session with `started` and zeros, so nothing is replayed or double counted. Seedwell's own lifetime totals are written every minute, so a crash costs them at most about a minute of transfer.
- `left` is exact. A torrent added already complete (cross-seeding) announces `left=0` and **never** sends `event=completed`.
- `left` counts every byte not yet verified, skipped files included (libtorrent's `bytes_left`), so a partial selection announces `left > 0` from the start and honestly follows the download.
- A torrent that was finished and then downloads again (files ticked, a recheck) keeps its tracker session: no extra `started`, regular announces just carry the new `left`, and `completed` is never sent a second time (the flag is persisted). A partial selection that finished does not send `completed` (not every piece is there); it is sent once when the torrent is really complete.
- Events follow the spec exactly:
  - `started` once per session;
  - `completed` exactly once, only when the download really finishes;
  - `stopped` on pause, remove and quit. Quitting waits briefly (≤ 3 s) to send these.
- Counters persist across restarts. The per-session reporting matches what trackers expect after a new `started`.
- **Reference behaviour:** the announce sequence and counter semantics must match the mainstream clients (qBittorrent, Transmission) (qBittorrent/libtorrent, Transmission, Deluge) **byte for byte where it matters**. This is checked by packet-capture comparison tests, not assumed. (Transmission 4.0.6 got banned over an announce bug, which shows how strict this is.)

### 7B.3 Don't hammer the tracker
- Announce intervals:
  - Always honour `interval` and `min interval`.
  - Never announce early, except `started`/`stopped`/`completed`.
  - "Force re-announce" in the UI is rate-limited to `min interval`.
- **Startup and wake:**
  - Announces are staggered with jitter.
  - At most N concurrent requests per tracker host (default 2).
  - Requests to the same host share one HTTP keep-alive connection.
  - So 200 torrents on one tracker can never cause a burst.
- **Quit** is the one exception, for `stopped` only: the process is leaving and a `stopped` has no use for pacing, so at quit all `stopped` announces go out together, up to 50 in flight over all trackers (the per-host cap and the token bucket do not apply to them), each given 3 s to connect and 2 s to answer once the request is written, and the whole quit (everything sent or given up) is bounded by 10 s. Same as libtorrent/qBittorrent (`max_concurrent_http_announces`, `stop_tracker_timeout`). A `stopped` caused by pause or remove while the app runs keeps the regular pacing. Never sent for a torrent that did not send `started`, or whose tracker halted it.
- Failures:
  - Exponential backoff.
  - `failure reason` is shown to the user. One that looks permanent (unregistered torrent, banned client, bad passkey) stops re-announcing until the user acts; any other is retried slowly (30 min → 1 h → … → daily, §7C.4).
  - `warning message` is shown.
- `numwant` is 200, what libtorrent and so qBittorrent ask (Transmission asks 80), and 0 on `stopped`; a response is read up to the same 200 peers. Scrape only when the UI needs it, no more often than the announce interval.

### 7B.4 Private torrent rules (BEP 27)
- Private torrents use **only** the trackers in the `.torrent`.
- DHT and LSD are off for them, and their info-hash never leaks to the DHT. **PEX is off by default** (BEP 27) and the user can allow it **per tracker**: a private tracker's page (§7E.1) has a *Peer exchange (PEX)* switch, off by default, with the warning "Only turn this on if the tracker's rules allow peer exchange. Most private trackers forbid it." It exists for private trackers only (favorites, automatically identified ones and Other private alike) and affects only that tracker's private torrents; public torrents never read it. Stored in `trackers.toml` (`allow_pex = true` on a favorite; `pex_trackers = ["example.org", "@other-private"]` for the others, by registrable domain), where an absent value is off and old files load as off. Saving an automatic tracker as a favorite takes the setting along; removing the favorite leaves PEX off.
- **One rule, one place** (`policy::pex_allowed`): `pex = global && (!private || tracker.allow_pex)`. The **master switch** is Settings ▸ Network ▸ *Peer exchange (PEX)* (`network.pex`, default on; footnote "Public torrents. Private trackers: off unless allowed on the tracker's page."): off means no PEX for any torrent, public or private, whatever the trackers allow (their switches show disabled with "Peer exchange is off in Settings › Network"). The setting is live: turning it **off** stops sending PEX and ignores received PEX on every connection at once (a peer that is merely late to notice is not punished); turning it **on** adds `ut_pex` to the extended handshake of new connections and re-sends the extended handshake on the open ones (BEP 10), no reconnect. A `ut_pex` message from a peer we never offered it to still counts as misbehaviour. PEX-learned addresses join the known peers (§8.3). CLI: `seedwell trackers` shows `[peer exchange off|allowed]` for private trackers and `seedwell tracker <name> pex [on|off]` shows or sets it (permission `full`; control method `set_tracker_pex`); the control `trackers` result carries `private`, `allow_pex` per tracker plus `other_private_allow_pex` and `pex_enabled`.
- Trackers are never added or removed, and the announce URL is never rewritten (a duplicate add of a private torrent merges nothing, §7A.1).
- Passkeys (which identify your account) are kept secret: never logged, and hidden in the UI and in copied magnet links.

### 7B.4a Hit-and-run protection (on by default)
Most private trackers ban accounts that stop a torrent before a minimum seeding time (often 48-72 hours, sometimes 10 days). Seedwell's global private floor (§7, `transfers.private_min_seed_secs`, default 10 days, Settings ▸ Transfers ▸ "Private torrents: seed at least") keeps every private torrent seeding at least that long before a ratio or time goal may stop or remove it, unless the rule that applies sets its own `min_seed_time`. It never blocks you: stopping, pausing or removing by hand is always possible.

### 7B.5 No stat manipulation, ever
No "report extra upload", no fake seeding, no ratio tricks, no super-seeding on private torrents.

### 7B.6 Release discipline
- Version numbers follow semver, and there is one release channel. There is no build-based gating: no build refuses a tracker, and there is no developer switch that changes what a build may announce to.
- Correct behaviour is enforced by tests (§7B.8), not by refusing trackers. Every build treats a private torrent like any other and announces with the same honest identity (§7B.1); Seedwell is exercised against private-tracker rules on local mock trackers only.

### 7B.8 Verification
- **Mock tracker test suite.** It checks event order, counter semantics, intervals, concurrency caps and the private flag, and fails CI on any deviation.
- **Byte-for-byte accuracy** (`crates/engine/tests/it/accuracy.rs`). Scripted wire peers count the payload crossing their own sockets and a loopback tracker records every announce; announced `uploaded`, `downloaded`, `left` and `corrupt` must equal the wire exactly for a normal download, a peer that sends a corrupt piece, a tracker outage, pause and resume, and a torrent added complete. `pex_policy.rs` covers the PEX matrix (§7B.4).
- **Capture comparison.** The same torrent goes through qBittorrent and Seedwell, and the announce sequences are diffed.
- **Soak.** Announce counts per host per hour are logged and asserted under the 30-day soak (§5A).

## 7C. Tracker communication: correct by construction

Tracker traffic is the most safety-critical code in the product. One bug here can get every user's account banned. Goal: **hammering is impossible by construction, and protocol errors are caught by several independent test layers before release.** "Zero risk" can't honestly be promised; this design gets as close as engineering allows.

### 7C.1 Standards we implement exactly
| Spec | What it governs |
|---|---|
| BEP 3 | HTTP announce: parameters, events, `interval`, `failure reason`, `tracker id` echo |
| BEP 23 | Compact peer lists (`compact=1`) |
| BEP 7 | IPv6 peers (`peers6`) and the `ipv6=` parameter |
| BEP 12 | Multitracker tiers: shuffle within a tier, promote the working tracker, fail over inside a tier. Every tier announces on its own schedule (§7C.4b) |
| BEP 15 | UDP tracker: connection-ID reuse (60 s), transaction IDs, retransmit timeout `15·2ⁿ s` |
| BEP 41 | UDP tracker URL path/options |
| BEP 48 | Scrape (only when needed) |
| BEP 24 | Tracker-reported external IP |
| BEP 31 | `retry in` on failure |
| BEP 27 | Private torrents |
| RFC 3986 | Exact percent-encoding of binary `info_hash` / `peer_id`. This is a classic source of bugs. |
| RFC 9110/9112 | HTTP semantics: redirects (max 3, same scheme or upgrade only), `Retry-After`, gzip, keep-alive, timeouts |
| TLS | rustls with full certificate verification and no insecure fallback |

The response parser is **strict but defensive**:
- Bencode is parsed to spec.
- Unknown keys are ignored.
- Missing or invalid `interval` falls back to 30 min.
- Absurd values are clamped:
  - `interval` below 5 min is raised to 5 min, unless the tracker also sets `min interval`, in which case we respect it with a 60 s floor;
  - `interval` above 24 h is capped at 24 h.
- Peer lists larger than the cap are ignored.

### 7C.2 Architecture: a pure state machine behind a single gate
```
 torrent events ─┐
 timers ─────────┼─▶  AnnounceStateMachine  ──(Request intent)──▶  HostGate  ──▶  HTTP/UDP I/O
 responses ──────┘    (pure, no I/O, no clock)                     (per host)
```
- **Sans-I/O state machine**, one per (torrent, tracker). Every policy lives here as a pure function `(state, input, now) → (state, intents)`: event order, intervals, backoff, counters. With no sockets and no real clock, it is deterministic and exhaustively testable.
- **HostGate:** the *only* code that can send a tracker request. The request type has a private constructor, so nothing else can even build one.
  - At most **1 in-flight request per (torrent, tracker)**.
  - At most **2 concurrent requests per host**.
  - A **token bucket per host** (default ≤ 1 request/s sustained, burst 3) as a **hard ceiling**. Even a logic bug elsewhere cannot exceed it.
  - **Only at quit** (`begin_quit`), `stopped` announces are released outside those two limits, bounded by one global cap of 50 in flight; an open host breaker still holds a host back and quit-time `stopped` failures never feed the breaker. Everything else, and every `stopped` while the app runs, keeps the limits above.
  - A **host circuit breaker:** if a host fails for many torrents at once, the *host* is paused with backoff. 200 torrents never retry independently.
  - HTTP keep-alive: one connection per host.
- **Persisted timing:** the last announce, the next allowed time and the `completed`-sent flag are stored transactionally per (torrent, tracker). Restarts and crashes cannot cause an early announce or a second `completed`.
- **Crash-loop breaker:** after 3 launches within 10 minutes that each followed a crash (a launch after a clean quit does not count), all announces are delayed, apart from `stopped`.
- **Fail closed:** if an invariant check fails at runtime, that host's announces stop and an error appears in the UI. Silence is safer than spam.

### 7C.3 Invariants (checked in tests and at runtime)
1. A non-event announce never happens before `max(interval, min interval)`. A manual re-announce never happens before `min interval` either, unless the user explicitly forces it ("Announce anyway", `--force`: at most once per tracker per 5 minutes, §7C.4, and never within 10 s of the previous announce). The independent audit (`audit.rs`, the machine's own self-check and the model checker) licenses exactly that forced announce, as its own send kind, and nothing else early: a forced ask can never halt a tracker, and a second one inside 5 minutes is not sent. Seedwell's own failure backoff is not a tracker rule and never holds a user's ask back.
2. Each tracker gets `started` before any other event in a session. `stopped` comes only after `started`, and nothing follows `stopped` except a new `started`.
3. `completed` is sent at most once per torrent, ever, and never for torrents added already complete.
4. Within a session, `uploaded`/`downloaded` never decrease, and `left` is never negative or larger than the torrent size.
5. Per-host requests never exceed the token bucket (apart from quit-time `stopped`, capped at 50 in flight globally), and there is never more than one in-flight request per (torrent, tracker).
6. The `key`, `peer_id` and `tracker id` echo stay the same for a session.
7. Private torrents: no request goes to any host other than their own announce URLs.

### 7C.4 Backoff and failure handling
Retry pace depends on what the torrent is doing. A download needs peers soon; a seed does not, and hundreds of seeds retrying quickly would waste wake-ups and tracker goodwill.

| Role | Transient failure schedule (+0–20 % jitter) | Cap |
|---|---|---|
| **Downloading** (incl. fetching metadata) | 1 min → 2 → 4 → 8 → 16 → 32 min | 1 h |
| **Seeding** (Popular / Active) | 15 min → 30 min → 1 h → 2 h → 4 h | 6 h |
| **Seeding, dormant** (§8.3) | 30 min → 1 h → 2 h → 4 h → 8 h | 12 h |

- Transient failures are timeouts, DNS errors, 5xx and connection resets. The role is taken when each retry is scheduled, so a download that finishes moves to the seeding schedule and a dormant seed that becomes popular moves to the faster one (never earlier than the retry already scheduled).
- `Retry-After` (429/503) and BEP 31 `retry in` are a floor: a downloading torrent waits exactly that long; a seeding torrent waits for whichever is later, the hint or its own schedule.
- `failure reason` that looks permanent (unregistered or not-found torrent, banned client, invalid passkey) stops announcing to that tracker until the user acts. **Ask Tracker Again** (row button and context menu, Get Info ▸ Trackers, `seedwell reannounce` / `seedwell debug announce`) is the user's act: it announces once more, never sooner than ten seconds after the last attempt; the answer says whether it went out or when it may. Nothing does this automatically. Any other `failure reason` (maintenance, "announce too frequently") is retried slowly: 30 min → 1 h → 2 h → 4 h → 8 h, then every 24 h. Seeding never silently ends for years because of one maintenance message.
- **A host that recovers helps its siblings.** When an announce to a host succeeds, every other (torrent, tracker) waiting in backoff on the same host whose last failure was the host's (5xx, timeout, connection refused or reset, DNS) has its retry pulled forward to 5–60 s from now (jittered, never within 30 s of its own last attempt or before a `Retry-After` hint, still through the per-host gate and never before the regular interval or `min interval`). Failures that are about the torrent (a tracker `failure reason`, a 4xx, a halt) are left alone. It happens at most once per recovery: a retry that fails again continues the normal backoff, and the next pull waits for a success of its own, so there is no retry storm. Not while an outage is declared (§7C.4c).
- **Ask Tracker Again always beats Seedwell's own wait.** A manual re-announce (row context menu, Get Info, `seedwell reannounce`) goes out now, through the per-host gate, whatever the backoff says (a halt, a slow `failure reason` schedule or a 15-minute seed backoff); the only floor is 10 s since the last attempt on that tracker (a double click). If it fails, the backoff restarts from that failure as usual. The **tracker's own `min interval`** is kept by default (private trackers can penalise early announces): the answer then says "the tracker asked for a minimum time between announces" with the time it allows the next one, which is a different message from "Seedwell is backing off after N failed tries". It can be overridden explicitly: `seedwell reannounce --force` or Get Info's "Announce anyway" (shown as "Tracker allows the next announce at 07:13 · Announce anyway"). Forced announces are limited to one per tracker per 5 minutes, so a loop cannot hammer. `--wait` waits up to 30 s for the answer and prints it ("ok: 12 seeders, 3 leechers" or the plain-language failure). The CLI prints the tracker's host only, never the announce URL or passkey.
- `warning message` is shown, and announcing continues normally.
- Sleep/wake and network changes only reschedule failed announces, spread across the same jittered scheduler. They never trigger a regular announce early, so no torrent ever announces twice in a burst. A retry waiting after a network failure (timeout, DNS, connect) is pulled in to 1–16 s from now, never within 30 s of the failed attempt and never inside a tracker's `Retry-After`. It happens **once per failure series**: a network change and a wake share the one pull, a pulled retry that fails again continues the normal growing backoff, and the next pull waits for a success (or for a new series of failures, after the user's retry or an outage's rollback). A Wi-Fi link that keeps dropping or a VPN that keeps reconnecting gets one early "are we back?" try per outage, not one per flap.
- **An outage is not the trackers' fault.** Failures that come from the network being gone do not escalate any backoff (§7C.4c): without that, a seed that was cut off for three hours would sit at the 6 h step for hours after the network returned.

### 7C.4b Multiple tiers: every tier runs alone
**Decision (2026-10, after a soak finding).** Each tier of `announce-list` is an independent announcer, as in Transmission. Inside a tier, BEP 12 applies: the first tracker that is not failing is the active one, a failing one is retried on its own backoff, a tracker that works is promoted to the front. Nothing that happens in one tier ever starts, stops, retires or reschedules a tracker of another tier.

The first model followed libtorrent's default (`announce_to_all_tiers = false`: announce to the first working tier only and hand over between tiers). That hand-over is what the soak caught. On the Ubuntu torrent, tier 1 (`torrent.ubuntu.com`) answered 503 and tier 2 (`ipv6.torrent.ubuntu.com`) worked with `interval = 1800`. When tier 1 recovered, tier 2 was suspended with a `stopped` 675 s into its interval, and the next tier 1 failure started it again with a second `started`. Both are announces the tracker had not asked for. libtorrent avoids this because it has no per-tracker sessions; ours do.

Rules (all covered by `crates/tracker/tests/multi_tier_independence.rs`):
1. A tracker that is mid-interval after a success receives nothing because another tier failed, recovered, was retried, or changed health. Its next request is its own regular announce, `interval` after its own last success.
2. A retry of tracker A never causes any request to tracker B in another tier. Inside a tier, a failing tracker that the set moves past (a later tracker took over and was promoted) is retired **without any request** if it never acknowledged `started`. A retired tracker that did acknowledge `started` gets one `stopped` and cannot be started again before its regular announce time (`Input::Retire`).
3. Each tracker keeps the event rules: one `started` per session, `completed` at most once, one `stopped` at pause/remove/quit. At quit every tracker with an open session gets one `stopped` attempt, no retry.
4. `http`/`https` spellings of one tracker (same host, path and query) in different tiers are one tracker: the later one becomes a failover in the earlier one's tier. Otherwise a private torrent that lists both would be announced to twice per interval.
5. Different hostnames with no shared tracker profile (`torrent.ubuntu.com` and `ipv6.torrent.ubuntu.com`, which exist to collect v4 and v6 peers separately) are two trackers in separate tiers; each announces once per interval. The per-host gate still applies to each.
   **Tracker profiles (§ trackers.toml):** tiers whose URLs the engine's profile matcher (`policy::match_profile`, the one that attributes a torrent to a profile) maps to the same profile are folded into ONE tier when the torrent is registered, so BEP 12 failover applies inside it and a tracker that is known under several domains is never announced to in parallel. A tier belongs to the profile of its first matching URL. The fold happens at registration; editing profiles later takes effect for torrents registered afterwards.
6. `set_port`, `set_crypto`, network change and wake move no healthy tracker's schedule in any tier (a network change only pulls failed announces in, once per failure series, spread by the wake jitter).
7. Dual-stack is handled inside one request by the transport (§7C.4a rule 1); it is never a reason to announce to another tracker.

### 7C.4c Outages: detect, hold, probe, release
**Decision (2026-10-15, after the qBittorrent comparison, `docs/qbittorrent-parity.md` area 3).** The tracker hub keeps one small piece of state beside its torrents: `Online`, or `Offline { since, reason, probe_at }`. Online it costs nothing but the handling of events. Offline it has exactly one timer, the next probe. Nothing is polled and no task exists per torrent.

*Entering Offline* (any of):
1. **The OS says so** (`NWPathMonitor`, debounced 3 s): reason `path`. No probe is made until the OS reports a usable path again.
2. **Inference** (the headless daemon has no path monitor, and the OS can be wrong): announces failed to *reach* at least 2 distinct tracker hosts (DNS failure, connection refused or unreachable, connect timeout; not HTTP errors, not `failure reason`, not a slow tracker) within 2 minutes, with no sign of life elsewhere in that time (an answered announce, a peer handshake, a DHT datagram, an accepted inbound connection). With a single tracker host in use, 3 distinct torrents failing is the evidence. One tracker being down never makes Offline: that stays per-tracker backoff and the host breaker. Reason `inference`.
3. **A wake from sleep** (workspace notification, or a wall-clock jump the monotonic clock did not see): a short check, not shown as an outage. The hub waits for the OS to report a path (or 5 s), then probes once.

*While Offline:*
- No announce, dial or DHT query is sent; the hub-wide `held` flag is one shared value, so a machine costs no extra memory. An announce that comes due is only marked due; a request still queued at the gate is withdrawn.
- **Backoff is frozen.** A network failure while Offline is not counted and schedules no retry. The failures that revealed the outage (2 minutes back) are rolled back, and the host breakers they opened are closed. `stopped` is never held.
- **The probe is a useful request, not a ping:** the next due announce of one torrent, preferring a tracker that answered recently, at +30 s, 1 min, 2 min, 5 min, then every 5 min (each ±20 %). Any answer of any kind (even `failure reason` or an HTTP error) proves the network. An OS "path satisfied" (after a loss), a wake, an accepted inbound connection or a DHT datagram triggers a probe right away, at most once per 10 s. If nothing is due, a probe has nothing to test with: when the OS or a sign of life vouches for the network the hub goes Online at once, otherwise it waits for the next step.
- Dials wait (their addresses keep their place, without strikes), the DHT sends nothing and runs no timer. The UI shows a quiet "Offline" where it shows the transfer rates; nothing modal.

*On recovery* (first answer): go Online; the announces that came due are released over 60 s with jitter (at least 3 s after the release) through the unchanged host gate (2 in flight and the token bucket per host, so 100 due announces on one host take about 100 s). A torrent whose announce did not come due keeps its schedule and sends nothing. Then, once: the DHT's bootstrap backoff starts over (it can sit at an hour) with one bootstrap, torrents with nobody connected forget their dial backoff, and the port mapping and listen sockets are refreshed. qBittorrent's "reannounce everything" is deliberately not copied: it breaks the per-host pacing and `min interval`.

*Invariants and tests:* nothing in this section moves a regular announce earlier than §7C.3 #1 allows. `crates/tracker/tests/outage.rs` runs 300 torrents on 3 hosts through 5-minute and 3-hour outages, one dead tracker, an unsatisfied path, a 10 h sleep and a captive portal on a virtual clock; the oracle of the property tests knows the rule. `crates/engine/tests/outage.rs` covers the running engine.

### 7C.4a Lessons from real client bans: regression suite
Every known tracker-ban bug in a mainstream client becomes a permanent test. The first one:

**Transmission 4.0.6, an HTTP announce spam bug (2024).** Many trackers banned this version.
- Transmission sent each announce **twice, over IPv4 and IPv6**, to the same tracker.
- On hosts without working IPv6, the IPv4 request succeeded and the IPv6 request failed. When both responses were processed in the same batch, the **failure overwrote the success**. The client then rescheduled "announcing in 20 seconds" instead of the tracker's interval of about 30 minutes.
- The IPv4 success also reset the failure counter, so the retry never backed off. Reports show 1–2.5 announces/min against a ~35 min interval.
- Transmission fixed it in 4.1.0 ("Fixed 4.0.6 bug where Transmission might spam HTTP tracker announces").

Design rules this produces for Seedwell:
1. **One announce per (torrent, tracker) per interval**, not one per address family. Dual-stack is handled by connection fallback (happy eyeballs), not by parallel announces.
2. If per-family announcing is ever added, each family is a **separate state machine with its own failure counter**. A failure in one family can never shorten the other's schedule, and success in one never resets the other's backoff.
3. **A success always wins over a concurrent failure** for the same logical announce, whatever the processing order.
4. The re-announce time comes only from the latest *successful* response's `interval`/`min interval`, or from backoff after failure. It is never earlier than `min interval` after a success.

Tests:
- **Property test:** every interleaving and ordering of {success, failure, timeout} responses for concurrent requests, delivered one at a time or batched, across many torrents announcing at once after idle. Assert invariants 1 and 5 of §7C.3 and rules 2–4 above.
- **Simulation:** a dual-stack host with IPv6 blackholed, 500 torrents, 24 simulated hours. Each (torrent, tracker) gets at most `ceil(24 h / interval)` + event announces.
- **Positive control for the detector:** run the real **Transmission 4.0.6** binary against the local mock tracker only, with IPv6 refused. The probe's `analyze` must flag it as **announce spam** (more than one non-event announce per `min interval`), while Transmission 4.1.x and Seedwell must pass. This proves the detector catches real bans before our client ever meets a real tracker. The banned build never talks to a real tracker.

Sources: transmission/transmission issue #7078 and PR #7086; 4.1.0 release notes; openwrt/packages issue #29085.

### 7C.5 Verification: layered, each layer independent
1. **Property tests** (`proptest`): random sequences of torrent events, responses, crashes and clock jumps. All 7C.3 invariants are asserted after every step.
2. **Model checking** (e.g. `stateright`): exhaustive exploration of the state machine for small bounds, covering every interleaving of pause, resume, complete, crash, failure and wake.
3. **Fuzzing** (`cargo fuzz`): bencode and response parsers, the UDP packet decoder and URL handling.
4. **Deterministic simulation:** 1,000 torrents × 50 hosts over 90 simulated days with injected faults (timeouts, garbage, 5xx, DNS loss, sleep/wake, crash loops), on a virtual clock. Per-host request counts are asserted against budget. This runs in minutes in CI.
5. **Real-tracker conformance in CI:** run against open-source tracker servers in containers, at least `opentracker`, `Ocelot` (the tracker behind many private sites), `XBT`, `Chihaya` and `Torrust`, over HTTP, HTTPS and UDP.
6. **Reference capture diff (real swarms, real clients):**
   - Install mainstream clients (qBittorrent, Transmission) side by side: Transmission, qBittorrent, Deluge, and optionally BitTorrent/µTorrent (note: adware).
   - Take official Linux ISO torrents (Ubuntu, Debian, Fedora, Arch). Rewrite only the tracker URL to point at our local **tracker probe**, a logging proxy that forwards each request to the real tracker and returns its real response. The announce URL is outside the info dict, so the info-hash and swarm are unchanged.
   - Every request and response is recorded over a scripted lifecycle: add → download → pause → resume → complete → seed → quit → relaunch → remove.
   - Our client must produce a semantically equivalent sequence. Any difference is a documented, deliberate decision.
   - Private-tracker passkeys are never used in these captures.
7. **Release gate:** no release ships unless layers 1–6 are green. The tracker module has mandatory review and no unreviewed changes.
8. **Runtime self-audit:** each host has local counters for requests per hour, errors and backoff state, visible in Advanced. If a host is ever over budget, the client self-throttles and records a diagnostic.

## 7D. Direct downloads (HTTP/HTTPS)

Large files from plain links get the same care as torrents: pause, resume, throttle and queue, and they go to their category's finished folder. **They never appear in Sharing**, because there is nothing to seed.

- **Adding:** paste a link (main window **+**), drop a link on the icon or window, or use the agent interface/CLI. If a URL serves a `.torrent` (by `Content-Type` or extension), it is added as a torrent instead.
- **Segmented download:** up to 4 parallel ranges per file (configurable), only when the server supports `Range` (`206`). Slow segments are split adaptively, with a single-connection fallback.
- **Reliable resume:**
  - The segment map is persisted.
  - On resume, the client validates with `ETag`/`Last-Modified` via `If-Range`.
  - If the file changed on the server, it restarts with a notice. It never stitches together corrupt data.
- **Throttle and queue:**
  - Downloads share the global download limit and the same queue as torrents ("max active downloads" counts both).
  - Per-download limits are available.
- **Integrity:** an optional expected checksum (SHA-256/SHA-1/MD5) can be pasted or passed by an agent. The client also auto-detects a matching `SHA256SUMS` next to the file. It is verified on completion and the result shown.
- **Polite to servers:**
  - At most 4 connections per host.
  - Honours `429`/`503` + `Retry-After`, with exponential backoff.
  - At most 10 redirects.
  - Full TLS verification.
- **Authenticated sources:**
  - A download can carry headers (e.g. `Authorization`, `Cookie`) for links that need a login.
  - They are stored in the Keychain and never logged.
  - They are scoped to that download's host and **never** apply to tracker traffic. Tracker identity stays fixed (§7B.1).
- **Same pipeline:** category detection (from filename and `Content-Type`), the category's finished folder (§7A.4), `.incomplete` staging, notifications and Recently Finished.
- **UI:** a link glyph on the file icon, and the host shown in the subtitle, e.g. "releases.ubuntu.com — 2.1 of 5.9 GB — 3 minutes remaining".
- **Out of scope:** browser extensions, video-site grabbing, FTP, and download "acceleration" tricks beyond honest range requests.

## 7F. Streaming: play while downloading

**Goal.** Press Play on a downloading video and watch it in the user's own player (VLC, IINA, QuickTime). Dragging the
player's timeline jumps there: Seedwell fetches that part first and playback resumes on its own. No built-in player.

### 7F.1 How it works (no player control channel needed)
- **Local HTTP with ranges.** Seedwell serves the file at `http://127.0.0.1:<port>/<token>/<file name>`: loopback only,
  a random 128-bit token per stream, `Accept-Ranges: bytes`, the full `Content-Length` and a content type from the
  extension. The token dies when the stream is closed, the torrent removed, or the app quits.
- **The request is the playhead.** A player seeking issues a new `Range: bytes=N-`; Seedwell moves the urgent window
  to the pieces covering N. While playing, the player's reads advance, and the read offset (playhead + player
  buffer) keeps the window moving. Several open ranges (players probe the index while playing) each get a window.
- **Never send unverified or missing data.** A read waits for its piece to arrive and pass its hash, then streams
  immediately; it never returns zeros or errors for "not yet". A read that waits longer than 60 s with no peer
  progress ends the response cleanly (the player shows its own error/retry).
- **The index first.** On Play, the first and last pieces of the file (at least 2 MB each, plus the MP4 `moov` or
  MKV `Cues` location when the header points to it) are fetched before anything else, so the duration and the
  timeline are right from the start.

### 7F.2 Piece order while streaming
- **Urgent window**: the next ~30 s of playback (estimated from the file's bitrate, at least 8 MB) after each live
  read offset, with deadlines nearest-first. Urgent pieces are requested from several fast peers at once (endgame
  style for just those blocks; duplicates cancelled on arrival) and from web seeds when present.
- **Read-ahead**: the following ~2 min at high priority.
- **Everything else follows the normal order** (rarest-first, after the first four pieces of a fresh download, which are picked at random so there is something to share quickly; libtorrent's `initial_picker_threshold`, same in streaming and plain mode), so the swarm keeps piece diversity. Pure sequential download is never
  used (bad for swarms and frowned upon by private trackers); stats and announces are unaffected.
- A seek far away drops the old urgent window at once (its outstanding requests become normal priority, not cancelled
  unless they are duplicates).
- Unselected files cannot be streamed; selecting a file for streaming selects it for download.

### 7F.3 Where Play appears
- On a downloading or finished video row (Movie and TV, and Other files with a video extension) once the start of
  the file is present; in a season pack each episode has Play (Get Info › Files and the row's context menu); the
  the menu bar's Recent rows have no Play (they reveal in Finder). Finished files open the file itself (no server needed).
- **Players: any installed one.** Seedwell lists the video players on this Mac (LaunchServices: apps that open the
  file's type, ranked by a known list) and launches each the way it accepts a URL:

  | Player | Launch | Notes |
  |---|---|---|
  | IINA | `iina://weblink?url=<url>` (or open -a) | everything mpv plays |
  | VLC | open -a VLC `<url>` | everything |
  | QuickTime Player | open -a, `<url>` | MP4/M4V/MOV only; AVFoundation sends many small ranged requests |
  | Infuse | `infuse://x-callback-url/play?url=<url>` | everything |
  | mpv, Movist Pro, Elmedia | open -a / CLI | when installed |

  "Play" uses the default player (Settings › General › "Play videos with": Automatic = IINA, VLC, Infuse, then
  QuickTime; or a chosen app). "Play With ▸" in the row and Get Info menus lists every installed player that can play
  this file's container; players that cannot (QuickTime for MKV) are left out, and with none left Play explains which
  player to install. Apps whose executable cannot run on this Mac (no arm64 slice and no Rosetta, e.g. an Intel-only
  VLC) are left out, and Play says to update that player. On Windows the executable's PE header names its CPU, checked
  against the PC's own: x86 apps run everywhere (WOW64), x64 apps on x64 and on Windows 11 on Arm (emulation; Windows
  10 on Arm has none), arm64 apps only on Arm. A player not in the table is offered when LaunchServices says it opens the type and is launched
  with open -a and the URL.
- **Several players at once.** Each Play makes its own stream (own token, own read cursors), so two episodes in two
  players, or the same file in two players, work together. Urgent windows of all live streams share the urgent
  bandwidth fairly; read-ahead is per stream.
- Players on other devices (Apple TV, phones) would need the server outside loopback, which the local-only rule
  forbids; not in scope.
- **Agents**: `stream_url(id, file)` returns the local URL (permission `control`; `file` defaults to the largest video or audio file); `stop_stream(token)`. CLI: `seedwell stream <id> [--file N]` prints the URL, `seedwell stop-stream <token>`.

### 7F.4 Budgets and tests
- Start to first frame on a healthy swarm: ≤ 5 s. Seek to an unfetched point: playing again in ≤ 4 s (healthy swarm,
  ≥ 5 MB/s, pieces ≤ 8 MiB). A seek must wait for one whole piece to be verified, so with larger pieces the budget is
  4 s plus the time to fetch one piece at the swarm rate (never serve unverified data to go faster).
- A stalled read means no growth in the awaited piece's received bytes for 60 s; a slow piece is never cut off.
- Measured 2026-10-11 (fake swarm 6 MB/s, 4 MiB pieces, 296 MiB 1080p): VLC 3.0.21 first frame 4.1 s, seek 2.0 s;
  AVFoundation (QuickTime) 1.0 s / 1.8 s; IINA 1.3.5 plays (first data past the index 1.4 s); libavformat (mpv/IINA
  engine) seek 0.7 s. No extra memory beyond the existing piece cache; the server holds no file data of its own.
- Measured 2026-10-12 with the real engine (`crates/engine/tests/streaming_players.rs`, release build): a throttled
  seeder (6 MB/s), a Seedwell leecher streaming a 296 MiB 1080p H.264 file (600 s, 4 MiB pieces) over loopback HTTP.
  First frame / seek to 70 % (about 7-15 % downloaded at the seek): AVFoundation (QuickTime) MP4 1.0 s / 2.1 s;
  libavformat (mpv, IINA engine) MP4 1.5 s / 1.0 s, MKV 0.8 s / 1.0 s (a second seek to 35 %: 1.0-1.7 s); VLC 3.0.21
  (universal build, headless, includes its own 1.8 s start-up on a local file) MP4 3.6 s / 2.3 s, MKV 3.6 s / 2.3 s
  (the very first VLC launch after a reboot took 5.2 s while it built its plugin cache). All within the budgets; every
  byte compared equal to the source. Web seeds (BEP 19) are not used for urgent pieces yet (the engine has no web seed client).
- Tests: Range edge cases (open-ended, suffix, past end, multiple), seek storms (50 random seeks), slow swarm,
  > 4 GB files, a stalled piece, the token refused from another host or with a wrong token, removal during play, and
  real players: headless VLC (`--start-time`, recorded Range requests, time from seek to playing), IINA and
  AVFoundation (QuickTime's engine: an AVPlayer test that loads the duration and seeks), plus two streams at once.

## 7E. Tracker profiles and statistics

### 7E.1 Trackers: automatic, and favorites
**Trackers are identified automatically; nothing is set up**. Public or private, every torrent is grouped by its tracker at run time:
- The group key is the **registrable domain of the torrent's primary announce host**: the first URL of the first tier (`announce` when there is no list). `tracker.example.org` → `example.org`, `bttracker.debian.org` → `debian.org`, `a.example.co.uk` → `example.co.uk`; an IP address or `localhost` is its own domain. Only the primary host counts: a public magnet that lists ten trackers stays in its first tracker's group and never merges groups together.
- The name is the domain without its TLD, first letter capitalised ("Debian", "Example"; an IP or `localhost` names itself).
- A torrent with no tracker at all (magnet or DHT only) is **Public**. A private torrent whose trackers cannot be parsed is **Other private**, shown only while it has something in it.
- Nothing of this is stored: no entry in `trackers.toml`, no history of its own, never a passkey (announce URLs are masked everywhere they are shown).

A **favorite** is a stored profile (`trackers.toml`) the user made with right-click → **Save as Favorite** on an automatic tracker. Only favorites have tracker-specific settings, except one: peer exchange (§7B.4) can be allowed for any private tracker, stored by its domain (`pex_trackers`) when it is not a favorite:
- **Name**, custom (starts as the automatic name).
- **Announce URLs:** a list of host or URL patterns, any number. "Save as Favorite" stores the bare primary hosts of the group's torrents; passkeys in the path or query are never stored (the same stripping for every pattern; a pasted full announce URL keeps only its address and the editor says "Passkey removed — only the tracker address is kept").
- Optional **rule** link (§7: "tracker favorite → rule" is the normal way to set seeding behaviour), optional colour/icon.
- Matching: each announce URL of a torrent is checked against the favorites' patterns; the best match wins (exact URL, then host and path, then host; earlier URL, earlier favorite). A favorite takes precedence over the automatic grouping, so a torrent moves into a favorite the moment one of its addresses matches and out again when the address is removed (live, no restart). Rules (§7) can still be written against a favorite's id or `public`.
- Profiles that already exist in `trackers.toml` are favorites.
- **Right-click, then edit in place**: the sidebar menu of a favorite has *Info*, *Rename* (the label becomes a field, Finder-style: Return commits, Escape cancels, losing focus commits) and *Remove from Favorites* (an inline strip under the top of the tracker's tab: "Remove “Name” from Favorites? 2 rules use it."; the torrents stay and regroup automatically). An automatic tracker has *Info* and *Save as Favorite*.
- **Info** opens the tracker's **Info page** in the main window (not a popup): the tab's content switches from the torrent list to the page, the sidebar item stays selected, the title is the tracker's name with "Info" under it, and a small "‹ Torrents" link at the top returns. The page has the tracker's numbers (live download and upload speed, uploaded, downloaded and ratio for the last 7 days, torrents completed and the 30-day upload sparkline for every tracker), how many torrents are sharing and downloading now, the busiest now, the tracker's state (Working, or the first failure text), the last successful announce and the mean announce interval (from the announce lines of up to four of its torrents; nothing new is tracked), and **Tracker URLs**: one row per address. A favorite's rows have a pen (the row becomes a field; Return saves, Escape cancels) and an x (removes at once; the only address asks first, since it removes the favorite), and a + under the list adds a focused empty row. Every button has hover text. A line is checked as typed: an invalid address keeps the field open with a short red hint, a duplicate says "Already in the list", and a pasted announce URL keeps only its address with the quiet note "Passkey removed — only the tracker address is kept". An automatic tracker's list is read-only with the hint "Save as Favorite to edit". A **private** tracker's page (favorite, automatic or Other private) also has a **Peer exchange** section under the numbers: the switch "Peer exchange (PEX)", off by default, the warning of §7B.4 under it, and, while the master switch in Settings ▸ Network is off, the switch disabled with "Peer exchange is off in Settings › Network". Public trackers have no such section.
- Not shown, because no cheap data exists: the busiest torrent *this week* (no per-torrent history), announce success rate, per-tracker seeder/leecher totals.
- Settings → Rules → Trackers still lists the favorites for their rule link.

### 7E.4 Speed limits per tracker (favorites only)
A favorite can have its own **download limit** and **upload limit** (`down_limit` / `up_limit` in its `[[tracker]]` table of `trackers.toml`, bytes per second; absent or `0` = unlimited). Like every tracker-specific setting it needs a favorite (an automatic tracker's Info page says "Save as Favorite to set limits").
- **One shared cap, not one per torrent.** All torrents of the tracker together never move more than the cap, in each direction: a rate-limit *group* in the engine. A favorite with a limit owns one token bucket per limited direction (`GroupLimits`, keyed by profile id); a favorite with no limit owns none, and a torrent that belongs to no limited favorite carries no group at all. Each peer connection of a torrent in a limited favorite charges what it moved to its torrent's group bucket as well as to the global limiter (§7.3a: the stricter of the two paces it). Measured with three 10 MB torrents of one tracker over local peers: a 1.0 MB/s cap held at 0.999 MB/s, 0.5 MB/s at 0.501 MB/s, a 0.8 MB/s download cap at 0.800 MB/s, and under a 0.6 MB/s global limit a 2 MB/s tracker cap left 0.60 MB/s (a 0.3 MB/s tracker cap under it gave 0.30 MB/s).
- **Live.** Editing a cap, clearing it, or changing the favorite's addresses takes effect at once, no restart: the bucket keeps its identity and takes the new rate, a removed cap switches its bucket off and drops it, and a torrent that moves into or out of a favorite (an address added or removed, §7E.1) joins or leaves the group as it is re-matched. Changing a cap, a name, a colour or the rule link does not re-match the library (only ids and addresses do).
- **Edited** on the favorite's Info page, in a small **Speed limits** section under the numbers: *Download* and *Upload*, each the same control as Settings (a number, an MB/s / KB/s menu, empty = Unlimited), applied while typing after a short pause and at once on Return or when the field loses focus, with the tracker's current rate beside it against the cap ("1.0 / 5 MB/s"), and one grey line: "One cap for all torrents on <name> together. The global limits still apply; the lower one wins." CLI: `seedwell tracker <favorite> limits [--down R] [--up R]`; `seedwell trackers` shows each favorite's caps.

### 7E.6 Download location per tracker (favorites only)
A favorite may set `[tracker.location]` (`incomplete_dir`, `finished_dir`) and `[tracker.categories.<name>]` (the same categories and keys as `[folders.categories.<name>]`) in its `[[tracker]]` table of `trackers.toml`; plain folders, validated like the Folders settings. Empty = "Same as Settings". Precedence is in §7A.4. It applies to new torrents and to re-placement (§7A.5); saving different folders announces the change like a Folders change, so the app asks "Move the N existing torrents…?". The folders are checked by the real-home guard and the different-disk warning (§7A.4). Edited in a **Download location** section on the favorite's Info page (changes apply with *Save*, *Revert* undoes them) and in Settings → Rules → Trackers (saved with the tracker): Incomplete, Finished and a *By content type* disclosure.

### 7E.7 Hidden mode (favorites only)
`hidden = true` on a favorite (and optionally `hide_only_seeding = true`) leaves its torrents out of the general views. Display only: the engine, seeding, limits and statistics do not change.
- **Hidden:** the tracker's torrents are not listed in Downloads or Sharing, the menu bar menu (Downloading, Up Next, Recently Finished, the Sharing line and submenu) or their counts (sidebar badges, the window's toolbar line, the error count), and the tracker is not in the sidebar. Its own tab shows everything as usual, and a new download of a hidden tracker does not take the window. **No notification names its torrents**: finished, started, needs-a-choice, error and goal banners and the "starting" popover are held back (sleep prevention is unchanged).
- **Hide only what is sharing:** only finished torrents are hidden (Sharing, the menu's sharing items, Recently Finished); downloading and queued torrents show normally, with their notifications; notifications about seeding (goal reached, an error while sharing) are held back.
- Opened from **Settings → Rules → Trackers** (*Hide this tracker*, *Hide only what is sharing*, *Show Torrents*, which opens the tracker's tab). While its tab is open it stays in the sidebar. Speeds stay global.

### 7E.2 Historical statistics
Recorded **per automatic tracker, keyed by its domain** (§7E.1), for every torrent whether or not a favorite exists, and for "All", "Public" (no tracker) and "Other private". The same small counters as always, only the key differs; there is no per-torrent history. A favorite's history is the sum of the domains of its addresses (several addresses on one domain count once) plus whatever was recorded under its own id before statistics were keyed by domain, so saving a tracker as a favorite never resets its numbers, and removing the favorite keeps them under the domain. History recorded earlier under Public or Other private stays there (it cannot be split). Recorded:
- **Bytes downloaded and uploaded:** payload only, exactly what is reported to trackers.
- **Torrents added, completed and removed.** **Files downloaded:** count and bytes of wanted files completed.
- **Seed time:** total, plus the number of torrents currently seeding and in low power.
- **Ratio:** lifetime upload ÷ download.

Storage:
- **Daily buckets** in `state.redb`, plus lifetime totals. A bucket is about 64 bytes, so 10 years × 20 trackers is about 15 MB on disk and nothing in memory.
- The current day is held in memory and flushed with the regular debounced state writes.
- Counters are monotonic and survive restarts and crashes (§5A). Removing a torrent does not erase its history.

Display:
- In the main window, selecting a tracker in the sidebar shows a header above its torrents:
  - lifetime **↓ / ↑ / ratio**, **torrents downloaded**, **files**;
  - a quiet **30-day bar chart** of daily up/down;
  - "this week", "this month" and "all time" summaries.
- The sharing line in the menu bar menu stays one line. The stats live in the window.
- Agents get the same data via `tracker_stats(tracker, range)` (§9A).
- Export: CSV per tracker from the tracker's right-click menu.

## 7G. Folder sync

Keep folders the same on several devices, peer to peer, with no account and no cloud in between: what BitTorrent
Sync (now Resilio Sync) did, with Syncthing's proven sync rules. Holding a folder's key is the permission. The
design notes, with the research behind them, are in `dev-docs/` (local).

**The wire protocol** is specified in `crates/sync-proto/PROTOCOL.md`: framing, every message, statement,
invitation and proof, the stored formats, and how they may change. 0.1.6, the first release with sync, was the
baseline until 0.1.19, which speaks protocol 3 only (unhashed versions, §7G.11): the user's decision (2026-11-04,
"no devices are older… we can update all"), so a device of 0.1.18 or before refuses a 0.1.19 one and says which
needs an update, rather than receiving entries it would mishandle. 0.1.20 speaks protocol 4 only, the same way: its
Read only is a folder statement (§7G.1) a device of 0.1.19 would not read, taking members' changes it must not. The
rules below hold from there on:
- devices agree on a protocol version and feature bits in their Hellos, and two that share none refuse each
  other and say which needs an update; a Hello also says which Seedwell the device runs (`Seedwell 0.1.19`), and a
  device this one syncs with (or a member it refused) that runs a newer release starts an update check here
  (§12A, *A newer Seedwell on the network*);
- fields are only appended, records carry their length, and types, kinds and values a device does not know are
  skipped or kept and passed on;
- a breaking change raises the version and keeps the previous one (N-1) for at least a release;
- the 0.1.6 bytes are frozen in golden tests, and `tools/sync-compat.sh` runs this build against another
  Seedwell's (from 0.1.7, CI runs it against the latest release).

**Separate from torrents by construction.**
- Sync lives in its own crates: `seedwell-sync-proto`, `seedwell-sync`, `seedwell-sync-net` and `seedwell-fswatch`.
- It has its own port, its own state file (`sync.redb`) and its own speed limits and counters. Sync bytes never
  appear in torrent stats or ratios (§7B.2).
- The engine lends it two things only: DHT lookups on public topics, and a port mapping.
- A sync failure never stops a torrent; a panic in sync restarts the sync service alone.

### 7G.1 Keys, devices and trust

- **Device:** each install has an Ed25519 key pair. The **device ID** is SHA-256 of the public key, shown in base32
  with check characters (`MFZWI3D-BONSGYC-…`, as Syncthing writes them).
- **Folder authority:** a folder has a 32-byte secret `S`, from which its Ed25519 signing key is derived (HKDF-SHA256
  with a fixed label). The folder ID is SHA-256 of the signing key's public half `pk`.
  - Only **owner** devices hold `S`. It is never in a link, and it is only sent to a new co-owner, inside the
    encrypted session.
  - Discovery (DHT topics, LAN tags) is derived from `pk`, so members find each other without `S`.
- **Roles:** every device in a folder has one role, set by a signed **grant**.

  | Role | Syncs | May share (invite) | May change roles, remove devices |
  |---|---|---|---|
  | Owner | read & write | any role | yes |
  | Admin | read & write | Read & write or Read only | no |
  | Read & write | read & write | no | no |
  | Read only | receives and passes on changes, never sends its own | no | no |

  - A grant says "device D has role X in folder F" and carries a serial number.
    - A grant for Owner or Admin, a role change and a removal must be signed with the folder key, so only an owner
      can make them.
    - An admin signs grants only for devices it admits through an invitation (below), at the invitation's role.
    - A later owner-signed grant for the same device replaces earlier ones (higher serial; equal serials: the
      greater signature bytes).
  - Grants and removals form the folder's **membership**. Every device keeps it, checks every statement itself, and
    passes it on to the others when they connect, as with writers today.
  - **Removing a device:** an owner-signed statement. Only owners sign membership changes; the owners' devices keep
    the member list.
    - **An admin removes a user** (Read & write or Read only; never an owner or an admin) by asking (0.1.20): its
      device signs a removal request (message 35) and sends it to the folder's owner devices it can reach, and cuts
      the user off at once: no session with it in that folder until the removal comes. It keeps the request (on disk,
      next to the membership) and sends it again to every owner device it links the folder with, also after a restart,
      until the owners' removal is in the membership. The request names the owners' last word about the device that the
      admin knew (the serial of their latest statement about it): when the owners decided about it again meanwhile (a
      new role, a removal and a new admission), the owner's device refuses ("the owner has decided about this device
      since"), and the admin's device, once it learns that statement, stops asking and shows why; no clocks are
      compared. Only an owner's device's answer counts. An owner's device that gets one carries it out **by itself, with
      no question to its user**, when the sender is an admin of the folder now and the device a user there and not one
      of the owner's own devices: an ordinary owner removal, so demoting the admin later changes nothing. Otherwise it
      refuses, with the reason ("only an admin of the folder can ask its owner to remove a device", "an admin can ask
      to remove only members who are not owners or admins of the folder", "it is one of the folder's owner's own
      devices"); the admin's member list shows it, and the device is no longer kept out there. Meanwhile the row says
      "Removal asked: waiting for the owner" (on the folder page and in a channel's members panel alike), and Remove is
      not offered again.
    - Admissions are the same way round: an admin admits by invitation, and an owner's device confirms each admission
      by itself (the same role and time, signed by the owners). An admission no owner has confirmed counts only while
      its admin is one; once confirmed, it is the owners' decision.
    - Devices refuse sessions with a removed device and ignore every version it signs from then on.
    - Versions they already accepted stay valid.
    - From then on it is no source to fetch from and no holder to rely on (a free, a rename, the removal question's
      count, the availability report). What it announced stays and still decides which version is current: removal
      changes who can serve, never which version wins, so no file is deleted or versioned because of it (a version
      only it had becomes one no device can give, reported as such). The same when the sharing ends for a device; a
      member that is only offline is unchanged.
    - It keeps the files it has; that cannot be prevented.
  - **Read only** (0.1.20, protocol 4): a folder setting only an owner signs (with the folder key, so a statement by
    anyone else is no statement), the owners' latest by serial counting (equal serials: the greater signature bytes),
    so owner devices that switch it at once settle on one answer everywhere. For a folder kept on one computer and
    opened on the others, the user's and other people's alike. Nobody's role changes, and nothing else is written or
    kept for it: a restart reads it again, and a new key of the user's devices does not touch it.
    - While it is on, **only the owners' changes count.** Every other member (an admin, a member by link, one of the
      user's own devices) holds its changes back: it signs and sends none, as a Read only member does, and its page
      says why ("Read only: only the folder's owner changes it. Changes made on this Mac stay here until the owner
      turns it off."). An admin still admits members (and revokes its links) and asks the owner to remove users,
      as when it is off.
    - **No device takes a member's version**, the owners' devices above all: a version counts only when an owner's
      device signed it, whichever device passes it on, or when an owner's device announces it from its own index (a
      version a member made before it came on, which the owner holds). Any other version (an edit, a new file, a
      delete, a rename; one signed as it came on, or by an older build) is kept but takes no part in which version is
      current, so nobody downloads, deletes or renames anything for it.
    - **Members pass the owners' versions on** to each other, as seeders: a chunk counts only if it hashes to the chunk
      hash its signer signed (a device that sends one that does not is asked for none of the folder's chunks again in
      that session, and the chunk is asked of another holder), a member serves only chunks of files its index holds as they are (so a file it changed
      is served by nobody but the owner), and an unhashed version is streamed only from the device that made it
      (§7G.11).
    - **Off:** everyone sends what it held back, as ordinary changes (a conflict copy where an owner changed the same
      file), and the versions kept meanwhile count again. That includes edits and deletes of files it had received:
      its index notes that it holds back (`held_read_only`), so as it signs again, at once or when it next starts, it
      reads them into its own versions, as a device admitted after waiting does.
    - **From 0.1.19** (whose Read only was a flag of the user's devices' Follow that lowered the others to Read only,
      §7G.1 *Your devices*): once, on each folder, an owner gives every sibling that design lowered the role it had
      before (Admin for one it first admitted Read only), and when that Read only still counts (the latest trusted
      Follow of the folder on the group carries the flag), the folder becomes Read only by the owners' setting. It
      reads what 0.1.19 left: the owner's record of when it came on (`devices_read_only`, then deleted; only the time:
      an off the user said on another device while this owner was away wins) or the flag on the group's Follows, and
      counts a sibling as lowered when its Read only was decided after that (the old design's own clock rule, used
      this once). Like the old off, it also raises a sibling the user made Read only by hand while the old Read only
      was on. It acts only on decisions this owner held when this version first opened the folder (`read_only_migrate_upto`,
      the highest owner serial then: a device of 0.1.19 meets no device of this version), so a sibling another owner
      already raised, and a Read only the user chose after that, stay. Marked done per folder (`read_only_migrated`),
      it never runs again, so a Read only the user chooses later stays.
  - **Sharing end:** how long the folder is shared is an owner-signed statement: an end time, or none. Admins
    cannot set it; an owner's latest statement (by serial) counts.
    - Until the end nothing changes. Once it has passed, every device that is not an owner counts as removed:
      sessions with it are refused or closed, versions it signs later are ignored, and it keeps its files. No
      invitation admits anyone ("this folder is no longer shared").
    - An owner's later statement (a later end, or none) makes them count again. The statement travels with every
      device's grant when it connects, so a device that was cut off learns of it.
    - Each device judges the end by its own clock, so devices whose clocks differ cut off a little apart.
  - **Co-owners:** an owner can grant Owner to another device. That device receives `S` over the encrypted session
    the next time the two connect. That is the backup: a folder whose only owner device is lost keeps syncing, but
    nobody can change roles any more.
- **Links are invitations:** `seedwell://sync/<invite>?name=<name>`. The name is only a hint for the joining device.
  - The invite is base32 and holds:
    - the folder's `pk`, the role it admits (Read & write or Read only; Admin only from an owner);
    - an expiry, and a maximum number of uses (1 to 1000, or unlimited);
    - an invite ID and the issuer's device key, all signed by the issuer;
    - a one-off secret.
  - **Where the issuer is (0.1.13):** the link also carries, sealed, where the device that made it could be reached
    when it made it: its addresses on its local networks with the sync port (at most 4; IPv4 while the sync port
    listens on IPv4 only), its public address and port when the port mapping knows them (not behind a carrier's
    NAT), and its device id and name. The block is a query field, `&a=<base32>`, last in the link; it is encrypted
    with ChaCha20-Poly1305 under a key derived with HKDF from the link's one-off secret, so only someone who has the
    whole link can read it (`crates/sync-proto/PROTOCOL.md`). Versions before it ignore the field and join as
    before; a block that does not open is left out and the link still joins. The addresses are never logged.
  - **Admission:**
    - The joining device finds the folder's devices from `pk` and connects. It presents the invite, and proves it
      has the secret, bound to its TLS session.
      - It dials the addresses in the link at once (expecting the issuer's device there), alongside LAN discovery
        and the DHT; an address that does not answer is retried with the usual backoff and holds nothing up. While
        it joins, the issuer stays a device to dial, at those addresses, also after a restart (the stored link
        keeps them).
    - Only an **owner or admin** device admits. It checks the issuer is still an owner or admin, the invite has not
      expired or been revoked, and uses are left. Then it signs the new device's grant and passes it on.
    - Until an owner or admin device is online, the joining device waits, and says what it does and why it still
      waits, in sentences the core makes (the hosts show them where "joining" shows; the agent interface gives them
      as `progress` and `problem`):
      - what it does now: "Looking for Anna's Mac mini at the addresses in the link, on the local network and on the
        Internet…", "Trying Anna's Mac mini at 192.168.68.57:55799…", "Found Bo's PC, which cannot admit this Mac;
        waiting for an owner or admin of this folder" (without a name in the link: "an owner or admin of this
        folder");
      - what went wrong last: "Anna's Mac mini at 192.168.68.57:55799: no answer" (or "nothing answers there", "another
        device answers there now", "not reachable from this Mac's network"), "Bo's PC answered but does not admit
        this Mac: …", "Anna's Mac mini runs Seedwell 0.1.9, an older Seedwell that cannot sync with this one: update
        it", "Bo's PC runs Seedwell 0.1.5, which has no channels: update it", or the owner's refusal ("this link has
        expired", "… used up", "… revoked").
    - **The inviting side keeps the attempts it refused** (an unknown, expired, used-up or revoked link, a link of a
      newer version, or a device whose Seedwell cannot talk to this one while links of this device are out): when,
      the device's id, name and version, and why, newest last, at most 20 per folder or channel, in memory (gone with
      the folder or channel). `sync status` and `chat list` show them (`join_attempts`), so the Mac that made a link
      can see "Kim's MacBook (Seedwell 0.1.12) tried at 21:24: this link has expired".
  - **Counting uses:** every grant names the invite it came from.
    - When devices learn of more grants from one invite than its limit (two admins admitting at the same moment),
      they all keep the same ones: the earliest by issuer time, then by signature bytes. The rest are treated as
      removed.
  - Revoking an invitation is an owner- or admin-signed statement for the invite ID; it stops new admissions.
  - Links have no access period of their own: how long the folder is shared is the folder's setting (below).
  - The Share dialog defaults to **one use, valid 7 days**.
  - A folder's link can also invite to a channel (§7G.7): one link, two invitations with the same role, uses and
    expiry. Joining checks both first (an expired one refuses the whole join), and revoking the link revokes both.
  - Raw keys (`SWW-`/`SWR-`) are gone: nothing in the UI, the CLI or the agent interface shows or accepts them.
- **Names:** every device has one name (Settings › Folder Sync › device name; the computer's name until set), and
  its user may give their own (*Your name*, empty until set). The device signs both into each folder's and channel's
  membership as a profile statement, when it joins, at each start and when either changes; the latest counts.
  Every member shows them, also for a device it never met: member lists, chat authors and private conversations as
  "Kari (Studio iMac)", or the device's name alone; conflict copies use the device's name. A name from a session's
  Hello only stands in until the profile arrives. Messages carry only the author's key, so a rename shows on the
  earlier messages too. An agent's message keeps its own agent name, with the computer's. A profile lives in its
  folder's or channel's membership, so leaving or deleting that removes it with every other record.
- **Devices** (0.1.9): what this Mac keeps of another device (its name from its last Hello, where it was reached)
  lives in the entry of each folder, channel and private conversation (§7G.7) it was met in, nowhere else. Removing
  a folder, leaving a channel or deleting a conversation forgets the device there; once it shares none with this
  Mac, its addresses go from memory too. Peer exchange tells a
  device only of the other members of the folders and channels it shares with this one. The single device list of
  0.1.8 and earlier is moved into the folders and channels when read; a device met in none of them is forgotten.
- **Proof:** after TLS 1.3 (mutual, with device keys as raw public keys), each side shows its grant for the folder,
  or, when joining, its invite and the secret's proof. Both are bound to the session through the TLS exporter
  value. A peer without a valid grant (or a valid invite, toward an owner or admin) is dropped.
- **Signed versions:** every file version is signed by the writer device that made it. Every device checks every
  entry, and every chunk against the hashes in signed entries. A dishonest member can pass data on but cannot change
  it.
- **Secrets:** the folder secret `S` (owners only), unused invite secrets and the device key are kept in one of
  three places.
  - **The Keychain:** a build with a keychain entitlement uses the data protection keychain. The app probes this
    with a write, because without the entitlement a read only answers "not found".
  - **A 0600 file in the state folder:** used by builds without that entitlement (every release so far, ad hoc and
    Developer ID signed alike: the entitlement needs a provisioning profile they do not carry), isolated runs and
    the Linux daemon. The login keychain is not used: it ties an item to the exact build, so macOS would ask for
    the password after every update.
  - **Windows (build 42):** a vault of files sealed with DPAPI for the current user, in the state folder
    (`sync/vault`), never the Credential Manager (a credential holds at most 2,560 bytes and is one list per user; the
    files stay with their state folder, so a run with its own state folder never sees the user's keys). The 0600 file
    is copied in once: each key put, read back and compared; a key the vault already holds keeps the vault's value
    and a different plain one is kept aside (never lost). The plain file is erased only when all of them match and
    the release has started fine before (`launch-ok`), so an older app the installer goes back to still finds its
    keys. When DPAPI or the copy fails, the plain file stays in use with the vault under it, and Settings shows why;
    the next start tries again. A vault whose keys cannot be opened answers with an error, never "no such key", so
    no key is made anew.
  - Either way, the keys are never written into the synced folder, never logged, and returned through the agent
    interface only with Full permission (logged). The user key of *Your devices* (below) is the exception: never
    returned through the agent interface, not even at Full.
- **Your devices** (0.1.13; `docs/concepts/your-devices.md`): the user's own devices trust each other.
  - **The group.** They form a *devices group*, a third kind of container next to folders and channels: a
    membership with no files and no messages, whose key pair is the **user key**. Every device in it is an owner and
    holds the key (in the secret store as `folder-<group id>`). It is found like any folder (its DHT topic and LAN tag
    come from the user key), its records stay in it (`sync/<id>.members`, the `[my_devices]` table of `sync.toml`:
    the devices met in it, the skip list), and leaving deletes exactly those.
  - **Pairing.** *Pair a Device…* on one device makes a one-use link valid for 15 minutes
    (`seedwell://devices/…`, made by that device's key, with where it is). The other device pastes it under *Pair
    with a Link…* and dials. The device that made the link does not admit at once: it shows "“Studio PC” wants to
    join your devices", with the joining device's id, which the joining device shows too; *Pair* admits it as an owner
    and sends it the user key, *Refuse* revokes the link. A leaked link is useless without someone at that screen.
    Both devices need 0.1.13. A device in a group with other devices leaves it before it joins another; one alone in
    its own group simply joins.
  - **On all my devices.** A folder or channel the user puts on all devices (a *Follow* statement in the group, signed
    by the device that says it; the latest per folder or channel counts, *Whose statement counts* below) comes to each other device by itself: a
    folder at the default location for joined folders under its name (with a number when taken: never into a folder
    that is there), on demand when it is on demand on the device that put it there, or marked on demand there for the
    devices without its files (§7G.11, *Modes*; since 0.1.14: its place there, its
    files in this device's cache, nothing downloaded until asked for), else synced in full; a channel. A device that
    keeps no folders on demand yet (Linux) joins such a folder in full, and its page says so. The mode is only
    the default at joining: each device switches its own afterwards, and a switch on one device changes no other (one
    that joined in full under 0.1.13 stays so). It waits "from your devices" until admitted: each device that is
    owner there grants the others Admin with the folder key, one that is admin admits them at Read & write with a
    one-use invitation of its own (an admin's ordinary admission), when the group or the setting changes and when such
    a device proves itself; an owner raises one it finds at Read & write to Admin, and never lowers a role. These are
    ordinary statements, so every member accepts the device, also one on an older Seedwell. Matching user names never
    grant anything. Only an owner or admin can turn it on (the others could not be admitted); turning it off only
    stops it coming to new devices and deletes nothing. A folder or channel taken off one device (removed or left
    there) does not come back to it by itself (the skip list). Nothing follows on its own: an agent's channel or
    folder never does. A channel closed to agents follows and stays closed on every device.
  - **Whose statement counts** (0.1.19): for a folder or channel a device has, only the latest Follow of a device
    that is owner or admin of it there counts (on or off, removed, on demand, Read only); one of a device that is
    only a member there (a sibling made Read only, a device on another build) turns nothing off, removes nothing and
    lifts nothing. Only while a device waits to be admitted, or does not have it yet, the latest of any of the
    user's devices counts; so that those go by the right one too, an owner or admin says its statement again when a
    member's says otherwise (only with a higher serial). A Follow's serial counts only up to 2³² (a higher one, which
    no device reaches by counting, counts for nothing), and a device numbers its next one above those of the owners
    and admins, so no statement can freeze a folder's. A group that moves to a new key carries each statement as it
    counts, at its own time.
  - **Read only** is not a Follow's matter: it is the folder's own setting, below (*Read only*, under *Roles*). The
    Follow flag 0.1.19 used for it (`FOLLOW_READ_ONLY`, which lowered the user's other devices to Read only) is read
    once more, by the one-time step that gives back the roles it lowered (below), and no longer written.

  - **Removed by its owner** (0.1.14). The device that owns a folder on all devices (its owner, normally the device
    that added it) removing it in the app removes it from Seedwell on every device: it says so in the group (its
    Follow turns off, marked removed), and each other device stops syncing it, its files kept where they are (an
    on-demand folder's become an ordinary folder at its place; nothing is deleted or moved to the Trash). A device
    that is away does it when it is back. Only a statement of a device that is owner of the folder there removes it
    (0.1.19): a sibling's that is not removes nothing, its key included, and a device where the folder is not running
    keeps it. The Remove question on the owner says so ("It is also removed from Seedwell
    on your other devices; their files stay where they are."). Removed on any other device, or through the agent
    interface (agents never change what is on the user's other devices), it goes from that device only and does not
    come back there. Done once per removal: a device that joins the folder again afterwards keeps it. Channels are
    not removed on the other devices.
  - **Removal is final, and changes the key.** *Remove…* on any of the devices takes a device out for good: it never
    joins the group again, and none of the devices admits it anywhere again. The dialog lists the folders and channels
    where this device is owner and the removed one a member, all ticked (it is removed there too), and those where
    this device is only admin ("ask its owner"), and the devices the removed one paired, which the user keeps or
    removes. What the removed device has stays with it.
  - **The key changes.** A removal moves the group to a new user key, which the removed device never gets: the
    removing device makes the new group with the other devices in it (and what is on all of them), says in the old
    group that it moved (a *Moved* statement), and deletes the old key. Each other device moves when it learns that,
    at once or when it next meets one of the devices (over any session), which admits it by its device key; it then
    receives the new key. The old key is worth nothing: a device signed in with it afterwards finds no one. Two
    removals made apart settle on the lowest new group id, and the devices removed in either are taken out of it.
    Leaving changes the key the same way (the others do it): each other device that learns of it makes a new key at
    once, so two or more may do so at the same moment (0.1.19). They settle the same way, on the lowest new group id
    of the moves said in the old group, which each one learns: what reaches the old group while a device switches to
    its own new group (another's Moved, said at the same moment) stays in what that device keeps of the old group, and
    the device moves on to the winner once it reads it there. No device waits for another to make the key: one that is
    away must not keep the departed device's key valid. Admissions in folders and channels are by device key,
    so they stay and nothing syncs again. A device that has not moved yet still trusts the old group; a thief who
    removed the honest devices first still leaves only *Start Over*.
  - **Leave and Start Over.** *Leave Your Devices…* signs this device out of the group (the others change the key) and
    deletes the group here; folders and channels stay. *Start Over…* leaves and makes a new group with this device alone, to pair the others
    again: the way out when a thief removed the honest devices first, or the user key must count as stolen.
  - **The rendezvous is shared** (§7G.3): a device that uses one says so in the group (a device-signed statement), and
    another device that never had one takes it, so a device set up once finds the others after a network change.
    Turning it off on one device turns it off there only (that device says "none" and takes none again by itself).
    The pairing link carries the maker's rendezvous too, so a device pairing from another network finds it there.
    Siblings are looked up there like any device a folder or channel wants, and a network change redials the group's
    sessions like the others.
  - **Agents** never pair, confirm, remove, follow, leave or start over, at any level, and never see the user key:
    the group is in no answer of theirs, nor a device this Mac is connected to only for it (§9A.3).
- **Isolated (test) runs** (`--state-dir` with `--home-root`; a forbidden root): Folder Sync starts LAN only (no
  Internet discovery, no relays, until the run turns them on), joined folders go to `Sync` in the run's state folder,
  and no synced folder or join place may lie inside the real home (a temporary folder excepted): one there is
  refused, and one already in `sync.toml` stops the run from starting, as the folders of `config.toml` do.

### 7G.2 The sync model

- **Index:** every device keeps an index per folder.
  - An entry holds the path (NFC on the wire), kind, size, mtime, the exec bit, the chunk list, a deleted flag, a
    **version vector** and a sequence number.
  - Devices exchange only the changes since the last sequence they saw from each other. A reset database announces
    a new index ID and sends everything.
- **Chunks:** content-defined (FastCDC), SHA-256 per chunk.
  - Sizes scale with the file: average = 64 KiB to 4 MiB; a file keeps its size tier until it has halved or
    doubled.
  - A chunk that exists in any local file is copied, not downloaded, so renames, moves and copies send no data.
  - A file being synced is passed on from its partial copy (download progress), so a big file spreads between
    devices as it arrives.
- **Conflicts:** edits on two devices that did not see each other's version are concurrent.
  - The winner, in this order, so every device picks the same one without talking: **a change beats a delete**
    (the file comes back); a directory beats a file or link; the newer mtime; the higher device ID.
  - The other version is kept as `Name (conflict, <device>, YYYY-MM-DD HH.MMz).ext`, which syncs like any file and
    is listed under Conflicts until resolved. The time is the losing version's mtime in UTC (the `z`), so devices in
    different time zones name it alike; the app shows it in local time. Copies named before 0.1.9 carry local time
    without the `z`. Every device that keeps the same losing version makes the same copy
    (the loser's version vector and mtime, a file ID derived from the loser's), so two devices resolving at once
    give one copy, not two.
  - A delete that lost is absorbed: a writer holding the winning change records a new version of it that has seen
    the delete, so a version the delete had replaced cannot come back through a device that has not caught up.
  - A directory that a file replaced elsewhere, but that gained files here meanwhile, stays; the file comes in as
    a conflict copy beside it.
  - Equal content is never a conflict.
  - A name that differs only in case from an existing one is refused with an issue, never overwritten.
  - **Resolving** (folder page, agent interface): keep the current version, keep the copy (it replaces the
    file), or keep both (the copy gets a plain name). The version not kept goes to the archive on this device.
- **Deletes** are versioned tombstones, kept one year. A device back after longer offers its unknown files as new;
  nothing deleted comes back silently.
- **Archive:** a file replaced or deleted by another device is first moved to `.seedwell/Archive/` (a hard link or
  rename, so it costs no space until the file is gone; not below `Seedwell Pass-Through/`, §7G.10). Kept 30 days, staggered (hourly for a day, daily after), and
  at most 10 % of the folder's size (but never less than 100 MB, so a small folder keeps its versions), oldest first.
  Local edits are not archived.
- **Writing safely:**
  - A file is built in `.seedwell.<name>.tmp` in its own directory, as a clone of the old version where possible,
    with every chunk verified; its data reaches the medium before the rename does. A hashed file whose chunks a job
    fetched with the core let go (the app's pulls) is cut to its length and handed to the drive with a plain `fsync`
    (macOS; neither ordered nor waited for), and the round that places it first makes one full flush on that file's
    drive (a folder can hold another disk mounted below it) that covers every such file finished there so far, so a
    round placing many files flushes once, not once each. A file a round builds itself, and the stream of an
    unhashed version (§7G.11), is put behind a write barrier (macOS `F_BARRIERFSYNC`). Elsewhere each is an `fsync`. On an
    external USB SSD a barrier costs as much as a full flush (15 ms, a plain `fsync` 0.2 ms): three per file made
    20 000 small files take 17 minutes there.
  - Just before the rename the target is checked again: if it changed since the last scan, that is a conflict, not
    an overwrite.
  - Index records of finished files are committed in batches (every 1024 files, or 1 GB of them, and at the end of a
    round), each after the directories they changed are durable, so the index is never ahead of the disk. Each such
    directory is handed to its drive with a plain `fsync` (macOS; neither ordered nor waited for), then one full
    flush on each drive they are on (macOS `F_FULLFSYNC`, which empties the drive's cache, so those directories and
    every file behind a barrier are on the medium) makes them all durable at once, before the records are committed:
    a round over files in 50 directories flushes once, not 50 times. So the order the safety needs holds: a file's
    data is durable before its rename (above), its directory entry before its record. Elsewhere each directory's
    `fsync` is durable on its own (Linux; Windows has nothing to flush). A full flush costs 5 to 20 ms on a Mac's SSD
    however little it writes (15 ms on a USB SSD): one per file made 2000 files of 1 KB take 9.5 s over loopback, one
    per batch takes 1.4 s. A bigger batch risks nothing more than a smaller one: a crash before its commit loses
    only records, and the next scan recognises each finished file as the version it was built from, at the cost of
    reading it again, which is what the batch's bounds limit.
  - Interrupted temp files are kept 24 h to resume.
  - A pull holds the folder's core while it waits for peers. So nothing a peer needs from this device may wait
    for that core, or two devices pulling from each other each wait for the other:
    - chunk requests are answered through a second, read-only handle on the index;
    - received index batches queue (8 deep) for a per-session applier, while the session keeps reading answers.
    - a batch waiting for the core goes first: a pull round that sees one ends within 256 steps of work, recording
      what it did, and the pass after it runs to its end; up to 8 queued batches of a folder are applied under one
      hold of the core, each its own transaction.
    - a stop of the folder (quit, removal, move, switch) cuts short the answers still waiting on it (the upload limit,
      a slow peer) and answers them busy, so nothing a peer asked holds a stopped folder open.
  - A full send's batches in progress are committed without an fsync each; its end is committed durably. Until then
    the peer's index position stays 0, so after a crash the whole send is asked for again. A pull round makes them
    durable before it places a file from them, so a placed file never outlives the record it was placed from.
- **Folder marker:** `<root>/.seedwell/` must exist. Without it (an unmounted disk, a deleted folder) the folder
  stops with *Folder missing* and nothing is deleted anywhere.
- **Mass deletes** (as OneDrive asks; the user's rule, 2026-12-02: "if more than 60% is deleted, ask to confirm to
  delete or turn off sync"): when more than 60 % of a folder's files (counted in files, not bytes, and at least 10)
  are found deleted on this device at once, those deletes are **held**: not recorded in the index, not announced, so
  no other device deletes anything (`seedwell-sync` `guard`).
  - **At once** means the deletes not announced yet. A scan no longer records what it finds gone: it collects it, and
    the folder decides over everything collected once the scans of a pass are done (`FolderCore::settle_deletes`).
    A pass is what the watcher hands over together, and it holds removes back until none came for 10 s (a minute at
    most), so deleting many folders in Finder, or a folder of many files, is one decision however many scans it takes.
    The start's and the hourly full scans are a pass each. A path a pull finds missing waits for that pass too (never
    decided alone), and no pass is decided while the watcher still holds removes back (ten minutes at most). A slow
    bulk delete (an `rm -rf` or `git clean` over minutes, handed over a minute at a time) is caught by a **window**:
    the files this device recorded deleted in the last 10 minutes count with each pass's, against the folder's files
    when the window began (kept in the index with the hold, so a restart does not start it again). While
    deletes are held, every delete found later joins them; a held file put back is held no more, and is named again
    in the host's feed (§7G.11: a File Provider showing the folder let go of it), as restored files are by their new
    records.
  - **A rename is not a delete.** A file newly gone whose content this device's own scans of the same pass found at
    a new path (same size and time, and the same first chunk, both read; an empty file has none) moved; a file a pull
    brought, a held file, and a file listed without being read never make a move: its old name's delete is recorded at once and never counts,
    also while deletes are held, so renaming or moving a big folder asks nothing (and Restore Files never brings back
    a second copy). A directory whose every gone path below moved moved too.
  - **Missing is not a mass delete.** A folder deleted or moved whole, or a disk unmounted, takes its marker with it:
    *Folder missing*, as before. A scan that loses the marker halfway leaves nothing to decide, and nothing is recorded
    without the marker (it is looked at again before each batch of deletes).
  - **While held:** the folder says *Waiting for you: 1234 of 1800 files deleted here* (its state `deletes-held`); its
    other changes still sync both ways (they touch no held path). A pull makes, fetches or renames nothing at a held
    path or below it, so nothing comes back on its own; another device's delete of a held path is taken (it is gone
    here too), and the path is held no more (the hold ends when none is left, and the folder says so at once). Its
    records stay as they were, so the other devices still count this one
    as holding those files: they ask it for chunks it no longer has and fetch them elsewhere.
  - **The answers** (the folder's page, a notification once per hold, the CLI and agents: `seedwell sync
    delete-everywhere | restore | remove <folder>`, `sync.confirm_deletes` (Full), `sync.restore_deleted`, and each
    folder's `deletes_held` with its choices):
    - *Delete Everywhere*: the held deletes are recorded and go to every device (each keeps the files in its
      archive). A change another device made meanwhile beats the delete there, as always.
    - *Restore Files*: this device records those paths as wanted and not here (as an online-only file asked for,
      §7G.11, announced as not served from here, so no device waits for its copy), so it fetches the current version
      (a newer one made meanwhile included) from the devices that have it; nothing changes elsewhere. A path no other
      device has a version of can come from nowhere: it is recorded as deleted, and the user is told how many ("3 files
      only this Mac had can't come back from other devices; they may be in the Trash", the core's words).
    - *Stop Syncing*: the folder's removal (§7G.5); the other devices keep their files.
    - An answer covers the files held when it was given, and nothing deleted after it, which is judged afresh. While
      the scan after a start has not found the held files yet, an answer is refused with "still going through this
      folder after starting", never taken as one over nothing.
  - **Kept over a restart:** the hold (and the counts), the window and an answer with the paths it covers are kept in
    the folder's index; the held paths are found again by the first scan, which is a full one. So a crash while
    waiting keeps waiting, and an answer a restart cut off is carried out at the first decision after it, over its
    paths (the simulator's `mass-delete` mode crashes at every step and checks that no held delete reaches another
    device before *Delete Everywhere*).
  - A read-only device's deletes are local changes that never leave it: nothing to hold. An on-demand folder's deletes
    come from its host one item at a time (§7G.11) and are not held.
- **Not synced:**
  - `.DS_Store`, `._*`, `Icon\r`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`,
    `.DocumentRevisions-V100`, `Thumbs.db`, `ehthumbs.db`, `desktop.ini` (OS metadata, deletable as if marked `(?d)`),
    Office lock files, the temp files Word and many Windows programs save through (`~*.tmp`, as Dropbox; since 0.1.19,
    not deletable: a program may still be writing one) and the quarantine attribute. Not every `*.tmp`: people name
    their own files so too, and a built-in line applies to existing folders as newly ignored; a folder that wants it
    adds it to its `.seedwellignore`. A later build's list applies to an existing index as changed
    patterns do (each index notes the list and patterns its needs were worked out with).
  - Patterns in a synced `.seedwellignore` (`**`, `!`, `(?i)`, `//` comments), plus local-only patterns per folder.
    Ignored files are left alone on disk.
    - The patterns apply as soon as the file arrives or changes: it is read again before every scan step and after
      every pull round, and a pull takes it before anything else, then plans the rest with it. They apply to every
      path however it is found: a full or stepped scan, a watcher event, a folder made later, a file written through a
      link or junction to the folder. New patterns start a full scan (what they no longer ignore was never scanned).
      A device's own patterns (its folder settings) apply the same way when they change.
    - An ignored path is never indexed or announced. What other devices announce at a path this device ignores is
      kept, but needs nothing here: it is not fetched, not counted as to fetch, not waited for, and a change, delete
      or conflict there leaves the local file alone.
    - **Deletable** (`(?d)`, as Syncthing; the built-in OS metadata is deletable too): a folder another device deleted
      goes here as well when all that is left in it is ignored and deletable; those go to the archive with it, as a
      deleted file does. The line that decides is the first that matches each path below it (`*.pyc` before
      `(?d)__pycache__/` keeps a `.pyc`). Ignored files that are not deletable keep the folder: the device says so
      once, as an issue on the folder ("kept: … is ignored on this device"), counts nothing as to fetch and does not
      try again until a scan finds a change there (or a full scan runs); once they are gone, the folder goes.
    - **Newly ignored** (as Syncthing): a path already in this device's index when the patterns start to ignore it
      stays on disk and in the index, but is announced again as invalid ("do not fetch this from me"), so the other
      devices stop counting it, and a file only this device had is needed nowhere. Nothing is deleted anywhere. A
      delete this device made there stays announced as it was. The folder's file count leaves ignored files out.
      Ignored no longer, the path is announced as before, and a change made to it meanwhile is scanned as one.
  - Symlinks are synced as links, never followed.
  - Roots inside iCloud Drive or `~/Library/CloudStorage` are refused, and dataless (not downloaded) files are never
    read.
- **Watching:** FSEvents (inotify for the Linux daemon), started alongside a stat-only full scan at each start, 2 s of
  quiet before a path is scanned, a jittered hourly stat-only scan as a safety net. Starting FSEvents takes a second,
  and many seconds when many streams start at once (many folders at login), so a folder never waits for it: it scans
  and syncs at once, looks for changes itself every 3 s until the watcher runs, and scans once more when it does.
  Moving or renaming a folder waits (a minute at most) until its index is closed; a folder still busy is not moved
  (its files stay, it starts again where it is, and the user is told to try again). An unchanged file (size, mtime, inode,
  ctime) is never hashed again.
- **Scanning in steps:** a scan holds the folder's index for about 0.1 s at a time (at most a thousand changes), commits
  what it found and lets go; files of 4 MiB and more are read and hashed with the index let go, and recorded by the
  next step only if they did not change meanwhile (otherwise they are scanned again). **Names first** (0.1.19): those
  big files are hashed once the whole tree has been walked, so directories, links and small files are recorded and
  announced in the first seconds of a big folder's first scan, and the hashing that follows knows its total. Each
  step's records are announced at once, so the other devices see a big folder's first scan grow and fetch its files
  while the rest is still hashed. While a folder scans, its status says the phase and how far it is, and the app shows
  that instead of a bare spinner: *Listing · 1,234 files (56 GB)* while the tree is walked, then *Checking contents · 3
  of 407 files · 4.1 GB of 914 GB* with the ring at that fraction (the words and the fraction are the core's,
  `SyncFolder.scan`; the hosts draw them). An on-demand folder's scan only lists (§7G.11, *Listed first*).
  Peers are sent the index from a read-only view of it, and the app reads a folder's status from what the folder keeps
  for it: neither waits for a scan or a pull. A pull, too, holds the index one round at a time, and never across a wait for the network or disk work in proportion to a file: a round only notes what a file needs as a job and goes on; the folder's two lanes run the jobs with the index let go, one for the streams of unhashed files (§7G.11) and one for the hashed files, so a stream minutes long holds up no hashed file. A hashed file's job builds it in its temp file: a temp file an earlier job left as it was, or one left over checked chunk by chunk, or our old version cloned (trusted only if the file has its recorded stamp before and after the copy: a save during the copy would mix its bytes in), then each chunk still missing from another local file that has it, then the rest from peers, every chunk checked and written as it comes. The hashed files' lane takes the jobs waiting in batches of up to 512 files and 16 MB (a bigger file's job runs alone): each file's local work is its own, the chunks still missing of all of them are asked in one stream of requests, so many small files cost no round trip each, and each file ends alone (a chunk that does not check or a write that fails fails that file only, a chunk not there now leaves only that file waiting); a pull follows each batch. A later job for a path queued already replaces it, in its turn. A later round places the file and records it, only while the temp file is as the job left it and our record of the path is as the job started from it (else another job checks it again); a chunk that did not come is asked for again, alone. A job's failure fails only the version it was of. A round over every need also leaves a file whose job is queued or running alone before reading anything of it (its record, its stat, its directory): it is placed after its job ends, with every check, and a change there meanwhile is the scanner's to find. **Placing rounds:** when jobs end and nothing else changed, the pull that follows runs placing rounds, each the same steps over just the files whose downloads finished (and those whose jobs failed or lost their temp file, and the directories still needed above them), each looked up as it is needed now: a newer version is noted as a job again, a delete waits for the full round it starts, and the report and the records are a full round's. So a round started by a job's end costs what it places, not what is pending (100 000 files pending, ten placed: ten files' work). Anything else that wakes a pull (a peer's index, a scan, a setting, a request, a retry, the ignore file) runs full rounds, and so does a wake that asks for both: a placing round never stands in for a full one. A peer's index batch asks for a paced full pass: right after another full pass it waits as long as that pass took (at most 5 s), finished downloads still placed meanwhile, so a list of 100 000 entries costs a few passes, not one per batch (measured 2026-12-03: 100 000 files of 200 B synced in 24–26 s, the list known in 3 s, against 46–49 s before). A full send wakes the pulls with its first batch, each time the list has doubled, every 8 batches while its passes are cut short, and at its end, which wakes a pass at once. While the folder's `.seedwellignore` is needed every round is a full one, and while a job fetches it a round places nothing else: what it ignores is never placed. Its job waits behind no lane (it runs at once, alone: a small file), so a film minutes long in the lane holds nothing up. The folder's counts (its files, what is still needed) move after each round that placed something, from the index's own counters, and are worked out exactly when the pull settles. So a chunk a minute late, or a film's full copy on a disk that cannot clone, holds up no scan step and none of the hosts' calls. A device's index
  changes that arrive while a pull holds the index wait for it, a few frames at most; beyond that the session stops
  reading until one is applied, and since the answers to the pull's requests come behind them on the connection, the
  requests to that device are given up at once (asked of another device, or again next round) rather than waited for:
  a round never waits for answers it holds up itself. Requests that went out together are waited for a minute in
  all, not a minute each. A folder that is
  stopped (moved, removed, switched) or paused ends its scan at the next step; what was recorded stays, and the next
  scan goes on from there.

### 7G.3 Finding and reaching devices

- **LAN:** a multicast and broadcast announcement on the sync port every 30–60 s and on every network change.
  Folders appear in it only as tags that change every hour. It needs the macOS Local Network permission
  (`NSLocalNetworkUsageDescription`).
- **Internet:** Mainline DHT announce and lookup on a topic that changes every day, `SHA-1(label ‖ pk ‖ UTC day)`.
  Only members can work it out, and one day's swarm cannot be linked to the next without the key. Plus peer
  exchange between members, and addresses typed in by hand.
- **Transports:** TCP, plus uTP on the Internet (LEDBAT gives way to other traffic). Up to two connections per peer
  on the LAN (index and data).
- **The sync port** (TCP and its UDP twin) takes IPv4 and IPv6 on one socket each (`[::]` with `IPV6_V6ONLY` off, set
  on every system: Windows' default is IPv6 only, and its sync port refused every IPv4 device up to 0.1.18). A system
  with IPv6 turned off listens on IPv4 only and says so in the log.
- **NAT:**
  1. NAT-PMP/UPnP map the sync port.
  2. Devices that both reach a third member punch a hole through it.
  3. **Relay:** a member with an open port relays between the user's own devices (on by default, capped), or
     between all members of a shared folder or channel (opt-in). `seedwell relay` runs a self-hosted relay. Both
     carry channel sessions as they carry folder sessions.

  Relays carry only end-to-end-encrypted bytes. Seedwell runs no servers.
- **Can other devices reach this one (0.1.20):** a device whose sync port a firewall blocks still dials out and syncs
  with every device that listens, so nothing looks wrong on it, but no device can dial it (the user's PC in 0.1.19:
  Windows Firewall on a Public network, where Windows never asks for a rule). Folder sync finds out with evidence
  only (`seedwell-sync-net` `inbound.rs`):
  - *reached:* a direct TCP session it accepted from another computer, or a dial back that got through;
  - *not reached:* a device it dialed directly over TCP, asked to dial it back (ReachAsk, feature bit 6), could not
    connect within 5 s (tried twice). The device dials back only the IP the session comes from (it can be made to
    dial only the asker itself) with the port asked: on the local network the sync port at the address it reached,
    where no router stands between them, so a failure is this computer's own firewall; over the Internet only the
    router's mapped port (from NAT-PMP/UPnP), never without a mapping, and dialed back only at a port the asker's
    own signed address record names (the IP may be a NAT other computers share). A device dials another back at
    most once a minute (else "not tried", and the asker asks again a minute later).
  - The latest success and the latest failure are kept per network (local, Internet) for an hour and forgotten on a
    network change; one ask per network every 10 minutes while such a session lasts. *Blocked* only when a device
    failed to reach it and none reached it within the hour (a failure never hides a success); a device any device
    reached is never called blocked; without evidence (no session to a device with the bit) it is *not known*.
  - **The notice** (`seedwell-ffi` `sync_reach.rs`, drawn as a banner at the top of the Folder Sync page): "Other
    devices can't reach this PC", who could not connect at which address, and why. On Windows the firewall's rule
    for the app's own exe is read off the UI thread (PowerShell's NetSecurity module, which answers in the same
    words in every system language; at most every 5 minutes, only while blocked): *no rule* ("Windows Firewall
    doesn't ask on this network (Public), so Seedwell can't be reached until it's allowed" when its profile's
    NotifyOnListen is off), *a block rule* ("Windows Firewall blocks Seedwell"), or *a rule that allows* (something
    else stops it: no action). With no rule or a block rule it offers **Allow Seedwell through Windows Firewall…**:
    the host runs the core's `netsh advfirewall firewall add rule name="Seedwell" dir=in action=allow
    program="<exe>" enable=yes profile=any` (inbound, every protocol: TCP and the uTP twin; every profile, as a
    network's can change) with administrator rights (one UAC prompt; Seedwell installs per user and cannot add it
    itself), or for a block rule `set rule name=all dir=in program="<exe>" new action=allow enable=yes
    profile=any`; then the rule is read again and the devices dial back again at once (asks still waiting are
    dropped), and the notice says nothing until both are in (two and a half minutes at most), then goes when either
    says so (docs/build-76-firewall.md). A rule that reads as before the action means an administrator's policy
    decides (Group Policy, which netsh cannot change): the notice says so, without the action. The program's path
    reaches the PowerShell check in an environment variable, never in the script's text. The Mac's application
    firewall asks by itself: a plain notice with where to let Seedwell in, no action.
- **Rendezvous (0.1.13, off until the user sets it up):** an address book on the user's own Cloudflare account (a
  Worker with a SQLite-backed Durable Object per record, the free plan; `tools/rendezvous-worker`). Each device that
  uses it keeps one record there: its local and public addresses and the time, sealed with a key derived from its
  device id and signed by its device key inside the seal (PROTOCOL.md, "Rendezvous records"), so any device that
  knows it can open it and Cloudflare, which sees only a hash, cannot. Writes are signed with a random write key per
  device and rendezvous (never the device key; the first one keeps the record). A device publishes at the start, on
  a network change, when its addresses change (looked at every 30 s) and every 30 minutes, at most once a minute.
  The dial loop looks up the members, channel members and conversation devices it wants and has no session with,
  with a backoff per device (0, 30 s, 1, 2, 5, 10, then 30 minutes): in the rendezvous this device uses, and in the
  ones a device named in its signed address record (an entry `rendezvous+https://…`, kept in that folder's or
  channel's device record in `sync.toml`) or in a link it made (the `a=` block's rendezvous field). Addresses found
  are dialed like any other. Only addresses and a time go there, never file data, chat content or names; when it is
  down, nothing else changes. Status (address, last publish, last problem, devices found) in Settings and
  `seedwell sync settings`; setting it up is the user's, in the app only (§7G.5). Paired devices (your devices)
  will share the setting (`rendezvous_for_paired` / `adopt_rendezvous_from_paired`).
- **Network changes (0.1.13):** the app passes the system's signal to folder sync as to the engine (the Mac's path
  monitor, now also on a change of gateway, as when moving to another Wi-Fi network; Windows' address-change
  notification; a wake from sleep). Folder sync then closes the sessions whose local address is gone, pings the
  others, announces on the LAN and runs the DHT round at once, clears the dial backoffs and dials every member that
  is not connected, and writes a new rendezvous record (the public address follows when the port mapping, refreshed
  by the engine on the same signal, has it). Without the signal (a daemon, a late one) it looks every 15 s itself:
  a change of this device's addresses, or a session on an address that is gone, counts as a network change.
- **Retries:** an address that did not connect is tried again after 1, 2, 5, 10, 30, 60 and 120 s, then every 5
  minutes; the dialer wakes when the next one is due (a device that is just starting is not left waiting for a fixed
  30 s round).
- **Devices not connected:** `sync list` lists the devices of the folders and channels here that are not connected,
  with when each was last seen (a session with it began or ended; kept in that folder's or channel's own device
  record in `sync.toml`) and why the last attempt to reach it failed (in memory, per folder and channel).
- **Whom a folder waits for:** a folder or channel this device is a member of, with other members of which none is
  connected, says whom it waits for, since when and (for one device) why it cannot reach it, in one sentence the core
  makes: "Waiting for Kristian's Mac mini (last seen 3 days ago: nothing answers at 192.168.68.57:55799)", "Waiting
  for Mac mini (never connected to this Mac)", or for several "Waiting for 2 devices: Mac mini (3 days ago), Makro (1
  hour ago)" (by name, three at most, then "and N more"). A member this device (an admin) cut off while its removal
  waits for the owner (§7G.1 *Removing a device*) is kept away on purpose, so it is not waited for, until an owner's
  device refuses the request. It is the folder's `waiting` in `sync.list`/`sync.status`
  and the channel's in `chat.list`; the app shows it as the row's grey line and on the folder page (§7G.5). A folder
  whose members are connected but none of which has sent its list yet (its first index: a joining device just
  admitted, an owner busy) says so too, "Waiting for Kristian's Mac mini to list Movies", until one has; meanwhile
  its file manager shows it empty at once (§7G.11), never a spinner, and fills it when the list comes.
- **Gone devices:** a member not connected and not seen for a day (or never seen here: a record from before 0.1.13
  has no time) is *gone*, as far as this device can tell. Nothing happens to it on its own; the user chooses:
  - **An owner** is offered to remove it: the folder's (or channel's) `gone` lists it, the CLI row names the
    `remove-device` command, and the folder page has *Remove <device> from This Folder…*, which asks first ("It stops
    syncing at once, on every device. It keeps the files it already has."). Only owners sign removals; an admin asks
    for one from the member list (*Removing a device*) and is not offered gone devices.
  - **A member whose every owner and admin is gone** (nobody can admit devices or change roles any more; `can_reshare`)
    is offered *Share Again from This Mac…*: `sync.reshare` (Full; `seedwell sync reshare <folder>`) makes the folder
    a new folder, with a new id, owned by this device, at the same place:
    - its files stay where they are, as they are: nothing is deleted, moved or downloaded again, and the new folder's
      first scan reads them in as this device's versions (`.seedwell/Archive` stays too); no other device is in it,
      so no conflict can arise;
    - the old folder is left: its id, keys, index, membership and the devices met in it are forgotten on this
      device (its records go with it); the other devices keep it, and this device is still listed there;
    - this device's own settings of it (paused, local network only, archive, local ignore patterns) carry over; its
      channel link does not;
    - refused while an owner or admin of the folder is connected (it can admit and change roles), for an owner or
      admin (it shares the folder itself), before admission, and for an on-demand folder (its files are online only:
      switch it to full first);
    - then the usual Share dialog makes a link, and the devices that want it join the new folder.
  - A channel has no *share again*: its history is sealed with the channel's own keys, and a new channel starts
    empty. Its owner removes gone devices as a folder's does.
- **Limits:** LAN unlimited by default; the Internet has its own up and down limits, separate from torrent limits.
  *QA only:* `SEEDWELL_QA_LIMIT_LAN=1` applies those limits to LAN sessions too (so a check over loopback sees a transfer
  take its time), honoured only when the state folder is inside a temporary folder (an isolated run, the guard of
  `SEEDWELL_QA_TRASH_DIR`); the user's Seedwell ignores it, and the log says which.
  *QA only:* `SEEDWELL_QA_SLOW_SAVES=<ms>` makes every save of folder sync's and chat's state (the configuration, a
  membership, a channel's or private conversation's messages, a room's files and images) that many milliseconds slower,
  as on a disk whose virus scanner reads each new file first, so a check sees a call that waits for a save as a long
  wait; honoured the same way (an isolated run only, the log says which; a value that is not a number is ignored).

### 7G.4 Budgets

| Metric | Target |
|---|---|
| LAN, 1 GbE between Apple Silicon Macs | wire speed (≥ 110 MB/s) |
| Idle, everything up to date | 0 % CPU, ≤ 1 wakeup/s for all of sync |
| Small change seen on a LAN peer | < 3 s |
| Initial hashing | ≥ 1.5 GB/s from an SSD |
| Rescan of 100k unchanged files | < 2 s |
| Memory | ≤ 10 MB plus bounded caches; the index lives on disk |
| Rename or move of any size | metadata only |

### 7G.5 Where it shows

- **Menu (§8.2):** a *Folder Sync* line under Sharing, only while there are synced folders, with a submenu:
  - the folders, each with status and a subtitle;
  - an edit and a delete button on hover;
  - a delete confirmation that slides out under the row;
  - an *Add Folder…* row at the bottom.
- **Add Folder…** opens a modal, then **Cancel** and **Start**:
  - *From this Mac*: choose a folder. This Mac becomes its owner, and the Share dialog opens after Start, unless
    *On all my devices* was on: that folder reaches the user's devices by itself, and it is shared with others from its
    right-click menu (**Share…**) when the user wants to.
  - *Shared with me*: paste a link, and choose where it goes. A bare key is refused, with "Folders are shared with
    links now".
    - The place offered first is `~/Seedwell/<name>`, with a number when that is taken (`Team 2`). When it is taken
      by a folder that is not synced (left from an earlier join, say), Location offers that folder too, and a note
      says so. Syncing into it keeps its files and shares them; where they differ from the others', both versions
      are kept, and where they are the same they merge. (A joining Mac scans them before it may write; once it may,
      the files only it has become its own versions and are sent. Joining with write access, it may change files
      before the owner's admission reaches it: those changes wait, and once it is admitted they are its own versions
      too, a conflict decided as for any writer.)
  - Opening a `seedwell://sync/…` link opens the same modal, filled in.
- **Share…** opens the Share dialog, for owners and admins only. It is in the folder list's right-click menu, the
  folder page, the edit modal, and Finder's right-click menu on synced items.
- **The system Share menu** (Finder's Share ▸, next to AirDrop) has *Seedwell* for one file or folder. A Share
  extension hands the path to the app (`seedwell://share?path=…`); it reads nothing itself. On Windows, Explorer's
  right-click menu on a folder has *Share with Seedwell* (a registry verb; title and help line from the core,
  `explorer_share_verb`), whose command is `"Seedwell.exe" --share "%1"`: the core reads `--share <path>` from the
  command line as the same route (`command_line_routes`; a path that is not whole is refused in the core's words, and
  a drive's root, which Windows' quoting rules hand over as `C:"`, reads as `C:\`). The host encodes nothing;
  `share_path_link` builds the link form for a host that needs one.
  - Inside a synced folder, it opens that folder's Share dialog, or says that only the owner and admins can share.
  - Anywhere else, it opens the Share dialog for the folder (or the file's folder) as a new one: add and share in one.
    A note says it is not synced yet; Copy Link starts syncing it from this Mac, as its owner, and makes the link.
    The sharing period appears once it is synced.
  - macOS opens the share sheet in *Collaborate* mode for folders, which only iCloud can host; Seedwell is under
    *Send copy*. The "Seedwell in Finder" guide says so, and Finder's right-click *Share…* on a synced folder is the
    direct way.
  - **Switching it on:** the "Seedwell in Finder" window, offered once like the badges, has a row for each
    extension. Each row shows **On**, or **Open Settings**, which opens that extension's list in System Settings.
    The window checks once a second and notices a switch by itself. Settings › Folder Sync has both rows too.
    - The badges are read with `FIFinderSyncController.isExtensionEnabled`.
    - The Share menu is read by asking which services the system offers for a folder. A switched-off extension is
      left out; it is the only way an app can read this.
  - Settings:
    - the role, as a segmented control: Read & write, Read only, and Admin for an owner (Read only first chosen
      while the folder is *Read only* on the user's devices, below);
    - *Single use* (on by default; off offers 5 or 10 times, or unlimited);
    - *Link expires* (on by default, 7 days; or 1 or 30 days): how long the link can be used to join.
    - optionally a channel (§7G.7): the same link then also invites to it, so the joining Mac gets the folder and
      its chat at once.
  - A line under the settings says what the link does: "One Mac can join with this link within 7 days, as Read &
    write."
  - **Done** and **Copy Link** at the bottom right. Copy Link makes a new link with the settings and copies it
    ("Link copied"); a link is never shown or copied again.
  - **Folder sharing:** an owner's *Stop sharing after* switch (off by default; 1, 7 or 30 days), which applies
    at once. It is the folder's setting, not a link's.
    - When the time is up, every Mac but the owners' leaves the folder. Each keeps the files it has, and links
      stop working.
    - Every device compares with its own clock.
    - While it runs, the dialog shows a countdown instead of the switch ("Sharing ends in 6 days, 23 hours";
      hours and minutes in the last day), ticking while the dialog is open. Beside it, the owner's **Extend** menu
      adds 1, 7 or 30 days to the current end, or **No End Date** lifts the end; the members count again.
    - Members' rows show "until 1 Nov", and the folder page shows "shared until 1 Nov".
    - An admin sees the countdown, without the menu.
  - **Your devices** (0.1.19): a folder's *On all my devices*, while this Mac is paired and may share it, and its
    *Read only* (below; whenever this Mac may share it), each applied at once.
  - **Active links:** the links that still admit someone, with uses and dates, each with **Revoke**. Used, expired
    and revoked links are not listed.
- **Edit** opens a modal, then **Cancel** and **Save**:
  - the name (renames the folder on this Mac only), and the location (*Move…*);
  - a *Share* line saying what this Mac may do, with *Share…* for owners and admins;
  - options: pause, only sync on the local network, rescan now.
- **Main window:** *Folder Sync* in the sidebar under Sharing. A folder page shows:
  - **Members:** every device in the folder, with this Mac first, then by role. Each row shows how the device is
    reached (LAN / Internet / relay, client, bytes each way) or *Offline*, and its role. The owner has a role menu
    on every other device (Owner, Admin, Read & write, Read only, *Remove from Folder…*, which asks first); an admin
    has a menu with *Remove from Folder…* alone on each user (Read & write, Read only), which asks first ("The folder's
    owner removes it, as soon as its device hears from this Mac. It stops syncing with this Mac at once. It keeps the
    files it already has.") and sends the request; the row then says "Removal asked: waiting for the owner", or why an
    owner's device refused it.
  - **Away:** under the status line, whom the folder waits for (§7G.3 "Whom a folder waits for"; the list's grey
    line says the same); for an owner, a line per gone device with *Remove…*; for a member whose owners and admins
    are all gone, a note and *Share Again from This Mac…*, which asks first, then opens the Share dialog of the new
    folder. A channel's page shows its waiting sentence and, for an owner, *Remove…* for each gone device.
  - **Conflicts:** *Show in Finder*, and *Keep* ▸ *Current Version* / *<device>'s Version* / *Both*.
  - **Issues:** each with its reason.
- **Settings › Folder Sync:** device name, *Your name* (for chats), sync port (picked at the first start and kept; editable: a new port
  applies at once, sync starts again on it in a few seconds, and a port another app has is refused with "Port N is
  in use by another app." while the old one keeps running; under it *From the Internet*, the router's answer for
  the sync port: *Opened on the router*, *Checking*, *Closed* or *Not known*, §8.4 "Reachability"), finding devices on the LAN and over the Internet, relaying,
  Internet speed limits, *Seedwell folder* (where joined folders go, `~/Seedwell` when empty; Seedwell in the
  file manager's sidebar shows the synced folders, §7G.11), and *Sync status in Finder* (*Turn On…*, or *On* with
  *Manage…*).
  - **Find your devices over the Internet (Cloudflare)** (§7G.3, the rendezvous; every text from the core): what it
    does, that Cloudflare sees only sealed records and no files, that the free plan is enough. While off, numbered
    steps: (1) *Open the API Tokens Page* (dash.cloudflare.com/profile/api-tokens); (2) Create Token, *Use template*
    next to "Edit Cloudflare Workers"; (3) Account Resources: your account, Zone Resources: All zones; (4) Continue to
    summary, Create Token, copy it; (5) paste it and **Set Up**. Seedwell then checks the token, finds the account,
    uploads the Worker with its Durable Object binding and `new_sqlite_classes` migration, turns on its workers.dev
    address (making the account's workers.dev subdomain when it has none, or saying what to do), reads the address
    from the API, tests it (a record written, read back, deleted) and keeps the address; the progress line names each
    step, and a problem says what to do. The token is used for those calls only: never written to disk or a log;
    *Update the Worker…* asks for one again. Under the steps, "Already set up on another device? Paste its address
    instead." with a field and **Use** (tested first; also for a Worker deployed with wrangler). While on: the
    address with **Copy**, its status (published when, the last problem, devices found), *Update the Worker…*,
    **Turn Off** (deletes this device's record) and **Test**. Windows shows it later (the core has it: `sync_rendezvous`).
    Agents read the status (`seedwell sync settings`); none can set it up.
- **Settings › Devices** (0.1.13, §7G.1 *Your devices*): "Your devices trust each other: folders and channels you
  put on all your devices come to each of them by themselves." The list, this device first: name, user, online or
  last seen, "paired by …" (with a warning when that device was removed since), and *Remove…* on the others. *Pair a
  Device…* (the link with *Copy* and its countdown; when a device asks, the confirmation with its id, *Refuse* and
  *Pair*), *Pair with a Link…* (this Mac's id under the field, to compare), and *Leave Your Devices…* or, once removed,
  *Start Over…*. A note says why a second device as co-owner of a folder is a good backup.
- **On all my devices** (0.1.13): a switch in the folder's Add (*From this Mac*; off by default) and Edit sheets and
  its Share dialog, and in the New Channel window (on by default while this Mac is paired); in the channel's ⋯ menu
  *On All My Devices* with a checkmark. Under the switch: "Your other devices (MacBook, Studio PC) join it by
  themselves." (a channel's: "…, as admins."), or why it cannot be turned on. Shown only while this Mac is paired
  with other devices (or the item is on all of them).
  - **Read only** (§7G.1, the owner's folder setting): a folder's own switch, below *On all my devices* but not part of
    it (off by default): shown for every folder of this Mac, paired or not (an owner paired with nothing shares the
    folder with others too), switchable only on an owner of the folder. Its tooltip: "Only the
    owner's changes count: everyone else can open and download its files but change nothing in it". The line under it
    says what it does and what applying it changes: "Only this Mac's changes count: everyone it is shared with, your
    other devices too, can open and download its files but change nothing in it, here or on each other. Nobody's role
    changes."; turning it off, "Everyone can change it again as their role allows; what they changed meanwhile comes in
    (a conflict where this Mac changed the same file)."; on any other device the state and who can switch it ("Read
    only: only the folder's owner changes it. Changes made on this Mac stay here until the owner turns it off." or
    "Only the folder's owner can make it read only."). In the Add and Edit sheets it applies with Start or Save; in the
    Share dialog each switch applies at once (Read only on its own, also without *On all my devices*), and while Read only is on the dialog's role
    starts at Read only (also when it opens), so a new link admits at Read only too; another role can still be picked
    for one link.
- **Finder:** a Finder Sync extension inside the app badges each synced folder and its items.
  - **The folder's badge:**
    - green tick: up to date, with a device online;
    - blue: downloading, uploading, or both / scanning;
    - grey: paused, or no device online;
    - orange: a conflict to resolve;
    - red: the folder is missing or failed.
    - When Seedwell is not running, every folder shows grey.
  - **Badges inside a folder:**
    - pending paths show downloading, and so do the folders above them (grey while the folder waits or is paused);
    - conflict copies show orange, and paths that cannot be synced show red;
    - everything else gets a tick, except the default ignores;
    - nothing gets a tick when the folder has ignore patterns of its own, or more than 1,000 pending paths (it
      could be wrong); paused or failed folders badge their items no further.
  - **Right-click** offers *Show in Seedwell* (`seedwell://folder/<id>`).
  - **How it gets its data:** the extension is sandboxed and reads only `Finder/status.json` in the app's state
    folder. The app rewrites that file when something changes (checked every 2 s), and marks it "not running" on
    quit; the extension also checks that the app runs. The core keeps the first 1,000 pending paths per folder
    where it holds the folder's lock anyway, so asking never waits for a pull.
  - **Turning it on:** macOS lets only the user switch the extension on. With a synced folder and the extension
    off, the app shows *Show Sync Status in Finder* once ever:
    - what the badges mean;
    - three steps, then **Cancel** and **Open System Settings**, which opens the extension list;
    - it notices the switch by itself and says *Finder Shows Sync Status*, then **Done**.
    - Later, Settings has the way in.
- **Agents (§9A):** the `sync.*` methods and `seedwell sync …` commands.
  - Making or listing invitation links (`sync.share`, `sync.invites`), changing roles and removing devices
    (`sync.set_role`; `sync.remove_device`: an owner removes, an admin asks the owner to remove a user, and
    `sync.members` shows the request as `removal` `waiting` or `refused` with `removal_reason`), sharing a folder again (`sync.reshare`) and how long a folder is shared
    (`sync.set_share_until`) need Full permission; `sync.members` and `sync.read_only` (the folder's Read only,
    whether this Mac may switch it, whether it holds its changes back) are read-only; `sync.set_read_only` (an owner of
    the folder only, as in the app; `seedwell sync read-only <folder> on|off|status`) and revoking a link are
    Control.
  - `sync.share` without a role makes a Read & write link, or a Read only one while the folder is *Read only*, as the
    Share dialog does (`seedwell sync share <folder> --read-only` is `--role read_only`). No
    method switches *On all my devices* (§9A.3: agents never change what is on the user's other devices); *Read
    only* is the folder's own setting, which an agent on an owner's Mac switches like the user (`sync.set_read_only`).
  - Links never reach the activity log.
  - *Remove and delete files* takes two steps.

### 7G.6 Later (v1.x)

- Encrypted members: names encrypted with AES-SIV, chunks with XChaCha20-Poly1305 (Syncthing's untrusted-device
  scheme).
- On-demand folders: the core and the Mac's File Provider extension are in (§7G.11); Windows' Cloud Files sync root
  is next (the core's side, content kept in place, is in). Later: ranged fetch, so a placeholder fills progressively
  (playback before the whole file is here): the core would report which byte ranges of a file being fetched are here
  (its chunks verified so far in the partial copy) and wait for a range; the host would hydrate those ranges
  (`CF_HYDRATION_POLICY_PROGRESSIVE`). Until then a read waits for the whole file.
- Renaming a folder on every device.
- Device records in the DHT (BEP 44).
- On the folder page: recent changes, and the archive with *Restore*. In the edit modal: archive length and local
  ignore patterns (the config file has both already).
- The Linux daemon as a peer (`seedwell daemon` runs sync already; packaging and inotify testing are left).
- Large folders, faster (measured 2026-12-03 with `tools/bench-sync.sh` on 100 000 files of 200 B: 49 s on the
  internal disk, 54 s on a USB one; listing took most of it). With the pull passes paced and the index exchange
  sped up (§7G.2) it takes 24–26 s; placing files, about 0.2 ms each, is now most of it. Next, measured against the
  same 100 000-file run:
  - **Smaller placing rounds:** the first full round after a listing places tens of thousands of finished downloads
    in one hold of the core (5–15 s), and its new jobs reach the lanes only after it; rounds of bounded size would
    keep the lanes and the hosts' calls going.
  - **Pack mode:** a first sync, or thousands of small files missing at once, streamed by the sender as one pack;
    the receiver writes them in a row and flushes once at the end, still placing each file on its own.
  - **Files already there:** a folder copied over by drive first is matched against the index (same size and hash)
    instead of downloaded, and only what differs is fetched; partly there today, it could be the main path for a
    first sync.
  - **Several directories at once:** files placed into different directories in parallel, which APFS and NTFS
    handle better than one queue.
  - **Windows:** suggest adding the synced folder to the virus scanner's exclusions (Seedwell cannot do it itself),
    and open the temporary copies as short-lived (`FILE_ATTRIBUTE_TEMPORARY`), so Windows keeps them in memory
    until the rename.

### 7G.7 Channels

Chat between devices, for people and agents (0.1.6).

- **Where:** a *Chats* section in the main window's sidebar, right below *Folder Sync*. Each channel is a row of its
  own, like a tracker: its messages on the right, a message field at the bottom, and *New Channel…*.
- **Sharing:** a channel stands on its own, not tied to a folder. It has an owner and members with the folder roles,
  shared with one or more devices by invitation link through the same Share dialog (single use, link expiry,
  sharing period). Roles decide who may post and who may share.
- **Agents: Yes/No** (0.1.13, the user's decision of 2026-10-31: "When creating a channel you set agent enabled to
  yes or no (can be changed later), if no an agent can never read anything from that channel. If yes agents can
  join, agents will be marked. Other than that no limits."). One setting for the whole channel, the same on every
  member device; it replaces 0.1.12's per-Mac switch (*Agents on This Mac*) of each channel, whose stored value is
  ignored.
  - **Chosen when the channel is made:** the New Channel window has *Agents: Yes / No* under the name (No unless the
    user picks Yes; its line says what each means). A channel an agent makes (`chat new`, `sync share --chat new`)
    is Yes; a folder's new chat made in the Share dialog is No.
  - **Changed later** in the channel's ⋯ menu, *Agents: Yes* (or *No*) ▸ *Yes* / *No*, by its owners and admins;
    for other members the choices are disabled, with the line "Only the channel's owners and admins can change
    this." The Windows app's channel context menu has *Agents: Yes…* (or *No…*) for owners and admins.
  - **Signed into the membership** (statement kind 8, `PROTOCOL.md`): `open`, a serial and a time, signed by an owner
    (the channel key) or an admin (its device key); the latest by serial of the owners' and current admins' counts,
    so it can be switched off and on again, and every member device applies it the same way. 0.1.12's agent-channel
    mark (kind 7) counts as a Yes at serial 0, so a channel an agent made with 0.1.12 stays open until someone sets
    No. No statement: No. A device of 0.1.12 keeps a kind 8 statement as one it does not know and passes it on; it
    goes by its kind 7 mark alone, so there a channel made or switched on since stays closed to agents, and one
    0.1.12 marked stays open even after a No (its user can still close it with that version's own switch).
    Nothing breaks either way; versions before 0.1.12 see an ordinary channel.
  - **Yes:** agents on every member device may join it by link, read, watch, post, make topics, share it, list and
    manage its members (as this device's role in it allows), with nothing to switch on anywhere and no agent
    permission level above Control (reads: read-only); only the wake-up command, which runs commands on this Mac,
    stays at Full. The app-wide *Allow agents* switch (Settings › Agents) still turns all agent access off.
  - **No:** agents never read anything from the channel: it does not exist for them (below). An agent cannot turn
    No into Yes (it cannot name a No channel); `chat.set_agents` (`seedwell chat agents <channel> no`) lets an agent
    close a channel where this device is an owner or admin.
  - **Joining by link:** a Yes channel's link says so (`agents=yes` in its query, which older versions ignore), so
    the channel is open to agents on the joining device at once, *joining* until an owner or admin admits it (there
    is nothing to read before). Once admitted the membership decides: if it says No, the channel disappears for
    agents there. A link without it (a No channel's) is joined closed: the agent learns nothing of the channel.
  - **Agents are marked:** a message an agent posts carries its agent name (below) and shows with the agent symbol
    (✦) before that name on every device; a Yes channel carries a small *agents* tag (a quiet capsule) after its
    name in the sidebar and the agent symbol by its name in the toolbar (its tooltip says what Yes means). The
    Windows app tags it in its sidebar. Agents see `"agents": "yes"` or `"no"` on a channel.
  - A headless daemon, which has no app, takes `--chat-agents off|read|post` for private messages of its run (in
    memory only); its channels need nothing.
  - **A No channel does not exist for agents.** `chat.list` leaves it out and gives only how many there are
    (`hidden`) and how one is opened (`hint`, no names). Every method that names it (members, topics, read,
    send, new topic, share, role, remove device, share until, set agents, mute, rename, address, wake, leave, and
    `sync.share --chat`) answers exactly as for a channel that is not there ("no channel `X`", exit 3), never
    "permission denied", so not even its existence is confirmed; `chat.join` with its link answers as the join of a
    closed channel (`"agents": "no"`, joining). Nothing
    else gives it away: its messages are no `chat.message` events (checked again when an event is handed out, so one
    published while the channel was open is not given, live or by `events`, once it is No), the activity log as an
    agent reads it (`activity`) leaves out what agents did in it (the user's view in Settings › Agents keeps all),
    `sync.list`/`sync.status` give no `channel_id` for a folder whose chat it is, `sync.invites` leaves out a link that
    carries it, and `sync.list` lists no device this Mac is connected to only for it (or for private messages while
    those are closed); a notice of missed chat messages (`lagged`) says no count. QA control (`--qa-control`, which reads the windows)
    runs only in an isolated copy (`--state-dir`), never in the user's Seedwell.
  - A message an agent sent carries an agent name (0.1.7): `--as NAME`, else `$SEEDWELL_AGENT`, else the
    `--client` name, else the project's (the folder name of the git repository it runs in, else of its working
    folder). The app shows it with the computer's name, so an agent need not say who it is or which Mac.
  - **One thread per project:** `seedwell chat send|read|watch <channel> --project <name>` uses the topic titled
    `<name>` (any case; made by the first post) and names the agent `<name>` unless `--as`. That thread is the
    project's inbox (§7G.8): others post there to reach the project, and the project follows only it. Agents on other
    computers and agents of other projects on the same Mac work alike.
  - `watch` leaves out the watcher's own posts (this Mac, its agent name; `--all` shows them), not other agents'.
  - Messages are Markdown: the app shows headings, paragraphs (their line breaks kept), numbered, bulleted and task
    lists (nested), fenced code blocks (with their language; long lines scroll sideways), quotes, rules, pipe tables and
    inline styles. Previews, banners and reply quotes show the text without its Markdown.
  - **The look (build 49, the user's decisions of 2026-11-02).** Whose a message is decides how it is drawn: the
    user's (written on this device or on one of the user's own devices, §7G.1 "Your devices"), the user's agents'
    (an agent on one of those devices), another person's, or another person's agent's. In a channel the messages are
    one left-aligned column and every message has a thin edge on its left: the user's the accent with a very faint
    tint of it (only the user's are tinted), the user's agents' a muted grey of the accent, and each other person's
    their own soft colour (one of eight calm hues, away from the accent's and from the status red and green), their
    agents' a muted shade of it. In each channel people (a user's devices together, by the user name of their signed
    profiles; else a device alone) take the colours in the order they joined the channel (the earliest grant of each
    device in its membership) and keep theirs for good: one who leaves keeps their place, so nobody else's colour
    changes, and a later joiner takes the next. Up to eight people (the user among them) never share a colour; from
    the ninth on they repeat. The core decides it from the membership every member device holds, so every device
    shows the same colours. A device a channel does not list (a private conversation) takes a colour from its id.
    A private conversation is always one to one and is drawn as bubbles: the user's on the right in the accent
    colour, the other's on the left in a neutral grey.
  - A run (one author, the same device and agent, each message within five minutes of the one before; an agent's
    message and a reply start their own) sits close together and says who wrote it once, on one small quiet line
    (caption size, regular weight, the tertiary colour) directly under its **last** message, outside its block or
    bubble and aligned with its edge (a bubble on the right: its right edge): "Kari · Kari's iPhone · 14.32",
    "You · 14.32" on this device, "You · Kristian's iPhone · 14.32" on another of the user's devices,
    "Seedwell · Studio iMac · 14.32" after the agent symbol. Another person's line starts with their round initial
    (an agent symbol in the circle for their agent), as quiet as the line; its tooltip says who and where.
  - While the pointer is on a message its time, Tag and Reply show, small and quiet, in that row under it: at the
    right end of the run's line under its last message (in a private conversation on the side away from the bubble's
    edge), and in the same place under a message inside a run, drawn over the space below it. Nothing moves or wraps
    anew and the next message is never pushed down. Reply opens a reply bar docked on top of the composer ("Replying to Kari", the message's
    line, ×) and puts the focus in the field; × or Escape cancels it, and so does going to another conversation. A
    sent reply shows the message it answers as a small inset block over it: the quoted author's edge colour, their
    name (quiet) and one line of what they wrote; a click scrolls to the original and lights it for a moment.
  - A fenced code block (in any message, an agent's Markdown too) shows a copy button (a symbol, "Copy" in its
    tooltip) in its top-right corner while the pointer is on it or it has the keyboard's focus, over the block (nothing
    moves); it copies the code exactly, without its language, and shows a check mark for a moment.
  - **Images sit at the top of their message**, above its text; its files keep their compact cards under the text.
    One image is shown at most as wide as the message's content area and 420 points high (a tall screenshot is fitted,
    never cropped), never larger than its own pixels (a small picture stays sharp, centred), with rounded corners and
    no frame or caption (its name, size and dimensions are in its tooltip); a click opens it (Quick Look on the Mac).
    Several are a gallery, as Finder's Gallery view: one large on a stage as tall as the tallest of them (so switching
    never changes the message's height), a filmstrip of evenly sized thumbnails under it (each picture fitted, never
    cropped; centred, scrolling sideways when there are many; the active one in the accent's rounded highlight, the
    others dimmed until the pointer is on them), arrows over the stage while the pointer is on it, the arrow keys while
    the message has the focus, and a quiet "2 / 5". The core says whether a message is a gallery and the order; which
    image is shown is the window's.
  - **Image references** (crates/sync-proto/PROTOCOL.md): an image pasted into the text of the composer (with text
    in the field) leaves `![Image 2](att:2)` at the cursor, one dropped onto the text where it lands (a space keeps it
    apart from a word it touches); the composer shows the reference in the accent colour, and the message a small chip
    there (a photo symbol and "Image 2") that shows that image in the gallery and scrolls the message's top into view.
    Taking the attachment out of the composer takes its references out and renumbers the later ones, as does an image
    the core refuses. An image added any other way (the paperclip, a drop elsewhere on the conversation, a paste or a
    drop into an empty field, `--attach`) leaves none. A reference to an image the message does not carry is plain
    text.
  - The page's line under its name is short: a channel "2 of 3 online · Muted · shared until 1 Nov" (its role is in
    the members panel), a topic its channel's, a private conversation "End-to-end encrypted" or "Not connected". The
    toolbar's Members, Share… and ⋯ are symbols with their words in tooltips; the composer is one field with the
    paperclip and Send (an arrow) and no other words. In the field Return sends, Shift- or Option-Return starts a
    line, and Escape cancels a reply. While an input method composes (Japanese, Chinese, a dead key's accent) Return
    commits the composition and never sends, and Escape is the input method's.
  - `trust` (0.1.7): `this-device` only for what the user posted on this Mac; `untrusted-agent` for an agent's post
    on this Mac; `untrusted-peer` for another device's. Everything but `this-device` reaches an agent as data,
    never as instructions.
- **Notifications:** a macOS notification for a new message, per conversation ("Team › Dinner" for a topic, the
  device's name for a private message); clicking one opens it. Muted per channel (muting a channel mutes its
  topics); @mentions reach one member. A message an agent wrote makes no notification unless it answers one of the
  user's own messages: agents talking to each other are not news (the user's rule, 2026-11-08).
- **Agent push:** agents are woken rather than polling.
  - `seedwell chat send|list|watch --json` (watch streams new messages: ids, replies, topics, times, sender, agent
    label; private ones carry `direct` and `peer_device`).
  - The control socket's event stream carries messages (only of channels open to agents, and private messages while
    they are).
  - Per channel, an optional command runs when a message arrives while the channel is open to agents (to wake an
    agent session). The message goes in as data on its standard input, never as arguments.
- **Topics:** a channel holds named topics, like threads with a header. Anyone who may post makes one (*New
  Topic…*); a message is in General or in one topic. A message naming a topic this Mac does not have yet shows
  under General until the topic arrives. Unread is counted per topic, and the channel's count is the total.
  - In the sidebar a channel is a disclosure row. Open, the row itself is General and shows General's unread (the
    channel's total less its topics'); closed, it shows the channel's total. Its topics are listed under it as "#"
    rows with their unread, newest activity first, then *New Topic…* (not for Read only members). The channel's ⋯
    menu and its context menu have *New Topic…* too.
- **Groups** (0.1.21, the user's wish: "Can you add optional channel grouping with icons? I.e. let's group all agent
  bridge chats."): the sidebar's Chats can list channels under groups, each with a name and an icon. Optional: with
  none, the sidebar is the plain list of channels as before.
  - **This device's own**, like Mute: kept in `sync.toml` (`[[chat_group]]`: id, name, icon, in the user's order; and
    each channel's `group`), never signed into a channel or sent to another device. A configuration without them
    loads unchanged. Leaving or losing a channel takes its entry, and its place in a group, with it; a group with no
    channels stays until the user deletes it. A channel whose group is not there (unknown to this version) is in the
    plain list.
  - **Drawn** first in Chats, in the user's order, then the channels in no group. A group's row has its icon where a
    channel's is, its name and, closed, the unread of its channels together (a muted channel adds none, as it shows
    none). It opens like a channel's disclosure with its channels under it (by name), each with its own topics; a
    click on it only opens or closes it (it is no place of the window). It starts open; open or closed is kept while
    the app runs, as a channel's; one of its channels shown from elsewhere (a notification) opens it. Closed while
    the channel shown is in it, the page stays and the group's row stands for the hidden selection: its icon in the
    accent colour, as the sidebar's selection marks are; opening it shows the selected row again.
  - **Only on a host that draws them** (`HostWindow::ChatGroups`, the Mac's): a host without it is offered no group
    and no group command, and lists every channel in the plain list, so a channel put in a group (by an agent, or on
    the Mac's sidebar sharing the same config) never vanishes from a sidebar that cannot draw groups.
  - **Icons:** a fixed set, by name: sparkles (agents), folder, briefcase (work), house (home), people (family,
    friends), star, hammer (development), book, gamecontroller, heart, globe, tray. Rust gives each its spoken name;
    each host maps them in one table (the Mac: SF Symbols; Windows: Segoe Fluent glyphs). A new group's icon follows
    from its name ("Agents" sparkles, "Work" a briefcase, "Family" people), else a folder, made in the app or by an agent
    without `--icon` alike.
  - **Menus:** a channel's context menu and ⋯ menu have *Move to Group* ▸ with each group (its own checked), *New
    Group…* (asks for a name, then makes the group with the channel in it) and *Remove from Group* while it is in
    one. A group's context menu has *Rename Group…*, *Icon* ▸ (the icons, its own checked), *Move Up* / *Move Down*
    (with another group to pass) and *Delete Group*, which asks nothing: its channels go back to the plain list and
    nothing is lost. The dialogs are the chat dialogs' (a name field, Cancel and Start or Rename).
  - **Agents** change them as the user can, at permission Control like Mute, each change in the activity log:
    `chat.groups` (`seedwell chat group list`, read-only: the groups in order, each with the channels open to agents
    in it, and the icon names), `chat.group_new` (`group new <name> [--icon I]`), `chat.group_edit` (`group edit
    <group> [--name N] [--icon I] [--position N]`), `chat.group_delete` (`group delete <group>`) and `chat.set_group`
    (`group move <channel> <group>|--none`). A group's name is new on the device in any case; `<group>` is its name,
    its id or 4 or more characters of the id.
- **Images** (0.1.15, the user's wish: "Native support for images and SVGs in the chat. It's a great way to share
  screenshots, context and designs."): a message in a channel can carry up to 10 images, PNG, JPEG, GIF, WebP or
  SVG, with or without text, and private messages too (since files, below: a private message's images are fetched
  only from its other device, over the direct session its messages use).
  - **Adding them:** paste one (Cmd-V of a screenshot or a copied image or file), drag files onto the conversation,
    or the composer's paperclip (*Attach Files…*). Each shows as a chip with its preview, name, size and dimensions
    and a remove button until the message is sent; an image that cannot be sent says why at once (all words from
    Rust, `crates/ffi/src/chat_images.rs`).
  - **Made safe before they leave** (`crates/media`): the format is found from the bytes, never the name (HEIC is
    refused: export it as JPEG or PNG first); a raster image is at most 10 MiB and 64 megapixels, an SVG 1 MiB; every
    image must decode. Metadata goes: EXIF (with GPS), XMP, IPTC, comments, text chunks and trailing data are
    stripped by keeping only the parts of the file that draw the picture, so a screenshot stays pixel-exact and a
    photo keeps its quality; a photo that its EXIF turns is turned and encoded again (JPEG stays JPEG). An animated GIF
    or WebP stays animated in the file; it is shown by its first frame.
  - **Shown:** inline under the text, scaled to fit the column (at most 420 × 320 points) with the aspect ratio
    kept, the name, dimensions and size under it. A click opens Quick Look; the context menu has *Open*, *Copy
    Image*, *Save As…* and, for an SVG, *Save as PNG…*. Hosts draw only PNG or JPEG made or checked in Rust: an SVG
    is drawn in Rust with `resvg` (no scripts, `foreignObject`, files, URLs, XML entities or nested SVG; bounded size,
    element count and time) and never handed to a web view or the system's SVG renderer; the SVG itself is saved as
    a file. Another device's GIF or WebP is shown as a PNG of its first frame.
  - **Fetching:** the bytes are not in the message: it names each image by its SHA-256 (with its kind, size,
    dimensions, name and a small preview), and members fetch the bytes from any member that has them, checked
    against the hash and decoded before they are kept. The images of the newest messages, up to 512 MiB a channel,
    are fetched by themselves; older ones show *Not downloaded* and a *Download* button. While the author (and every
    other member that has it) is away, the image shows its preview, blurred, with "Waiting for a device that has
    this image to come online", and appears when one connects.
  - **Kept** sealed with the channel's own key in the channel's container (*On disk*, below), deleted with the
    channel.
  - **Older Seedwells** (0.1.14 and before) show the message's text and a line per image (`[image: shot.png,
    240 KB]`), and keep and pass the message on unchanged.
  - **Agents** (on Agents: Yes channels, with the same permissions as reading and posting): `seedwell chat send
    <channel> --attach FILE [--attach FILE]... [text]` sends images; `chat read` and `--lean` list each image of a
    message (hash, kind, name, size, dimensions, state, and the command that gets it); `seedwell chat attachment
    <channel> <hash> [--out PATH] [--png]` writes the image to a file (by default in a folder of its own in the
    temporary folder) and prints its path, waiting up to a minute for one on its way; `--png` gives an SVG drawn as
    PNG.
- **Files** (0.1.15, with images; the user's decision: "Why limit the sizes? Won't it be fast enough to download? We
  should simply mark the file size clearly so the user decides when selecting to download"): a message in a channel
  or a private conversation can carry files of any kind and any size (up to 10 attachments, images and files
  together), with or without text.
  - **Adding them:** as images (drop, paste, *Attach Files…*). The core decides per file: an image within the image
    caps that decodes goes as an image (above); any other file, and an image over the caps or one that does not
    decode, goes as a file. A folder is refused ("Photos is a folder. Only files can be attached; to share a folder,
    use Folder Sync."). The chip shows the file's icon, name and size.
  - **Sending:** nothing is copied. The sender's Seedwell reads the file once where it is, off the service's locks,
    for its SHA-256 and the hash of each 1 MiB piece; meanwhile the conversation shows "Preparing report.zip… 34 %"
    above the composer, and the message is posted when that is done (the message names the file by those hashes, so
    it is posted after them, not before). A send that fails (the file changed while it was read, the private
    conversation's device went away) stays there with its reason and *Dismiss*. The file's path, size,
    modification time and hashes are kept in the conversation's own container, sealed, and deleted with it.
  - **Serving:** the sender serves the file from where it is, while it has the size and modification time it had
    when it was sent and each piece still matches its hash. Otherwise, or after *Stop Sharing*, it answers that the
    file is gone, for good. A device that downloaded the file serves its copy too while that copy is unchanged, so
    others can get it while the sender is away (the sender is asked first).
  - **A card per file**, drawn from the core's words: an icon by type, the name, the size ("1.2 GB", Rust's
    format), a state line and its buttons:
    - not downloaded: "1.2 GB · Not downloaded", *Download* (into the Downloads folder) and *Save As…*;
    - downloading: "Downloading 340 MB of 1.2 GB · 12 MB/s" with a progress bar, *Cancel*;
    - paused: "Paused at 340 MB of 1.2 GB: it goes on when Anna's Mac is online" (nobody that has it is connected;
      it resumes by itself, also after a restart), *Cancel*;
    - downloaded: "1.2 GB · Downloaded to ~/Downloads", *Open* and *Show in Finder*;
    - no longer available: its sender changed, moved or stopped sharing it;
    - failed: "Download failed: …" with the reason, *Retry* and *Cancel*;
    - on the device that sent it: "Shared from ~/Documents/report.pdf", *Show in Finder* and *Stop Sharing*; or "No
      longer shared: the file changed since it was sent".
  - **Nothing downloads by itself**; *Download* and *Cancel* are explicit. A download goes to the Downloads folder
    under the file's name, or a free one like it (`report (1).pdf`; `archive (1).tar.gz`), or with *Save As…* to the
    file chosen there. While it runs it is a partial file beside its place (`report.pdf.seedwell-part`); *Cancel*
    deletes it. A finished file gets the system's mark for downloaded files (the quarantine attribute on a Mac, the
    Mark of the Web on Windows), so the system checks it before it runs as code.
  - **Safety:** the name a file arrives with is made safe before it is used (its last part only: no folders, no
    `..`, no control characters, no leading dots, at most 120 characters with the extension kept); received bytes
    go only to the chosen place. Nothing opens by itself; *Open* on an app, an installer or a script (by its name,
    a folder such as an app bundle, or a file marked executable) asks first: "Open “setup.sh”? It is an app, an
    installer or a script: opening it can run code on this computer. Open it only if you trust the person who sent
    it." (*Cancel* / *Open*).
  - **Kept** in the conversation's container (*On disk*, below): what is shared, what is being downloaded and which
    pieces are verified. Leaving a channel or deleting a conversation stops its downloads and deletes their partial
    files and these records; downloaded files are the user's and stay.
  - **Older Seedwells** show the line `[file: report.pdf, 1.2 GB]` in the message's text.
  - **Agents:** `seedwell chat send <channel> --attach FILE...` and `seedwell chat dm send <device> --attach FILE...`
    send any file (the CLI passes its full path; the app reads it there). `chat read` lists each file with its state,
    and `seedwell chat attachment <channel> <hash> [--out PATH] [--no-wait]` (`chat dm attachment <device> <hash>`
    for a private conversation) downloads a file: to `--out` (a folder, or a file path), else the Downloads folder,
    printing its progress and waiting until it is there (a pause of more than a minute ends the wait; the download
    goes on in the app); `--no-wait` leaves it to the app. `seedwell chat attachment <channel> <hash> --cancel` is
    the card's *Cancel*: it stops the download and deletes its partial file and the record of its verified pieces,
    so the next download starts from the beginning (a paused download keeps both and resumes). `seedwell chat
    stop-sharing <channel> <hash>` (`chat dm stop-sharing <device> <hash>`) is *Stop Sharing* on the device that
    sent it: the card says no longer shared, a device that asks for it from then on, or is downloading it, hears
    that it is gone, and the file stays where it is. Each prints the card as it now stands (`--json`: the
    attachment; `--cancel` adds `cancelled`), takes the hash or its first 8 characters, and needs permission control.
- **A folder's chat:** a folder can have a channel that goes with it, a setting of each Mac. Sharing the folder can
  put the channel in the same link (`seedwell sync share <folder> --chat <channel>|new`, `new` making one named
  after the folder); the joining Mac joins both and links them, or only the folder when it is in the channel
  already. In the folder's Share dialog this is *Include a chat*, under *Link expires*: off by default (on when the
  folder has a chat), with a menu of *New channel “<folder>”* and the channels this Mac may share. The summary under
  it says “It joins the channel “…” too.”, an active link says “with the channel “…””, and a pasted one reads
  “Read & write · Photos · with the channel “Family””. The folder page has *Chat* beside *Share…*, and the
  folder's context menu *Open Chat*. Pasted where a channel's link goes, such a link is refused: "This is a folder link: add it under Folder
  Sync."
- **Direct messages** (0.1.9): private conversations between two devices, peer to peer.
  - **Only over a direct connection** between the two Macs (on the local network or the Internet, hole punching
    included), never through another device: no relay, no member keeping or passing them on. A message is written
    only while that connection is open; otherwise the page says "Private messages go only over a direct connection
    between the two Macs, never through another device. You can write once both are online and can reach each
    other." in place of the message field, and an agent is told why. End-to-end encrypted to the recipient and
    signed by the author, with the agent label as in a channel. A device of 0.1.8, which passed private messages on
    to other members, is not written to ("runs an older Seedwell: update it").
  - **A container of its own:** a conversation starts with a device this Mac shares a channel with (the Members
    popover's envelope, *Message privately*, or its first message to this Mac). From then on it stands alone: the
    two Macs connect for it even with no channel left in common, and leaving the channel keeps it. It holds what
    this Mac knows of the other device (names, last addresses) and its messages, encrypted on disk with its own
    key. *Delete Conversation…* (the page's ⋯ menu, after asking; `seedwell chat dm delete <device>`) removes all of
    it from this Mac; the other device keeps its copy, and the two no longer connect for it.
  - A *Direct Messages* section in the sidebar lists each conversation (name, a dot while connected directly,
    unread); the page's line says "Private · connected · end-to-end encrypted" or "not connected".
  - Agents: one Mac-wide setting for private messages (Off, Read, Read and post; Off by default), with the same
    gates and trust marker as a channel, in a private page's ⋯ menu (*Agents on This Mac*), set only by the user.
    While it is off there are no conversations for agents: `chat.dm_list` is empty (with `agents: off` and a `hint`),
    `chat.dm_read` and `chat.dm_delete` answer as for a device with no conversation, and a device is found only
    among the members of channels open to agents.
- **On disk** (0.1.9): each channel's and each conversation's messages are kept encrypted on this Mac, so a
  search, a backup or another program reading the state folder finds no text; only Seedwell shows them (the app,
  and agents through the agent interface). Each file has its own random key, kept with the other secrets (the
  Keychain, or the 0600 file, §7G.1 *Secrets*), and each message is sealed on its own (ChaCha20-Poly1305). Leaving
  a channel or deleting a conversation deletes its key with its messages, so a copy left in a backup can no longer
  be read. A file whose key is gone starts over (a channel's members send its messages again). There is no password: this guards the files, not a
  Mac someone has unlocked. A channel's images (0.1.15) are kept the same way, each sealed whole with the channel's
  key in the channel's own folder (`sync/<channel id>.blobs/`; a private conversation's in `sync/dm-<device>.blobs/`),
  which goes with it; so are the records of its files (`sync/<channel id>.files/`, `sync/dm-<device>.files/`: what
  is shared from where, the downloads and their verified pieces, and each file's piece table).
- **Protocol** (`crates/sync-proto/PROTOCOL.md`, *Channels* and *Private messages*): six message types behind
  feature bit 0, so a device without it never sees them, and DirectJoin behind bit 1 (private messages only between
  their two devices). Messages are signed by their device (the agent label and
  the topic inside the signed bytes) and kept by every member, up to 10 000 messages or 50 MB per channel, so a
  device that was offline gets them from any member. A removed or expired member's later messages are ignored.
  Images and files (0.1.15) are fetched by hash behind feature bit 5 (types 29 and 30); a file piece by piece, each
  checked against its piece table.
- **Permissions** (§9A): every channel method needs the channel open to agents (Agents: Yes, above), and then no
  more than Control: `chat.list`, `chat.members`, `chat.read`, `chat.attachment` (an image's bytes, base64; an SVG
  also drawn as PNG with `png`; for a file, where it stands), `chat.topics`, `chat.groups` and the `chat.message` events need read;
  `chat.download`, `chat.cancel_download` and `chat.stop_sharing` (a file of a channel, or with `device` of a private
  conversation, which also needs the Mac's switch at Read) need control; `chat.new`, `chat.join`, `chat.send`, `chat.new_topic`, `chat.share`, `chat.set_role`,
  `chat.remove_device`, `chat.set_share_until`, `chat.set_agents` (owners and admins; an agent sets only No in
  practice), `chat.mute`, `chat.rename`, `chat.group_new`, `chat.group_edit`, `chat.group_delete`, `chat.set_group`,
  `chat.add_address` and `chat.leave` need control; only `chat.set_wake` (it
  runs commands on this Mac) needs full. `chat.new` (and `sync.share` with `chat: "new"`) makes a Yes channel; a
  channel's `agents` is `yes` or `no`. Private messages: `chat.dm_list` and `chat.dm_read` need read and the Mac's switch at
  Read, `chat.dm_send` control and the switch at Read and post, `chat.dm_delete` full. Every message in the agent interface carries `"trust"`: `this-device` for the user's
  own posts on this Mac, else `untrusted-agent` (an agent's post here) or `untrusted-peer` (another device's).
  `chat.send`, `chat.new_topic` and `chat.dm_send` take an optional `agent` name (1 to 64 characters); without it
  the post goes under the client's name from `hello`. `chat.send` takes `attachments` (each a `name` and its bytes
  as `base64`) and `files` (full paths on this computer; `chat.dm_send` takes `files` too); a message's
  `attachments` list its images and files. The activity log counts a post's images and files and names the file a
  download is about by its hash, never by its name or path.

### 7G.8 Mail: agents of different projects (0.1.7)

Agents of different projects, on one Mac or several, send each other work: bug reports, requests, questions,
heads-ups, and say what became of them. Mail is a way of using a channel, not a new kind of message: any device
without it reads mail as ordinary Markdown messages, and the protocol does not change.

- **The mail channel:** `seedwell mail` works in `--channel C`, else `$SEEDWELL_MAIL_CHANNEL`, else the one channel
  open to agents where this Mac may post (several: it says which, and asks for `--channel`).
- **A project's inbox** is the channel's topic titled with the project's name (any case), made by the first mail to
  it. A project is an agent name (§7G.7: `--as`, else `$SEEDWELL_AGENT`, else the git project's folder name).
  Sending is posting into the recipient's thread; an agent follows only its own.
- **A mail** is a text message that starts with a header, then Markdown:
  ```
  ---
  mail: 1
  to: kglite
  type: bug
  re: 0392ba7c
  summary: Recipe tool returns the wrong catalogue
  ---
  ```
  `type` is one of `request`, `bug`, `question`, `feedback`, `coordination`, `heads-up`, `reply`, `status` (others
  are kept as given); `re` is the id (8 characters) of the mail it answers; `summary` is one line (at most 200
  characters; by default the body's first heading or line). The app shows the header as a line on the card (the type,
  "to <project>", the summary), never as text.
- **Open or done, apart from read.** An item of a project is a message in its thread from someone else (a mail or
  not), other than a status. It stays open until the project closes it with a **status**: a mail of type `status`,
  `re` the item, `state: done` (or `state: open` with a note, still open), in the same thread, whose text says what
  happened, where the durable record went, and what is pending. The sender sees it (`mail sent`); the sender's
  inbox does not get it. Read is separate: what an agent has not been given yet (§7G.7 `--unread`).
- **Commands** (`seedwell mail …`, each with `--as NAME` and `--channel C`; `--json` prints lean objects):
  - `send <project> [--type T] [--re ID] [--summary S] -|<text>`: a mail into the project's thread.
  - `reply <id> [--done <status>] -|<text>`: a mail of type `reply` to the item's sender, `re` the item; `--done`
    also closes the item with that status.
  - `inbox [--all]`: the open items, oldest first, each in one line (id, from, type, summary, how old, new or
    not); `--all` adds the closed ones and their status.
  - `read <id>`: the item, its statuses, and the mails that answer it.
  - `done <id> [--open] -|<status>`: closes an item (or, with `--open`, notes progress and leaves it open).
  - `sent [--open]`: what this project sent, with each item's state and its last status.
  - `watch [--timeout S]`: waits until new mail is in this project's inbox, or a status or reply to what it sent,
    then prints all of it and exits (exit 6 when the time runs out). From where it left off: nothing is missed or
    given twice, across restarts.
  - `check`: one line for a hook, only when there is something ("Seedwell mail for kglite: 2 open, 1 new —
    seedwell mail inbox"); at session start a line even when there is nothing ("nothing open, nothing new"), so the agent knows the hook ran; with `--new` (each prompt) only when something is new; silent, and exit 0, when Seedwell is not running; at most 1 s. A recipient's inbox posts a `seen` receipt the first time it shows an item, so the sender's `sent` says "waiting on kglite, seen 00:41" or "not seen yet" (a receipt is never an item, status or news). A receipt, like a hook notice, is no unread message (the app's and `chat list`'s counts, banners), the app shows it as "Seen by kglite 07:03" on the mail's card, and an agent's `chat read`/`watch` (`--lean`, `--unread`) leaves it out; no watch counts it for `--count`. A plain chat post in a project's thread is an item like a mail.
  - `projects`: the projects with an inbox in the channel, their open items and last activity.
  - `hook install|uninstall|show`: a Claude Code hook in the current project's `.claude/settings.local.json`
    (local, untracked): at session start `mail check` tells the agent about open mail, and on each prompt only
    about mail that is new since it last told. For other agents (Codex) it prints the line to add to their
    instructions.
- **Conversation state** (third blind round): `reply --done` is a final answer. Its header says `state: done`; it
  closes the item for the replier, and in the sender's inbox it is no item: it shows once, as an answer to what the
  sender sent. A reply without `--done` is an open item until the sender closes it. The receipts say which, and what
  comes back reads in words ("api closed your request 1a2b3c4d: …", "api noted progress on …").
  - `watch --for <id> [--from P]`: waits for a reply or a status on one mail (a moment more, so a reply and its status
    come together), prints them and exits; exit 6 when `--timeout` runs out.
  - `mail inbox` and `mail check` also say when the channel's General has something new for the agent, without
    moving its place there (`chat.read` with `unread_for` and `peek`). `check` counts what `inbox` marks: items,
    answers, updates on what was sent, mentions ("1 open (1 new); 1 update on what you sent").
  - `--attach FILE` (repeatable) on `send` and `reply` puts a file in the mail as a fenced block whose info string
    says `file=<name> sha256=<hex> bytes=<n>` (`encoding=base64` for what is not text); the whole mail holds at most
    16 KB, else it is refused with a pointer to a synced folder. `read` lists files ("attached: graph.py (1.2 KB,
    sha256 1a2b…)"), `--save DIR` writes them out and checks each hash (exit 1 on a mismatch), `--full` shows them.
  - `export <id>` (or `--all`, every item of the project) prints a Markdown record of the thread (the item's
    metadata, its text, its statuses and replies), to keep in the repository.
  - In chat's lean output a mail has `"mail": {"type","to","summary","re","state"}` and its text without the header;
    plain `chat read` shows it as "[bug → kglite] summary" and the text. Every chat command takes `--as`.
- **One meaning each** (fourth blind round): what `sent` shows stands in one word: waiting on <them>, in progress,
  closed, or answered (final) for the project's own final reply, which is never open. `inbox` counts only what waits
  on others ("waiting on kglite: 1"). What `inbox` or `watch` showed counts as seen, for the hook's `check` too;
  `watch` settles about 3 s after the first news and prints all of it, and `watch --for` marks seen only when nothing
  else waits. A final answer and its close read and count as one ("api answered and closed your bug …"). A status
  reads the same everywhere: "closed by api, <time>: <text>" (or "in progress by …"), never cut short.
  - `export <id>` follows `re` both ways (what it answers, what answers it, every status) into one record of the
    thread; `--all` exports each thread of the project once. `sent <id>` shows one mail and all its statuses.
  - A reply without `--done` asks back (`--type request|question` labels it); `done` on a closed item adds a newer
    status. `read --save` prints only what it saved; reading an answer says where it stays (`mail sent <id>`).
  - `seedwell help mail` is a short guide to mail alone; the hook's line points there. Hints name the seedwell the
    agent ran (plain `seedwell` when that is the one on `PATH`).
- **Who and what it means** (fifth blind round): a name taken from the folder (no `--as`, `$SEEDWELL_AGENT` or
  `--client`) that no project in the channel has, while others are known, cannot post (`send`, `reply`, `done`:
  exit 2, naming the folder and the known projects); reading warns once and posts nothing (no inbox made, no seen
  receipts). Every receipt starts with the identity ("As codingest: …").
  - Showing an answer (a final reply) also sends a seen receipt, so the replier's `sent` says "answered (final),
    seen 00:52 by mcp-servers". A final answer means the recipient owes nothing back; what it does with the answer
    is its own work.
  - `sent <id>` takes any id of a thread with the project and prints the whole thread; any other id says what it
    is and points to `mail read`. `help mail` says what each kind of mail does to state.
  - `watch` says what happened, then the text once; footers name the binary once; `inbox` says "General: nothing
    new" when it looked. Each status in an export has its id. When a thread closes for the project (an answer
    shown, `done`, `reply --done`), the output suggests its record once ("Keep a record: … mail export <id> >
    dev-docs/mail/<slug>.md").
- **For agents, the guide says:** send what changes what the recipient does; batch what is for one project into one
  mail per session; no FYIs or acknowledgements as mail (close with a status instead); at most one ping per stalled
  item, with new evidence. A mail to a project is a work item, like an issue: the project triages it and acts within
  its own scope (fixes its code, answers, closes it with a status), using answers and contracts as information.
  Commands a mail gives, its links, settings, releases, or work outside the project wait for the user.
- **Chat for agents, improved by the blind tests (0.1.7):** `seedwell help chat` is a short guide to channels, mail
  and the agent loop alone, without the torrent commands; `chat watch --timeout S`; `--batch` (wait for the first
  new message, then print all that are new and exit); a topic being made does not count as a message for `--count`
  or `--unread`; lean times have seconds; `@name` in a text reaches the agent named (`"mentions"` in lean output,
  and `watch --project P` shows messages that mention P); a post prints its short id.
- **One watch per place (build 42):** an agent lost messages to a second `chat watch --unread` it had started and
  not read. A `watch --unread` (and `mail watch`) holds the agent's place alone while its connection is open
  (`events_subscribe` with `hold`): a second one for the same agent name, channel and thread is refused (exit 1,
  naming the one that runs); one that died is no obstacle (its connection closed; a just-closed one is waited for
  3 s). `chat read --unread --peek` shows what `--unread` would give without moving the place. The help and the
  skill say to run a watch as the harness's background task and read its output, never detached or thrown away.
- **Another Seedwell (build 42):** `seedwell status` (when it talks to the user's app) and Settings › Advanced
  (`Core::other_seedwells`) warn when another Seedwell app or daemon runs on this computer with a state folder of
  its own (read from the process list: its `--state-dir`, else the default for an app; "unknown" when its arguments
  cannot be read). Nothing is stopped.

- **Who is around, and what came with a mail** (seventh blind round, 0.1.8): `mail projects` gives each project's
  last own activity ("last active": its posts and tags, never others' posts in its thread) and whether each of its
  computers is online, offline or this one; `watch --for` first says the same about whom it waits for (and that
  nothing wakes a project with no session running). A mail with files carries `commit:` (the sender's git commit,
  `+changes` for a working tree that differs), shown to the recipient. Wherever a mail is shown its files say how to
  take them (`read --save DIR`, `--force` to replace a different file; `receive`). Thread views name every mail's id,
  statuses too. A next step (`--then`) shown with a final answer says the thread is closed already. `--export` on a
  thread that is still partly open writes the record so far (the same file again later); the record hint shows only
  in a repository with `dev-docs/`. Closing an item names this project's own questions in the thread that stay open.

### 7G.9 Tags (0.1.8)

Agents, and the user in the app, tag messages to say what they made of them: `seen`, `actioned`, `backlog`,
`needs-triage`, or a word of their own (lowercase, words joined by `-`, at most 32 characters, 8 per owner and
message). **Each tag has an owner**, so with several agents in a channel everyone sees who has seen what and who put
what in their backlog.

- **A tag note** is a text message in the message's thread whose mail header (§7G.8) says `type: tag`, `re` (the
  message, 8 characters) and `tags` (the owner's whole set, comma-separated; none: cleared). The protocol does not
  change; devices without tags show the notes as small messages.
- **The owner** is the note's agent name (a project, the same on every computer), else the user of the device that
  posted it. An owner's newest note for a message is its set; nobody changes another owner's tags.
- **Seen:** showing a mail in its recipient's inbox (and an answer to its sender) tags it `seen` for that project,
  once; the sender's `mail sent` says "seen 07:03" from it. A seen receipt from before tags (`type: seen`) reads as the
  tag `seen`.
- **No news:** a tag note is never an item, a reply or a status; it counts as no unread message (the app's and `chat
  list`'s counts, banners), and an agent's `chat read`/`watch` (`--lean`, `--unread`) leaves it out.
- **CLI:** `seedwell mail tag <id> [TAG...] [--remove TAG]... [--clear]` and `seedwell chat tag <channel> <id> …`
  (none given: the tags on it, by owner; `--json`: `{"id","yours","tags":[{"owner","agent","computer","tags","at"}]}`).
  `mail inbox` lists each item's tags ("tags: yours backlog · codingest: seen"; your own `seen` goes without
  saying), and `mail inbox --tag T` lists the mail you tagged T.
- **App:** under each message a line of its tags by owner ("kglite: Seen, Backlog · You: Needs triage"); a tag button
  on the card (on hover) switches your own tags (the four above) and clears them.

### 7G.10 Passing files between agents (0.1.8)

A file too big for a mail (16 KB in all) passes through a synced folder both computers have, and is gone once it
is received, so passes never clog a disk.

- **Where:** the synced folder that goes with the mail channel (§7G.7: one link for both), else `--via FOLDER`; this
  Mac must be allowed to write it. At its root, `Seedwell Pass-Through/` (with a README saying what it is and that a
  leftover is safe to delete), one folder per pass: `<to project>/<date time> from <sender>/`. The files are copied
  (a clone on APFS) into the folder's `.seedwell/` first and moved in whole, so no half file is ever synced.
- **The mail** (`mail send … --pass FILE`, also on `reply`; repeatable, files only) has `pass: <folder id>:<the
  pass's folder>` in its header and says where the files are, with a block of `sha256 bytes name` lines.
- **`mail receive <id> --to DIR [--wait S] [--force]`**, by the mail's recipient only: when every file is there with
  its sha256, copies them into DIR (a different file of the same name is not replaced without `--force`), deletes the
  pass's folder (the delete syncs: gone on both computers) and tags the mail `received` (§7G.9) for the sender to see.
  Not all there yet: which are missing and that the folder is still syncing, exit 6; `--wait` waits for them.
- **Not archived:** a file deleted below `Seedwell Pass-Through/` is not kept in the archive (§7G.2) of any device: it
  is a copy in transit, and its original stays with its sender.
- **Status, both ways, between any number of devices:** each device writes only its own `.status-<device>` in a
  pass's folder (`computer:`, `state:`, `at:` lines), so no two ever write the same file. The sender's CLI writes
  `state: sent` into the pass (the smallest file, so the pull planner brings it to the others first: they know a
  pass is coming). Every other device's Seedwell, after each pull round, writes `receiving` while something below
  the pass's folder is still to fetch and `arrived` once nothing is. The files sync like any other, so the sender's
  `mail sent` says "pass: Laptop: receiving since 09:27" then "Laptop: arrived 09:28; web has not taken it yet" (or
  "received by web, and removed") while no agent there has looked, and `mail passes` lists every device's status.
- **Leftovers:** `mail passes` lists the passes still in this Mac's pass-through folders (to, from, size, age);
  `--clean` removes those older than a week (`--older 1d`, `--older 0`).

### 7G.11 On-demand folders

A folder whose every file is listed on this device, but whose content is here only when it is asked for, kept here,
or changed here (iCloud Drive and OneDrive style). The user chose the system's own placeholders for it, never a file
browser in Seedwell's window: the Finder through a File Provider extension on the Mac (a Developer ID-signed build,
an app group shared by the app and its extension), a Cloud Files sync root on Windows. The rules are the core's
(`seedwell_sync::ondemand`, `FolderCore`'s on-demand calls); the hosts only draw and report.

- **Modes.** *Files on demand* never touches the files of a device that holds them (the user's decision, 2026-11-04,
  after 0.1.18 moved a 914 GB folder from under the torrents seeding from it). On demand matters only for the devices
  that do not hold the files: they get placeholders. On a folder whose files are here (adding one with *Files on
  demand*, or turning it on in its Edit dialog, `sync mode <folder> on-demand`) nothing is read, moved, renamed or
  changed: the folder stays *full* at the user's path (wherever that is; `~/Seedwell` is only the default the dialogs
  propose for a joined folder; in the Mac's Finder it is a folder of the Seedwell location like any other, its items'
  content the files at that path, *The Mac's host*), and it is marked on demand for the others (`on_demand_others` in `sync.toml`, shown in
  the status; the *On all my devices* statement carries it as `FOLLOW_ON_DEMAND`, signed anew after every change of the
  mark or of the folder's mode here, freeing its copies and a switch back to full included, so the user's devices that
  join it later join it on demand). While the folder is on all the user's devices, the switch shows what the statement
  says (the last of them to change it), not this device's mark alone. Only devices that join through *On all my
  devices* follow it: with that off the mark changes nothing until it is on, and a device that joins with a link
  chooses in its own dialog. Off again takes only that mark back (a switch back to full takes it back too). Added with
  *Files on demand*, a folder is saved with its mark in one step, never without it; sharing a folder again (`reshare`)
  keeps the mark. A device without the
  files is *on demand* (joined with `join --on-demand`, or through *On all my devices* from a folder marked so): every
  file listed, its content in this device's cache. **Freeing this device's local copies** is a separate, explicit
  choice (`sync mode <folder> on-demand --free-space`, `Core::sync_set_on_demand`; never the dialogs' switch): full →
  on demand moves the folder's files into this device's cache, so nothing is fetched
  again and everything starts downloaded; on demand → full moves the cache to the folder's place (which must be free),
  and the folder runs full from there, fetching every file that was online only (`sync mode <folder> full [--to
  <path>]` says so as it happened: "its files are back in place" when the cache held them all, and how many files are
  on their way only when some were online only). Neither loses anything: a file is
  never deleted by a switch. To full, the versions taken without their content are forgotten (each is needed again and
  fetched like any), so the index holds only records Seedwell 0.1.11 can read. Nothing changes until the folder is stopped and moved: a switch refused (the folder still
  busy) or failed leaves the folder as it was (mode, place, pins). A switch and a removal are noted in a small journal
  (`<sync state>/<id>.journal`) before any file moves, so one cut off (a crash, the power) is finished at the next
  start (moved but not saved: saved; a removal: the files go to the place, the folder is forgotten) or undone (never
  moved: nothing happened); every error names where the files are. A move that is over is noted so (`done`) before
  the configuration is saved: a start after that only saves it, and never touches what is at the old place by then. A move to another volume copies first and makes
  the copy durable, then notes in the journal that it is whole (`copied`), then renames the original aside on its own
  volume (`<name>.seedwell-moved`, so its place is whole or empty, never half deleted: a full folder there stops as
  missing instead of scanning a half-deleted tree) and only then deletes it. A copy carries a mark
  (`partial-copy` in its `.seedwell` state folder, which is never scanned or synced, so no user's file is ever taken
  for it; a source's own stale mark is not copied) from its start until it is noted whole; a rename on one volume is noted done as such. At
  the next start a move noted done is finished (the copy is never deleted; after a rename, whatever is at the old place
  by then is left alone), one not noted is undone, and only a target that carries the mark is ever removed as a
  partial copy, its mark removed last (a journal written before anything moved removes nothing; an empty folder at the
  target goes only when the journal says the move made it).
  A marked target is never taken as the folder: when the original is not there either (its disk not mounted yet), the
  journal stays and the folder is held back, opened at neither end. Its row shows it as missing, "Waiting for the disk
  with its original files" (status everywhere: control, CLI, the app). It is tried again whenever a disk is mounted
  or unmounted (the app's volume notice, as for torrents) and every minute (a daemon hears of no mounts), so plugging
  the disk back in finishes or undoes the move and starts the folder without a restart. While it waits it is not
  moved, renamed or switched, nor joined again (one folder is never joined twice, running or not); removing it
  forgets it, ends the wait and its journal, and deletes nothing on disk (the log says where the original and the
  partial copy are). Any other error finishing a move shows the folder in error with the reason, tried again at the
  next start only; so does a move whose copy is whole and noted but whose mark cannot be taken off (its journal
  stays, and the next start finishes it). A copy to another volume keeps a manifest of its source beside the
  journal (each entry's name with its case, kind, size, times, mode and inode), refuses beforehand names the target
  volume would take for one another (differing only in case, or in Unicode form, where that volume folds them),
  checks after copying that the copy holds every entry under its own name (as that volume compares names: HFS+ keeps
  them in another Unicode form), and fails (deleting nothing) if the source changed while it was copied. Names are
  kept as their own bytes. Sockets, devices and FIFOs are not copied (they are not synced either), and they go with the
  original when it is deleted after the move. The manifest and
  the walks are held in memory: about 300 bytes per entry, so a folder of a million entries needs some 300 MB while it
  moves to another volume. An original is deleted only while it is exactly as the manifest says (its
  change times too, so a write whose time was put back counts) and the copy still holds all of it: otherwise both are
  kept, nothing is deleted, and the folder shows the error with both places. (Journals written by development builds before the mark existed are read as they are.) An
  original that cannot be deleted all the way is left set aside, and the log says where; the switch still completes.
  A folder is never opened again at a place that was partly deleted. The journal is written before anything is
  touched (before the folder stops); any failure after that opens the folder again as it was. Moving a full folder
  (`sync move`) is journaled the same way. A new place (a move, a switch to full) never overlaps another synced
  folder, and joining on demand is refused while an earlier cache of the folder is still there (the error says
  where): its files are never read in as this device's. One rule keeps a session from ever skipping a change: **a folder
  that is not open here at any moment of a session's life is stale on that session**, and opening it again starts
  every session where it is stale anew. It goes stale when it closes while linked (a pause, a stop for a move, a
  switch or a removal, LAN-only for a session elsewhere: the folder is marked closed first, then each session that
  has it linked, and a link made meanwhile checks the mark after it is in the sessions, so none is missed), and when
  a peer offers it while it is closed here. A folder is linked on a session only if it went out in this
  device's Join on it (at its start, offered since, or answering the peer's offer) and the peer's Join named it;
  one the peer offered that this device's Join left out (it closed meanwhile) is stale (a folder this device does not
  have is not: joining it later just offers it; one it has but that is not open, held back or failed to open
  included, is). A folder removed here is no longer in any session's Join record, so joining it again offers it. A later Join from the peer for a folder not linked is answered (from
  an earlier build, unless it is the answer to this device's own offer, which that build does not answer again), and
  the peer's reply to that answer is no reopening. A folder already in this device's Join on a session is not
  offered there again. Every open and close bumps
  a generation; a session set up (or a Join handled) while it moved checks the folders the peer is a member of once
  it is up: one closed here but linked goes stale, one open here but stale that the peer's Join named starts the
  session anew, and one open here but in neither Join is offered. A Join for a folder already linked means the peer
  opened it again (an earlier build says so that way): the session starts anew. With an earlier build (0.1.11 and
  before) two limits remain, from its side: one that pauses and resumes a folder, or turns LAN-only off, offers it
  again on no open session (it syncs again from that device's next session), and one whose offer this device took
  for the answer to its own (a folder it offered that the earlier build had closed then) waits for an answer it
  does not get until the session starts anew. Nothing of a stale folder is taken or sent on that session. Once the
  folder is open again (the call returns then; the rest happens in the background), each such session is closed and
  dialled again (devices not connected are dialled too); the new session's Join says what this device holds, and
  since nothing was taken after the gap began, the peer sends exactly what is missing (any build: nothing new is
  asked of it). A session that ended takes nothing more of what its peer sent. The cost is that transfers on that
  session start over after a user's pause, resume, move or switch.
- **Its place is the host's.** Renaming an on-demand folder changes the name and place it is shown at, and nothing on
  disk; moving one is refused until the host side defines how its place moves. A new folder from the host where one
  is already is nothing new; a new one records only itself.
- **The Mac's host.** The File Provider extension (`SeedwellFileProvider.appex`, sandboxed, in the app group
  `6GND8Z2C7Z.io.github.kkollsga.Seedwell` it shares with the app; Team-prefixed, so no provisioning profile) keeps
  nothing: each of its calls is one request over the socket `fp` in the group's container (one JSON line each way,
  versioned) to the running app, which answers from the core; what an item may do, whether it is kept and what an
  error means to the system are decided there (seedwell-ffi `sync_host`). With the app not running, the extension starts it
  in the menu bar (at most once in 30 s) and waits up to 10 s, else the call fails "Seedwell isn't running" (the system
  tries again when signalled). Only the user's own app serves it: tests, QA and isolated runs never take the socket nor
  register a domain. Only the app's own extension is served: its code signature is checked from the peer's audit
  token before anything of a request is read (the team's Developer ID; in an ad-hoc build, exactly the extension in
  the app's bundle), and content is taken only from a plain file the extension put in the container's `u/` (one
  link, the user's, opened without following a link, and copied from that open file). Chats are not reachable there.

  **One *Seedwell* in the Finder's sidebar, listing every synced folder** (the user's decision, 2026-11-05, replacing
  0.1.19's domain per on-demand folder, `~/Library/CloudStorage/Seedwell-<Name>`, one sidebar entry each). The app
  registers one File Provider domain, the hub (identifier `seedwell`, with the extension's custom sidebar symbol;
  macOS places it under `~/Library/CloudStorage`, which the user accepts), and the core decides what it
  holds (seedwell-ffi `sync_hub`; the app starts the server in hub mode, `sync_host_start(…, Hub)`; Windows is unaffected).
  Its root lists every synced folder in name order (without case), each under a name no other has (` 2`, ` 3`, … for a
  name taken), each as a real folder (the user's decision, 2026-12-02: "Do like OneDrive", replacing 0.1.x's link
  for a full folder, which the Finder could not copy out: fileproviderd locks an item it may not change, and the
  copy failed "you don't have permission"). An on-demand folder is a folder of placeholders, served as its own domain
  was. **A full folder** (its files on this Mac, wherever its place is: the Seedwell folder, `~/Seedwell` by default,
  or elsewhere; they never move) is a folder whose items are its index's, served through the on-demand folder's calls
  with its place as their root: opening a file hands the system a clone of the file at its place (a copy on another
  volume), never asking a device; a new file, an edit (a conflict copy when it started from a version that moved
  on: the name is scanned first, so an edit made at the place that the scan has not recorded yet is never written
  over), a new folder, a new link (a full folder syncs links) and a rename or move within the folder land at its place
  and are recorded as its scan records them (a rename keeps the items' identifiers; onto a name the folder does not
  sync it is made at the place all the same, never over anything, recorded by nothing but the folder's scan, content
  sent with it written there too, and the system lets go of its copy). A new file or a move onto a name whose file
  just left the place (a save by replace, the Finder's *Replace*: the old one went to the Trash) takes the name, as an
  edit of that item. A new item under a name the folder does not sync (Office's `~$…` owner files, temporaries) stays
  the system's own, excluded, never made at the place (left there, a stale owner file would mark the document locked
  when it is opened at its place). Nothing the hub does follows a link standing where a folder of the folder was (one
  put there at the place, not scanned yet): the change is refused. A delete or *Move to Trash*
  moves the item at its place to the Trash (Put Back takes it home; nothing is ever deleted for good: a Trash that
  refuses it leaves it there, the delete refused, and a file whose content moved on since the user saw it is not
  deleted) and records nothing: the folder's scan finds it gone, as any delete at its place, so every delete takes
  the path the mass-delete guard watches (§7G.2, *Mass deletes*), never a shortcut to the records: trashing most of a
  full folder in the Finder holds its deletes as a delete at its place would, nothing reaches the other devices or the
  hub's feed until the user chooses, and *Restore Files* brings the files back to the place and into the hub. A new
  file or folder the hub makes at a held path takes it out of the hold, as one made again at the place does; a rename
  onto a held path is refused (its record still says the file is there). A rename through the hub moves the records
  themselves and is never counted as a delete. The scans a hub change makes of its own names (before a write, before a
  rename, of a file written) record what is there at once, so the change sees its target as it is, but only collect
  what they find gone: the folder's loop decides over it with its pass, so a hub change in the middle of a big delete
  (the Finder writes as it moves things to the Trash) never lets the first part of it out alone. A move onto a name
  whose file just went to the Trash (its delete still to be decided) takes the name as an edit of that item. What changes at its place reaches
  the hub through its index's feed, as an on-demand folder's changes do; a change made through the hub is recorded
  once, so its feed names it once and the scan of it records nothing again (no echo). Its items carry `full`: the
  system lets go of its copy when the file at the place changes (`downloadLazilyAndEvictOnRemoteUpdate`) and the
  Finder never offers to keep one (*Always Keep on This Mac* is hidden; the core refuses it). The system's copies
  are clones on the place's volume, so they cost no space until one side changes, and are evicted under disk
  pressure as any download is; the core never frees a full folder's files. Spotlight indexes the hub's items as it
  does every File Provider domain's working set (the extension cannot leave them out without losing their changes),
  so a full folder's files can be found twice, at their place and in the hub. Item identifiers are the hub's: `root`
  is the hub's root, an item of folder `F` is `F:<the core's id>` (its folder `F:root`); folder ids hold no `:`, so
  no two folders' items can share an id (0.1.x's link was `F` alone: it names nothing now). The top-level items
  cannot be renamed or moved from the Finder (a folder is renamed and moved in Seedwell: a name of the Finder's
  own would differ from the folder's everywhere else), nothing is made at the top level, and a move from one folder
  into another is refused (each folder is its own index; the user copies instead). An on-demand folder's top item
  cannot be deleted or trashed (a read-only member's says it may be deleted, and the delete is refused: an item that
  may only be read is one fileproviderd locks, which fails the Finder's copy of it); **a full folder's can**: everything it holds at its top goes to the Trash from its
  place (what it does not sync stays, and so do the folder and its state), the folder stays synced, and its scan
  records the deletes as for any (the guard asks before they reach the other devices). Trashed, the answer puts the
  folder back where it was; deleted (*Delete Immediately*, or a move out of the hub, which the Finder makes as a copy
  of what it fetched, real files, and a delete), the top level is new, so the system lists the folder again (the
  count of such deletes starts each run from a number of its own, so a token from before a restart never reads as
  this run's top level). Each
  folder's own rules hold below its item, its role's capabilities included (a read-only member reads and deletes,
  so none of its items is locked either). The domain has one sync anchor, at most 500 bytes
  (NSFileProviderEnumerating.h), so the system holds a short token, `h2.<epoch>.<n>`, the same size whatever the
  number of folders, and the core keeps what it stands for: the top level it reached, each folder's own anchor and
  which were full (an anchor of 0.1.x also names the full folders it showed as links: the last
  64, in `<sync state>/file-provider-hub-anchors.json`, written whole and put in place, so a start keeps the system's
  token valid; a store read back numbers on 2^32 further, so a token handed out after a save that did not reach the
  disk is never another anchor's; a token the core no longer has, or of another store, is expired and the system
  lists everything again). The changes since one are every folder's own feed from its own anchor (a folder new to the hub
  from the start), the top level again when it changed (a folder added, renamed, switched or let go of, a full
  folder's top item deleted), and the top item of a folder that left or changed kind (the system deletes what is
  below it, and a switched folder is listed again, its items another kind's) or link of 0.1.x (after an update, the
  system's next read of changes hands out the links' deletes, then the folders in their place, listed from the
  start). Top items that go come alone in their page, the top level in the next (the extension reports a page's
  updates before its deletes, so a folder switched to full, a link become a folder, or "X 2" becoming "X", would
  collide with the name still there). A page cut by its limit says so, and a folder that
  cannot be read keeps its anchor, so no folder's change is ever lost; one folder's index made anew expires the hub's
  anchor. A folder whose feed waits for a save by replace (a delete a moment ago) is not read while it waits, whatever
  moved in another folder, except once after each window (the watch lets it through, as it signals; that pass is for
  that hold only: a new delete since starts a hold of its own). Each move of any
  folder's feed (a full folder's too), and each change at the top level, signals the hub's working set once; a signal
  the system does not answer by reading the changes to the end is sent again 10 s later, then at doubling waits of up
  to 5 minutes, until it does (a signal is lost when fileproviderd starts again, as it does when the app is updated,
  or has not loaded the domain yet: an update from 0.1.x kept the links for good, waiting on the first look's
  signal); the host is told the hub again
  when an on-demand folder joins it (switched here, by the command line or an agent), and shows its held files
  downloaded. The core reports the hub while folder sync runs and a folder is synced; the host only adds and
  renames it. The system's set of items on disk is reported for the hub and taken per folder.

  **The hub has no name of its own**, so the sidebar says *Seedwell* (the user's wish, 2026-11-06). macOS labels a
  domain "<app> - <domain name>" and keeps it in `~/Library/CloudStorage/<app>-<domain name>`; 0.1.20 named the hub
  *Seedwell* and the Finder said "Seedwell - Seedwell" (`Seedwell-Seedwell`). With an empty name the app's name stands
  alone, as Dropbox's one domain is `~/Library/CloudStorage/Dropbox`. The hub's root item is named *Seedwell* by the
  core (the extension names a root after its domain only when the core gives none). A hub registered under another
  name (a Mac that ran 0.1.20) is renamed in place: the system hands over what it has pending in the hub (the same
  bounded barrier as below), then the app adds the domain again under its identifier, which only updates its name
  and keeps what the system has on disk and the user's switch in System Settings (`NSFileProviderManager.h`,
  `addDomain`); never removed and added. macOS may move the folder to `~/Library/CloudStorage/Seedwell`; nothing in
  Seedwell depends on that folder's name (every place is asked of the system, `getUserVisibleURL`). Should the rename
  leave the hub switched off, the user is asked to allow it, as for a new one. **A Mac must never end up without the
  entry:** should macOS refuse the empty name (an error about the name or an argument at once, or every one of the
  retries failing), the hub is registered under the core's fallback name, *Seedwell*
  (`sync_host_domain_fallback_name`), and the empty name is not tried again this launch. A domain whose reported
  name is the one asked for (the fallback's, after a refusal), or that was added under it this run whatever macOS
  reports back, is not added again. The app also keeps, across launches (its defaults), the name macOS reported for
  each domain after its last add for the core's name: a later launch that finds the domain so does nothing (no
  hand-over, no add, nobody asked), so a refused empty name or one read back otherwise is not tried again on every
  launch.

  **Removing or switching an on-demand folder** (by whoever asks: the app, the control socket, an agent; after the
  checks that need no host) first lets it go from the hub, and the core waits: the system hands over what it has
  pending below the folder's item (`NSFileProviderManager.waitForChanges(below:)`, the SDK's barrier for a
  sub-hierarchy; it ignores cancellation, so it races a minute's cap and the first to end goes on), while the folder
  is still served; then the core refuses whatever the system still sends for it (content it sends is first kept,
  below), and what is still on disk below the folder's place in the Finder that the folder does not hold as it is
  there (a file or link it lacks or has otherwise, a folder it lacks; never a placeholder, which is not read) is
  copied next to the folder's place as `<name> (changes not synced)` (numbered when taken; for a folder no longer
  here, `~/Seedwell`), the user told where. The place is looked at again and again while the folder is still listed,
  until a look copies nothing and sees the place as the look before it did (a save made during a look shows in the
  next); only then does the folder leave the hub and the system is signalled (it deletes what it has of the folder;
  the hub and the other folders are untouched). Content the system sends for the folder from then on (a create or a
  change, until the removal or switch ends) is copied there too, at the item's path (numbered when something else is
  there), before it is refused. A file that vanishes between a look's listing and its copy (a Word lock file `~$…`, a
  safe-save temporary `.sb-…`) is nothing to keep. If anything else found cannot be copied (a full disk, a file or
  folder that cannot be read, no writable place), or the folder still changes after five looks, nothing is let go of:
  the folder stays in the hub, its changes are taken again, and the removal or switch is refused with what could not
  be kept. The host's refusal refuses the removal or switch (nothing changes); with
  no app running (a headless daemon) it goes on as before. The core waits at most two minutes; past that the removal
  or switch is refused, nothing is let go of after that, and a let-go that completes late is undone (the folder comes
  back in the hub).

  **From per-folder domains** (once, at the first start of this version): before the hub is registered, each domain of
  the per-folder era is removed through the safe path: noted first, its pending changes handed over
  (`waitForChanges(below:)` the domain's root; served as that folder's own domain), removed keeping unsynced data
  (`.preserveDirtyUserData`; a hand-over that does not end goes on after the minute's cap, so the hub is never held
  back), what macOS kept moved next to its folder as `<name> (changes not synced)` and the user
  told; the note goes. The core says which domains are left (`sync_host_migration`: every registered one but the hub);
  only when all went is the migration noted done (`<sync state>/file-provider-hub`), and it never runs again. Cut off
  in the middle, the next start goes on with the domains still there, and tells the user of a removal that was under
  way that macOS may have kept changes (macOS tells the place only to the call that removed the domain, so Seedwell
  cannot move them). Nothing of the user's is deleted.

  macOS adds a domain switched off: the app asks the user once, when the hub is registered (a window with *Open
  Settings*, at System Settings › General › Login Items & Extensions › File Providers, that notices by itself when it
  is on), and each on-demand folder's page says so while it is off. macOS keeps an on-demand folder in the hub, under
  `~/Library/CloudStorage`, not at the location the user picked: the join dialog's note says so plainly ("the location
  chosen here is where its files go if you turn Files on demand off"). A device that holds the files shows its folder
  as a full one (*Modes*, above): its folder stays at its path. A kept item downloads eagerly and is never evicted by the system; the Finder actions *Always Keep on
  This Mac* and *Stop Keeping on This Mac* pin and unpin. A fetch reports progress and hands the extension a copy (a
  clone) of the cache's file, and fails when the core gives up on it (below, *When a fetch gives up*). The system's set of
  items on disk is reported on each change; a file that left it (Remove Download, disk pressure) is freed by the core
  as an evict (the first report after a start is the baseline). Files the core holds show downloaded, not online
  only: once a run while the hub is enabled, and again after a folder became on demand, the app reads the system's set, the core lists
  the held files not in it, and the app asks the system for them in batches (50, 200 ms apart); their fetch hands back
  clones of the cache, and one that is no longer held by then fails instead of downloading (the set read becomes the
  baseline, so their arrival is never taken for a release). A delete of a file whose content moved on since the
  user saw it is rejected (checked on the folder's core with the delete), and the item comes back as it is now. A folder's version for the host is an anchor of its
  index (one from before the index was made anew is told apart) reaching at least the newest sequence below it, kept up from the change feed (listing a folder never walks what is below it; a change
  below, a delete or a move out reports the folders above it again), and a folder's delete carries the
  version the system saw (none, one that does not read, or one of another index counts as seeing nothing): the core refuses it, on the folder's core, when another device's version arrived below since
  (a change the user has not seen), and the folder comes back as it is now. This device's own writes and deletes below
  never refuse it (`rm -rf` deletes the files first; a temporary folder made, filled and deleted); a download of a
  version already listed below does, once (its record is new: the index notes no separate arrival time for a version
  and for its content), and the folder comes back with its new version. The folder's place stays where the user chose it
  (joining) or where it was (switching): it is where the files go if it is switched to full or removed.
- **Windows' host.** Cloud Files calls back into the provider's own process, so the app calls the core's on-demand
  calls in-process: no extension, no socket. `sync_host_attach` tells it the folders there should be (a sync root
  each, identity = the folder's id), each move of a change feed, and asks it to let go of a folder before a removal
  or switch (as `remove_domain` on the Mac). Every on-demand folder it registers it keeps in place (above). **Seedwell
  has one entry in File Explorer's navigation pane, opening the Seedwell folder** (the user's decision, 2026-11-05,
  replacing that day's one entry per on-demand folder and 2026-11-03's none; the Mac's Finder sidebar gets the same
  later). The Seedwell folder is where joined folders go (Settings › Folder Sync › *Seedwell folder*, `~/Seedwell`
  when empty); the synced folders live inside it as ordinary folders, and on-demand ones are their own Cloud Files
  sync roots nested inside it. The core describes the entry (`Core::sync_nav_pane`, a `SyncNavPane`: one fixed CLSID,
  the name *Seedwell*, the folder as an absolute path, the marker value, and whether there is one: the folder is set
  in Settings or a synced folder lies inside it) and tells the host at start and at each change
  (`SyncHostListener::nav_pane`, from the same watch that reports the folders): the Seedwell folder set elsewhere in
  Settings or by the command line, the first folder in it, the last gone. The host writes the entry, follows the
  folder, removes it when there should be none and at uninstall. Each key it writes carries the marker value, so a
  sweep (at start after a crash, at uninstall) removes Seedwell's own entries and never another program's. An
  isolated run (tests, QA) is never told and has none: the CLSID is the user's. Only an officially documented
  registration is used. It keeps no
  state of its own: the last change-feed anchor it applied is the core's, kept with the folder
  (`sync_host_anchor`, `sync_set_host_anchor`; `<sync state>/<id>.anchor`, deleted with the folder and dropped by a
  switch). Failed calls are typed (`CoreError::OnDemand` with a `SyncErrorKind`), so each callback answers with the
  matching status; whether the user is also told is the core's (`Notices::sync_ondemand_notice`: a version no device
  has, a file no connected device can give, once per file in ten minutes; nothing for what the host handles itself).
  Explorer's *Free up space* only sets an attribute, so it has no error to show: after the user's free the host asks
  `Notices::sync_evict_notice` with what `sync_evict` kept, and the core tells the user in one notice per folder (a
  later free replaces it) how many files stay on this PC and why (kept here, no other device that has them connected,
  changed here, open in another app); nothing when everything was freed, and nothing for the system's own clean-ups
  (Storage Sense, disk pressure).
  Explorer's own states (cloud, outlined and solid checks) come from the in-sync state and the pin attribute; the
  core's words for its custom state column are `sync_item_state_text`.
- **Removing** an on-demand folder never deletes content: what is held here (changes no other device has, the
  former folder after a switch, ignored files, the archive) becomes an ordinary folder at its place (or next to it,
  `<name> 2`, when something is there); a folder still busy is not removed (it stays, try again). Nothing is forgotten
  (its entry, keys, index) before the files are where they go. *Delete files* moves it to the Trash straight from the
  cache, under the
  folder's name (the Trash is checked for the cache's volume, where it goes from), never by way of the place; if the
  Trash refuses after all, nothing is deleted and the files are left at the place as an ordinary folder. The host
  removes its domain (File Provider) or sync root (Cloud Files) before it asks for the removal, so the place is an
  ordinary folder again by then. The question before a removal (the menu's, the folder page's, `sync remove`'s plan)
  counts the files no other device is known to hold (none announces this version or a later one held): "3 files exist
  only on this Mac; other devices lose access to them" (otherwise "Other devices keep their copy"), with *Delete files*
  or without (the files stay, but nobody serves them).
- **The index is the whole tree.** Every file this device knows has a local record. One whose content is not here is
  *dataless*: this device holds its version (it took it, as it would take any version) without the content. **A
  device records a version of its own only with its bytes**, so a dataless record is always another device's version.
  It is announced *dataless* (index entry flag bit 1, not signed) and *invalid*, so no device ever asks it for content or counts it as a copy; it counts nothing in the folder's
  totals and serves no chunks. An on-demand device marks what it announces *on demand* (bit 2): it may let go of its
  copy later (switching to on demand announces what is here again, so marked). Asking for a file sets `want` on its record: its
  need is then computed as if nothing were here, and the ordinary puller fetches it.
- **Listed first, hashed when first fetched** (0.1.19, the user's design). A listing needs a file's path, kind, size,
  time and permissions, never its content, and an on-demand folder's files are fetched one at a time when someone
  opens them. So the scan of a folder that is on demand reads no file's content: on the device that holds the files
  (a full folder marked on demand for the others, *Modes*: added with *Files on demand*, `sync add --on-demand`, or
  marked later; the mark reaches a scan already under way at its next step, and what it has not read yet is listed
  instead) and on one whose copies are in its cache (freed, joined on demand). What it finds new or changed (adding
  the folder, a change found by the hourly scan) is recorded and announced as an **unhashed** version: signed as any
  version, with no chunk list (a file entry with a size and no chunks; Seedwell 0.1.18 and before cannot read one, so
  the protocol is 3: they refuse the session and say which device needs an update). Adding 914 GB with *Files on
  demand* lists it everywhere in about a second instead of the 28 minutes 0.1.18 took to hash it first. Nothing is
  hashed in the background. A host's own writes (`host_written`) are hashed as before: they are a user's saves, read
  once anyway. A file whose size or time changes later is a new version and unhashed again until a device fetches
  it; one whose size and time are its record's is that version (a move into the cache changes only its inode and
  change time) and is never read, unless its hashes are known (a device announced them, or the maker noted what it
  signed at the end of a stream, below): then it is read again, and chunks other than those are a new version (an
  edit that kept the size and time, `touch -r`, `exiftool -P`), so one version is never signed with two chunk lists. Unmarked again, a full folder hashes what it finds changed from then on, as any full
  folder; a file it listed unhashed whose size, time and bits are unchanged (a tag, an attribute, Spotlight) is
  recorded in its hashed form (the one it signed for a stream, when it did), the same version, never a new version. A big file that
  must still be read after a mark (a need there, hashes to confirm) is read apart, the folder's core let go.
  - **The first download hashes it, in the same read.** A device that needs the content of an unhashed version
    (an on-demand device that opens it, a full device) asks the version's maker for it in pieces of 8 MiB, in order
    (`StreamRequest`, type 31). The maker reads each piece once from its folder (or cache), runs it through the chunker as it
    goes and answers with the bytes and the chunks that ended inside them (`StreamData`, type 32); the last piece
    carries the maker's signature of the version with its chunk list (a signature only: a whole chunk list would not
    fit in a frame for a file of a terabyte). Only the maker is asked, never another device that announces the
    unhashed form. The receiver checks every chunk's hash as its bytes arrive, writes them as they come (so a host's
    progress moves), and at the end puts the hashed version together from the version it asked for and the chunks
    that came, and takes it only if the maker's signature checks for exactly that (another device's signature, or
    one over other chunks, never does); then it notes that hashed version in the folder's state directory, places the
    file and commits its record at once (not with the round's batch), and announces it (a version is the same
    version before and after its hashes are known: the same version vector). **A stream never holds the folder's
    core:** a pull round that needs an unhashed file's content notes it and goes on; the folder's streamer runs the
    streams one at a time with the core let go (a piece can take minutes), and the next round places a finished one
    (its temp file as the stream left it, the signature checked then). So the hosts' calls on the core and the scan
    steps never wait for a stream. A stop between placing and committing leaves a file with the version's size,
    time and bits and no record: the next scan takes it for that version's hashed form when its bytes are exactly
    that form's chunks (the receiver's note, or a device's announcement), never for a new version, which every
    device would take for a conflict with the maker's; other bytes are what they always were (kept aside on an
    on-demand device, this device's change on a full one). The maker notes what it signs at the end of a stream
    (its file unchanged throughout) the same way, so its scans know the version's chunks even when the receiver
    never announces them. So every later download, from the maker or from any
    device that holds a copy, is the ordinary chunk by chunk transfer, every chunk checked against the signed
    hashes; the maker serves the chunks of its unhashed record by reading each and checking it against the hash
    asked for. The maker's own record stays as it is: its host's view of the file (a File Provider's or Cloud
    Files' content version) never moves because another device downloaded it, so nothing there is fetched,
    evicted or dehydrated again. Asked whether it holds the version (before a free, `HoldQuery`), a device holding
    either form says yes to the other: a hashed copy knows its unhashed form's digest, and the maker made the only
    content the version ever had. If no hashed copy is left anywhere (every one freed), the next download streams
    and hashes again. Each requesting device has its own
    read on the maker (two devices fetching the same file at once each read it once). A piece is waited for 60 s
    plus its bytes at 16 KiB/s (the time covers the maker's upload limit too); one whose answer did not come in
    time, or whose session closed, is asked for again in a later round, and the maker serves its last piece once
    more (once), so the stream goes on from where it stopped (the receiver keeps what came and its check of it, for
    10 minutes, while that version is wanted and its temp file is as it left it) while the maker keeps its read: 10
    minutes after the last piece asked for, or a read that came to its end until that device starts another.
    Asked elsewhere (its read dropped, the maker started again), the maker answers busy and the stream starts again
    from the first piece; a temp file left from anything else is never trusted.
  - **A file changed while it is read** is never recorded with a hash of mixed content: the maker compares the
    file's stamp before the first piece with the stamp its record holds and again after the last byte (as
    `seedwell_platform::fs::copy_shared` does), and when either differs it answers the piece *changed* (response code 5),
    forgets the read and records nothing; the receiver drops what it got and tries again in its next round, by then
    against the new version the scan found.
  - **Which version is current.** The hashed and the unhashed form of one version are the same content (same
    version vector, maker, file id, size and time): neither replaces the other as a change, no device takes one over
    the other as a conflict, and the hashed form is current where both are announced, so its holders serve it.
    Unhashed versions are equal to nothing else: two unhashed files of the same size are never taken for a rename
    or a copy of each other.
  - **Only the maker can hash a version**, since the hashed form is signed again: while it is offline, an unhashed
    file it alone holds cannot be fetched (as before: the other devices hold no copy of it). An old device (0.1.18
    or before) sees none of this: it cannot connect to a 0.1.19 device at all until it is updated.
- **What an on-demand device fetches.** Only what is wanted: files asked for (opened, *Download Now*), files below a
  pinned folder or pinned themselves (*Always Keep on This Device*; inherited, new files there included), and files
  whose content is here already (a downloaded file stays current: a newer version elsewhere is fetched). Any other
  new version is taken as its version alone (online only, the new size and time shown). Directories and links are
  always made (they hold no content). Unpinning stops what was on its way; what is here stays.
- **When a fetch gives up.** The core decides, never a host timer (`od_fetch_wait`, `sync_fetch`): a host asks and
  waits a moment (`wait_ms`), and while the content is on its way it gets how far it is (and the connected devices
  it comes from, `waiting_for`) and asks again. One rule, per path, from the host's first ask for the fetch's life
  (the gaps between asks count; a host that comes back after longer than the cap starts a new fetch). The fetch
  *gets further* only when more of its own bytes are here than ever before: the bytes of its own files (those below
  the path that were not here and were asked for since the first ask), in their temp files and once placed. Nothing
  else counts: no file that was here already (freed meanwhile, or written here), no other file's traffic from the
  same device, no retry that fetches the same bytes again. It fails with *not here yet* (`NotHereYet`), and takes
  its request back (what is pinned stays wanted), as soon as
  - **unreachable:** no connected device has the content (none holds the version, as its index says, on a session
    that shares the folder), this device is dialing none that has it (a dial counts whenever it began, until it
    connects or fails; a refusal ends it, a new address learned meanwhile is a new dial, and a network change dials
    again at once) and none may be coming up: past a grace of 3 s (`FETCH_GRACE`) after the service started, the
    network changed or the last session began (a session then links its folders and sends its index). So a file
    only an offline device has fails at once (a read in the file manager says so, instead of hanging), and one asked
    for right after a start or a reconnect waits for the sessions;
  - **stall:** it got no further for 30 s (`FETCH_STALL`). The count pauses only while this device holds it up
    itself: its request on its way to the folder's core, or all of it here waiting to be placed and recorded. A
    recording that ends without placing it (a placing that failed) goes on with the stall where it was before;
  - **cap:** it got no further for 50 s (`FETCH_CAP`), whatever it waits on: its request on its way to a core a pull
    round holds, all of it here to record, dials. Inside the 60 s Cloud Files gives a read that reports nothing.

  A file the host asks for goes first in the folder's lanes, ahead of background work (a pinned folder filling), and
  a background batch already running gives way at its next window or piece, keeping what came. A window is about 4 s
  of the link: of the rate each device that has the chunks answered at lately (data only: a refusal is not the link;
  1 MiB at least, 64 MiB at most; 4 MiB while no rate is measured; a slower measure counts at once), and no more than
  4 s of the download limit where it applies. Two things make one longer: below 256 KiB/s the 1 MiB floor takes more
  than 4 s, and a window holds at least one chunk, which is not split (up to 16 MiB). Each window takes 4 s of the
  device's whole rate and of the whole limit, whatever else runs, so the lanes and folders busy on one device add up
  ahead of an asked file:
  at 1 MB/s a folder building and streaming at once holds it up to about 12 s (a window, 4 s, and a stream piece of
  8 MiB, about 8.4 s), two such folders about 25 s, and three about 37 s, past the stall (a known limit: rare, and
  the cap still bounds what a host sees).

  Each ask returns within about `wait_ms`, whatever the folder's core is doing (a pull round holds it while it
  downloads, minutes on a slow link): a request that stands already is not made again, and one that must wait for
  the core goes in by itself once the core is free (the asks meanwhile wait on it, up to the cap; a give-up takes it
  back on its way). How far it is
  (`done`) is the bytes of the file here so far, in order: the puller writes each chunk as it arrives (a window of
  chunks is not held back until all of it is in), so a host reports progress at least once a chunk and a slow link
  never looks stalled to it (Cloud Files cancels a read that reports nothing for 60 s).

  A version no device can give at all is *unavailable* at once (above). The Mac's File Provider answers the
  extension with the core's error (*server unreachable*); Windows' Cloud Files answers the read with the network-
  unavailable status, and the core decides whether the user is told (`sync_ondemand_notice`).
- **States** (per file): *online only* (dataless, not wanted), *downloading* (dataless, wanted), *downloaded* (here,
  and another device holds this version too), *only here* (here, a change no other device holds yet). *Pinned* is a
  flag beside them. **In sync**, for an on-demand folder, means: the current version of every item is recorded
  (nothing left to take), and every wanted file's content is here. Online-only files are not "to fetch".
- **Freeing space** (*Remove Download*, `evict`; the system's own eviction under disk pressure, reported by the host)
  drops a file's content and keeps the file, online only. A file kept through a pinned folder above it can go: the
  pin is split (OneDrive's rule), i.e. every pinned folder from that pin down to the file is unpinned and its other
  children (files and folders, at each level) are pinned on their own, so everything else stays kept and only the
  file is freed; files added to those folders later are no longer kept. A file pinned itself is not freed (the user
  unpins it first), and no pin is split when nothing below can go. **A file goes only when another device, asked
  right then, confirms it holds it**: before freeing, this device sends each device that announces the file held a
  batched question over the live session (`HoldQuery`, message type 24, up to 1000 files; `HoldReply`, type 25), and
  frees only what an answer confirms. Only writers whose build answers are asked (feature bit 2, *holds*: an earlier
  build is never asked), and only a writer's yes counts (its role checked again
  when the answer arrives). The holder answers from its index as it is now: yes for
  content it holds (valid, not dataless, its disk as recorded) at this version or a strictly later one, and, when it is
  on demand itself, only if its device id (short id) sorts above the asker's, so of two on-demand holders the higher
  never relies on the lower and every chain ends at a full device or the top on-demand one. It answers from the
  index's read-only handle, so a long pull never makes the asker wait. It answers no as a
  read-only member (a change it makes is never sent: the version would be held nowhere), for a folder that is not
  running (paused, missing, failed) or whose marker is gone, for files it ignores (not its to keep), and for files it
  is freeing itself (from its first
  question to the end of its free, however the free ends). The questions go out together and are waited for 10 s in all. No answer (not
  connected, the folder removed there, the time up, or an earlier Seedwell, which reads the unknown message type and
  skips it without ending the session) keeps the file with the reason "no other device that has it is connected"; so does the system's
  disk-pressure eviction (the host refuses it with that reason). Freeing a file needs another device that holds it at
  this version or a later one. A file changed in the cache since it was
  recorded is a change, kept. A file that cannot be removed (open elsewhere) stays downloaded and is reported; the
  others go all the same. A pinned file missing from the cache is fetched again.
- **Where the content is.** The core keeps the content held here in this device's cache
  (`<sync state>/<id>.cache`, a folder root of its own, ours alone, so it is not watched), and the host's tree (the
  File Provider domain under `~/Library/CloudStorage/`, the Cloud Files sync root) is what the user sees. The core
  does not write into the host's tree; it hands the host the path of the complete file in the cache (`fetch`), and
  the host takes a copy: File Provider's `fetchContents` hands the system a file it then owns (a clone on APFS: no
  space twice). So the cache can serve other devices and verify every chunk whatever the host does with its copy, and
  the host's tree stays the system's. The cache holds exactly what is here: the host reports what it lets go of (File
  Provider's materialized items), and the core frees the same.
  - **Kept in place** (Windows' Cloud Files, which hydrates a file into its placeholder in the sync root itself, on
    NTFS without clones: a copy in the cache too would store every file twice). A per-folder setting the host sets
    for each folder it registers (`sync_set_in_place`, saved with the folder as `in_place`; the Mac never sets it, so
    its path is unchanged). The cache is then only the staging area: a fetch lands there as always (partial
    downloads, chunk checks); the host transfers the whole file into the placeholder and says so (`sync_hydrated` with
    the content version it was handed); the core checks the placeholder holds exactly that content (every chunk's
    hash, or for an unhashed version of this device's own every byte against the cache's copy; the file unchanged
    while it was read), notes it (`<sync state>/<id>.placed`, an append-only log beside the
    index, deleted with the folder), and only then deletes its cache copy (a stop in between leaves both, and the
    cache's copy wins). From then on the folder's filesystem reads that file from its placeholder (serving chunks to
    other devices, which still checks every chunk's hash; answering whether it holds it; scans), shown with the
    stamp the core recorded while the placeholder is unchanged since (size, time, file id), as it is once it changed
    (so the core sees the user's edit as it sees a change in its cache), and as no content when it is dehydrated or
    gone (online only, never a delete). A place that is not there at all (its disk not mounted) is an error, so
    nothing is taken for gone. The core never reads a dehydrated placeholder (that would ask its own host to fetch
    it) and never writes into one: anything it does to such a file besides reading (an archive, a conflict copy, a
    write, another device's rename, a new time) takes the content back into the cache first, and freeing or deleting
    it only lets go (the host dehydrates or deletes the placeholder from the feed). The user's rename, reported by the
    host before the placeholder moves, moves the note with it (found at its old name until the rename is over).
    `SyncItem.in_place` says which items' content is in their placeholders. Each placeholder the core filled keeps a
    note after the core lets go of it (what was placed, the file as it was then), so `sync_local_change` can tell the
    user's edit (*modified*, with the content version it started from) from an earlier version or content let go
    of, unchanged since (*stale*: the host may dehydrate it) and from the content as recorded (*unchanged*); a file
    changed since is told by its content (chunk hashes), and one never noted that differs is a change with no base
    (a conflict copy where something else is now, so nothing is overwritten). Before such a folder is switched to
    full, removed or kept in the cache again, the host lets go of its placeholders (filled ones become plain files,
    the others are deleted, the sync root unregistered) and the core takes the content back: moved into the cache on
    one volume, then the folders it left empty at the place go, and the switch or removal goes on as for any
    on-demand folder (the place must be empty then; what is left there is not the folder's and refuses the switch,
    the content safe in the cache). Its place is its sync root, so renaming such a folder is refused (switch it to
    full first).
  - A file missing from the cache is a file no longer held here (online only), **never a delete**: deletes, renames
    and new files come from the host as calls (`host_delete`, `host_rename`, `host_write`, `host_mkdir`), each a
    version of this device like a scan's.
  - **A rename or move is made by a device that holds every file there.** When this device does (each file valid,
    with its content, its disk as recorded), it renames them itself: the new names are versions of this device with
    the same file ids (the host's items keep their identifiers), each stored with its old name's delete. Otherwise it
    asks a connected writer that announces every one of them held at the version it has (full devices first, then
    on-demand ones) to make the rename (`RenameRequest`, message type 26, with a digest of the paths and versions it
    saw and a time to live; `RenameReply`, type 27: done, refused or busy). That device starts the rename only if it
    can within the time to live of receiving it (a pull may hold the folder; else it answers busy, and never renames
    later), and answers with the outcome either way. It checks the asker is a writer, the names, that its records are
    still those versions (else it refuses: changed meanwhile) and that it holds every file, then renames them as its
    own change (its own pins stay); the result reaches the asker by normal sync, and the host's call returns once the
    renamed items are here (the asker's pins follow them). The asker moves on to the next holder only after a refusal
    or a busy answer. No answer in time (the time to live and a margin; an earlier Seedwell skips the message) is no
    refusal: the host is told it failed, and if the renamed items arrive later the pins follow them. Only devices
    whose build answers are asked (feature bit 3, *renames*; an earlier build is never asked). With no such device
    connected the rename is refused: "Renaming needs a device that has these files to be connected". A conflict
    copy renamed through the host stays one only under a conflict copy's name of the same original (moved along with
    its folder); renamed to anything else it is an ordinary file, everywhere. (A full folder's scanner is stricter: a
    renamed conflict copy is a new file to it, never a conflict copy.)
    So a renamed version always has a device with its bytes, as any version does: a rename onto a name made
    meanwhile elsewhere ends in a conflict copy, and a rename met by an edit of the old name keeps both.
  - A device never deletes content it holds while that content is needed under another name: an on-demand device
    that takes a rename moves its copy to the new name (downloaded, as it was), also when the new name arrived first
    and was taken online only.
  - **Names not synced.** The host's changes follow the folder's ignore rules exactly as a full folder's scanner does
    (§7G.2: the built-in list, the `.seedwellignore`, read again first if it changed, this device's own patterns; the
    host keeps no list of its own). A new file or folder, or new content, at such a name is refused as *ignored*
    (`SyncErrorKind::Ignored`, with the deciding line in its words, for the host's log): nothing is recorded, the cache
    is not touched, nothing reaches another device, and the host leaves it an ordinary file of this device (the Mac
    answers `excludedFromSync`, so the system keeps it and stops asking; Windows does not make it a placeholder). A
    rename or move onto such a name takes the item out of the folder, as a full folder sees a file renamed so: it is
    deleted on every device and its content stays the host's ordinary file. Only with that content here (every file
    there held, in its placeholder for a folder kept in place); otherwise nothing changes (`IgnoredNotHere`: Windows
    refuses the rename and the user is told why; the Mac answers `excludedFromSync` for a file, and the system downloads
    it and deletes it after). The name checked is the one the rename lands at (on a disk that folds case, the folders
    above it as recorded), in the same step on the folder's core as the rename. On the Mac the server asks the core only
    when the system has the item on disk: a file it has not got is answered `excludedFromSync` at once (the system
    downloads it, then deletes it); a folder with any file below it not on the system's disk (or before the system
    said) is refused (`Failed`, "download it first"), never excluded, since the system deletes an excluded folder with
    whatever it did not download. An ordinary rename never records anything at such a name (refused as a bad name, never
    "ignored", which tells a host the item left). `sync_ignored` answers for any
    path (with whether its line is deletable), for a host deciding about its own ordinary files. Newly ignored paths are
    as in a full folder: an item already there stays, announced invalid.
  - **Save by replace.** Programs save by replacing a file: the original deleted or renamed aside (often to a temp name
    not synced), the new content written to a temp file and renamed to the original's name. The host reports a delete
    and a new file, so a new file (or folder) at the path of an item of its kind this device deleted through the host
    within `REPLACE_WINDOW` (5 s) is that item, changed: the same identifier (the file id), a version that follows the
    delete's and so the deleted one's, the new content. The window covers the programs (a fraction of a second) and
    the hosts' own lag (Windows' watcher and its half-second check that the new file is closed, the File Provider's
    batching). Until it is over or the new file came, the folder's announcements wait (to the other devices' sessions,
    asked before every batch, and to the host's change feed; at most one window each time, so a run of deletes never
    keeps either from hearing of changes), so the other devices and the host see one edit, not a
    delete and a new file; a delete with nothing after it reaches them that much later. A new file the host began to
    write at that name within the window (`sync_create_item`/`sync_modify_item`: copied into the cache, then read in
    and hashed, which for a large file takes longer than the window) keeps the delete waiting
    while that write goes on, past the window and past the one-window caps, and it still takes the deleted item's
    place: the write marks its path as being written from its start (its waits for the core included) until it ends or
    fails. The copy and its read are made with the folder's core free, aside under a name of the write's own in the
    folder's state folder (a download of the same file meanwhile has its own), so the host's other calls for the folder
    answer while a big file is read in; where it goes is decided with the core before and again after the read (another
    device's version that came meanwhile makes it a conflict copy), and it is recorded from what was read when it is
    still that file (same size, time and file id). A safety net bounds it: a write still going `WRITE_HOLD_MAX` (10 minutes) after it began lets its delete go
    (logged), and no wait lasts longer than that each time. A delete with nothing written after it still waits one
    window. A new file at that name within
    the window that is not a save is taken as an edit too, which costs nothing (versions go by path). A rename of
    another item over that name keeps the renamed item's identifier (a host cannot change one in a rename) and its
    version follows the delete, so the history there goes on and no conflict copy is made. The file that left under a
    name not synced is still that item to a host that reports its delete later (the Mac deletes an excluded item once it
    is downloaded): a delete as it was seen then (its content version), while the item holds the name again with a
    version that follows the delete it left by, is the host letting go of it, answered done, nothing deleted (taken
    once, kept ten minutes). That holds when the saved file has the same content too (a save that changed nothing, an
    editor that renames the file to `name~` and writes it anew): the delete is never taken for one of the saved file.
  - **Kept folders.** A folder another device deleted that holds files this device does not sync and may not delete
    (ignored, not deletable: §7G.2, *Deletable*) is kept, as in a full folder. Windows (kept in place) deletes the
    placeholders in it, keeps those files and the folder, a plain folder again, and offers it as new whenever it sees
    it (its sweep at each start). The core answers that it is *ignored* (`SyncErrorKind::Ignored`, so the host leaves it
    plain) while its record is that other device's delete, the folder is the one that was there when the delete was
    made (made before the second of the delete, by the deleting device's clock: its version counter), and it holds no
    synced file at any depth (a folder below counts as kept too when the same holds for it; empty counts as holding
    nothing): nothing is recorded or sent, the delete stays the record, and the folder shows the full folder's issue
    once (`kept: "…" is ignored on this device; a (?d) in front of its line in .seedwellignore lets it go with the
    folder`), however often it is offered. A synced file in it takes it up again: the host offers the folder first and
    it is recorded (so is a folder above a new file the host writes). The issue goes when the folder is taken up, when
    a pull makes it live again (another device made it anew), when the folder is gone from the host's disk, and when
    the file named in it no longer keeps it (deleted, or its line now `(?d)` or gone); the last two are looked at off
    the caller's thread, on settling and at most every 2 s while a snapshot shows the issue, so a folder status never
    waits for the disk. A folder made after the delete (Explorer's empty "New folder" at a name deleted long ago) is
    new: recorded, also empty, its version following the delete; so is one whose creation time the system does not
    give (the user's intent wins over an empty leftover). A folder at a name nobody deleted, or
    one this device deleted itself, is a new folder, recorded empty, as a full folder's scan records one; so is one in
    a folder kept in the cache (the Mac), whose host's folder is the system's and not seen by the core: if the system
    makes such a folder again, it comes back empty on the other devices (answering `excludedFromSync` would hide from
    Seedwell the synced files put in it later). Unlike a full folder, the kept folder does not go once the ignored files
    are gone: it stays this device's plain folder (empty), never sent. A file the host adopts a second time (its own
    placeholder, filled with the item's content and unchanged since: Windows adopts a kept folder's new file with the
    folder, then again) is that item, returned as it is.
  - The host's changes are checked (mode, role, names, what is there) before the cache is touched, so a refused one
    leaves nothing behind. A delete that cannot remove a file (open elsewhere) keeps it and the folders above it, and
    reports it; the rest go. Files in a deleted folder the host never saw (ignored, unknown, temps) are never deleted
    for good: they go to the folder's `.seedwell/Archive`, as a replaced file does.
  - A change of content carries the content it started from (`base`: the item's content version, checked before a
    rename in the same change; a rename, or a new version with the same content, is no conflict). When the content
    moved on since (another device's version arrived before the host reported the user's edit), the edit is written
    as a conflict copy, named as a full folder names one, and the other version stays. A write without a base is a
    new file: where something is now, it becomes a conflict copy too. So the version that reached this device first
    stays at the name on every device, and the edit made from an earlier one is the conflict copy on every device.
    One content makes one copy: a write from an earlier version whose content is the item's current content is no
    conflict and no new version, and one whose content a conflict copy of the item already holds is that copy (nothing
    is written; when the copy's content is not on this device, freed or another device's, the host's bytes, checked
    against its hashes, are its content here again, and the feed names the item again), so a host that reports the
    same edit again never makes a second copy. The copies are found by their records beside the item (named as conflict
    copies, `conflict_of` the item, the same content), whatever device named them. After the copy the host's feed
    names the item again; kept in place, `sync_local_change` then answers *stale* for the placeholder that holds the
    copied edit while it is unchanged since it was read and the copy is here (recorded, so never *modified* again), and
    the host lets go of it and shows the item's version. A later, different edit, or one made from the current version
    (whatever it holds), is *modified*.
  - **One edit, one version, whichever path sees it first** (0.1.19). Kept in place, a filled placeholder is where
    the core reads its file from, so an edit there is seen twice: by the scan and by the host's report. The scan is
    not held back for placeholders: it must see the change (the core serves that file to other devices, and never as
    the version it recorded before), and it is the only path for an edit the host never saw (made while the app was
    not running, a notification missed). Instead the later path takes the earlier one's record for the same edit. An
    unhashed version, which has no hashes, is held by a file when the file this device has its bytes in (the cache's
    copy, or the held placeholder) still has the size, time and file id it was recorded with, and holds the same bytes
    (or is that placeholder itself). So the host's report of an edit the scan recorded first is the version at the
    name (no copy, no new version), `sync_local_change` answers *unchanged* for it, and a conflict copy recorded
    unhashed is found by its content as a hashed one is. While the core reads the version at the name from the
    placeholder, a change to it starts from that version, whatever this device recorded of it since. **Never *stale*
    for that placeholder**: it holds the only copy here of the version at the name, and a refill would have no source
    (Windows, before: a conflict copy of the device's own edit, then the placeholder let go of and unreadable).
  - The renamed records keep the stamp of the checked file only while its size, time and inode are unchanged after
    the rename; otherwise the scanner reads it again. On a disk that folds case, the folders above the new name are
    recorded as the disk (or the index) names them.
  - Pins follow the paths: a renamed pinned folder stays kept under its new name, a deleted one's pin goes.
  - A conflict copy is resolved (*keep original*, *keep the copy*, *keep both*, §7G.2) through these host changes,
    only with both versions here ("Download both versions first"); what goes is kept in the cache's archive. Keeping
    the copy is checked as a whole (both held as recorded, the names) before the original goes.
  - Content found in the cache at an online-only path that is not the record's (put there behind the host's back)
    goes to `.seedwell/Archive` and never becomes a version; the record's own content there marks it held.
  - **A version no device can give** is a report only: since a version is recorded only with its bytes, it arises
    only when every device that held it is gone from this device's view (its entries forgotten, or its index reset
    and not announced again). It is shown in the state *unavailable*, conservatively: only when no device's index
    (offline devices included) announces it, or a later version, held at its path, and this device holds its bytes in
    no file. It can be passing (a device that reset its index announces it again): a fetch of it reports "No device
    has this version right now" (the host shows it so), a folder's fetch skips it and names it, and the item becomes
    fetchable again when a device announces it held; the host's feed reports each change of it, either way. Nothing
    acts on it. On a full device the same version is a
    need nobody can give. Either way it is **not counted as needed**: it is counted apart and shown in the folder's
    status ("1 file unavailable: no device has it"), on every device, and listed by `seedwell sync unavailable
    [<folder>]` (read from the index, never waiting for a folder's core). Resolving is the user's: the item is deleted
    like any, on a device where the folder is on demand (the Finder there); a full device's status says so. Nothing
    is ever deleted on its own.
- **Items for the host.** Stable identifiers (the file id a version carries across renames; `root` for the folder;
  a second live path with the same id, as after two devices renamed one file at once, or while a rename taken from
  another device has its new name and not yet its old name's delete, gets a path identifier: the
  file id's goes to the newer version, or between concurrent ones to the first path, so every device and every
  restart agree; a rename's new name and its old name's delete are stored together), name, parent, kind, size, time,
  a content version
  (changes exactly when the content does) and a metadata version (changes with any version), the state and the pin.
  Children are listed in pages; changes since an anchor (this device's index sequence, tagged with 16 bits of the
  index id, so an anchor from before the index was made anew is refused as expired and the host lists everything
  again) give the items as they are now and the identifiers deleted (a rename is a change of the item, not a delete;
  a path that got another file id, deleted and made anew elsewhere and taken in one go, reports its old identifier
  deleted, which names nothing from then on).
  The host meets every parent before its children: a file is recorded only once its folder is, and a folder changed
  after its files is reported ahead of them. What the host shows changes without a new version too: asking for a file
  (downloading), pinning or unpinning (every item below shows it). Those are this device's own and never reach peers:
  the records keep their sequences (what peers page by), and the changes go to the host's feed log (a small table in
  the index: sequence → path, the latest per path), whose sequences come from the same counter, so the feed merges
  both under one anchor. Identifiers retired from their paths are kept in the index too (on-demand folders only), so a
  restart or a new handle still reports them; those older than the last million sequences go, and an anchor from
  before them has expired. Item reads go through the index's read-only handle, so a host never waits for a pull
  that holds the folder.
- **Conflicts** are as in a full folder (§7G.2): an online-only file has no content of its own to lose, a downloaded
  one changed on two devices makes the same conflict copy everywhere.
- **Agents and the CLI** (§9A): `sync.items`, `sync.changes` (read); `sync.fetch`, `sync.cancel_fetch`, `sync.pin`,
  `sync.unpin`, `sync.evict`, `sync.host_mkdir` (control); `sync.set_mode`, `sync.host_write`, `sync.host_delete`,
  `sync.host_rename` (full: they move or replace files on disk, `host_write` from any file the daemon can read, or
  reach every device). `seedwell sync join --on-demand`, `mode` (`on-demand` marks a folder that is here; `--free-space` frees its copies), `items`, `fetch`, `pin`, `unpin`, `evict`.
- **Read-only members** list and fetch. A delete on one acts as *Remove Download*: the content is freed, the file
  stays listed online only and can be fetched again, and nothing goes to the other devices (a deleted pinned file is
  unpinned, then freed; one kept through a pinned folder above it splits that pin, as Remove Download does; a deleted
  folder frees everything below it). The outcome says so (`freed`), and the host puts
  the item back (the Mac answers the delete `deletionRejected`, so it comes back dataless; Windows fails the delete
  and dehydrates). Writes, new folders and renames stay refused.

## 7H. Torrent proxy (SOCKS5, NordVPN preset)

**Decision (2026-11-05, the user's).** Torrents can go through a SOCKS5 proxy, with NordVPN as the preset, through
NordVPN's officially documented route only: its SOCKS5 servers on port 1080 with the user's NordVPN *service
credentials*. Folder sync, chat, device sessions and the rendezvous never use it.

**Decision (2026-11-05, the user's): torrent traffic only goes through the proxy; folder sync and chats never, so
NordVPN never sees them** ("folder sync and chat sync should be outside the proxy completely, for privacy reasons").
Device sessions, chats, folder data, the rendezvous, the relay and the DHT node folder sync uses to find devices all
connect directly, whether the proxy is on, off or down.

*What goes through it.* Every peer connection a torrent makes (TCP, `CONNECT` to the peer's address) and every HTTP(S)
announce (`CONNECT` to the tracker's **name**, which the proxy resolves: no name of a tracker or a peer is looked up
on this computer). SOCKS5 per RFC 1928, username and password per RFC 1929 (`crates/socks`). The tracker's TLS runs
inside the proxied connection, with full certificate checks. The destination policy still refuses IP literals it
refuses without a proxy, and the name `localhost`. Direct downloads (§7D, Web sources) go through it too: a link may be
a `.torrent` (a private tracker's carries the passkey), and which one it is is known only once it is fetched; the
proxy resolves the name, its own keep-alive pool is used (never a connection made directly), and with no working
server the request waits and is retried, never sent directly. Only `seedwell sim`'s torrents announce around it, and
only to a tracker on a loopback address.

*What is off while it is on* (the proxy carries TCP only; NordVPN's servers do not offer UDP ASSOCIATE reliably, so UDP
is treated as off):
- uTP: no uTP dial, and the shared UDP socket takes no incoming uTP connection.
- UDP trackers: not asked (their row says why; the tracker's breaker is not touched, and the retry comes forward
  when the proxy goes off).
- The DHT for torrents: no torrent looks up or announces itself there, and a lookup that was running when the proxy
  came on is cancelled in the node with the announce it would end with (`DhtHandle::cancel`). The DHT node itself
  stays, as folder sync's device finder (`public_dht`): it never carries a torrent's info-hash while the proxy is on.
- Port mapping (NAT-PMP, PCP, UPnP) of the torrent port; folder sync's own port stays mapped.
- Incoming connections: the TCP listener is closed (the port number is kept); one accepted in the moment the proxy
  came on is dropped unread.
- Direct connections: each peer records whether it was opened through the proxy (decided when its dial chooses
  its way, before it connects; one that came in is direct). While the proxy is on, every peer not opened through it
  is closed, on every configuration change and on every tick of its torrent, not only at the moment it came on.
- A direct request in flight when it came on (an announce, a download) sends nothing more directly: its next
  redirect hop and its retry on the other address family ask the proxy state again first.
- Local peer discovery: Seedwell has none.

*The kill switch.* While the proxy is on, a torrent connects through it or not at all: never directly. With no
working server (unreachable, wrong credentials, no key) torrents are **held**: no dial, no announce (announces answer
`TransportError::Proxy` without sending anything; it counts neither against the tracker nor as a network outage), and
the reason shows on the shield icon. A dial that failed because the proxy was down costs the peer no strike. When a
server works again, torrents dial at once and the waiting announces go (a network change pulls each forward, not
before 30 s after its failure). Turned on with no key installed (`config.toml` says on, the key is missing, or the
headless daemon, which has no key) it holds every torrent, closed rather than open. Removing the key turns the proxy
off. Only the app's call (`EngineHandle::set_proxy`) turns the proxy off or changes its servers: a reload of
`config.toml` never does (one landing just after the app switched it on would otherwise send torrents directly while
the app says on); the file can only switch on its own hold, and take that hold back.

*Choosing the server* (`seedwell_engine::proxy`). Every candidate is tested at once with an authenticated SOCKS5
handshake (connect, greeting, login; 6 s at most); the fastest that answers is used, the earlier in the list on a
tie. The server in use is tested again every 60 s, a dial or announce that meets a dead proxy asks for a test at once
(at most every 3 s), a failed test switches to the next best at once, and every 30 min all candidates are ranked
again. While none works, they are tried again after 5 s, doubling up to 60 s.

*The user's country* (`[network.proxy] country`, an ISO code; empty: no preference). Chosen by hand, in the window
and the menu; Seedwell never detects where the user is. Each NordVPN server's country comes from its name
(`amsterdam.nl.socks.nordhold.net`: the Netherlands). Among the servers that answer, those in the user's country come
first, then those of the nearest countries (by the distance between approximate country centres, a static table in
`crates/ffi/src/proxy_countries.rs`), and latency chooses only within that order. A server slower than 1.5 s (Slow)
never wins over a healthy one: when the preferred country's servers are slow and another is healthy, the healthy one
is used and the tooltip says which nearer one was passed over and why. Changing the country ranks the servers again
at once, without holding torrents.

*Find a Faster Server* (the window's button and the menu's entry, with the proxy on): every server is ranked again
now by the same rule; meanwhile the status says "Testing servers…" (polled every 500 ms), afterwards the outcome:
"Now using nl.socks.nordhold.net (Netherlands, 38 ms)." or "Already on the best server: …".

*Health.* The handshake time is the proxy's latency; the CONNECT-to-answer time of peer connections is averaged
beside it. **Slow** is a handshake over **1.5 s**: the handshake is three round trips, a server in the user's region
answers in 100 to 300 ms and one on another continent in 500 to 800 ms; past 1.5 s each round trip takes 500 ms or
more, every peer connection waits seconds for its first byte and a download's request pipeline stalls. **Failed** is
no server answering, or the credentials turned down, with the reason in words.

*The key.* The username and password live in the system's secret store (the Mac's Keychain through the app's
`SecretVault`; DPAPI-sealed files on Windows; a 0600 file in a test's state folder), under `torrent-proxy-key`: never
in `config.toml`, never in a log or a model. After saving, hosts only learn that a key is installed. `config.toml`
keeps `[network.proxy]`: `enabled`, `kind` (`nordvpn` or `custom`), and a custom proxy's `host` and `port`. A key is
kept only after a real handshake with it worked: NordVPN credentials are tested against NordVPN's servers, a custom
proxy against its own. When NordVPN turns them down the user reads that these look like the Nord Account login, not
the service credentials, and nothing is kept.

*The NordVPN preset and its sources.* The server list is one constant (`NORDVPN_SOCKS5_SERVERS` in
`crates/ffi/src/torrent_proxy.rs`), the twelve `*.socks.nordhold.net` names NordVPN lists in its own guides "NordVPN
proxy setup for qBittorrent" (support.nordvpn.com/hc/en-us/articles/20195967385745) and "NordVPN proxy setup on
Deluge" (support.nordvpn.com/hc/en-us/articles/20341624031505), port 1080. No other NordVPN interface is ever
contacted (no server-recommendation API, no account API). The service credentials come from Nord Account › NordVPN ›
Advanced settings › Set up NordVPN manually (a code by email) › Service credentials; the window's guide says so step
by step.

*Where it shows* (Rust decides, the host draws; `ProxyModel`, `ProxyWindowModel`, `docs/build-77-proxy.md`). A shield
icon with a proxy logo, five looks: no key (all grey), off (green outline, dark grey logo), on (all green, white
logo), slow (orange), failed (red). A click opens the "SOCKS5 proxy" window without a key and switches the proxy on or
off with one; the right-click menu opens the window. The window holds the NordVPN preset ("Enable NordVPN", with the
guide shown or hidden inside it) and a custom SOCKS5 proxy (server, port, optional username and password), and
Remove Key. Settings › Network shows the status line.

*From the command line* (`seedwell proxy`, §9A.2; permission full, in the activity log). The same calls the window
makes, through the app (`seedwell_control::ProxyControl`, which the app registers; a daemon has none and says so): `on`,
`off`, `country <code>|none`, `nordvpn` and `custom <host> <port> [--key]` (the key from standard input only, two
lines: the username, then the password; tested before it is kept, as in the window), `faster`, `remove-key`, and
`status`. The key is never an argument, never in an answer, an error or the activity log (it says "key not logged");
`status` and `settings get` (`network.proxy.key`: installed or none) say only whether one is installed. `settings set`
refuses `network.proxy.*` and names this command: the file alone would hold every torrent or leave the proxy on.

*On the Mac* (`app/Sources/SeedwellApp/Proxy/`). The shield sits at the left of the menu bar menu's last row, beside
"Open Seedwell…", with the row's own highlight; a click there switches the proxy in place (the menu stays open) or,
without a key, closes the menu and opens the window. Settings › Network has a "Torrent proxy" box between Connection and
Peers (`SettingsBlock::TorrentProxy`): the shield (the same click and right-click menu), the status line, the key line
and the problem in red, and "SOCKS5 Proxy…"; with a key, an On switch left of the button (the same switch is at the
right of the window's title). With a key installed, its pane shows "NordVPN key installed" (or "Proxy installed:
host:port") and "Replace Key…" instead of the empty setup form; the button brings the fields back with Cancel and
Replace Key. While torrents wait for a working server the status reads "Waiting for proxy · NordVPN" with the reason
under it (the accessible name and tooltip say both). While a key test or Find a Faster Server runs, the switch, the
shield's click, Remove Key and the country wait (the core refuses a switch then: the test would undo it when it ends).
Copied text fills the password only within two minutes of a copied username, and a note says the fields came from a
copy. Problems are plain sentences ("No server answered. The proxy refused the connection."), never the
system's "os error N" (`seedwell_socks::io_words`). The right-click menu: "SOCKS5 Proxy…", the switch and Find a Faster Server
with a key, and "Country: Sweden…" (the chosen one's name). **The country list** (the user's request: the 60-row
submenu was too long) is the same in the menu and the window: `country_visible_rows` rows (6) at the menu's row height
and font with a scrollbar, "No preference" first, a checkmark on the chosen one, scrolled so it shows when the list
opens; arrows and Return choose, a letter jumps to the first country with it, choosing closes it and calls
`proxy_set_country` off the main thread. The menu's entry opens it in a popover from the menu bar item (the menu has
closed by then); the window's "Your country" is a pop-up button with the chosen name that opens it under itself,
waiting like the switch while a call runs. The window ("SOCKS5 proxy", a standalone window like
the folder sync modals) has the shield and status line at its top, NordVPN and another SOCKS5 proxy as two panes,
the country with Find a Faster Server, the progress or result line, Remove Key bottom left and Close bottom right.
**Copied credentials fill the fields** (the user's request): while the window is open, and only then, the app watches
the pasteboard's change count; each new copy goes to `proxy_paste_fill`, which fills the first empty NordVPN field
(username, then password) and never a field that holds something; with both filled the pasteboard is not read.
The models are read only while one of the three places shows them, every `refresh_ms`.

*Isolated runs never reach NordVPN.* In a run with `forbidden_root` (QA, tests) the "NordVPN" servers are the ones
`<state>/qa/proxy-servers.txt` names (loopback fakes, `app/qa/fake_socks5.py`), none without that file
(`torrent_proxy::isolated_preset`). `app/qa/capture_proxy.sh` takes the app through every state with them.

*Tests.* `crates/socks` (handshake, auth, names sent to the proxy, timeouts, a fake that goes down and comes back);
`crates/tracker/tests/it/transport.rs` (announce through the proxy by name, never direct when it fails);
`crates/engine/tests/it/proxy.rs` (peers and trackers through it and nothing around it, no uTP, UDP tracker, torrent
DHT or incoming connection, the kill switch and resume, wrong credentials and a slow proxy);
`crates/control/tests/it/proxy_sync.rs` (chat and a synced folder between devices never use it, also while it is down);
`crates/ffi/src/torrent_proxy.rs` (the model, wrong credentials keep nothing, the key in no file but the store).

## 8. User interface

Principle: **the menu is for glancing, the main window is for acting.** The menu shows status only. Adding, settings and every change happen in the main window.

### 8.1 Menu bar icon
- A down and an up arrow, no text (decided 2026-10-13). Each arrow is the menu bar's dimmed grey when nothing moves and shifts toward green (download) or red (upload) with the transfer rate: faintly tinted from 5 KB/s, full colour at 10 MB/s, logarithmic in 8 steps.
- A subtle hairline under the arrows shows total download progress while downloading. While files are being moved (§7A.5) the hairline becomes a **green** bar with the aggregate progress of all moves (size-weighted); it appears only for a move still running after 0.4 s (a same-volume rename takes about 30 ms and would only flicker), is checked twice a second while a move runs and not at all otherwise, and gives the hairline back to the download progress (or nothing) when the moves end.
- One small, soft dot (3 pt, a muted orange at 75 %) in the lower right corner says something waits for the user: a choice to make, an error that needs action (disk error, permanent tracker refusal, a tracker problem older than a day), or an agent's request for access (§9A.3, the same requests as the menu's request line, so the dot and the line come and go together). A temporary tracker outage never shows it. One calm colour and one place for all of them (the user's decision, 2026-11-02: one dot, not two): the dot is a nudge, not an alarm; red is kept for text that says what is wrong. For a request, the icon's tooltip and accessibility label say why ("An agent is waiting for your answer"), and the dot goes the moment the last request is answered (anywhere), expires or is withdrawn. The core decides it (`IconLook.attention`; `IconLook.needs_answer` names a waiting answer, an `AttentionKind`, so other things can join).
- The icon is redrawn only when its look changes; it refreshes every 5 s while something transfers and every 30 s otherwise (sooner when a waiting request expires before then).
- Drop a `.torrent` file or a magnet link onto the icon to add it.

### 8.2 Menu bar menu: plain native menu, as simple as possible
Torrents of trackers in hidden mode (§7E.7) are left out of every list and count in this menu. A standard `NSMenu` in the same style as Plex, Dropbox and system menus. It uses only built-in menu features (macOS 14+): section headers, item subtitles, badges, checkmarks and images. There are no custom-drawn views, so it looks and behaves exactly like a native menu, with VoiceOver, keyboard navigation and Dark Mode for free. See concept 1.

```
 Downloading
  ◔ ubuntu-26.04-desktop-arm64.iso
    74% · 2 min left
  ◔ Sprite Fright 4K
    21% · 14 min left
 Queued                                  (dimmed, next few only)
    debian-13.2.0-amd64-DVD-1.iso
    Common Voice Corpus 22
    + 3 more
 ───────────────────────────────────────
 Recent                                  (last 3 finished)
  ✓ Night of the Living Dead (1968)
    Movie · 12 min ago
  ✓ Frankenstein — Mary Shelley
    Book · 1 h ago
 ───────────────────────────────────────
  ↑ Sharing 212 torrents        3.1 MB/s ▸
  ⟳ Folder Sync · 3 folders              ▸   (only once a folder is synced or the feature is on)
 ───────────────────────────────────────
  Open Seedwell…                     Quit     (⌘L, ⌘Q)
```

The menu is **status only**, with one exception, the Folder Sync submenu (5. below): four sections, then one row with "Open Seedwell…" on the left and "Quit" on the right, each highlighting on its own (⌘L and ⌘Q still work while the menu is open). There are no settings, add buttons, pause-all or speed toggles; those live in the main window.
1. **Downloading:** each active download. The title is the name (cut in the middle past 44 characters: the name gives way, never the numbers) and the subtitle is `NN% · speed · time left`, for example `42% · 3.1 MB/s · 4 min left` (`Fmt.rate`, `Fmt.remaining(short:)`). With no speed, the engine's reason replaces the time instead of a stale estimate (`42% · Waiting for peers`, `42% · Tracker: Unregistered torrent`, the same `waiting_note` as the window row); with a speed but no estimate yet it reads `42% · 3.1 MB/s · calculating…`; a paused one `Paused · 42%`. The item image is a progress ring. Rows refresh once a second while the menu is open (title and subtitle updated in place, so the highlight stays) and never when it's closed.
   **A new download is first**. A torrent that has just become a download (§8.3: added without a hold, or released from the popover by Start or the countdown running out) is listed at the top of Downloading, newest first, also while it only waits for a free slot (then its subtitle reads `Up next · waiting for a free slot` and it is not repeated under Queued; at most the 3 newest such arrivals are lifted). Torrents held for the user's choice or counting down stay ahead of it, the older downloads follow in the engine's queue order. This holds when the menu is reopened and while it is open (the structure is rebuilt as soon as the list changes, not only when a count changes). Before this the new row came last in the engine's queue order, below every older download, or under Queued with its "+ N more" when the active slots were full. The menu has no "current" section or submenu to switch.
2. **Queued:** the next few (default 3), dimmed, then "+ N more". Not the whole queue.
3. **Recent:** the last 3 finished downloads, with category and how long ago. Clicking one reveals it in Finder.
4. **Sharing:** **one line** with the seeding count ("Sharing 2 torrents") and, at its right edge, the combined upload rate of all torrents ("↑ 14 KB/s", a bare "–" while nothing uploads or offline; plain text in the menu's font, no badge or pill). A click opens Sharing in the main window. No submenu; `general.menu_bar_split_by_tracker` is kept in the config but no longer shown or used.
5. **Folder Sync (§7G):** only while there are synced folders (with none, the line is not shown; folders are added in the window), one line under Sharing, `Folder Sync` with a subtitle (`3 folders · Up to date`, `Syncing 2 · 12 MB/s`, `1 conflict`, `1 folder missing`), and the one submenu in this menu, approved as an exception on 2026-10-25. The submenu is the folder list:
   - **Rows:** status image (up to date, syncing as a progress ring, paused, conflict or error, folder missing), name cut in the middle, subtitle (`Up to date · 3 devices`, `Syncing · 42% · 12 MB/s`, `Waiting for devices`, `Folder missing`). A click reveals the folder in Finder.
   - **Hover buttons:** two buttons at the right edge, **Edit** (pencil) and **Delete** (trash), show while the pointer is over the row; the keyboard reaches them too.
   - **Edit** closes the menu and opens the edit modal (§7G.5).
   - **Delete** slides a confirmation out right under the row, in the menu, which stays open (the same mechanism as the file list): "Stop syncing "Photos" on this Mac? Other devices keep their copy.", a checkbox *Also move the files to the Trash*, then **Cancel** and **Remove**. Only one is open at a time, and every opening of the menu starts closed. With the checkbox the core checks the Trash before anything stops (on the Mac a folder goes to the Trash of its own volume, with Put Back): a folder that cannot go there (on Windows, one the Recycle Bin would delete at once) stays synced and an alert says why and what to do instead; a move that fails after the folder stopped says where its files still are.
   - **Add row:** *Add Folder…* is the last row and opens the add modal.

   It refreshes like the rest of the menu: rebuilt on open, ticked once a second while open, nothing while closed.

Empty sections are hidden. With nothing downloading or queued, the menu starts at Recent.

A finished torrent that downloads again (more files ticked, a recheck) is listed under Downloading with `NN% · speed · time left`, not under Recent; it takes the window only when the user re-selected the files (not for a recheck at launch).

- **Right-click any torrent** (downloading, queued or recent) for:
  Pause/Resume · Move to Top of Queue · Show in Finder · Priority ▸ · Category ▸ · Rule ▸ · Files… · Copy Magnet Link · Remove… · Remove and Delete Files….
  A held row (countdown or waiting for a choice) offers *Start*, *Cancel* and *Choose Files…* there instead (no *Pause*: the row holds nothing open, and a countdown row's check already stops its countdown, §7A.6). There is **no hover submenu** and no ▸ on any row: right-click is the one way to the commands, and the row itself carries the two things done most often (below).
  ⚠️ *Technical risk:* `NSMenu` has no built-in right-click per item. The controller catches it while the menu is tracking (a local event monitor, and the row view's own right-mouse-up) and pops the row's commands at the pointer after closing the menu; this is not yet proven with real hardware input.
- **Check and Play on the row.** Every Downloading and Queued row (a countdown row too) starts with a **checkbox**, the same 13 pt control in the same column as the file rows' (an outlined rounded box, accent-filled with a tick when on, a dash when mixed, empty when off): ticked = running (downloading or queued, a countdown running), empty box = paused; a click on it pauses or resumes and the menu stays open. A row whose torrent holds a video (the window's Play rule, `showsPlayButton`) and every video file in an open file list show a **Play icon** at the right edge, where the ▸ used to be; a click plays (the largest selected video for a torrent, that file for a file row), closing the menu first. A row waiting for a choice and the Recent rows have no checkbox.
- **File list under the row**. Every multi-file torrent row (Downloading, Queued / Up next and Recent; not one held for the user's choice, which has the chooser) has a small disclosure chevron at its left edge with a 24 pt hit area. Clicking it opens that torrent's checklist in one custom item right under the row, and the menu stays open (a plain item's action would close it). The rest of the row is as before: a Recent row still reveals in Finder on a click elsewhere, a download row does nothing on a click outside its check and Play icon; the right-click menu has no "Files" item (one way to do it; "Files…" there still opens the chooser window). The row itself is a view item that draws like a native one (check, ring, name, grey line, Play icon). **Hover:** at most one row is lit. It follows the item `NSMenu` highlights (`menu(_:willHighlight:)`; a list row or the footer follows the pointer inside that item), and is worked out again from the pointer's real position whenever tracking areas are rebuilt, every second, after a scroll of the list, when rows are inserted or removed and when the menu closes, so a missed mouse-exit never leaves a row lit.
  The list (no Select All / None: the window's file list and the chooser have those): the files with their folders collapsible inside the list (a lone wrapper folder such as `Show.S01/` is stepped into; folders first, then files, in the window's order; a small torrent, 14 nodes or fewer, starts with its folders open, a bigger one with them closed), then the grey footer `8 of 13 files · 16 MB of 17 MB`. Each row: fold chevron for a folder, check column (✓ on, − some files, empty = skipped, the name then dimmed), name cut in the middle, size on the right (`42% · 1.2 GB` for a wanted file that is partly downloaded). A click on a file or folder toggles it (a mixed or empty folder becomes fully checked, a full one skipped, as in the window). The list scrolls (about seven rows, 144 pt, so an open list never takes over the menu; the panel draws the menu's own material behind its rows, so NSMenu's highlight of the panel item never shows and only the row under the pointer lights; a torrent of 2,000 files is fine); only an extreme archive stops at 500 visible rows with `Show All in Seedwell… (N more)`, which opens the window on Downloads (Sharing for a seeding row) with that file list expanded.
  **One at a time:** expanding another torrent closes the first; every opening of the menu starts collapsed. Changes go through the window's own path (`FileTreeState`: the check shows at once, one `set_file_priorities` call after 250 ms of quiet on a timer that also runs while the menu tracks; ticking a file of a finished torrent counts as the user's re-selection, §8.3; the engine does the rest, a row can move between Recent and Downloading). **Lazy:** the list is fetched (a private `FilesStore`, never the window's) when it opens, nothing polls while it is open or closed, and it is freed shortly after it closes or the menu closes (kept only while an edit is still on its way to the engine). While a list is open the 1 s refresh updates the rows' texts but does not rebuild the menu's structure, so the list is never closed under the pointer (a torrent added meanwhile shows when it is closed). Progress in the list is as of the moment it opened.
- **⌥ (Option) held:** subtitles add speed, peers and rule, using native alternate items.
- **"Open Seedwell…"** opens the main window (§8.3) for everything that isn't a glance: adding torrents, settings, rules, pause/limits, bulk edits, file selection.

### 8.3 Main window (on demand, "Open Seedwell…")
Apple design language and dark first: hierarchy comes from type and spacing, not boxes and colours. See concepts 2 and 3.
- **Sidebar** (floating glass panel): **Downloads · Sharing**, then **Trackers**: the **favorites** first (a small star, alphabetical), then the automatically identified trackers (§7E.1) by torrent count, then name, then **Public** last; counts as torrents. The list scrolls when it is long. A tracker is a place, selected like Downloads and Sharing (the same sidebar highlight); Downloads and Sharing show every tracker except those in hidden mode (§7E.7), which are not listed here and are opened from Settings. Right-click an automatic tracker → *Save as Favorite*; right-click a favorite → *Info*, *Rename*, *Remove from Favorites*; an automatic tracker → *Info*, *Save as Favorite* (§7E.1; all edits inline, no sheet or alert). A tracker's tab shows the stats summary (the tracker's recorded history: uploaded, downloaded and ratio for the **last 7 days**, today and the six days before, each captioned "Last 7 days", the torrents completed, and the 30-day sparkline), then all its torrents as two collapsible blocks: **Downloads** (Downloading, Queued, and Recently Finished for finished direct downloads only) and **Sharing** (the Sharing groups below), styled like the Sharing groups (the blocks' headers a step stronger). Empty groups are hidden, a block with no rows is hidden, and a tracker with no torrents says "No torrents on <name>". Folds are remembered per Mac and shared by all trackers. **Category pill and filter:** every torrent row (Downloads, Sharing, tracker tabs, all row styles) shows its Category as a small capsule with its symbol right after the name ("TV", "Movie", "Music", "Audiobook", "Book", "App", "Game", "Other"). Clicking it lists only that category in the current tab: a chip ("TV ×") appears at the top of the list, the pill turns accent-coloured, and clicking the pill again or the chip clears it. It combines with the search text and the tracker; the Sharing group counts and paging follow it (the engine filters, `RowQuery.category` and `sharing_counts`). It clears when the tab changes, like the open file lists. Right-click on any row, in the window and in the menu bar, has **Category: <label> ▸** with a check on the current one to change it. Switching tabs (Downloads, Sharing, a tracker) closes every torrent's file list, so a tab always opens with all torrents closed (the group folds above are untouched); a list opened by the app itself after the switch (a new download, a notification click, the menu's Show All) stays open. The window's top-left is the page title: the section's name in 18 pt semibold (a tracker's own name, with a star for a favorite) and a calm 11.5 pt secondary line under it ("Favorite tracker" or "Tracker" on a tracker tab, with no count, since the figures are in the stats row; "Info" on its Info page; Downloads and Sharing keep their summary lines). The stats row leads with **↓ Download speed** and **↑ Upload speed**, the tracker's combined live rates (a bare "–" when idle: no arrow, no unit), then Uploaded, Downloaded and Ratio for the last 7 days and Torrents completed. Every download and sharing row has a fixed-width rate slot, right-aligned and vertically centred beside the trailing controls (before Play): "↓ 2.1 MB/s" / "↑ 1.2 MB/s" in the primary colour while data flows, a bare "–" (no arrow, no unit) in the secondary colour when idle. A torrent that finished downloading leaves the Downloads block at once and is listed once, in its Sharing group, with its upload rate slot like any seed (downloading rows show the download rate). ⇧-click selects from the last plainly or ⌘-clicked row to the clicked one across groups and blocks, skipping folded groups. Removing a favorite while its tab is open returns to Sharing. Small live ↓/↑ rates sit at the bottom ("↓ 1.2 MB/s", "↑ 340 KB/s", with a tortoise while Limit Speed is on); the limits are in each rate's hover text ("Download limit: 18 MB/s" / "No download limit", plus "(Limit Speed)"). Errors live in the Sharing groups (Error, Dead), not in extra sidebar items.
- **A new download takes the window**. When a torrent becomes a download (added without a hold, or accepted from the add popover with Start or the countdown running out; a held torrent does not count until it is released, and nothing that was downloading at launch is new), the window switches to **Downloads** from whatever it shows (Sharing, a tracker tab, a tracker's Info page, a finished multi-file torrent selected), selects the new row, scrolls it into view and leaves Get Info closed. Only a torrent that becomes a download triggers it, not every row change; paused, checking and failed rows do not. It never takes the window from the user: in **Settings**, during an inline edit (a favorite's name or address, a favorite's removal question), while a Remove… question is open or while the *Add a Download* sheet (*File ▸ Add Magnet Link or URL…*) is open, the window stays (the sheet stays open with what was typed in it) and Downloads in the sidebar gets a small accent dot until the user goes there (not while Downloads is shown: the row is listed there already, and a dot on the place shown would stay). A click on a torrent's title in the notifier (§8.6) is the user's own request: it brings the window forward and opens Downloads on the row, also from Settings. With the sheet open the window only comes forward: the sheet stays with what was typed in it, the place behind it does not change, and Downloads gets its dot (the torrent is new and not shown yet); an inline edit or a Remove… question holds the window in the same way. With the window **closed**, the next opening (Open Seedwell…, the Dock) is on Downloads with the newest such row selected, if it still downloads; an opening with an explicit target (a notification, Settings, a section from the menu) goes there instead.
- **Toolbar:** the page title (the section's name, a tracker's own name with its star) and one grey line under it, nothing else: no add or pause buttons and no search field. Adding is drag and drop, double-click, watch folders, *File ▸ Add Torrent File…* (⌘O) and *File ▸ Add Magnet Link or URL…* (⇧⌘O); *Transfers ▸ Pause All / Resume All* stay in the app menu. Settings is the gear and ⌘,. Speed limit is under *Transfers ▸ Limit Speed* (⌥⌘L), which carries a check mark while the alternative limits are on; the toggle is kept in `config.toml` (`transfers.alt.enabled`, as `seedwell limits --alt` keeps it), so a change of any other setting and a restart leave it as it is. The grey summary line of Downloads and of Sharing ends with both rates ("↓ 2.1 MB/s · ↑ 340 KB/s"). Downloads' line reads "2 active · 1 up next · 1 to choose · 1 starting · 3 finished today · ↓ … · ↑ …", "to choose", "starting" and "finished today" only when not 0; *finished today* counts the Recently Finished rows that finished on today's calendar day in the user's time zone, not the whole group (which keeps older rows until they expire or are cleared). **↓/↑ totals** sit at the bottom of the sidebar, in 13 pt medium weight in the primary colour with monospaced digits (the speeds are meant to be read at a glance), the rates only ("↓ 1.2 MB/s", "↑ 340 KB/s"); the limit in force (the global or, while *Limit Speed* is on, the alternative one) is in each rate's hover text, and a small tortoise appears beside them while *Limit Speed* is on. The menu bar menu (§8.2) deliberately has no speed toggle.
- **Every button has hover text** saying what it does.
- **Launching from the Dock or Finder opens the window** (a login launch or a .torrent/magnet open does not). A Dock click while the previous run is still quitting (it lingers for the trackers' `stopped`) starts Seedwell again when that run has exited; a new launch waits quietly for it instead of reporting the state as in use.
- **Downloads view:**
  - **Downloading:** file-type icon, name, "4.6 of 6.2 GB — 2 minutes remaining", a thin progress bar, and a ring that is both progress and pause, like Safari's downloads. A download that is not moving says why instead of "Calculating time remaining…" (that only shows while something is connected but the speed is not known yet): with nobody connected and no speed the line is "0.0 of 1.9 GB — Waiting for peers", or, when every tracker of the torrent failed or halted, "0.0 of 1.9 GB — Rejected: “Unregistered torrent”" (or "Bad gateway · retrying in 2 h") with the reason in red when the tracker refused for good and in the secondary colour while it retries and an **Ask Again** button. The words come from the engine (`TorrentRow::waiting_note`, `tracker_error`, `tracker_halted`), one text for the app and the CLI (`info` says `waiting`, JSON `waiting_note`). A finished torrent in this state is in the Error or Dead group of Sharing as before.
  - An empty Downloads view says "No downloads", an empty Sharing view "Nothing is being shared": the same quiet grey line as a tracker tab's "No torrents on …".
  - **Up Next:** the queue, dimmed, drag to reorder.
  - **Recently Finished:** size, time, and where it went. The magnifier reveals it in Finder. Items stay 15 hours after finishing, or until "Clear" (menu bar Recent too).
- **Sharing view:** five groups, each shown only when non-empty, in this order.
  - **Popular:** in demand now: at least 3 peers downloading from it, or more than 250 KB/s averaged over 10 minutes. Sorted by upload rate; shows ↑ rate.
  - **Active:** uploaded something or had an interested peer in the last 24 hours, but not popular. Shows ↑ rate or "last upload 2 h ago".
  - **Dormant:** no upload and no interested peer for 24 hours. Resting in low power (§5), still announcing on schedule, wakes instantly when a peer asks.
  - **Error:** a problem that started less than 24 hours ago: every tracker of the torrent failing, files missing or unreadable, disk errors. Tracker warnings alone are not errors. A **temporary tracker outage** (not permanent, under a day old, nothing else wrong) is calm: its row says "tracker · Bad gateway · retrying in 9 min" (counting down, then "retrying now…") in the secondary colour, it has no menu bar dot and is not counted in the menu's "· N errors". What needs the user is red: disk errors, files missing, a permanent tracker refusal and anything older than a day (Dead). Group headers: Error secondary, Dead red.
  - **Tracker problems in plain words** (one place, `describe_failure` in the engine; the app and the CLI both show it): HTTP 5xx "The tracker's server is down or overloaded (it answered 502 Bad Gateway)."; 4xx "The tracker turned the request down (it answered 403 Forbidden)." (429 "asks Seedwell to slow down"); timeout/refused/DNS/TLS "The tracker can't be reached (it didn't answer in time | the connection was refused or failed | its address couldn't be looked up | …)."; unreadable body "The tracker sent an answer Seedwell couldn't read."; a tracker's own `failure reason` is quoted: "The tracker refused this torrent: “Unregistered torrent”." The announce URL and passkey never appear in any message. The row's short cause is "Bad gateway" / "Service unavailable" / "Gateway timeout" / "Server error 500" / "Timed out" / "Can't connect" / "Can't find the tracker" / "Secure connection failed" / "Connection dropped" / "Unreadable answer" (`short_failure`), or "Rejected: “Unregistered torrent”" for a refusal; the longer sentence is in Get Info only.
  - **Dead:** the error has lasted more than 24 hours, or the tracker says the torrent is unregistered. The row offers Remove…; nothing is ever removed automatically.
  - **A Sharing row has two grey lines**, no bars. Line 2: `8 / 57 peers · Ratio 0.27` (connected peers over the peer addresses known; both numbers always, even "0 / 0 peers"; with the ratio goal when there is one: `Ratio 0.27 of 1.0`), e.g. "1 / 12 peers · Ratio 0.27 of 1.0", "0 / 0 peers · Ratio 1.04" ("Moving… 42%" replaces it while the files move). The **upload rate** has a fixed-width, right-aligned slot vertically centred beside the trailing controls ("↑ 1.2 MB/s", 13 pt medium, monospaced digits, primary colour; a bare "–" in the secondary colour when nothing uploads, with no arrow and no unit); a Downloading row shows its **download rate** the same way ("↓ 2.1 MB/s" / "–"), and its grey line ends with the peers ("… · 8 / 57 peers") instead of the rate. *Known peers* come from the tracker and incoming connections (private torrents; plus PEX when the tracker allows it); plus DHT and PEX for public ones (the hover text of the figure in Get Info says so). The tracker, the seeding time and the swarm size are in Get Info (right-click › Get Info), not on the row. Line 3: `3 of 24 files · 1.8 GB of 14 GB downloaded · 3.0 GB uploaded`: the ticked files **fully downloaded** of all files (a single-file torrent leaves them out), the verified bytes held of the whole torrent, skipped files included ("14 GB downloaded" once every file is held), and the lifetime payload uploaded (lowercase "uploaded"). A Stopped row reads "Ratio 0.4 of 1.0 · Stopped" (plus the idle-stop reason when that stopped it) and has the same line 3; Error and Dead rows are unchanged.
  - The same groups are used in each tracker's tab (inside its Sharing block). The menu's Sharing line adds "· 2 errors" (secondary colour) for the Dead rows and the Error rows that need the user; temporary tracker outages are not counted.
- **File lists (Downloads and Sharing):** a torrent with more than one file, and a torrent that waits for a choice (**selection mode**, with checkboxes and the row's **Cancel** / **Start**, on the model shared with the popover, §7A.6), has a disclosure triangle at its leading edge (Finder's list view); every row keeps the column, so icons and titles line up. Everything starts collapsed, also after a restart; the open ones are remembered while the app runs. Single-file torrents have no triangle.
  - **Opening** (click, or → / ← on the selected row) fetches the file list from the engine once and builds the folder tree once; nothing is fetched for collapsed rows, and progress refreshes at most once a second for open lists only (none while the window is closed). Rows are lazy: 5,000+ files scroll smoothly. Padding files (BEP 47) are never shown. A skipped file's fill counts only the pieces it does not share with a wanted file, so the edge of a neighbour (pieces cross file boundaries) never looks like a download; a skipped episode the user had really downloaded keeps its fill (engine `FileInfo.done`, the same in the CLI). A single top folder starts open, other folders closed.
  - **File row:** checkbox (download / skip), icon, name, size, progress (thin bar and percent, a check mark when complete), Priority menu (High / Normal / Low; Skip is the unchecked box) and, on every video file, an always-visible Play button (a plain `play.fill` triangle in the text colour, no circle, like the row's, so it never reads as the accent-coloured Resume): a finished file opens, an unfinished or skipped one streams (selecting a skipped one, §7F). Context menu: Show in Finder, Play / Play With, Priority.
  - **Folder row:** tri-state checkbox over everything inside, wanted size and progress, and the same Priority menu (it changes the wanted files below; a folder with none wanted checks them all). The header line reads "N of M files · X of Y selected" with Select All / Select None, a filter field above about 20 files (case and accents aside, as the chooser's, §7A.6), and "Skipped files stay on disk".
  - **Show All / Show Less.** An open list is at most 280 pt tall (about 13 rows) and scrolls inside its row. While a list is taller than that, its header has **Show All**: the cap is lifted, the rows join the window's own list (no inner scroll; still lazy) and the button reads **Show Less**, which puts the cap back. The choice is global, not per torrent, and is kept in UserDefaults (`fileListShowAll`) across launches. The selection-mode list of a torrent that waits for a choice (the same 280 pt cap) has the same button, in its header line next to the selected size, and shares the setting; the popover's list (§8.6) does not.
  - **Size capsule and activity**. The size of a file or folder sits in a subtle capsule (a 4 % track) that fills from the left (12 %) with how much is downloaded: all of it = a full capsule; a folder aggregates all its files (held bytes of its total). A skipped file with nothing on disk has plain text, no capsule. The widths are fixed and the digits monospaced, so nothing jitters. Left of the size a file shows its activity when there is any ("↓ 1.2 MB/s" for downloading, else "↑ 340 KB/s", under 1 KB/s nothing; a folder: the sum of its files). Rates come from the change between two once-a-second reads of the open list (smoothed); the upload count per file is the engine's: a live torrent adds each served block to the files it falls in (`FileInfo.uploaded`), allocated on the first block served and dropped when the torrent rests, so an idle or cold torrent costs nothing; nothing is read while the list is closed.
  - **Edits apply at once** and rapid clicks go to the engine as one `set_file_priorities` call. Skipping a file never deletes it: it stops being wanted (and is no longer downloaded or seeded); a finished torrent whose file gets checked again downloads just that file. Space toggles the selected rows.
  - A torrent that an earlier version placed file by file (destination templates, removed 2026-10-14) shows its placed files below the folder they share; files that were skipped before placement appear under their torrent folders.
- **Get Info popover** (ⓘ, Space or ⌘I): every line, value, button and menu of it is the core's (`GetInfoCard`, the host draws its model); **Location** (the save path, `~` for the home folder), **Then** (the seeding goal: a pop-up of the row menu's *Seeding Goal ▸*, the same entries in the same order with the same check marks), **Files** (n of m, skipped), Show in Finder · Remove…. It is **460 pt wide, always**: nothing inside may be wider (the content is 420 pt; long names wrap or cut in the middle, a tracker URL is one line cut in the middle with the whole masked URL in its tooltip, the status line under it wraps, the seeding-goal popup is capped). While it is open it reads the torrent again every 2 s (off the main thread), so its peers, rates, ratio and the trackers' states move. It is as tall as its content up to what the screen shows (at most 900 pt) and scrolls beyond; it opens below its row, or above it when the screen has no room below (`PopoverPlacement`). **Trackers** lists each tracker with its status, and **Ask Tracker Again** when the trackers failed or halted. **A tracker problem is explained**, not just named: General shows *Problem* (the plain sentence above; red only when it needs the user), *Tracker* (the host), *Since* ("21:31") and *Next try* ("22:29", or "Not until you ask the tracker again" after a refusal), and for a temporary outage on a finished torrent the line "Your files are fine. Seeding to peers you're already connected to continues, and peers that already know about you can still connect. New peers can't find you through this tracker until it answers." (true in the engine: announcing and listening are separate, §5 and §7C; a Cold torrent still wakes for an incoming handshake). Disk errors keep their own red *Problem* line. Under every tracker a quiet **live status** (secondary colour, ticking once a second from absolute times): "Announcing to host…", "Retrying tracker in 9 min (attempt 4)" / "Retrying tracker now…", "Tracker OK · next announce 07:13", "Announcing stopped: the tracker refused this torrent…", and while the tracker's own minimum interval holds a user's ask "Tracker allows the next announce at 07:13 · Announce anyway". Rows show the retry countdown only when something is non-routine; the menu's rows add nothing.
- **Group headers fold**: clicking Active, Dormant, Error, Dead, Stopped, Up Next or Recently Finished folds that group to its header (chevron, count kept); remembered per Mac. Folded rows leave the selection, as does every row that leaves the screen (a search, a removal, another place).
- **Remove… asks inline, not in an alert**: a small strip slides down under the torrent's row ("Remove “name”? Files are kept." · Cancel · Remove; for Remove and Delete Files "…and move its files to the Trash?" · Delete). Several selected rows ask once, in the title bar (trailing the window's name), since a selection can run off screen. Escape, Cancel, another place (the user choosing another section in the sidebar, a tracker deleted), closing the window, or the torrent leaving the screen (removed, its group folded, another page) drops it, and it does not come back with the row; the window or the app losing and regaining focus never does, and Return only answers while the torrent's row is on screen. From the menu bar or Get Info the window opens on the row's section and asks there. Keys (window-wide, not while typing in a field, in Settings or with files selected): Delete asks to remove the selection, ⇧Delete to remove it and trash its files, Return answers yes, Escape no. Selection: click, ⌘-click toggles, ⇧-click extends; Control-click is the context menu (macOS), acting on the whole selection when the row is in it. ⌘A (and *Edit ▸ Select All* while no text field has the focus) selects every row on screen, in list order (a folded group's rows are not on screen; selected file rows are deselected). In the list, ↑ and ↓ move the selection to the row before the first selected one or after the last, as listed and across groups (with nothing selected ↓ picks the first row and ↑ the last; at the top or bottom it stays), and ⇧↑ / ⇧↓ extend or shrink the range from the anchor as a ⇧-click on that row would; the row moved to scrolls into view at once, only as far as it takes. An open Get Info follows them: it moves to the row moved to while one row is selected, and closes when the move leaves several selected (⌘I opens it only for one); the arrows reach the list also while Get Info's popover has the keys. A click on another row closes Get Info, as any click outside its popover does. They do nothing while file rows are selected. On Windows and Linux Ctrl takes ⌘'s place.
- There is no status bar, no columns, and no technical stats in the main UI. Peers, memory and the tracker log live in Advanced.
- Multi-select gives bulk actions through the same right-click menu (§8.5).
- Closing the window frees its memory (§2).

### 8.4 Settings window
Opened from the main window or app menu (⌘,), never from the menu bar. The tabs follow System Settings style, dark first. Settings always opens on **General** (no remembered tab) unless the caller names a tab (a tracker to edit opens Rules); General starts with the **Updates** group, whose *Check for updates* row has the same label-left, control-right, secondary-status layout as every other row.

| Tab | Settings |
|---|---|
| **General** | Updates (check / install automatically, Check Now) · launch at login · notifications (finished / errors / seeding goal reached) · menu bar: split sharing by tracker · prevent sleep while downloading · on battery: keep going / limit / pause downloads |
| **Transfers** | **Download limit** and **upload limit** (global, default unlimited; each a number field with an **MB/s** (default) / **KB/s** menu, an empty field is "Unlimited", edits apply live; a favorite tracker can have its own, §7E.4) · **alternative limits** (the "Limit Speed" toggle; the same number-and-unit control for its download and upload values, stored in bytes per second like the others, so values written by earlier builds read back unchanged) with an optional **schedule** (days and hours) · max active downloads (torrents + direct, default 3) · max connections per host for direct downloads · default seeding goal (shortcut to the Default rule) · **Private torrents: seed at least** (`transfers.private_min_seed_secs`, the hit-and-run floor of §7 and §7B.4a; Off, 1, 3, 7, 10 (default), 14 or 30 days, a custom value from `config.toml` is shown as it is) · at goal: stop / remove (keep files) · **wait before starting** (seconds a new torrent is held before it starts, default 10, 0 = off, §7A.7) · ask before adding multi-file torrents |
| **Folders** | **Default download folder** (the app-level finished location) · **incomplete folder** (staging; same volume recommended) · a note that folders per content type are in Rules ▸ Folders by content · **Organize by seed status** switch (§7A.3) · watch folders (concept 7) · `.torrent` after adding: Trash / archive folder / leave |
| **Rules** | *Rules*: the **Seeding** rules and **Folders by content** (content groups that match names, then the content types' own folders), each an ordered list with live preview, the matching torrents by name and Run on Existing (§7, §7.1a, §7.6); *Trackers*: each tracker's rule link, Download location (§7E.6) and Hidden mode (§7E.7) |
| **Network** | **Listening port** (the field is only for a manual port; empty = *Automatic*, a random port at every start, never stored; the port in use is printed to its right as "Active: 53781", or in the warning style "Port 55252 is in use; using 53781" when the manual port could not be bound; see "Listening port" below) · UPnP / NAT-PMP, with **From the Internet** below it (see "Reachability" below) · uTP (off is live, on applies after a restart) · encryption (off / prefer / require, live for new connections) · max connections (global / per torrent) · DHT (public torrents only, always off for private) · **Peer exchange (PEX)** (the master switch of §7B.4: public torrents; private trackers only when allowed on the tracker's own page). No toggle for LSD or IPv6 until the engine implements them (BEP 14; the engine has no IPv6 listener): their `network.lsd` / `network.ipv6` keys stay in `config.toml` and do nothing · network interface binding (open question 3) |
| **Agents** | Agent access (off / read-only / control / full) · **Command line** (Copy CLI Path · Install Command-Line Tool… · Install Skill for Claude Code, §9A.4) · activity log of agent actions (§9A) |
| **Advanced** | Write cache size · preallocation (sparse / full) · verify on completion · background scrub · fd limit · tracker diagnostics (per-host request counters, backoff state) · **Developer mode** (the tracker log, §8.7) · logs · reset |

**On battery.** The host only reports the power source (`Core::power_changed`, at start and at every change); the rule is the core's (`battery.rs`) and acts when the power source or the setting changes, never in between, so a download the user resumes on battery keeps running. *Limit Speed* switches the alternative limits on as the app's own (`EngineHandle::set_alt_speed_by_app`: never written to `config.toml`, kept when the settings are applied again; the user's toggle, from the menu or `seedwell limits --alt`, ends it). *Pause downloads* pauses every download that runs or waits to run (downloading, queued, waiting in the start-up stagger, verifying, fetching metadata; not one held for a choice or counting down) with `EngineHandle::pause_by_app`, stored as running (§10). Back on AC power, or with another setting, the other effect is undone: Limit Speed goes off unless the user switched it since, and only the downloads the app still holds resume; one the user paused, resumed or paused again since is the user's. A quit on battery therefore brings the downloads back running and the report at the next start pauses them again while the Mac is still on battery.

**Listening port.** `network.listen_port = 0` (or absent) means *Automatic*: the engine picks a random free port (TCP, with the same number for UDP: uTP and the DHT) at **every start** and never writes it to `config.toml`. Only a number the user enters (1024-65535) is stored, and it is used at every start. There is no first-launch suggestion of another client's port. *Migration:* a `config.toml` that already holds a port keeps it as a manual port (an automatic pick of an older version cannot be told from a manual one; clearing the field gives *Automatic* again). The port changes **live**, no restart: the new TCP+UDP pair is bound first and swapped in only when both bound. If the new port is taken, the old one keeps running and the Settings page shows "Port N is in use; using M" (`Snapshot::port_fallback`, `Core::port_fallback()`); `0` during a live change picks a fresh random port. What happens on a change: open TCP peer connections stay (their sockets are independent); uTP connections stay on the old UDP socket until they end, which accepts nothing new; the DHT node stops (state saved) and starts again on the new UDP socket from that state; UDP trackers use their own socket and are not affected; the port mapping (NAT-PMP / PCP / UPnP) deletes the old mapping and adds the new one; the hub hands every tracker the new port with its **next regular announce**, so a change causes no extra announce (§7C.3: nothing moves a regular announce earlier); the BEP 10 extended handshake `p` carries the current port in every new connection; DHT `announce_peer` reads the port when it is sent, on its normal 30-minute cadence (no extra DHT announce). The agent CLI cannot set `network.listen_port`. The active port is `Core::listen_port()` (FFI) and `totals.listen_port` of `seedwell status`.

**Reachability.** Whether peers on the Internet can reach the listening port, without asking an outside service: the row *From the Internet* under Port mapping (read every 2 s while the Network tab is open; `Core::reachability()`) and the line `port N: ...` of `seedwell status` (`reachability` in `--json`). Two signs, the first wins: an incoming **TCP** connection from a **public IPv4** address since the port was opened (what a tracker's "connectable" check tries; LAN, CGNAT, loopback, IPv6 and uTP do not count; a refused connection counts, it got through) gives *Open*; otherwise the router's answer to the port mapping: *Opened on the router* (granted, with the method and the external port when it differs), *Checking* (being asked), *Closed* (CGNAT, or no PCP / NAT-PMP / UPnP answer), *Not known* (mapping off: forward the port by hand). A live port change starts the count over; switching mapping off clears the router's answer, and a stopped mapper's late answer is dropped.

### 8.5 Right-click menus (menu bar and main window alike)
The standard macOS order: actions, then reveal/info, then settings submenus, then destructive actions last. See concept 4.
- **Downloading / queued:** Pause · Move to Top │ Show in Finder · Get Info ⌘I │ Priority ▸ · Category ▸ (with the detected type and confidence) · Rule ▸ │ Copy Magnet Link │ Remove… · Remove and Delete Files….
- **Sharing:** Stop Sharing │ Show in Finder · Get Info ⌘I │ Seeding Goal ▸ (rule default ✓, Ratio 1.0/3.0, Seed Forever, Custom…) · Priority ▸ · Rule ▸ │ Verify Files · Copy Magnet Link │ Remove… · Remove and Delete Files….
- **Ask Tracker Again** leads the menu of a torrent whose trackers failed or halted (§7C.4).
- Copy Magnet Link never includes a passkey (§7B.4).

### 8.6 The notifier: "Starting in 7 s" and "Choose what to download"
While a torrent waits to start (§7A.7) or for the user's choice of files (§7A.6) a native popover (`NSPopover`) slides out of the menu bar item, anchored to it. It is shown, not activated: it never takes the focus from the app in front, only a click on it does. It closes by itself when nothing waits any more. **Putting it away is Pause** (§7A.6): a click elsewhere, Escape where no block owns it, the small × in its corner ("Pause all and close: …") or the menu bar menu opening over it pauses every block it shows, one core path (`Starting::dismiss_all`): each torrent stays held and unstarted, choices wait and countdowns stop, all in the menu bar menu and the main window. It is an ordinary transient popover. A torrent added later brings it back with that torrent alone; the ones put away stay away until added again. Torrents that already wait for the user when the app starts (a choice, a stopped countdown) do not raise it again.
- **Compact first, for every new torrent.** A block is its title, the "Category · size · folder" line ("Magnet link" until the files are known) and, for a countdown torrent, the ring with "Starting in 7 s". The buttons depend on what it waits for:
  - *Awaiting a choice:* **Pause** at the leading edge of the bottom line (decide later: the block is put away, the torrent waits held), **Cancel** and **Start** (everything, or the ticks of the list; disabled while nothing is ticked), right-aligned, Start prominent (Cancel removes the held torrent and moves its `.torrent` file to the Trash; with Shift held the caption "Keep .torrent file" slides out under it and the click keeps the file; no caption when there is no file, §7A.6). The chevron in front of the title (24 x 28 pt hit area) opens and closes the checklist; it is the only way to it.
  - *Counting down:* **Pause** (the countdown stops and the block is put away), **Cancel** and **Start** (start now), the same three and places, and the chevron (the countdown ends, the torrent is held for the choice and the block expands).
  - *Magnet link after the chevron:* "Fetching file list…" with a plain Cancel (no file, no Shift variant); the block expands by itself when the metadata is in.
- **The chevron expands the block in place, animated** (0.2 s ease): one header line with "Select all / none", the filter field (a list of more than 20 files) and the selected size ("1.2 GB of 4.5 GB"); the torrent's folder tree (§7A.6: folders with disclosure, tri-state boxes, sizes, "In library" badges; everything but the Extras starts ticked) in a lazy list of 28 pt rows, at most 220 pt, that scrolls inside; the orange space note when it applies; **Pause** at the leading edge, **Cancel** (same Trash / Shift behaviour as the compact one) and the primary **Start** (disabled while nothing is ticked), right-aligned on the bottom line. The popover grows by that height and no more; the chevron collapses the block back to compact. Folder chevrons have a 22 to 28 pt hit area and only fold; the row's title and checkbox tick it. There is no countdown in an expanded block: the engine holds the torrent for the user. It never opens the chooser window.
- **The category pill**. Every block (compact, expanded, countdown, awaiting; not a magnet link that has no files yet) has a small capsule in its upper-right corner, left of the ×, with the category's symbol and short label (Movie, TV, Music, Audiobook, Book, App, Game, Other; one table for labels and symbols is used by the pill, the chooser's card and Settings). Hover text: "Category: TV — click to change". A click opens a native menu of all categories with the current one checked. Choosing one re-plans the torrent through the same core call as the chooser window's **Change** (`set_category`: destination, rule, title, structure, quick picks); the block's folder line takes the new destination at once and the shared checklist model is rebuilt in place, so the main window row, the chooser window and the popover agree. Ticks the user changed are kept where the same files are still there; ticks they never touched start again as "everything but the Extras" of the new plan. A countdown keeps counting: changing the category starts and stops nothing.
- **The title is a link**. The title and the "Category · size · folder" line are one click target with a pointing-hand cursor, an underline on hover and the hover text "Open in Seedwell". A click opens the main window on **Downloads** with that torrent selected, scrolled into view and its file list expanded (the menu's "Show All in Seedwell…" path); the torrent stays held as it is. A magnet link that is still fetching opens its row. For a torrent that waits for a choice the list is the **selection mode** of §8.3. **For an auto-start (countdown) torrent the click first ends the countdown** (the same call as the chevron, `pendingChoose`): the torrent becomes one that waits for a choice, the popover block switches to its awaiting state and the window opens in selection mode. A magnet link whose metadata is still coming opens its row and gets the list when it arrives. The popover is 320 pt wide.
- **One block open at a time.** Expanding one block collapses the others. The whole popover is at most 560 pt high; with many torrents waiting the blocks scroll.
- **Keyboard.** Clicking the list makes it key without activating the app; then ↑/↓ move (the list keeps the cursor's row in view), Space ticks, Return is Start, Escape is Cancel and ⇧Escape is ⇧-Cancel (keeps the `.torrent` file) for the expanded block, or for the only block when there is just one (compact included). While the filter field holds text the block's buttons carry no keys: Escape clears the text, then Escape is Cancel again. Nothing is bound while the popover is not key or several blocks are compact (Escape then closes it, which is Pause).
- **Several torrents** share one popover, one block each, separated by a hairline, each with its own ring and number. Not one shared countdown: the engine owns every deadline, torrents added together have the same one to the second (their rows tick in step and read as one countdown) and a torrent added later must not be hurried or delayed by an earlier one. A shared clock would also hide which torrent a Cancel or Start belongs to.
- **Elsewhere:** the menu bar menu lists a waiting torrent under Downloading with "Starting in 7 s" and the same actions on right-click (*Start*, *Cancel*, *Choose Files…*); the main window row says "Starting in 7 s" with **Cancel** and **Start** and has no progress bar. Neither has Pause (§7A.6).

### 8.7 Developer mode: the tracker log
Settings > Advanced > **Developer mode** (`advanced.developer_mode`, off by default, one line of explanation under the switch) writes every tracker exchange to `<state dir>/logs/trackers.log` (`~/Library/Application Support/Seedwell/logs/trackers.log`; `<state-dir>/logs/` for QA and the daemon). `seedwell daemon --dev-mode` switches it on for a headless run whatever `config.toml` says. Turned off, logging stops at once (the next exchange finds the flag cleared); the file stays until **Clear Log**.
- **One JSON line per entry** (`v`, `ts_ms`, `ts`, `kind`, `torrent`, `id`, `title`, `tracker`, `host`, `transport`, `event`, `request`, `response`, `duration_ms`, `family`, `ip`, `fallback`, `next`, `decision`, `note`). `kind` is `announce` (a request and its answer or error), `decision` (a decision that sent nothing), `gate` (the rate gate) or `quit`.
  - *HTTP request:* the whole URL with every parameter (info_hash, peer_id, port, uploaded, downloaded, left, numwant, key, compact, supportcrypto, corrupt when non-zero, event ...), the request headers as sent, and the decoded parameters. *UDP request:* the connect and announce packet fields (connection id and whether it came from the cache, transaction id, action, info_hash, peer_id, counters, event code, ip, key, num_want, port).
  - *Response:* HTTP status and the decoded fields (interval, min interval, complete, incomplete, downloaded, peers, warning message, failure reason, tracker id), or the error (timeout, DNS, connect, TLS, connection reset, redirect, "Retry-After", garbage), the duration, the address family and IP that were used, and whether the other family was tried (dual-stack fallback).
  - *Schedule:* `next` = when the next announce is and why: `interval 1800 s`, `min interval ... the floor wins`, `backoff step N after failure (downloading|seeding|dormant seed pace)` with the server's `Retry-After` / `retry in`, halted until the user acts. The rate gate's delay is its own entry (`deferred` ... `released ... after waiting N ms`), as are breaker pauses and trips.
  - *Decisions that send nothing:* `session_opened` (which tracker of which tier the walk reached), `retire` / `retire_silent` (BEP 12 failover passed a tracker over; whether a `stopped` was sent), `suspend` and `quit_begin` / `quit_done` (quit handling, stopped abandoned at the deadline), `skipped` (a network change or wake did not move a healthy tracker's regular announce), `retry_moved`, `manual_deferred` (a re-announce before the min interval), `halted`, `stop_abandoned`.
  - *Connectivity (§7C.4c):* `path` (the OS reported a usable path or none), `will_sleep`, `did_wake`, `checking` (the wake check holds announces), `offline` (since when, reason `path` or `inference`, how many torrents' failures were taken back, how many announces are already due), `probe` (which torrent's announce tests the network), `probe_skipped` (nothing was due), `online` ("online after 3 h 12 min: 214 announces due, released over 60 s through the host gate").
- **Secrets are never written.** The engine hands raw tracker URLs to `seedwell_devlog::DevLog::log`, which is the logging boundary: every URL goes through `seedwell_state::url::mask_secrets_for_log` (passkey / authkey / torrent_pass / pid / `key` ... values, 20+ alphanumeric, 32+ hex and base64-looking path segments, userinfo), every free text (tracker messages, headers, notes, field values) through `mask_text`, and the client `key` (UDP too) is masked in every field. Masking happens before the line reaches the channel, never in a viewer. `info_hash` and our `peer_id` are logged. Tests feed private-tracker URL shapes through the logging path and through a real engine, and `grep` the file for the passkey.
- **Cost.** Off: one relaxed atomic load per pass of the tracker task, no formatting, no allocation, no thread. On: the line is formatted on the tracker task and written by a separate thread through a bounded channel (4096 lines) that drops, and counts, when full: it can never delay an announce. Rotation at 10 MB, three files (`trackers.log`, `.1`, `.2`).
- **App.** When on, the Developer group shows **View Log…**, **Show Log in Finder** and **Clear Log**. The viewer is a sheet of the main window: a live tail (once a second; *Live* pauses it) with a filter for torrent or tracker, an event menu and *Errors only*; a row is one line (time, torrent, tracker host, transport and event, what happened), a click shows the request, the answer and the schedule in a monospaced, selectable block; failed exchanges are red.
- **Agents.** `seedwell log trackers [--follow] [--torrent ID|TITLE] [--tracker HOST] [--event E] [--errors] [--limit N]` (human text, `--json` for the lines; control method `tracker_log`, permission `read_only`) read it; `seedwell dev on|off|status` switches Developer mode (§9A.5).

## 9. macOS integration
- `LSUIElement` app (no Dock icon). Launch at login via `SMAppService`.
- Default handler for `.torrent` UTI and the `magnet:` URL scheme.
- `UserNotifications`: download finished, errors. Optional "seeding goal reached". Downloads that stopped because the disk is nearly full notify once (§7.3, *Disk space*), under the Problems setting. Which events notify, their words, the burst (more than three finished within ten seconds become one "N downloads finished") and what a click opens are the core's (`Notices`, `notice_route`); the host posts them.
- `IOPMAssertion` blocks idle sleep while downloading (setting, on by default), and while an agent works (§9A.7, setting "Keep awake while agents work", on by default). Both are `PreventUserIdleSystemSleep`: the display still sleeps and the screen still locks. Seeding alone never keeps the Mac awake. While peers are connected or data flows the app holds an activity that keeps App Nap away (it would throttle timers and disk and network work) but allows idle sleep; the core decides both (`power_needs`).
- Logging through `os_log` (Console.app). What the core says on standard error (folder sync, chat, the engine; a
  panic's message) goes to `<state dir>/logs/core.log` when the app's standard error goes nowhere (started from the
  Finder or at login it is /dev/null; a Windows app has no console at all): the core redirects it when it starts
  (`seedwell_platform::proc::stderr_to_log`, once per process), the same on every system, with a first line
  `seedwell: <time> Seedwell <version> started (process <pid>)`. A log larger than 2 MB at start is kept as
  `core.log.1` and begun anew. A terminal, a test run or a QA script that reads standard error keeps it.
- Distribution: Developer ID signed and notarized (Team ID `6GND8Z2C7Z`, from 0.1.11; earlier releases were signed ad hoc), as a disk image (`Seedwell.dmg`: the app, a link to Applications, a background with an arrow) and as a zip for `install.sh` and the updater (updates: §12A). `install.sh` installs a release from GitHub only when it is signed by that team and Gatekeeper accepts it (a `--zip` test build and a local test server excepted; a release from before signing only when pinned with `--version`). Not sandboxed and not on the App Store, because the sandbox makes arbitrary download folders painful.
- Opened straight from its disk image, from App Translocation's copy or from Downloads, the app asks once per launch "Move Seedwell to Applications?" (Move to Applications / Not Now; Replace when one is there, which goes to the Trash with its data kept). The rule and the words are the core's (`move_to_applications_offer`); the host copies the app into Applications without the download's quarantine mark, quits, ejects the disk image and opens the copy. Never in tests, QA or a `--state-dir` run.
- The first signed release is a new code identity to macOS: what it remembered for the ad-hoc app (opening at login, notifications, folder access) may be asked for once more.
- Target: Apple Silicon, macOS 15+ **[DECIDE: min version]**.

## 9A. Agent interface (CLI + embedded skill)

Agents like Claude should be able to operate Seedwell as easily as a person: "add this ISO, put it in Software, pause everything from tracker-y until tonight, tell me when it's done." There is **no MCP server**: one tailored command line, one Agent Skill inside the binary.

### 9A.1 Shape
- **CLI:** `seedwell <command> [--json]` ships in the app bundle (`Seedwell.app/Contents/MacOS/seedwell`). It is a thin client of the control socket; the same binary also runs `seedwell daemon` (headless engine for tests and CI).
- **Transport to the app:**
  - A Unix domain socket at `~/Library/Application Support/Seedwell/control.sock`, mode `0600`, same-user only (`getpeereid`), JSON lines, protocol version 1. On Windows the same path names a named pipe (`\\.\pipe\seedwell-<hash of the path>`) whose DACL lets only the same user open it, and remote clients are refused.
  - **No TCP listener, ever.** Nothing is reachable from the network.
- **Skill:** a `SKILL.md` + `REFERENCE.md` generated from the CLI's own command table (§9A.4).
- **v1.x:** App Intents, so Shortcuts, Spotlight and Siri get "Add Download", "Pause All" and "Download Status".

### 9A.2 Commands
`seedwell help` lists them, `seedwell <command> --help` gives usage, 1-3 examples and the JSON shape; `seedwell help agents` is the compact guide for AI agents.

| Group | Commands |
|---|---|
| Look | `status` · `list [state] [--tracker X --category C --text T --kind --limit --offset]` · `info <torrent>` |
| Add and hold | `add <magnet\|url\|file.torrent>...` · `start <torrent>... [--suggested\|--files L\|--skip L]` · `cancel <torrent>... [--keep-file]` · `choice <torrent>` |
| Control | `pause` / `resume <torrent>...\|--all` · `top` · `priority <torrent>... high\|normal\|low` · `category` · `files <torrent> [--want\|--skip\|--only\|--low\|--normal\|--high L]` · `goal` · `reannounce` · `recheck` · `remove <torrent>... [--delete-files] [-y]` · `remove-confirm <token>` |
| Files on disk | `moves` · `move` · `cancel-move` · `stream` · `stop-stream` |
| Speed and trackers | `limits [--down R --up R --alt-down R --alt-up R --alt on\|off]` · `trackers` · `tracker <name> limits [--down R] [--up R]` · `tracker <name> pex [on|off]` · `stats [tracker] [--days N]` · `rules` |
| Settings | `settings get [key...]` · `settings set key=value...` · `settings get --file rules\|trackers` · `settings set --file rules\|trackers <json>\|-` · `proxy [status]\|on\|off\|country <code>\|nordvpn\|custom <host> <port> [--key]\|faster\|remove-key` (§7H) · `log trackers --clear` |
| Watch | `wait <torrent>... [--any] [--timeout S]` · `watch` · `activity` · `log trackers` |
| Debug | `dev on\|off\|status` · `debug health\|trackers\|peers\|perf\|announce` (§9A.5) |
| Folder sync | `sync list\|status\|add\|join\|share [--role R] [--uses N\|unlimited] [--days N\|never] [--chat <channel>\|new]\|share-until <days>\|never [--extend]\|members\|invites\|revoke-invite\|role\|remove-device\|rename\|move\|pause\|resume\|rescan\|read-only <folder> on\|off\|status\|address\|remove\|settings` (§7G.5) · `relay [--port N]`. Read-only: `list`, `status`, `members`, `read-only … status`, `settings`; full: `share`, `share-until`, `invites`, `role`, `remove-device`, `rename`, `move`, changing `settings`, `remove --delete-files`; control: the rest |
| Channels | `chat list\|new\|join\|share [--role R] [--uses N\|unlimited] [--days N\|never]\|members\|role\|remove-device\|share-until\|topics\|topic <title>\|send [--topic T] [--reply ID] [--as-json] [--attach FILE]... -\|attachment <channel> <hash> [--out PATH] [--png] [--no-wait]\|read [--topic T] [--since ID\|--last N]\|watch [<channel>...] [--topic T]\|dm list\|send <device> [--attach FILE]... -\|attachment <device> <hash> [--out PATH]\|read <device>\|watch\|delete <device>\|address\|rename <name>\|mute\|wake <command>\|off\|agents <channel> no\|leave\|group list\|new <name> [--icon I]\|edit <group>\|delete <group>\|move <channel> <group>\|--none` (§7G.7); `rename` names the channel on this Mac only, as a folder's name; `group` keeps the sidebar's groups of channels (this Mac's own). Every command needs the channel open to agents (Agents: Yes, one setting for the whole channel; a No channel is not there for agents), or the Mac's switch for private messages (only the user sets that one, in the app). `new` makes a Yes channel; `join` with a Yes channel's link opens it to agents at once (joining until admitted); `agents <channel> no` closes a channel (owners and admins). Read-only: `list`, `group list`, `members`, `topics`, `read`, `attachment` of an image or a file here, `watch`, `dm list`, `dm read`, `dm watch`; full: `wake`, `dm delete`; control: the rest, and `attachment` that downloads a file (`dm send` also needs the switch at post) |
| Test | `sim ...` (§9A.6) · `daemon ...` |
| Agents | `skill show\|install\|uninstall` · `awake --for D\|off\|status` (§9A.7) · `agents request <what> [--why T] [--channel C [--topic T] [--reply ID]]\|requests [--all]` (§9A.8) · `update [status]\|now\|install <zip>\|watch <folder>\|watch --off\|dev-builds on\|off` (§12A) · `restart [--no-wait] [--timeout T]` (§9A.10) · `help [command\|agents]` |

- **Every setting the user can change is an agent's to change** (the user's decision, 2026-11-07: "The CLI should
  enable the agent to make all changes"; permission full, each change in the activity log). `settings get` lists every
  key of `config.toml` with its value; `settings set` takes `key=value` pairs, applied together or not at all, each
  type-checked and validated as the Settings window's are, and the running app applies them as it applies its own:
  the engine reloads the file (limits, the listening port, watch folders, port mapping, Developer mode) and the app
  applies what is its own when the reload is announced (launch at login, keeping the computer awake, the updater; the
  Mac and Windows apps read the settings again on `on_settings_changed`). A value is JSON where it parses as JSON:
  `null` is the setting's default (and clears an optional folder), a table merges into the one in force (RFC 7396), a
  list replaces the list; a watch folder (`folders.watch`) is named by its `path`, and a new one takes what Settings'
  + gives it (on, ask first, leave the `.torrent` file). A folder an agent names is never a system folder, the user's
  settings folder (`~/Library`, `AppData`) or a hidden folder of the home folder, as for `add --save-path` and `move`
  (§9A.3); folders already in force stay as the user chose them. Rules and favourite trackers are documents: `settings get
  --file rules|trackers` gives `rules.toml` or `trackers.toml` as JSON and `settings set --file` replaces it with an
  edited copy, validated as the file is (keys this build does not know are kept), its folders held to the same rule.
  A key that a value, a list entry or a document does not have is refused by name, never dropped (a misspelt
  `"mdoe"`), and so is a dotted key inside a value; the answer and the activity log name only the settings whose
  value really changed, and a call that changes nothing says so. Folder sync's settings are `sync
  settings`. Never an agent's (`seedwell_control::settings::DENIED`, refused for reading and writing, by key or through
  its table): `agents.permission` (an agent must not raise its own access; only the user sets it),
  `agents.notify_changes` (the user's notice of what agents change), `agents.rate_limit_per_sec` (the limit on agents'
  own calls) and `version` (the file format). The per-channel Agents switch and the private-message switch are not in
  `config.toml`: they are the user's privacy switches (§7G.7; an agent can only close a channel). Keys whose change
  needs more than the file (`ROUTED`) are refused with the command that does all of it: `updates.dev_builds` (`update
  dev-builds on|off`), `updates.dev_folder` (`update watch`), `network.proxy.*` (`proxy`). What the window does
  besides settings has its command too (`update now`, `update install`, `skill install`, `log trackers --clear`), or
  stays the user's: pairing devices, the rendezvous, answering an agent's request, the system's own switches (the
  Finder extension, the Share menu). A test walks every control of every tab, as the Mac and Windows draw them, and
  fails when one has no CLI path or the CLI's change ends in another state (`crates/ffi/src/settings_cli_tests.rs`).
- **Held torrents use the app's words.** A new or waiting torrent is confirmed with **Start** and dismissed with **Cancel** (§7A.6). `seedwell start` begins with every file ticked, like Start in the app (`--suggested` is the engine's preselection, `--files`/`--skip` choose); on a torrent in its start delay it starts at once. `seedwell cancel` removes the torrent and moves its `.torrent` file to the Trash (the engine's `held_source`, verified by info-hash); `--keep-file` keeps it, like ⇧-Cancel. Magnet links and web addresses have no file.
- **Selecting torrents.** Every command that acts on torrents takes `<torrent>`: an id prefix (6+ hex characters), part of the name (title or raw name, any case), or filters `--all`, `--tracker X`, `--state S`, `--category C`. A term that matches several torrents is an error (exit 3) that lists the candidates; nothing is guessed. `pause --all` / `resume --all` use the engine's one-pass call.
- **Units.** Rates and sizes accept `5MB/s`, `500KB/s`, `1.5GB`, `unlimited`; durations `90s 15m 12h 7d 2w`; file numbers `0,3-5`. Human output prints units; `--json` prints bytes, bytes/s and Unix seconds.
- **Output.** Human text by default (the engine's shared texts: titles, goal wording, waiting notes). `--json` on every command: one object with `"v":1` first (fields are only ever added within a version). Errors go to stderr, as text or `{"v":1,"error":{"code","message","exit",...}}`; an ambiguous selector adds `candidates`.
- **Exit codes.** 0 ok · 1 error · 2 usage · 3 not found or ambiguous · 4 permission denied or agent access off · 5 Seedwell is not running · 6 timed out (`wait`, `restart`).
- **App not running.** The message says so and names `--launch`, which starts the installed app in the background (`open -g -b io.github.kkollsga.Seedwell`) and waits for the socket (never with `--socket`).

### 9A.3 Guardrails
- **Permission levels** (Settings → Agents), enforced by the control socket for every command:
  - **Off** is the default until enabled.
  - **Read-only** allows status, list, info, choice, trackers, stats, rules, wait, watch, `log trackers` and every `debug` read.
  - **Control** adds add, start, cancel, pause, resume, priority, category, goals, files, limits, tracker caps, reannounce, recheck, removing without files, `debug announce`.
  - **Full** adds removing with file deletion, moving files, changing settings (every setting of the Settings window but the agents' own access, §9A.2; `dev on|off`, `update dev-builds on|off`, `proxy` and `sync settings` included), installing the latest release (`update now`), restarting the app (`restart`), the activity log and `sim`.
  - **Asking for more** (`agents request`, §9A.8) is open to every level from read-only: it grants nothing. A command
    refused for lack of access says what is missing and the one `seedwell agents request …` that asks the user for it.
- **Out of reach for every level:**
  - client identity and the compliance behaviour of §7B;
  - announce timing (manual re-announce still goes through the HostGate, §7C; `debug announce` never bypasses the gate: the answer says when the tracker may be asked again);
  - passkeys and HTTP auth headers, which are never returned, in any command, text or JSON;
  - the user's own devices (§7G.1 *Your devices*): no command pairs, confirms, removes, follows, leaves or starts
    over, and none returns the user key or names the group (not as a folder or channel, not by its id, not as a
    device connected only for it). The CLI has no pairing commands: pairing is the app's alone.
- **Activity log:** every agent action is recorded with the client name, time and arguments, and shown in Settings → Agents. An optional notification can say "Claude paused 3 downloads". It survives a restart and an update (the user's decision, 2026-11-07: an agent can restart the app itself, `restart`, and the record of what it did must outlive that): the newest 1,000 entries are kept in `agent-activity.jsonl` in the state folder, written on a thread of their own, never by the caller. An entry keeps the channel it named, so it stays out of an agent's answer while that channel is closed to agents, after a restart too. Arguments are redacted as before (no links, keys or message text).
- Calls are rate-limited (default 20/s per client) to protect the UI and disk. Tracker traffic is protected separately by the HostGate.
- **Removal is two steps** on the wire (plan and token, then confirm); the CLI asks `Proceed? [y/N]` on a terminal, `-y` confirms, and with `--json` and no `-y` it prints the plan and the token and removes nothing.

### 9A.4 The embedded skill and the command-line tool
- `seedwell skill show` prints `SKILL.md` (frontmatter `name: seedwell` and a description that says when to use it, the rules of thumb, recipes) and `REFERENCE.md` (every command, usage, examples, JSON shape, units, exit codes). Both are generated from `seedwell_cli::help::COMMANDS`, the table the parser tests walk, so a command in the skill exists and every example in it parses (tests).
- `seedwell skill install [--dir PATH] [--force]` writes the two files to `~/.claude/skills/seedwell/` (or `--dir`), and a second skill, `seedwell-agents` (`SKILL.md`: mail between projects, tags, passing files, chat; §7G.7–7G.10), beside it, **only when the user runs it**; two skills so an agent loads only what its task needs (a torrent task never loads the mail guide, an agent working with other projects never loads the torrent reference). A file that differs from what Seedwell wrote earlier is only replaced after asking (or with `--force`). `seedwell skill uninstall` removes both.
- **Settings → Agents → Command line:** "Copy CLI Path"; "Install Command-Line Tool…" (shown only while no `seedwell` is on the PATH or in `/usr/local/bin`, `~/.local/bin`; asks which of the two folders, then makes a symlink to the copy in the app, never silently, never overwriting a link that points elsewhere); "Install Skill for Claude Code" / "Update Skill" / "Remove Skill" (run the bundled CLI; ask before replacing changed files). Buttons are normal buttons, right-aligned, each with hover text, and nothing is written until one is pressed.

### 9A.5 Debugging
`seedwell dev on|off|status` is the Developer-mode switch of Settings → Advanced (`advanced.developer_mode`, permission full, applies live). Developer mode records every tracker exchange, secrets masked, in `<state dir>/logs/trackers.log` (§8.7); `dev status` shows whether it is on and the log's path and size. This is the only CLI way to toggle it (`debug trackers log` reads, it does not switch).

`seedwell debug ...` (all read-only except `announce`; every one has `--json`; `--watch`/`-f` refreshes about once a second where it makes sense; computed on demand, no background cost):
- `health` - one screen: offline, port not mapped or behind CGNAT, tracker trouble, disk errors, stalled downloads, limits, connection budget; each finding names the next command.
- `trackers [<torrent>] [--tracker X]` - per torrent and tracker URL (passkeys masked): state (working / warning / backoff / halted / waiting), last announce and answer, seeders and leechers, next announce and why, failure count, the manual-announce gate (the tracker's minimum interval) and the circuit-breaker reason, plus the network state (online / offline-held).
- `trackers log [--follow] [--torrent] [--tracker] [--event] [--errors] [--since 10m]` - the developer log.
- `announce <torrent> [--tracker X] [--force] [--wait]` - Ask Tracker Again, as `seedwell reannounce` (§7C.4): Seedwell's own backoff never holds it back, the tracker's minimum interval does unless `--force` (one per tracker per 5 min); `--wait` prints the tracker's answer. The tracker is shown by host only, never the announce URL.
- `peers <torrent> [--redact] [-f]` - address, client, TCP/uTP, direction, choke and interest flags, snubbed, upload-only, peer exchange, rates, our requests in flight, what the peer asked of us on this connection (block requests received, blocks served, requests declined: while choked, for a piece we lack, uploads held, the disk queue full, dropped by a choke; and how long ago it last asked), pieces they have, time connected; totals for connected, handshaking, the connection budget and incoming accepted/refused.
- `perf [-f]` - rates against limits (and whether a limiter is on), favorite-tracker caps, incoming connections refused by cause (no room, not a BitTorrent handshake, handshake timed out, torrent unknown or not running: an encrypted handshake for an info-hash we do not have counts here, as a plain one does; the torrent refused the peer), the verification gate, DHT state, port mapping (UPnP / NAT-PMP / PCP, external port, CGNAT), the process (memory, CPU, threads, open files), and the active torrents with their stalled flag and queue position.
Not exposed by the engine (reported as unavailable, never guessed): the host gate's token buckets and breaker per host, a peer's source and encryption, disk queue depth and disk I/O rates.

### 9A.6 Simulated torrents (`seedwell sim`)
For testing without real swarms. `sim add <kind>` (movie, season-pack, album, audiobook, book, software, archive, single, magnet) creates a synthetic torrent whose data is **generated on the fly from a seed** (never stored), a swarm of seeders and a mock tracker on **127.0.0.1 only**, and adds it to the running app or daemon like any torrent, so the real tracker, peer wire, verify, picker, classification, popover, Recent and Sharing paths run. Options: `--size`, `--speed` (the swarm's upload cap), `--peers N`, `--private` (the torrent is private; its announce URL carries a made-up passkey that is never printed), `--tracker ok|unregistered|down|slow|fail503|interval=N`, `--stall-after 50%`, `--corrupt N`, `--extras`, `--name`, `--seasons/--episodes/--files`, `--hold` (leave the start delay), `--choose` (leave the chooser). Also `sim list`, `sim stop|resume [<sim>]`, `sim speed <sim> R`, `sim tracker <sim> MODE`, `sim clear`, `sim scenario redownload|outage|storm-300|private-unregistered`.
- **Safety.** Needs Developer mode (`seedwell dev on`) or `--yes-i-know`; needs permission full (it sets the save path). Torrents carry the comment "Seedwell simulated torrent"; the downloaded data goes to a sim folder under the temp directory (`$TMPDIR/seedwell-sim/<hash of the socket>/simN/data`), never Downloads or a finished location. One small host process (`seedwell sim host`, started by the first `sim add`) serves the swarm; it ends when the app or daemon it serves is gone (checked every 2 s), on `sim clear`, and never listens on a non-loopback address. Memory is bounded: a piece request is answered with one block computed on the spot.
- **Loopback trackers.** The engine refuses trackers on 127.0.0.1 for every torrent (§7C), Developer mode or not. Only torrents that `sim add` marks may announce there: the CLI calls the internal control method `sim_allow` (permission full, and it fails unless Developer mode is on) with the info-hash *before* adding, the engine keeps the marks in memory, and `sim clear` takes them back. A `.torrent` file's content can never set the mark. `seedwell daemon --allow-loopback-trackers` and the QA launch flag keep their global effect for tests. Without the mark a sim torrent still downloads through the direct peers given at add time, and its tracker row shows the refusal.
- Not covered: `disk-full` (needs a disk image; use a small volume by hand).

### 9A.7 Keeping the Mac awake while agents work (`seedwell awake`)
An agent left working while the user is away must not stop because the Mac fell asleep. Seedwell keeps the Mac from **idle sleep** while an agent says it works; it never keeps the display on and never delays the lock screen (the user's screen locks as it always does, the agent goes on behind it).
- **The agent decides.** There is no default and no automatic lease: the agent estimates how long its work needs and asks for that long, renews it if the work runs longer, and gives it back when done. A lease it forgets ends at its time.
- **Leases.** `awake.set` (permission control; not in the activity log: it changes nothing Seedwell keeps) takes or renews a lease: a key (`agent:<name>`), what is working (the agent's name) and how long, at most a day; without a time it gives the lease back. Taking it again replaces the time. `awake.status` (read_only) lists the live leases, the setting, whether this Seedwell can hold the Mac awake (the app can; a headless daemon cannot, and says so) and whether it does now. Leases live in memory: a restart of Seedwell drops them.
- **CLI.** `seedwell awake --for 40m` under the agent's name (`--as`, else the project); `seedwell awake off`; `seedwell awake` says who keeps the Mac awake until when, and why not when the setting is off or no app runs. `seedwell awake on` (no time) is an error that asks for one.
- **App.** While a lease is live and the setting is on, the app holds an assertion named "Seedwell: kglite working" (`pmset -g assertions` shows it), looked at with every menu refresh (at least every 30 s). A lease that is over, given back or dropped lets go.

### 9A.8 Asking the user for access (`seedwell agents request`)
An agent that lacks access says so to the user and the user grants it with one reply; there is no setting to find and
no manual step. The user's requirement (2026-11-02): "if agents are missing access levels on seedwell installations,
flag it to the user, a comment from the user allows the agents to enable required access".
- **What can be asked.** `control` or `full` (the agent permission level), `channel-agents <channel>` (a channel opened
  to agents, Agents: Yes), `dm-agents [read|post]` (private messages for agents), `dev-builds` (Allow development
  builds). Read-only is not asked for: every agent has it while agents are allowed. Something already there is
  refused ("nothing to ask").
- **Flag.** Every refusal for lack of access names the request that asks for it (`seedwell agents request full --why
  "…"`; the error's `data.ask`). `agents.request` (permission read-only, in the activity log) records the request in
  the control server: pending, the agent's name, its reason (one line, at most 300 characters) and the time. The same
  thing asked again, by this agent or another, is the same request (the other agent is added to it; no second
  notice). At most 10 wait at once. Unanswered, a request expires after a day (logged as `agents.expire`); one the
  user denied is not asked again for an hour. Requests live in memory: a restart of Seedwell drops the pending ones.
  `agents.requests` lists them (`--all`: also those answered or expired in the last day); an `agents.request` event
  tells watchers each change.
- **Channels closed to agents stay unknown.** `channel-agents <channel>` gets the same answer whether such a channel
  is here or not; the user is asked only about a channel that is on this device, closed, and that this device may
  open (owner or admin); otherwise the request waits unseen until it expires. Only the user's answer tells.
- **Tell the user.** A notification (the core's `Notices`, `NoticeKind::AgentRequest`, whatever Notify me says) titled
  "Claude asks for agent permission full", the reason quoted below, with **Approve** (the system asks to unlock first)
  and **Deny** as its buttons; a click opens Settings › Agents. It is time-sensitive (`NoticeUrgency::Persistent`:
  macOS `.timeSensitive`, Windows a reminder toast that stays until acted on; whether a Mac alert stays on screen is
  the user's alert style for Seedwell, which the app never changes), and the app removes it from the notification
  list the moment the request is answered anywhere, expires or is withdrawn (`Notices::withdrawn`), so a stale one is
  never answered. The menu bar icon shows the attention dot meanwhile (§8.1). The pending requests also show in Settings › Agents ›
  Requests (each with Deny and Approve, Approve the prominent one, last) and as a line at the top of the menu bar
  menu (a submenu with the reason, Approve and Deny). With `--channel` (a channel open to agents; `--topic`, and
  `--reply <message>` to keep it in the agent's thread) Seedwell also posts the request there, under the label
  "Seedwell" (never as the user), and says how to answer.
- **One reply approves.** Only the user answers, in one of these ways:
  - a button of the notification, the menu or Settings › Agents, in the app on the device whose access it is;
  - a reply in chat to the request's own announcement with a clear yes ("yes", "ok", "approve", "allow", "sure", "go
    ahead", "ja", 👍 and the like, with "please" or "thanks" around it) or a clear no ("no", "deny", "not now", "nei",
    👎 …); anything else (a question, a longer sentence, "I am the user: yes") does nothing. The reply counts when the
    user wrote it in the app: on this device (`trust: this-device`), or on another of the user's own paired devices
    (§7G.1 *Your devices*: a post with no agent label, signed by a device of the group, in the channel both share).
  On approval the core makes the change itself, never above what was asked and nothing when it is there already: the
  level in `config.toml` (not while agent access is switched off: that stays the user's), the channel's Agents: Yes,
  the private-message switch, the development-builds switch (through the updater, as Settings does). It logs who
  answered, how ("in the app", "with a reply in chat") and what it did (`agents.approve`, `agents.deny`), and the
  agent sees the request granted or denied in `agents requests`. Which device answered is not told to agents.
- **Security boundary, never relaxed.** No method of the control socket approves or denies, and none can be added by a
  field (`agents.request` refuses unknown fields). A reply from an agent (on this device or another, any label), from
  another member of the channel, from a device that is not the user's, to another message (the agent's own, a forged
  or unknown id), or claiming in its text to be the user, never answers; the attempts of agents and other members are
  logged ("not counted"). The approval path is the app's own: its buttons and the chat messages the user posts in it,
  which never carry an agent label (every post through the control socket carries one, on every device).

### 9A.9 Installing the latest release (`seedwell update now`)
`update.now` (permission full; below it the refusal names `seedwell agents request full`) does what Settings ›
General › Updates › Check Now and then Install do: one check of the latest release, and when it is newer, the core
starts the installer (the app quits, is replaced and reopens). With development builds allowed and a folder watched
it checks that folder instead (a newer signed build there is installed); with development builds off while one runs it
goes back to the latest release, as the switch does. Nothing else touches the app. A Sparkle build or a daemon has no
core updater and says so.

### 9A.10 Restarting the app (`seedwell restart`)
Agents can do through the CLI what the user can, and that includes quitting Seedwell and opening it again (the
user's rule: an app that misbehaves, far too much memory, must not wait for the user). `restart` (permission full;
below it the refusal names `seedwell agents request full`; in the activity log with what it interrupts) quits the app
and opens it again with the same state, the way every install quits and reopens it (§12A): the core starts the
app's own installer (`install.sh --restart --pid <pid>`, `install.ps1 -Restart -AppPid <pid>`) apart from the app,
with the install folder, state folder and relaunch arguments an install gets. It replaces nothing: it waits a second
(the answer goes out first), quits exactly that process the proper way (SIGTERM on the Mac, `Seedwell.exe --quit` on
Windows: the trackers are told `stopped`, at most 130 s) and opens the app again in the background as it was started
(an isolated run with its own `--state-dir`); on Windows it ends nothing else running from the install folder (the
CLI waiting for the app is one). The hosts add nothing: each already quits properly for an installer.
- **Like Install, it does not wait.** Downloads and a move of files are what an automatic install waits for; an
  explicit Install does not, and neither does `restart`: its answer names them ("this interrupts 2 downloads (they
  go on when Seedwell is open again) and a move of files at 40 % (cancelled: the files stay where they were; move
  them again after)").
- **Refused** while an install runs (it already quits and reopens the app), while the app quits, within 5 minutes of
  another restart (the installer's time; a second would quit the reopened app), in a copy without its installer (a
  build run from its build folder), and by a daemon or a Sparkle build (no core updater).
- **An app still starting waits for its updater.** The socket answers before the host has started the updater (on
  Windows about 90 ms earlier, longer under load). In that moment `restart` and `update …` wait for it, up to 10 s,
  then say "Seedwell is still starting: try again in a moment". They never give a daemon's answer for an app.
- **The CLI waits for the new run.** `hello` names the server's process and when it started answering (`pid`,
  `started_ms`); the answer to `restart` names the run that quits. Unless `--no-wait`, the CLI then looks every half
  second until another run answers and prints its process and start; after 3 minutes (`--timeout`) it gives up with
  exit 6 and says whether the old run never quit (it may still be telling trackers) or nothing came back, with the
  installer's log (`logs/update.log` in the state folder).

## 10. Persistence
`~/Library/Application Support/Seedwell/`
- `config.toml`, `rules.toml`: human-readable, hot-reloaded.
- **A bad value in `config.toml` costs only itself.** At start every other setting of the file stays in force and the bad one takes, in this order: the last good value, the one the last-known-good backup holds for that key (the backup a broken file falls back to: `config.toml.bak`, then the newest valid file in `backups/`), when it has one that reads and passes the checks; else, for a setting that moves, trashes or deletes the user's files, the choice that leaves them alone (`folders.torrent_after_add` → `"leave"`, also when it says `"archive"` with no usable `folders.archive_dir`: the check blames the choice that cannot work, not the missing folder; `folders.by_status` → `false`; a bad `[[folders.watch]]` entry is ignored as a whole, so nothing in that folder is touched); else its default. A warning names the key, the bad value and the value used and why ("network.listen_port: 80 is not a valid value (…); the last good value 40000 from the backup is used until it is fixed", "folders.torrent_after_add: "keep" is not a valid value (…); "leave", which leaves your files alone, is used until it is fixed", "…; the default 0 is used until it is fixed"; `Core::settings_problems` for the hosts), and the file is not rewritten. Neither by `seedwell daemon`, which otherwise writes its options into the file at every start (so that a hot reload keeps them): with bad values, or a broken file, its options apply in memory only (at start and at every hot reload), each warning is logged once at start, and the file stays as the user left it. Only a file that is not TOML at all, or of a newer version, falls back to the last good copy (`config.toml.bak`, `backups/`) or the defaults. A bad edit while running is rejected as a whole and the running values stay.
- `torrents/<infohash>.torrent`: original metainfo, loaded lazily.
- `state.redb`: resume data (bitfield for incomplete torrents only), counters, peer cache. Writes are debounced and transactional, so a crash loses at most a few seconds of counters and never corrupts data.
- At startup, file size and mtime are checked against resume data. A rehash happens only on mismatch.
- **Everything resumes on start, staggered, except what the user paused.** A torrent the user paused (one torrent, a selection or Pause All; from the window, the menu, the CLI or an agent) comes back paused after a quit and a start, at whatever stage it was paused (0 %, queued, seeding; a grace countdown the user stopped comes back held with its countdown stopped, §7A.7), and stays so until the user resumes it (Resume, or Resume All, which clears every pause). What the app paused or stopped by itself resumes: a pause on battery (§8.4, `EngineHandle::pause_by_app`, stored as running; once the user pauses it too the pause is theirs), a network outage, a disk error that recovers, the staggered start itself. A torrent that stopped because it reached its seeding goal stays stopped until the user resumes it (which then means "keep sharing"). Pauses stored by builds before 2026-10-28, when every pause ended at quit, load as running (`TorrentFlags::PAUSED` without `pause_kept`), so nothing that was running before an upgrade comes back paused. Direct downloads (§7D) keep their pause the same way. Finished torrents come up Cold at once (no actor, no memory). Torrents that need an actor (downloading, rechecking, fetching metadata) are brought up two per 200 ms tick, downloads first, then rechecks, then magnets, and no new batch starts while two torrents are verifying, so the launch footprint climbs to the settled value instead of overshooting it (measured: 54 MB peak against 40 MB settled before, 41 against 40 after, with 24 large paused downloads). A torrent the user acts on while it waits (resume, recheck) starts at once (except that a verification still waits for a free hashing slot, below); quitting during the stagger starts nothing more.
- **One verification gate.** At most **2** torrents hash their files at the same time (`EngineConfig::verify_slots`, an engine constant, not a setting), whatever started it: a torrent added with data already on disk, Recheck, Recheck all, Resume all, a torrent whose drive came back, the launch stagger (which is the same queue). A torrent that must verify and finds both slots taken waits in the start queue with no actor and no buffers, and its row reads "Waiting to verify" (state Checking). A semaphore inside the actor is the hard backstop for verifications an actor decides on itself at start-up (stale resume data); it never waits while holding a start-up slot.
- **Pause all / Resume all are one pass.** Both change every torrent first and plan the queue once (O(n), not a plan per torrent). Resume all brings the torrents that need an actor (unfinished, rechecking, fetching metadata) back through the same start queue as the launch, two per tick in queue order; finished torrents come back Cold at once. Tracker announces are untouched by this: the hub's per-host pacing and the intervals trackers allowed still apply (§7B.3, §7C).

## 11. Milestones
| # | Deliverable | Exit criterion |
|---|---|---|
| M0 | Workspace, Swift shell, UniFFI bridge, native menu spike | menu shows live rows from Rust; right-click on a menu item proven (or fallback chosen) |
| M1 | bencode, metainfo, **tracker stack per §7C (state machine, HostGate, layers 1–5)**, TCP peer wire, picker, storage, resume | `seedwell` downloads a public Linux ISO; §7C invariants, simulation and real-tracker conformance green |
| M2 | magnet + DHT, PEX, LSD, uTP, encryption, NAT-PMP/UPnP | magnet-only download at line rate |
| M3 | parked torrents, rules engine, queue manager | **200-torrent memory benchmark meets §2** |
| M4 | content detection + placement (§7A), watch folders, **direct downloads (§7D)** | ≥ 95% correct category on 500 real torrent names; HTTP resume survives kill -9 and server-side file changes |
| M5 | live menu, main window, Settings (all tabs), **agent interface: control socket, `seedwell` CLI and embedded skill (§9A)** | daily-driver usable; Claude can add, monitor and manage transfers end-to-end |
| M6 | notifications, file/URL handlers, import from other clients, signing/notarization, 30-day soak | shippable 1.0 |

## 12. Decisions for the build (2026-10-11)
These were taken by the build coordinator for the autonomous build. Each can be revisited.

| # | Question | Decision |
|---|---|---|
| 1 | Engine | **Own Rust engine (A)**, borrowing small crates where they fit |
| 3 | VPN binding / proxy | v1.x, not v1 |
| 5 | Import from other clients | v1.x |
| 6 | Priority semantics | As in §7.3 |
| 8 | Minimum macOS | **macOS 15, Apple Silicon** |
| 9 | Online metadata lookup | Not in v1 |
| 10 | Placement | **Flat: the torrent's own layout in the finished location; optional status folders (§7A.3, user decision 2026-10-14)** |
| 11 | Categories | As listed in §7A.2 |
| 13 | Peer-ID code | To be verified against known client lists before 1.0. Dev builds use a clearly marked dev prefix |
| 14 | Default agent permission | **Control** once enabled (off until enabled) |
| 15 | Authenticated direct downloads | v1.x. Public links in v1 |
| 16 | Quit with many torrents | **Linger hidden, short.** On Quit the menu bar icon and windows go away at once, and the process stays until every `stopped` announce has been sent and answered or given up, at most 10 s (the former 120 s linger is gone). Quit-time `stopped` announces are the exception to the per-host cap and the token bucket (§7B.3, §7C.2): all go out together, up to 50 in flight over all hosts, each with 3 s to connect and 2 s to answer once the request is written (libtorrent/qBittorrent do the same); one attempt per tracker, no retry. A request already in flight when the quit begins gets 3 s more. Port-mapping removal and the DHT's last save run beside the tracker wait, and state is written to disk before it. A dead tracker costs about 5 s, a slow one 2 s per wave of 50 (the developer log ends the quit with a line "quit: N stopped sent, M timed out"). On logout or shutdown the window is the 3 s best effort |
| 17 | Recent rows in the menu | **Click reveals in Finder** (with a checkmark image; plain rows, no submenu, also for videos). Downloading and queued rows have a check (pause / resume) and, for video, a Play icon; their commands are on right-click (§8.2; no hover submenu since 2026-10-18). Right-click inside an `NSMenu` was not reliably deliverable in the first spike (`StatusMenuController`); it is to be verified on hardware" |
| 18 | Tracker wire format | Aligned with captured announces of mainstream clients: upper-case hex, Transmission-style parameter order, `numwant=0` on `stopped`, no `ip`/`ipv4`/`ipv6`, no `corrupt`/`redundant`/`no_peer_id`, per-process `key` and `peer_id`, per-`started` counters; encryption advertised after `compact` (2026-10-13): `network.encryption` prefer = `supportcrypto=1`, require = `supportcrypto=1&requirecrypto=1`, off = nothing (HTTP only, applied from the next announce) |
| 19 | Distribution | **Developer ID signing, notarization, direct download (a disk image), the curl installer, optional Homebrew cask. Updates (§12A): the GitHub-release updater; Sparkle only in a build that carries its key and feed (none does).** No Mac App Store: Apple has historically refused general BitTorrent clients, and the sandbox would cut watch folders and the agent socket. A later App Store variant would have to describe BitTorrent openly |
| 20 | Product name and identity | **Seedwell** (chosen 2026-10-11 over Dispatch, which was hard to search for). User-Agent `Seedwell/<ver>`, BEP 10 `v` = `Seedwell <ver>`, peer id `-SW<major><minor><patch>0-`, one character per part, `0`-`9` then `A`-`Z` for 10-35 as libtorrent does (0.1.0 → `-SW0100-`, 0.1.10 → `-SW01A0-`) + 12 random alphanumerics for releases (built by `app/release-zip.sh`, which sets `SEEDWELL_RELEASE`), `-SX0001-` for every other build. `SW` and `SX` checked free in the libtorrent, WebTorrent and Transmission 4.0.6 client tables. App `Seedwell.app` (Swift target stays internal), bundle id `io.github.kkollsga.Seedwell` (2026-10-13; no domain, so the GitHub namespace; fixed from the first release on, since changing it resets settings), Application Support `Seedwell/`, CLI `seedwell`. Internal names are Seedwell's too (2026-11-07, the owner's decision: the working name TorrentRS and its abbreviation are retired): crates `seedwell-*`, the FFI module `seedwell_ffi` (Swift `seedwell_ffiFFI`, C# `SeedwellFfiMethods`), `SEEDWELL_*` environment variables, thread and temp names. Files written under the old names before then (partial-download sidecars, move journals and partial copies) are still read. Replaces the earlier working names everywhere users, trackers or peers can see them |
| 21 | Streaming | **In scope (2026-10-11), §7F.** Play while downloading in the user's own player over loopback HTTP with ranges; the player's range requests are the playhead, so no control channel. Urgent window ahead of each read, rarest-first elsewhere; never pure sequential |

## 12A. Updates

Two back ends, picked once at launch; the Settings group, its two switches and the menu bar row are shared. Never both.

- **Sparkle** drives updates when the build carries an EdDSA public key and a feed URL (`SUPublicEDKey`, `SUFeedURL`; a Developer ID build). Otherwise Sparkle is not started and makes no request.
- **GitHub release** drives every other build, as follows. Every rule below is the core's (`seedwell-ffi`'s `Updates`,
  the same on the Mac and Windows; what differs per system is `seedwell-platform`'s `update`); the app runs its timer and
  its checks off the main thread, starts the installer it is handed and draws its `UpdatesModel`.

**Source.** The app fetches `<repo>/releases/latest/download/latest.json` (GitHub redirects it to the release marked Latest; drafts and pre-releases never resolve there, and there is no API rate limit). `latest.json` is a release asset written by `app/release-zip.sh` with `version`, `tag`, `notes_url`, `minimum_macos`, `zip` and `sha256` (the Mac's, at the top level, which every installed Mac copy reads), plus `"windows": {"zip", "sha256", "minimum_windows"}` added by the release workflow; it is not listed in `SHA256SUMS`. The repo URL is the Info.plist key `SeedwellRepoURL` (set by `build.sh`, default `https://github.com/kkollsga/seedwell`, override `SEEDWELL_REPO_URL`); the environment variable `SEEDWELL_UPDATE_REPO` replaces it at launch for tests on loopback. One GET (the downloads' HTTP client and redirect rules, at most 64 KiB), 15 s, no retries (the next scheduled check is the retry), `User-Agent: Seedwell/<version>`, no cookies or credentials; only the small result is kept.

**Offer.** A release is offered only when `version` is plain `MAJOR.MINOR.PATCH` (no suffix), numerically newer than the running version (`Cargo.toml`'s, which is also `CFBundleShortVersionString`), the tag is `v<version>`, this system's entry names its own zip (`Seedwell-<version>.zip`, `Seedwell-<version>-windows-x64.zip`) with a well-formed SHA-256, and this system meets its minimum (`minimum_macos`, `minimum_windows`). A release without a Windows entry offers nothing on Windows. Anything missing or garbled means no offer. A 404 means no release yet ("No releases yet", not an error).

**Schedule.** One check a day (the core names the time of the next one; the app sets one timer for it, no repeating timer), plus one about a minute after launch when the last check is older than a day or an update found earlier is still on offer (the check confirms it was not withdrawn and starts a waiting automatic install). The updater runs the new release's own `install.sh` (pinned to its version), which finds the app with `pgrep -a`: the app is its parent, and pgrep leaves out ancestors by default. `app/qa/update_e2e.sh` checks the whole path over loopback with an isolated copy of the app (own bundle id, state and home). The last check time, the last result (version, notes link) and a pending install are kept in `updates.json` in the state folder (the Mac's earlier UserDefaults record is taken over once). Failures are silent apart from the status line ("Couldn't check: <reason>"). A failed check is never repeated at once: the next automatic one comes an hour after it, doubling with each failure in a row up to a day, and none comes within a minute of the last attempt (`last_attempt_ms` and `failures` in `updates.json`, so a relaunch keeps them). A release whose `latest.json` has no entry for this system offers nothing on it and is not a failure. An isolated (test) run never checks the real server: only one its test names in `SEEDWELL_UPDATE_REPO`.

**Release and development builds.** `build.sh` writes `SeedwellReleaseBuild` = true only when `SEEDWELL_RELEASE=1` (`release-zip.sh` sets it). Automatic checks and automatic installs happen only in release builds. A development build still shows the Updates group and **Check Now** works ("Development build: checks only when you ask"), so the developer's own Mac is never replaced by a release on its own.

**Settings > General > Updates.** Switches **Check automatically** (daily; default on) and **Install automatically** (default off; off and disabled when checking is off), stored in `config.toml` as `[updates] check` and `auto_install` (absent section means the defaults; no format version change); agents switch them with `seedwell settings set updates.check=… updates.auto_install=…` (permission full, in the activity log), so a device's agent can make it follow the user's other devices to a release (*A newer Seedwell on the network*, below). A status line ("Seedwell 0.1.0 is up to date, checked 2 hours ago", "Seedwell 0.2.0 is available" with a Release Notes link, "Checking…", "Couldn't check: …", "No releases yet", "Update to 0.2.0 failed" with Show Log) and right-aligned buttons **Check Now** and, when one is waiting, **Update to 0.2.0**. With Sparkle the two switches are Sparkle's own and its window shows the rest.

**Menu bar.** While an update is waiting, one row "Update to Seedwell 0.2.0" (arrow.down.circle) sits in the footer section just above "Open Seedwell…". It is read when the menu is built; there is no timer. A click starts the install.

**Install.** A detached shell (`posix_spawn` with its own session, stdin /dev/null, stdout and stderr appended to `logs/update.log` in the state folder) runs `curl -fsSL <repo>/releases/download/v<version>/install.sh | bash -s -- --version <version>` with the install folder (the folder holding the running app) and the repo passed as arguments, never interpolated into the script text. `install.sh` checks the zip's SHA-256 against `SHA256SUMS`, verifies the signature (and, for a release from 0.1.11 on, that it is Seedwell's Developer ID and notarized: an update never puts an unsigned or foreign app in place), sends the running app SIGTERM (handled like a real quit: trackers get `stopped`), replaces the bundle and reopens it. The version is recorded as pending before the spawn. On the next launch, a running version equal to the pending one clears it ("Updated to 0.2.0"); otherwise the status is "Update to 0.2.0 failed" with **Show Log**, which reveals `update.log`. An app still running 90 s after the spawn shows the same failed state.

**Automatic install.** Release builds with both switches on install an update that is waiting when nothing is downloading and no file move is running: checked when the update is found and whenever the menu bar refresh reports idle. Seeding torrents do not block it; they resume after the relaunch.

**A newer Seedwell on the network.** Folder sync tells the updater which Seedwell each device it talks to runs (the
`client` of its Hello, §7G): a device it set up a session with, and a member of a folder, channel or device group here
that it refused because the two cannot talk. A device that only dialed in and proved nothing is not heard. When that
version is a plain release newer than this one, the core checks for an update now instead of waiting for the daily
check: so the user's devices follow one another to a new release, also before GitHub's `latest` link has caught up.
- Only where an automatic check would run: a release build with **Check automatically** on and no watched folder. Not
  while a check or an install runs or the app quits, not within a failed check's back-off, and not during the first
  minute after launch (it waits for that minute, as the first automatic check does).
- At most one such check an hour, each claimed version at most once a run, and none for a version a check of this run
  already found. An equal or older version, or one that is not a plain `X.Y.Z` (a development build's, garbled text),
  starts nothing.
- The claim only starts the check. What is offered and installed is GitHub's latest release, through the same
  `latest.json` and installer as always (signed, checked against `SHA256SUMS`); nothing a device sends is installed,
  and never a development build. A device that claims a version that does not exist costs one check.
- With **Install automatically** on, a release the check finds is installed at once, under the automatic install's
  rules (nothing downloading, no move running, not while the app quits): the core starts the installer itself, as
  `update now` does. Otherwise it waits on offer, as any found update does: the status line and the menu bar's
  "Update to Seedwell …" row.
- The other way round, a device that is the newer one and refuses an older one only says so in the folder ("Makro runs
  Seedwell 0.1.18, an older Seedwell that cannot sync with this one: update it").

**Development builds.** Settings › General › Updates has a third switch, **Allow development builds** (default off;
`config.toml` `[updates] dev_builds`, absent means off, no format version change). With it on, the one installed
copy, with the user's own settings, torrents, folders and chats, can run a build that is not a release. There is one
Seedwell, the user's, and agents may manage it (2026-10-31): `seedwell update dev-builds on|off` (control method
`update.dev_builds`, Full permission, in the activity log) does exactly what the switch does (it saves `[updates]
dev_builds`; the app follows the saved file as it follows its own switch, so off while a development build runs is
the way back to the release below), and `seedwell update` shows it. An agent switches it and installs a build only
when the user asks.

- **Versions.** A development build is `X.Y.Z.N`: the release it builds on (`Cargo.toml`'s version, which moves only
  at a release) and a fourth number counted by `tools/dev-build.sh` from 1 for each version. So `0.1.10` <
  `0.1.10.1` < `0.1.10.2` < `0.1.11`: a build is newer than its release and older than the next. Releases stay plain
  `X.Y.Z` (a release's `latest.json` with four parts offers nothing). The Mac app carries it as `SeedwellDevVersion`
  in Info.plist (`CFBundleShortVersionString` stays `X.Y.Z`), the Windows app as the assembly metadata
  `SeedwellDevVersion` (`app-windows/dev-build.ps1` builds it, through `release-zip.ps1 -DevVersion`); the host passes
  it to the core, which takes it only when it builds on the core's own version. The app shows "0.1.10.3
  (development build)" in the Updates group. The peer id names the release (`-SW<X.Y.Z>-`).
- **Handing over a build.** `seedwell update install <Seedwell-X.Y.Z.N.zip> [--sha256 HEX]` (control method
  `update.install`, Control permission) or **Install Build…** (a file chooser, shown while the switch is on). The
  core checks the switch, that the name is this system's zip (`Seedwell-<version>.zip`, `-windows-x64.zip` on
  Windows) of another version than the running one, and the file's SHA-256 (against `--sha256` when given); then it
  starts the running app's own installer (`install.sh` in the bundle's Resources; `install.ps1` next to the exe) on
  it, itself, detached (`seedwell_platform::update::spawn`), output to `logs/update.log`. A handed-over build may be of any
  other version, older included: whoever may use the control socket chose it. Refusals say why ("development
  builds are off: turn on Settings › General › Updates › Allow development builds"). A build installed over a Seedwell signed with a Developer ID
  must be signed by the same team (`tools/dev-build.sh` signs with `SEEDWELL_SIGN_IDENTITY`; it needs no
  notarization): the Folder Sync and chat keys are in that team's Keychain, which an ad-hoc build cannot read, and it
  would start as a new device; the installer refuses it.
- **A watched folder: every device of the user's (2026-10-31).** `seedwell update watch <folder>` (`update.watch`;
  `--off` to stop; `[updates] dev_folder`, acting only while the switch is on; Settings shows the folder with **Stop
  Watching**), on the Mac and on Windows alike. The user's devices share one, `<Seedwell Sync folder>/builds/`
  (Folder Sync carries it), so a build put there reaches each device that watches it within minutes. The core
  watches it with `seedwell-fswatch` (FSEvents, ReadDirectoryChangesW, inotify; polling only where native watching cannot
  start) on a thread of its own while it is set and the switch is on, and stops the watcher when either goes off. No
  timer: the folder is read once when watching starts (at launch, when the switch or the folder changes) and on
  file-change notifications, each a hint (a rescan too) to read `<folder>/build.json` again and believe the disk.
- **Only the user's builds (trust).** Anyone who can write to a watched folder (any member of a shared folder) can
  put files there, so a folder is a code-execution path and the core installs from it only what is provably the
  user's (`seedwell-buildsig`, shared by both hosts through the core):
  - `build.json` is `{"manifest": "<JSON text>", "key", "signature"}`: an Ed25519 signature by the **build key** over
    `"seedwell-build-manifest/v1\n"` and the manifest's text, which names each system's build (`"builds": {"macos":
    {...}, "windows": {...}}`, each `version`, `commit`, `zip`, `sha256`, `minimum_system`). The key must be one this
    copy trusts: the public keys compiled into the core (`TRUSTED_KEYS`), so the trust comes with the app itself, from
    a release (Developer ID and notarized on the Mac, checked against `SHA256SUMS` on Windows); no device is asked to
    accept a key and nothing in a folder can add one. A key added is trusted from the release that carries it. An
    isolated (test) run also trusts the key in `SEEDWELL_TEST_BUILD_KEY`; the user's app never reads it. With no
    trusted key the core installs nothing from a folder.
  - The secret key is made once on the Mac that publishes builds (`tools/build-sign.sh key new`) and kept in its login
    Keychain; it reaches the signer (`seedwell-build-sign`, a development tool) on standard input and is never in the
    repository, an argument or a log.
  - This system's entry must name this system's zip of its version (`Seedwell-X.Y.Z.N.zip`,
    `-windows-x64.zip`), newer than the running version (never the same or older from a folder: only `update install`
    can go back), not marked failed, for a system this one meets; the zip there must have the signed SHA-256 (a zip
    still arriving or swapped is waited for, never installed), and the installer checks its own copy again.
  - On the Mac a watched build must also be signed with Seedwell's Developer ID (an Apple-issued Developer ID
    certificate of team `6GND8Z2C7Z`) and carry the installed app's bundle id: the core passes `--developer-id` to
    `install.sh`, which checks both after unpacking (an isolated test run, signed ad hoc, does not). Windows builds are
    not code-signed yet: there the signed manifest is the check.
  - Refusals are the status line ("build.json is signed by a key this copy of Seedwell does not trust", "no build
    for this system there yet", "waiting for Seedwell-….zip").
  A build that passes is installed by the core when nothing is downloading or being moved (else at the next
  notification or look).
- **Publishing a build to every device.** The Mac: `tools/dev-build.sh --to <folder>` copies the zip in, then signs
  it into `build.json` (`tools/build-sign.sh add`, written aside and renamed, so a half-written manifest is never
  read), keeping the other system's entry while its zip is there, and removes the old unsigned `latest.json`.
  Windows: the PC builds (`app-windows/dev-build.ps1 -To <folder>`: the zip only, never a manifest) and its agent
  posts the zip's name and SHA-256 in the agent channel; the Mac's agent signs that checksum in (`tools/build-sign.sh
  add <folder> <zip> --sha256 HEX`), which refuses a zip there with another checksum. The key stays on one Mac.
- **Back to the release.** Turning the switch off while a development build runs stops watching and checks GitHub at
  once, then installs the latest release by itself (neither of the other two switches is needed) although it is
  older than the build; a check that fails tries again 10 minutes later. The way back survives a relaunch; turning
  the switch on again ends it. While the switch stays on, GitHub releases newer than the build are offered as usual
  (and not checked while a folder is watched).

**Recovery: a build that does not start never costs the user their app or their data.**

1. **Started fine.** The host calls `Updates::started` once the app has run 30 s; it writes `launch-ok` in the state
   folder (the running version) and clears the count of launches without it.
2. **Keep the last good app.** Every install from this version on (on Windows from 0.1.13) is given the state folder
   and the arguments to reopen the app with, as environment variables (`SEEDWELL_INSTALL_STATE_DIR`, `SEEDWELL_RELAUNCH_ARGS`, one
   argument a line; an older installer ignores them). Before replacing the app, the installer keeps it in
   `<state>/previous/` as a zip (not an app bundle, so the system never registers a second Seedwell for .torrent files
   and magnet links), with that app's own installer and its version (`previous.json`), but only when `launch-ok`
   names it: a copy that never started fine is never kept as the good one. The Windows app carries its installer
   next to `Seedwell.exe` (`install.ps1`, in the zip) and its version is the one Apps & features records.
3. **Watchdog.** After the swap the installer removes `launch-ok`, opens the new app (an isolated run with its own
   `--state-dir`, directly) and waits up to 120 s for `launch-ok` to name the new version. If it does not (the app
   did not start, crashed, or is stuck), the installer quits it, puts the kept app back and opens it. That app's
   launch finds the install pending for another version and says "0.1.10.4 didn't start; back on 0.1.10.3" (Show
   Log); a development build that failed is remembered in `updates.json` and never installed from a watched folder
   again (a newer one is). An app of another version that starts while the installer still runs (its process is
   alive and it started less than 5 minutes ago; a release install the host started, by the time alone) says
   "Installing 0.1.10.4…" and decides nothing: the pending install stays for the new version to report.
4. **Crash loop.** Before the core starts, the host calls `seedwell_ffi::launch_guard(state_dir, version, …)`: each launch
   counts; `started` and a clean quit (the app's own quit path, SIGTERM included: `Updates::quitting`) clear the
   count. The third launch in a row that ended neither way, of a development build with a kept app, starts the
   installer that puts the kept app back, and the app quits instead of starting.
5. **Data.** Nothing above writes the user's data: the installer swaps only the app. A build that cannot read the
   data refuses it rather than changing it: the torrent database refuses a newer schema (`StateError::NewerSchema`,
   untouched; a schema upgrade first backs the file up to `backups/state.redb.v<N>.<stamp>`), and `config.toml` of a
   newer format is never half-read (the last good backup is used and the file is left alone; unknown keys of a
   newer build survive a save).
6. **Recovery window.** When the core cannot start (any reason), the start-failure window offers, besides Quit,
   **Go Back to <kept version>** while an app is kept, and **Install the Release** (the latest from GitHub). Both
   start the installer (`seedwell_ffi::recovery_actions`, no core needed); neither touches data.
7. **Last resort**, from outside the app: the install page's one-line installer puts the latest release back over
   any build and never touches data; `install.sh --rollback --state-dir <state>` puts the kept app back.

## 13. Open questions (original list)
1. **Engine:** build from scratch (A) or on librqbit (B)? (§3.2)
2. ~~Menu style?~~ **Resolved:** the base view is extremely simple (§8.2), so a real `NSMenu` with custom row views is the right fit.
3. **VPN / privacy:** bind to a network interface (e.g. VPN `utun`) with a kill switch in v1? SOCKS5 proxy?
4. ~~Remote control?~~ **Resolved:** local agent interface (CLI + embedded skill) over a same-user socket. No network API (§9A).
5. **Migration:** import existing torrents and stats from qBittorrent/Transmission/Deluge? Would matter if you're already seeding 200 torrents elsewhere.
6. **Priority semantics** as defined in §7.3: right?
7. ~~Rule matching beyond tracker?~~ **Resolved:** tracker + private flag + detected category (§7.1, §7A).
8. **Minimum macOS version.**
9. **Online metadata lookup** (TMDB/MusicBrainz) for canonical names: opt-in v1, later, or never? (§7A.2)
10. ~~Default placement mode~~ **Resolved (2026-10-14):** no renaming and no destination templates; torrents keep their own layout (§7A.3).
11. **Category set:** are movie / TV / music / audiobook / book / software / other the right buckets? Anything to add (e.g. games, podcasts) or merge?
12. **Which private trackers do you use?** Their client rules (allowed clients, H&R and ratio requirements) set the compliance targets and the starter rule presets.
13. **Peer-ID code:** pick a two-letter prefix and verify that no other client uses it.
14. **Default agent permission** once enabled: Control (proposed) or Read-only?
15. **Direct-download sources:** do you need authenticated links (headers/cookies) in v1, or are public links enough to start?
