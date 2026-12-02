//! `seedwell sync …`: folder sync (SPEC 7G) through the control socket, and `seedwell relay`.
//!
//! `<folder>` is a folder id, an unambiguous prefix of it (the first group is enough) or the folder's name;
//! the app resolves it (`sync.*` methods), so an ambiguous one is exit 3 with the candidates. Invitation links
//! are secrets: `sync share` and `sync invites` print them (permission full), nothing else does, and
//! `sync join -` reads the link from standard input so it stays out of the shell history.
#![allow(missing_docs)] // variant fields are named after the options they hold

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write as _};

use seedwell_control::human;
use seedwell_control::proto::*;
use seedwell_control::types::*;

use crate::args::{Opts, Usage, parse_rate};
use crate::commands::{CliError, Global, R, ask, connect, json_text, show};

/// A `sync` subcommand.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Cmd {
    /// `sync list`
    #[default]
    List,
    /// `sync status <folder>`
    Status { folder: String },
    /// `sync add <path> [--on-demand]`
    Add { path: String, on_demand: bool },
    /// `sync join <link> [--to <path>] [--on-demand]` (`-` reads the link from standard input)
    Join { key: String, to: Option<String>, on_demand: bool },
    /// `sync mode <folder> full|on-demand [--to <path>] [--free-space]`
    Mode { folder: String, on_demand: bool, to: Option<String>, free_space: bool },
    /// `sync items <folder> [<path>] [--more <cursor>]`: an on-demand folder's items.
    Items { folder: String, path: String, cursor: Option<String> },
    /// `sync fetch <folder> <path> [--wait S | --no-wait]`
    Fetch { folder: String, path: String, wait_s: u64 },
    /// `sync pin <folder> <path>` / `sync unpin <folder> <path>`
    Pin { folder: String, path: String, on: bool },
    /// `sync evict <folder> <path>`
    Evict { folder: String, path: String },
    /// `sync unavailable [<folder>]`
    Unavailable { folder: Option<String> },
    /// `sync share <folder> [--role R|--read-only] [--uses N|unlimited] [--days N|never] [--chat <channel>|new]`
    Share { folder: String, role: Option<String>, uses: Option<u32>, days: Option<u32>, chat: Option<String> },
    /// `sync share-until <folder> <days>|never [--extend]`: `days` 0 = no end; `extend` counts from the current end.
    ShareUntil { folder: String, days: u32, extend: bool },
    /// `sync members <folder>`
    Members { folder: String },
    /// `sync invites <folder>`
    Invites { folder: String },
    /// `sync revoke-invite <folder> <invite-id>`
    RevokeInvite { folder: String, invite: String },
    /// `sync role <folder> <device> owner|admin|read_write|read_only`
    Role { folder: String, device: String, role: String },
    /// `sync remove-device <folder> <device>`
    RemoveDevice { folder: String, device: String },
    /// `sync reshare <folder>`
    Reshare { folder: String },
    /// `sync rename <folder> <name>`
    Rename { folder: String, name: String },
    /// `sync move <folder> <path>`
    Move { folder: String, path: String },
    /// `sync pause <folder>`
    Pause { folder: String },
    /// `sync resume <folder>`
    Resume { folder: String },
    /// `sync rescan <folder>`
    Rescan { folder: String },
    /// `sync delete-everywhere <folder>`: the deletes held there go to every device.
    DeleteEverywhere { folder: String },
    /// `sync restore <folder>`: the files whose deletes are held there are downloaded again.
    Restore { folder: String },
    /// `sync lan-only <folder> on|off`
    LanOnly { folder: String, on: bool },
    /// `sync read-only <folder> on|off|status` (`on`: `None` for status)
    ReadOnly { folder: String, on: Option<bool> },
    /// `sync conflicts <folder>`
    Conflicts { folder: String },
    /// `sync resolve <folder> <copy> --keep original|copy|both`
    Resolve { folder: String, copy: String, keep: String },
    /// `sync address <folder> <host:port>`
    Address { folder: String, address: String },
    /// `sync remove <folder> [--delete-files] [-y]`
    Remove { folder: String, delete_files: bool, yes: bool },
    /// `sync remove-confirm <token>`
    RemoveConfirm { token: String },
    /// `sync settings`: read them.
    Settings,
    /// `sync settings --device-name N ...`: change them.
    SetSettings(SyncSettingsParams),
}

/// The one-line usage.
/// What `sync mode` did, as it happened: a folder whose files are here stays as it is when it becomes on demand; one
/// switched to full has its files back in place, and only files that were online only are fetched.
fn mode_words(d: &SyncFolderDto, free_space: bool) -> String {
    let pc = seedwell_platform::computer!();
    if d.on_demand {
        let moved = if free_space { format!(" Its files moved to this {pc}'s cache.") } else { String::new() };
        format!("{} is on demand: every file stays listed, and only what you fetch or pin is on this {pc}.{moved}", d.name)
    } else if d.on_demand_others {
        format!(
            "{} is on demand for your devices that don't have its files: those that get it through On all my devices list every file and download it when it is opened (with On all my devices off, nothing changes until it is on; a device that joins with a link chooses for itself). This {pc} keeps every file where it is, in {}.",
            d.name, d.path
        )
    } else {
        match d.fetching {
            Some(0) => format!("{} is full again, at {}: its files are back in place.", d.name, d.path),
            Some(1) => format!("{} is full again, at {}: its files are back in place, and 1 file that was online only is on its way to this {pc}.", d.name, d.path),
            Some(n) => format!("{} is full again, at {}: its files are back in place, and {n} files that were online only are on their way to this {pc}.", d.name, d.path),
            None => format!("{} is full, at {}: every file is on this {pc}.", d.name, d.path),
        }
    }
}

pub const USAGE: &str = "usage: seedwell sync list | status <folder> | add <path> [--on-demand] | join <link> [--to <path>] [--on-demand] | mode <folder> full|on-demand [--to <path>] [--free-space] | items <folder> [<path>] | fetch <folder> <path> [--wait S|--no-wait] | pin <folder> <path> | unpin <folder> <path> | evict <folder> <path> | unavailable [<folder>] | share <folder> [--role read_write|read_only|admin|owner|--read-only] [--uses N|unlimited] [--days N|never] [--chat <channel>|new] | share-until <folder> <days>|never [--extend] | members <folder> | invites <folder> | revoke-invite <folder> <invite-id> | role <folder> <device> owner|admin|read_write|read_only | remove-device <folder> <device> | reshare <folder> | rename <folder> <name> | move <folder> <path> | pause <folder> | resume <folder> | rescan <folder> | delete-everywhere <folder> | restore <folder> | lan-only <folder> on|off | read-only <folder> on|off|status | conflicts <folder> | resolve <folder> <copy> --keep original|copy|both | address <folder> <host:port> | remove <folder> [--delete-files] [-y] | remove-confirm <token> | settings [--device-name N] [--user-name N] [--port N] [--lan on|off] [--dht on|off] [--relay-own on|off] [--relay-everyone on|off] [--up R] [--down R] [--default-location PATH]";

fn on_off(v: Option<String>, name: &str) -> Result<Option<bool>, Usage> {
    match v.as_deref() {
        None => Ok(None),
        Some("on" | "yes" | "true") => Ok(Some(true)),
        Some("off" | "no" | "false") => Ok(Some(false)),
        Some(x) => Err(Usage(format!("{name} is on or off, not `{x}`"))),
    }
}

fn args(o: Opts, n: usize, usage: &str) -> Result<Vec<String>, Usage> {
    let pos = o.finish()?;
    if pos.len() != n {
        return Err(Usage(format!("usage: seedwell sync {usage}")));
    }
    Ok(pos)
}

/// Words after `sync`.
pub fn parse(args_in: Vec<String>) -> Result<Cmd, Usage> {
    let mut it = args_in.into_iter();
    let sub = it.next().ok_or_else(|| Usage(USAGE.into()))?;
    let mut o = Opts::new(it.collect());
    let one = |o: Opts, usage: &str| -> Result<String, Usage> { Ok(args(o, 1, usage)?.remove(0)) };
    Ok(match sub.as_str() {
        "list" | "ls" => {
            args(o, 0, "list")?;
            Cmd::List
        }
        "status" | "info" => Cmd::Status { folder: one(o, "status <folder>")? },
        "add" => {
            let on_demand = o.flag(&["--on-demand"]);
            Cmd::Add { path: one(o, "add <path> [--on-demand]")?, on_demand }
        }
        "join" => {
            let to = o.value(&["--to"])?;
            let on_demand = o.flag(&["--on-demand"]);
            Cmd::Join { key: one(o, "join <link> [--to <path>] [--on-demand]   (- reads the link from standard input)")?, to, on_demand }
        }
        "mode" => {
            let to = o.value(&["--to"])?;
            let free_space = o.flag(&["--free-space"]);
            let mut p = args(o, 2, "mode <folder> full|on-demand [--to <path>] [--free-space]")?;
            let on_demand = match p.remove(1).as_str() {
                "on-demand" | "on_demand" | "ondemand" => true,
                "full" => false,
                x => return Err(Usage(format!("the mode is full or on-demand, not `{x}`"))),
            };
            if free_space && !on_demand {
                return Err(Usage("--free-space goes with on-demand only".into()));
            }
            Cmd::Mode { folder: p.remove(0), on_demand, to, free_space }
        }
        "items" | "files" => {
            let cursor = o.value(&["--more"])?;
            let mut p = o.finish()?;
            if p.is_empty() || p.len() > 2 {
                return Err(Usage("usage: seedwell sync items <folder> [<path>] [--more <cursor>]".into()));
            }
            let path = if p.len() == 2 { p.remove(1) } else { String::new() };
            Cmd::Items { folder: p.remove(0), path: in_folder(&path), cursor }
        }
        "fetch" | "download" => {
            let no_wait = o.flag(&["--no-wait"]);
            let wait = o.number::<u64>(&["--wait"])?;
            let mut p = args(o, 2, "fetch <folder> <path> [--wait S|--no-wait]")?;
            let wait_s = if no_wait { 0 } else { wait.unwrap_or(600).min(3600) };
            Cmd::Fetch { path: in_folder(&p.remove(1)), folder: p.remove(0), wait_s }
        }
        "pin" | "keep" | "unpin" => {
            let on = sub != "unpin";
            let mut p = args(o, 2, if on { "pin <folder> <path>   (/ = the whole folder)" } else { "unpin <folder> <path>" })?;
            Cmd::Pin { path: in_folder(&p.remove(1)), folder: p.remove(0), on }
        }
        "unavailable" => {
            let mut p = o.finish()?;
            if p.len() > 1 {
                return Err(Usage("usage: seedwell sync unavailable [<folder>]".into()));
            }
            Cmd::Unavailable { folder: p.pop() }
        }
        "evict" | "remove-download" => {
            let mut p = args(o, 2, "evict <folder> <path>   (/ = the whole folder)")?;
            Cmd::Evict { path: in_folder(&p.remove(1)), folder: p.remove(0) }
        }
        "share" | "invite" => {
            let mut role = o.value(&["--role"])?;
            if let Some(r) = &role
                && !matches!(r.as_str(), "read_write" | "read-write" | "rw" | "read_only" | "read-only" | "ro" | "admin" | "owner")
            {
                return Err(Usage(format!("--role is read_write, read_only, admin or owner, not `{r}`")));
            }
            // --read-only: the same as --role read_only.
            if o.flag(&["--read-only"]) {
                if role.as_deref().is_some_and(|r| !matches!(r, "read_only" | "read-only" | "ro")) {
                    return Err(Usage("--read-only and --role say different roles: give one".into()));
                }
                role = Some("read_only".into());
            }
            let uses = match o.value(&["--uses"])?.as_deref() {
                None => None,
                Some("unlimited" | "any") => Some(0),
                Some(n) => Some(n.parse::<u32>().ok().filter(|n| (1..=1000).contains(n)).ok_or_else(|| Usage(format!("--uses is 1 to 1000 or unlimited, not `{n}`")))?),
            };
            let days = match o.value(&["--days"])?.as_deref() {
                None => None,
                Some("never" | "unlimited") => Some(0),
                Some(n) => Some(n.parse::<u32>().ok().filter(|n| *n >= 1).ok_or_else(|| Usage(format!("--days is a number of days or never, not `{n}`")))?),
            };
            let chat = o.value(&["--chat", "--channel"])?;
            Cmd::Share { folder: one(o, "share <folder> [--role R|--read-only] [--uses N|unlimited] [--days N|never] [--chat <channel>|new]")?, role, uses, days, chat }
        }
        "share-until" | "shared-until" => {
            let extend = o.flag(&["--extend"]);
            let mut p = args(o, 2, "share-until <folder> <days>|never [--extend]")?;
            let days = match p.remove(1).as_str() {
                "never" | "no-end" if !extend => 0,
                n => n.parse::<u32>().ok().filter(|n| (1..=36_500).contains(n)).ok_or_else(|| {
                    Usage(format!("share-until takes a number of days{}, not `{n}`", if extend { "" } else { " or never" }))
                })?,
            };
            Cmd::ShareUntil { folder: p.remove(0), days, extend }
        }
        "members" | "devices" => Cmd::Members { folder: one(o, "members <folder>")? },
        "invites" | "links" => Cmd::Invites { folder: one(o, "invites <folder>")? },
        "revoke-invite" | "revoke" => {
            let mut p = args(o, 2, "revoke-invite <folder> <invite-id>")?;
            Cmd::RevokeInvite { invite: p.remove(1), folder: p.remove(0) }
        }
        "role" | "set-role" => {
            let mut p = args(o, 3, "role <folder> <device> owner|admin|read_write|read_only")?;
            let role = p.remove(2);
            if !matches!(role.as_str(), "owner" | "admin" | "read_write" | "read-write" | "rw" | "read_only" | "read-only" | "ro") {
                return Err(Usage(format!("the role is owner, admin, read_write or read_only, not `{role}`")));
            }
            Cmd::Role { device: p.remove(1), folder: p.remove(0), role }
        }
        "remove-device" => {
            let mut p = args(o, 2, "remove-device <folder> <device>")?;
            Cmd::RemoveDevice { device: p.remove(1), folder: p.remove(0) }
        }
        "reshare" | "share-again" => Cmd::Reshare { folder: one(o, "reshare <folder>")? },
        "rename" => {
            let mut p = args(o, 2, "rename <folder> <name>")?;
            Cmd::Rename { name: p.remove(1), folder: p.remove(0) }
        }
        "move" => {
            let mut p = args(o, 2, "move <folder> <path>")?;
            Cmd::Move { path: p.remove(1), folder: p.remove(0) }
        }
        "pause" => Cmd::Pause { folder: one(o, "pause <folder>")? },
        "resume" => Cmd::Resume { folder: one(o, "resume <folder>")? },
        "rescan" | "scan" => Cmd::Rescan { folder: one(o, "rescan <folder>")? },
        "delete-everywhere" => Cmd::DeleteEverywhere { folder: one(o, "delete-everywhere <folder>")? },
        "restore" => Cmd::Restore { folder: one(o, "restore <folder>")? },
        "lan-only" | "lan_only" => {
            let mut p = args(o, 2, "lan-only <folder> on|off")?;
            let on = match p.remove(1).as_str() {
                "on" | "yes" | "true" => true,
                "off" | "no" | "false" => false,
                x => return Err(Usage(format!("lan-only is on or off, not `{x}`"))),
            };
            Cmd::LanOnly { folder: p.remove(0), on }
        }
        "read-only" | "read_only" => {
            let mut p = args(o, 2, "read-only <folder> on|off|status")?;
            let on = match p.remove(1).as_str() {
                "on" | "yes" | "true" => Some(true),
                "off" | "no" | "false" => Some(false),
                "status" => None,
                x => return Err(Usage(format!("read-only is on, off or status, not `{x}`"))),
            };
            Cmd::ReadOnly { folder: p.remove(0), on }
        }
        "conflicts" => Cmd::Conflicts { folder: one(o, "conflicts <folder>")? },
        "resolve" => {
            let keep = o.value(&["--keep"])?.ok_or_else(|| Usage("usage: seedwell sync resolve <folder> <copy> --keep original|copy|both".into()))?;
            if !matches!(keep.as_str(), "original" | "copy" | "both") {
                return Err(Usage(format!("--keep is original, copy or both, not `{keep}`")));
            }
            let mut p = args(o, 2, "resolve <folder> <copy> --keep original|copy|both")?;
            Cmd::Resolve { copy: p.remove(1), folder: p.remove(0), keep }
        }
        "address" | "add-address" => {
            let mut p = args(o, 2, "address <folder> <host:port>")?;
            Cmd::Address { address: p.remove(1), folder: p.remove(0) }
        }
        "remove" | "rm" => {
            let delete_files = o.flag(&["--delete-files", "--delete"]);
            let yes = o.flag(&["-y", "--yes"]);
            Cmd::Remove { folder: one(o, "remove <folder> [--delete-files] [-y]")?, delete_files, yes }
        }
        "remove-confirm" => Cmd::RemoveConfirm { token: one(o, "remove-confirm <token>")? },
        "settings" => {
            let p = SyncSettingsParams {
                device_name: o.value(&["--device-name", "--name"])?,
                user_name: o.value(&["--user-name"])?,
                port: o.number::<u16>(&["--port"])?,
                lan_discovery: on_off(o.value(&["--lan"])?, "--lan")?,
                dht_discovery: on_off(o.value(&["--dht", "--internet"])?, "--dht")?,
                relay_own_devices: on_off(o.value(&["--relay-own"])?, "--relay-own")?,
                relay_everyone: on_off(o.value(&["--relay-everyone"])?, "--relay-everyone")?,
                up_limit: o.value(&["--up"])?.map(|v| parse_rate(&v)).transpose()?,
                down_limit: o.value(&["--down"])?.map(|v| parse_rate(&v)).transpose()?,
                default_location: o.value(&["--default-location"])?,
            };
            args(o, 0, "settings [--device-name N] [--user-name N] [--port N] [--lan on|off] [--dht on|off] [--relay-own on|off] [--relay-everyone on|off] [--up R] [--down R] [--default-location PATH]")?;
            if p.is_empty() { Cmd::Settings } else { Cmd::SetSettings(p) }
        }
        other => return Err(Usage(format!("unknown sync command `{other}`. {USAGE}"))),
    })
}

/// A path in a folder as the protocol has it: `/` between names, none at either end (`/` or `.` alone is the folder).
fn in_folder(p: &str) -> String {
    let p = p.trim().trim_matches('/');
    if p == "." { String::new() } else { p.to_owned() }
}

/// A path as the app needs it: `~/…` stays (the app expands it), anything else is made absolute against the
/// current folder (the app does not know where the CLI runs).
fn abs(p: &str) -> R<String> {
    if p == "~" || p.starts_with("~/") {
        return Ok(p.to_owned());
    }
    std::path::absolute(p).map(|a| a.display().to_string()).map_err(|e| CliError::plain(2, format!("{p}: {e}")))
}

/// The link from standard input, for `sync join -`.
fn key_from_stdin() -> R<String> {
    if std::io::stdin().is_terminal() {
        eprint!("Folder link: ");
        let _ = std::io::stderr().flush();
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| CliError::plain(1, format!("cannot read the link: {e}")))?;
    let k = crate::chat::without_bom(line.trim()).trim().to_owned();
    if k.is_empty() {
        return Err(CliError::plain(2, "no link given on standard input"));
    }
    Ok(k)
}

fn folder(folder: String) -> SyncFolderParams {
    SyncFolderParams { folder }
}

/// Run a `sync` command.
pub async fn run(cmd: Cmd, g: &Global) -> R {
    let mut c = connect(g).await?;
    match cmd {
        Cmd::List => {
            let (raw, l): (_, SyncListDto) = ask(&mut c, Request::SyncList(Empty {})).await?;
            show(g, &raw, || list(&l));
        }
        Cmd::Status { folder: f } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncStatus(folder(f))).await?;
            show(g, &raw, || status(&d));
        }
        Cmd::Add { path, on_demand } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncAdd(SyncAddParams { path: abs(&path)?, on_demand })).await?;
            show(g, &raw, || format!(concat!("Sharing {} from {} (this ", seedwell_platform::computer!(), " is its owner).\nInvite another device: seedwell sync share {}"), d.name, d.path, first_group(&d.id)));
        }
        Cmd::Mode { folder: f, on_demand, to, free_space } => {
            let path = to.as_deref().map(abs).transpose()?;
            let mode = if on_demand { "on_demand" } else { "full" }.to_string();
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncSetMode(SyncModeParams { folder: f, mode, path, free_space })).await?;
            show(g, &raw, || mode_words(&d, free_space));
        }
        Cmd::Items { folder: f, path, cursor } => {
            let p = SyncItemsParams { folder: f, item: None, path: Some(path), cursor, limit: Some(1000) };
            let (raw, d): (_, SyncItemsDto) = ask(&mut c, Request::SyncItems(p)).await?;
            show(g, &raw, || items(&d));
        }
        Cmd::Fetch { folder: f, path, wait_s } => {
            let p = SyncFetchParams { folder: f, item: None, path: Some(path.clone()), wait_s: Some(wait_s) };
            let (raw, d): (_, SyncFetchDto) = ask(&mut c, Request::SyncFetch(p)).await?;
            show(g, &raw, || match &d.local_path {
                Some(at) => format!("{} is on this {} ({}).", shown(&path), seedwell_platform::computer!(), at),
                None if wait_s == 0 => format!("Fetching {}.", shown(&path)),
                None => format!("Fetching {}: {} of {} so far.", shown(&path), human::bytes(d.done), human::bytes(d.total)),
            });
        }
        Cmd::Pin { folder: f, path, on } => {
            let p = SyncItemParams { folder: f, item: None, path: Some(path.clone()) };
            let r = if on { Request::SyncPin(p) } else { Request::SyncUnpin(p) };
            let (raw, _d): (_, SyncHostDto) = ask(&mut c, r).await?;
            show(g, &raw, || {
                if on {
                    format!("{} stays on this {}: what is not here yet is on its way, and new files there come too.", shown(&path), seedwell_platform::computer!())
                } else {
                    format!("{} is no longer kept on this {}; what is here stays (seedwell sync evict frees it).", shown(&path), seedwell_platform::computer!())
                }
            });
        }
        Cmd::Unavailable { folder } => {
            let (raw, d): (_, SyncUnavailableDto) = ask(&mut c, Request::SyncUnavailable(SyncUnavailableParams { folder })).await?;
            show(g, &raw, || {
                if d.folders.is_empty() {
                    return "No file is unavailable.".to_string();
                }
                let mut t = String::new();
                for f in &d.folders {
                    t.push_str(&format!("{}: {} file(s) unavailable (no device has them right now):\n", f.name, f.files.len()));
                    for x in &f.files {
                        t.push_str(&format!("  {} ({})\n", x.path, human::bytes(x.size)));
                    }
                }
                t.push_str("Each can be deleted like any file, on a device where the folder is on demand (in the Finder).");
                t
            });
        }
        Cmd::Evict { folder: f, path } => {
            let (raw, d): (_, SyncEvictDto) = ask(&mut c, Request::SyncEvict(SyncItemParams { folder: f, item: None, path: Some(path.clone()) })).await?;
            show(g, &raw, || {
                let mut t = format!("Removed the download of {} files ({}) in {}; they stay listed, online only.", d.files, human::bytes(d.bytes), shown(&path));
                for k in &d.kept_why {
                    t.push_str(&format!("\nKept {}: {}", k.path, k.error));
                }
                for f in &d.failed {
                    t.push_str(&format!("\nCould not free {}: {}", f.path, f.error));
                }
                t
            });
        }
        Cmd::Join { key, to, on_demand } => {
            let key = if key == "-" { key_from_stdin()? } else { key };
            let path = to.as_deref().map(abs).transpose()?;
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncJoin(SyncJoinParams { key_or_link: key, path, on_demand })).await?;
            show(g, &raw, || {
                let mut t = match d.role.as_deref() {
                    Some(r) => format!("Joined {} at {} ({}).", d.name, d.path, role(r)),
                    None => format!("Joining {} at {}: it starts once one of the folder's owners or admins is online.", d.name, d.path),
                };
                if let Some(p) = &d.progress {
                    t.push_str(&format!("\n{p} (seedwell sync status {} shows how it goes)", first_group(&d.id)));
                }
                if let Some(ch) = &d.channel_id {
                    t.push_str(&format!("\nIts channel ({}) is in `seedwell chat list`.", first_group(ch)));
                }
                t
            });
        }
        Cmd::Share { folder: f, role: r, uses, days, chat } => {
            let (raw, i): (_, SyncInviteDto) = ask(&mut c, Request::SyncShare(SyncShareParams { folder: f, role: r, uses, days, chat })).await?;
            show(g, &raw, || invite(&i));
        }
        Cmd::ShareUntil { folder: f, days, extend } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncSetShareUntil(SyncShareUntilParams { folder: f, days, extend })).await?;
            show(g, &raw, || match d.share_until {
                Some(t) => format!("{} is {}; after that only its owners sync.", d.name, shared_until(t)),
                None => format!("{} is shared with no end.", d.name),
            });
        }
        Cmd::Members { folder: f } => {
            let (raw, m): (_, SyncMembersDto) = ask(&mut c, Request::SyncMembers(folder(f))).await?;
            show(g, &raw, || members(&m));
        }
        Cmd::Invites { folder: f } => {
            let (raw, l): (_, SyncInvitesDto) = ask(&mut c, Request::SyncInvites(folder(f))).await?;
            show(g, &raw, || invites(&l));
        }
        Cmd::RevokeInvite { folder: f, invite: i } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncRevokeInvite(SyncRevokeInviteParams { folder: f, invite: i })).await?;
            show(g, &raw, || format!("The link admits nobody from now on ({}).", d.name));
        }
        Cmd::Role { folder: f, device, role: r } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncSetRole(SyncSetRoleParams { folder: f, device: device.clone(), role: r.clone() })).await?;
            show(g, &raw, || format!("{device} is now {} in {}.", role(&r.replace('-', "_")), d.name));
        }
        Cmd::RemoveDevice { folder: f, device } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncRemoveDevice(SyncDeviceParams { folder: f, device: device.clone() })).await?;
            show(g, &raw, || format!("{device} is out of {}; it keeps the files it has.", d.name));
        }
        Cmd::Reshare { folder: f } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncReshare(folder(f))).await?;
            show(g, &raw, || {
                format!(
                    concat!(
                        "{} is a new folder now ({}), owned by this ",
                        seedwell_platform::computer!(),
                        ", its files where they were: {}. The old folder is left. Make a link for it with `seedwell sync share {}`."
                    ),
                    d.name,
                    first_group(&d.id),
                    d.path,
                    first_group(&d.id)
                )
            });
        }
        Cmd::Rename { folder: f, name } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncRename(SyncRenameParams { folder: f, name })).await?;
            show(g, &raw, || format!("Renamed: {} is now {}.", first_group(&d.id), d.path));
        }
        Cmd::Move { folder: f, path } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncMove(SyncMoveParams { folder: f, path: abs(&path)? })).await?;
            show(g, &raw, || format!("Moved {} to {}.", d.name, d.path));
        }
        Cmd::Pause { folder: f } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncPause(folder(f))).await?;
            show(g, &raw, || format!("Paused {}.", d.name));
        }
        Cmd::Resume { folder: f } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncResume(folder(f))).await?;
            show(g, &raw, || format!("Resumed {}.", d.name));
        }
        Cmd::Rescan { folder: f } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncRescan(folder(f))).await?;
            show(g, &raw, || format!("Scanning {} now.", d.name));
        }
        Cmd::DeleteEverywhere { folder: f } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncConfirmDeletes(folder(f))).await?;
            show(g, &raw, || format!("The deletes held in {} go to every device now.", d.name));
        }
        Cmd::Restore { folder: f } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncRestoreDeleted(folder(f))).await?;
            show(g, &raw, || d.restored.as_ref().map_or_else(|| format!("Restoring the files deleted in {}.", d.name), |r| r.text.clone()));
        }
        Cmd::LanOnly { folder: f, on } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncSetLanOnly(SyncLanOnlyParams { folder: f, lan_only: on })).await?;
            show(g, &raw, || if on { format!("{} now syncs only with devices on the local network.", d.name) } else { format!("{} syncs with devices everywhere again.", d.name) });
        }
        Cmd::ReadOnly { folder: f, on } => {
            let req = match on {
                Some(on) => Request::SyncSetReadOnly(SyncReadOnlyParams { folder: f, read_only: on }),
                None => Request::SyncReadOnly(folder(f)),
            };
            let (raw, d): (_, SyncReadOnlyDto) = ask(&mut c, req).await?;
            show(g, &raw, || read_only_text(&d));
        }
        Cmd::Conflicts { folder: f } => {
            let (raw, l): (_, SyncConflictsDto) = ask(&mut c, Request::SyncConflicts(folder(f))).await?;
            show(g, &raw, || conflicts(&l));
        }
        Cmd::Resolve { folder: f, copy, keep } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncResolve(SyncResolveParams { folder: f, copy, keep: keep.clone() })).await?;
            show(g, &raw, || format!("Resolved in {} (kept {keep}); the other version is in the folder's archive.", d.name));
        }
        Cmd::Address { folder: f, address } => {
            let (raw, d): (_, SyncFolderDto) = ask(&mut c, Request::SyncAddAddress(SyncAddAddressParams { folder: f, address: address.clone() })).await?;
            show(g, &raw, || format!("{} will try {address}.", d.name));
        }
        Cmd::Remove { folder: f, delete_files, yes } => remove(g, c, f, delete_files, yes).await?,
        Cmd::RemoveConfirm { token } => {
            let (raw, r): (_, SyncRemovedDto) = ask(&mut c, Request::SyncRemoveConfirm(RemoveConfirmParams { token })).await?;
            show(g, &raw, || removed(&r));
        }
        Cmd::Settings => {
            let (raw, s): (_, SyncSettingsDto) = ask(&mut c, Request::SyncSettings(Empty {})).await?;
            show(g, &raw, || settings(&s));
        }
        Cmd::SetSettings(p) => {
            let mut p = p;
            if let Some(loc) = p.default_location.take() {
                p.default_location = Some(if loc.trim().is_empty() { loc } else { abs(&loc)? });
            }
            let (raw, s): (_, SyncSettingsDto) = ask(&mut c, Request::SyncSetSettings(p)).await?;
            show(g, &raw, || settings(&s));
        }
    }
    Ok(())
}

async fn remove(g: &Global, mut c: seedwell_control::Client, f: String, delete_files: bool, yes: bool) -> R {
    let (raw, plan): (_, SyncRemovePlanDto) = ask(&mut c, Request::SyncRemove(SyncRemoveParams { folder: f, delete_files })).await?;
    if !yes {
        if g.json {
            println!("{}", json_text(&raw, true));
            eprintln!("seedwell: nothing removed yet; confirm within {} s with `seedwell sync remove-confirm <token>` or repeat with --yes", plan.expires_in_secs);
            return Ok(());
        }
        println!("{}", plan.summary);
        if !std::io::stdin().is_terminal() {
            return Err(CliError::plain(1, "not removing: no terminal to ask on; repeat with --yes to confirm"));
        }
        print!("Proceed? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Cancelled; nothing was removed.");
            return Ok(());
        }
    }
    let (raw, r): (_, SyncRemovedDto) = ask(&mut c, Request::SyncRemoveConfirm(RemoveConfirmParams { token: plan.token })).await?;
    show(g, &raw, || removed(&r));
    Ok(())
}

/// `seedwell relay` arguments.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RelayArgs {
    /// `--port` (default [`RELAY_PORT`]; 0 = any).
    pub port: Option<u16>,
    /// `--bind` (default all interfaces).
    pub bind: Option<String>,
    /// `--key-file`: where the relay's key is kept (its id is part of its address, so it must persist).
    pub key_file: Option<String>,
}

/// The relay's port unless `--port` says otherwise.
pub const RELAY_PORT: u16 = 22067;

/// `seedwell relay [--port N] [--bind ADDR] [--key-file PATH]`: a self-hosted relay for folder sync (SPEC 7G.3).
pub fn parse_relay(args_in: Vec<String>) -> Result<RelayArgs, Usage> {
    let mut o = Opts::new(args_in);
    let a = RelayArgs { port: o.number::<u16>(&["--port", "-p"])?, bind: o.value(&["--bind"])?, key_file: o.value(&["--key-file"])? };
    let pos = o.finish()?;
    if let Some(x) = pos.first() {
        return Err(Usage(format!("unexpected argument `{x}`; usage: seedwell relay [--port N] [--bind ADDR] [--key-file PATH]")));
    }
    Ok(a)
}

/// Where the relay keeps its key by default: in Seedwell's state folder.
#[cfg(feature = "daemon")]
fn default_relay_key_file() -> R<std::path::PathBuf> {
    let dir = seedwell_platform::dirs::state_dir().ok_or_else(|| CliError::plain(1, "no home folder is set; give --key-file"))?;
    Ok(dir.join("relay.key"))
}

/// The relay's key: read from `path`, or made on first start and written there (0600).
#[cfg(feature = "daemon")]
fn relay_key(path: &std::path::Path) -> R<seedwell_sync_proto::device::DeviceKey> {
    use seedwell_sync_net::secrets::{FileSecrets, SecretStore};
    use seedwell_sync_proto::device::DeviceKey;
    let fail = |e: &dyn std::fmt::Display| CliError::plain(1, format!("relay key {}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| fail(&e))?;
    }
    let store = FileSecrets::new(path.to_path_buf());
    if let Some(pkcs8) = store.get("relay").map_err(|e| fail(&e))? {
        return DeviceKey::from_pkcs8(&pkcs8).map_err(|e| fail(&format!("{e:?}")));
    }
    // The system's random source (there is no /dev/urandom on Windows).
    let k = DeviceKey::generate_system().map_err(|e| fail(&format!("{e:?}")))?;
    store.put("relay", &k.to_pkcs8()).map_err(|e| fail(&e))?;
    Ok(k)
}

/// Run the relay until SIGINT or SIGTERM. It prints one line when it listens:
/// `seedwell relay ready address=relay://<ip:port>#<relay id> pid=<pid>`.
#[cfg(feature = "daemon")]
pub async fn relay(a: RelayArgs) -> R {
    use seedwell_sync_net::RelayOptions;
    let key_file = match &a.key_file {
        Some(k) => std::path::PathBuf::from(k),
        None => default_relay_key_file()?,
    };
    let key = relay_key(&key_file)?;
    let bind: std::net::IpAddr = match a.bind.as_deref() {
        None => std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        Some(b) => b.parse().map_err(|_| CliError::from(Usage(format!("--bind expects an IP address, got `{b}`"))))?,
    };
    let port = a.port.unwrap_or(RELAY_PORT);
    // `--bind ::` takes IPv4 too, on every system (Windows' default for `[::]` is IPv6 only).
    let listener = seedwell_platform::net::listen_tcp(std::net::SocketAddr::new(bind, port)).map_err(|e| CliError::plain(1, format!("cannot listen on {bind}:{port}: {e}")))?;
    let local = listener.local_addr().map_err(|e| CliError::plain(1, e.to_string()))?;
    let opts = RelayOptions::new(key);
    println!("seedwell relay ready address={} pid={}", opts.url(&local.to_string()), std::process::id());
    let _ = std::io::stdout().flush();
    let mut stop = seedwell_platform::signal::Shutdown::new().map_err(|e| CliError::plain(1, e.to_string()))?;
    tokio::select! {
        _ = seedwell_sync_net::run_relay(listener, opts) => {}
        _ = stop.recv() => {}
    }
    eprintln!("seedwell relay: stopped");
    Ok(())
}

/// Built without the daemon (the thin client): no relay.
#[cfg(not(feature = "daemon"))]
pub async fn relay(_a: RelayArgs) -> R {
    Err(CliError::plain(1, "the sync relay is not available in this build (built without the `daemon` feature)"))
}

// ----------------------------------------------------------------------------- text

fn first_group(id: &str) -> &str {
    id.split('-').next().unwrap_or(id)
}

fn access(a: &str) -> &'static str {
    match a {
        "read_write" => "Read & write",
        "read_only" => "Read only",
        _ => "Encrypted",
    }
}

fn role(r: &str) -> &'static str {
    match r {
        "owner" => "Owner",
        "admin" => "Admin",
        "read_write" | "rw" => "Read & write",
        "read_only" | "ro" => "Read only",
        _ => "?",
    }
}

/// `shared until 2026-11-01 (in 6d 23h)`, or `no longer shared (since 2026-11-01)`.
fn shared_until(t: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if t >= now { format!("shared until {} ({})", human::date(t), when(t)) } else { format!("no longer shared (since {})", human::date(t)) }
}

/// When a link expires, from now: `in 6 days`.
fn when(t: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if t > now { format!("in {}", human::duration(t - now)) } else { "now".into() }
}

fn ago(t: Option<u64>) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    match t {
        None => "never".into(),
        Some(t) if t <= now => format!("{} ago", human::duration(now - t)),
        Some(_) => "just now".into(),
    }
}

/// `sync list`.
pub fn list(l: &SyncListDto) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        concat!("This ", seedwell_platform::computer!(), ": {}  (device {})  port {}{}"),
        l.device_name,
        first_group(&l.device_id),
        l.port,
        l.external_port.map(|p| format!(", router port {p}")).unwrap_or_default()
    );
    if l.folders.is_empty() {
        let _ = write!(o, "No synced folders. Share one with `seedwell sync add <path>` or join one with `seedwell sync join <link>`.");
        return o;
    }
    let _ = writeln!(o, "\n{:<8} {:<20} {:<13} {:>10} {:>7}  NAME / PATH", "FOLDER", "STATE", "ROLE", "TO FETCH", "DEVICES");
    for f in &l.folders {
        let _ = writeln!(
            o,
            "{:<8} {:<20} {:<13} {:>10} {:>3}/{:<3}  {}  {}",
            first_group(&f.id),
            f.state,
            f.role.as_deref().map_or("joining", role),
            if f.need_bytes > 0 || f.need_files > 0 { human::bytes(f.need_bytes) } else { "-".into() },
            f.connected,
            f.members,
            f.name,
            f.path
        );
        if let Some(t) = f.share_until {
            let _ = writeln!(o, "{:<8} {}", "", shared_until(t));
        }
        join_lines(&mut o, &format!("{:<9}", ""), f.progress.as_deref(), f.problem.as_deref(), &[]);
        if let Some(h) = &f.deletes_held {
            let _ = writeln!(o, "{:<8} {} (seedwell sync status {})", "", h.text, first_group(&f.id));
        }
        away_lines(&mut o, &format!("{:<9}", ""), "sync", &f.id, f.waiting.as_deref(), &f.gone, f.can_reshare);
        if !f.join_attempts.is_empty() {
            let _ = writeln!(o, "{:<8} {} refused join attempt(s): seedwell sync status {}", "", f.join_attempts.len(), first_group(&f.id));
        }
    }
    if !l.devices.is_empty() {
        let _ = writeln!(o, "\nCONNECTED DEVICES");
        for d in &l.devices {
            let _ = writeln!(o, "  {:<7}  {}  ({}, {} via {}, {} folders)", first_group(&d.id), d.name, d.client, d.address, d.via, d.folders.len());
        }
    }
    if !l.offline_devices.is_empty() {
        let _ = writeln!(o, "\nNOT CONNECTED");
        for d in &l.offline_devices {
            let seen = d.last_seen_at.map_or_else(|| "never connected here".to_owned(), |t| format!("last seen {}", ago(Some(t))));
            let why = d.last_problem.as_deref().map(|p| format!("; {p}")).unwrap_or_default();
            let name = if d.name.is_empty() { "(name not known)" } else { d.name.as_str() };
            let _ = writeln!(o, "  {:<7}  {}  ({seen}{why})", first_group(&d.id), name);
        }
    }
    o.trim_end().to_owned()
}

/// A folder's or channel's devices that are away (`indent` before each line): whom it waits for, the gone devices an
/// owner may remove (with the command), and whether a folder may be shared again from this computer. `cmd`: `sync`
/// or `chat`.
pub(crate) fn away_lines(o: &mut String, indent: &str, cmd: &str, id: &str, waiting: Option<&str>, gone: &[GoneDeviceDto], reshare: bool) {
    if let Some(w) = waiting {
        let _ = writeln!(o, "{indent}{w}");
    }
    for d in gone {
        let seen = d.last_seen_at.map_or_else(|| "never connected here".to_owned(), |t| format!("last seen {}", ago(Some(t))));
        let _ = writeln!(o, "{indent}gone: {} ({seen}); remove it with `seedwell {cmd} remove-device {} {}`", d.name, first_group(id), first_group(&d.device_id));
    }
    if reshare {
        let _ = writeln!(
            o,
            concat!(
                "{indent}nobody can admit devices or change roles any more (every owner and admin is gone): `seedwell sync reshare {id}` makes it a new folder owned by this ",
                seedwell_platform::computer!(),
                ", its files kept where they are"
            ),
            indent = indent,
            id = first_group(id)
        );
    }
}

/// A joining folder's or channel's lines: what it does now and its last problem (`indent` before each), and the
/// join attempts refused here, newest first.
pub(crate) fn join_lines(o: &mut String, indent: &str, progress: Option<&str>, problem: Option<&str>, attempts: &[JoinAttemptDto]) {
    if let Some(p) = progress {
        let _ = writeln!(o, "{indent}{p}");
    }
    if let Some(p) = problem {
        let _ = writeln!(o, "{indent}last problem: {p}");
    }
    if !attempts.is_empty() {
        let _ = writeln!(o, "{indent}refused join attempts (newest first):");
        for a in attempts.iter().rev() {
            let who = match (a.name.as_str(), a.client.as_str()) {
                ("", "") => first_group(&a.device_id).to_owned(),
                (n, "") => format!("{n} ({})", first_group(&a.device_id)),
                ("", c) => format!("{} ({c})", first_group(&a.device_id)),
                (n, c) => format!("{n} ({c}, {})", first_group(&a.device_id)),
            };
            let _ = writeln!(o, "{indent}  {}  {who}: {}", crate::chat::time(a.at), a.reason);
        }
    }
}

/// `sync status`.
pub fn status(f: &SyncFolderDto) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{}  {}", f.name, f.path);
    let _ = writeln!(o, "  id         {}", f.id);
    let _ = writeln!(o, "  state      {}{}", f.state, f.error.as_deref().map(|e| format!(": {e}")).unwrap_or_default());
    if let Some(h) = &f.deletes_held {
        let _ = writeln!(o, "  deletes    {}", h.text);
        let _ = writeln!(o, "             {}", h.why);
        for c in &h.choices {
            let _ = writeln!(o, "             {}: {} (`{}`)", c.title, c.help, c.command);
        }
    }
    let _ = writeln!(o, "  role       {}{}", f.role.as_deref().map_or("not admitted yet", role), if f.role.is_some() { format!(" ({})", access(&f.access)) } else { String::new() });
    let _ = writeln!(o, "  devices    {} connected of {} known{}", f.connected, f.members, if f.lan_only { " (local network only)" } else { "" });
    if let Some(t) = f.share_until {
        let _ = writeln!(o, "  sharing    {}", shared_until(t));
    }
    if let Some(c) = &f.channel_id {
        let _ = writeln!(o, "  channel    {} (seedwell chat read {})", first_group(c), first_group(c));
    }
    if f.unavailable > 0 {
        let _ = writeln!(
            o,
            "  unavailable {} file(s): no device has them right now (seedwell sync unavailable; delete them on a device where the folder is on demand)",
            f.unavailable
        );
    }
    if f.need_files > 0 || f.need_bytes > 0 {
        let eta = f.eta_secs.map_or(String::new(), |e| format!(", eta {}", human::duration(e)));
        let _ = writeln!(o, "  to fetch   {} files, {}{eta}", f.need_files, human::bytes(f.need_bytes));
    }
    if f.on_demand {
        let _ = writeln!(o, "  on demand  {} files ({}) on this {}; the rest online only", f.files, human::bytes(f.bytes), seedwell_platform::computer!());
    } else if f.on_demand_others {
        let _ = writeln!(o, "  on demand  on the devices that don't have its files; every file is here, where it is");
    }
    let _ = writeln!(o, "  in sync    {}", ago(f.last_synced_at));
    if f.conflicts > 0 {
        let _ = writeln!(o, "  conflicts  {}", f.conflicts);
    }
    if !f.issues.is_empty() {
        let _ = writeln!(o, "  not synced ({}):", f.issues.len());
        for i in f.issues.iter().take(20) {
            let _ = writeln!(o, "    {}: {}", i.path, i.reason);
        }
    }
    if f.progress.is_some() || f.problem.is_some() {
        let _ = writeln!(o, "  joining");
    }
    join_lines(&mut o, "    ", f.progress.as_deref(), f.problem.as_deref(), &[]);
    if f.waiting.is_some() || !f.gone.is_empty() || f.can_reshare {
        let _ = writeln!(o, "  away");
    }
    away_lines(&mut o, "    ", "sync", &f.id, f.waiting.as_deref(), &f.gone, f.can_reshare);
    if !f.join_attempts.is_empty() {
        join_lines(&mut o, "  ", None, None, &f.join_attempts);
    }
    o.trim_end().to_owned()
}

/// A path in a folder, for a sentence.
fn shown(path: &str) -> String {
    if path.is_empty() { "The whole folder".into() } else { path.to_owned() }
}

/// `sync items`.
pub fn items(d: &SyncItemsDto) -> String {
    let state = |i: &SyncItemDto| match i.state.as_str() {
        _ if i.kind == "dir" => "folder",
        "online_only" => "online only",
        "downloading" => "downloading",
        "modified_here" => "only here",
        "unavailable" => "unavailable (no device has this version any more)",
        _ => "here",
    };
    let line = |i: &SyncItemDto| {
        let size = if i.kind == "file" { human::bytes(i.size) } else { String::new() };
        format!("{:<12} {:>10}{}  {}{}", state(i), size, if i.pinned { "  kept" } else { "      " }, i.name, if i.kind == "dir" { "/" } else { "" })
    };
    if d.item.kind != "dir" {
        return format!("{}\n{}", d.item.path, line(&d.item));
    }
    let mut o = String::new();
    let _ = writeln!(o, "{}", if d.item.path.is_empty() { "(the folder)".to_string() } else { format!("{}/", d.item.path) });
    if d.items.is_empty() {
        let _ = writeln!(o, "  (empty)");
    }
    for i in &d.items {
        let _ = writeln!(o, "  {}", line(i));
    }
    if let Some(n) = &d.next {
        let _ = writeln!(o, "More: --more {n}");
    }
    o.trim_end().to_owned()
}

/// `sync conflicts`.
pub fn conflicts(l: &SyncConflictsDto) -> String {
    if l.conflicts.is_empty() {
        return format!("No conflicts in {}.", l.name);
    }
    let mut o = String::new();
    let _ = writeln!(o, "{} conflict{} in {}:", l.conflicts.len(), if l.conflicts.len() == 1 { "" } else { "s" }, l.name);
    for c in &l.conflicts {
        let by = match (c.device.is_empty(), c.when.is_empty()) {
            (false, false) => format!("  ({}, {})", c.device, c.when),
            (false, true) => format!("  ({})", c.device),
            (true, false) => format!("  ({})", c.when),
            _ => String::new(),
        };
        let _ = writeln!(o, "  {}  <- {}{by}", c.copy, c.original);
    }
    let _ = write!(o, "Settle one with: seedwell sync resolve {} <copy> --keep original|copy|both", first_group(&l.id));
    o
}

/// `sync share`: the new link.
pub fn invite(i: &SyncInviteDto) -> String {
    let uses = if i.max_uses == 0 { "any number of devices".to_string() } else if i.max_uses == 1 { "one device".to_string() } else { format!("{} devices", i.max_uses) };
    let until = i.expires_at.map_or_else(|| "with no expiry".to_string(), |t| format!("expiring {}", when(t)));
    let with = i.channel_name.as_deref().map(|c| format!(" (the folder and the channel {c})")).unwrap_or_default();
    format!(
        "{} link{with} for {uses}, {until}. Anyone who has it can join with it: send it only to people you trust.\n  {}",
        role(&i.role),
        i.link
    )
}

/// `sync invites`.
pub fn invites(l: &SyncInvitesDto) -> String {
    if l.invites.is_empty() {
        return format!("No links for {}. Make one with: seedwell sync share {}", l.name, first_group(&l.id));
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut o = String::new();
    let _ = writeln!(o, "Links of {}:", l.name);
    for i in &l.invites {
        let status = if i.revoked {
            "revoked".to_string()
        } else if i.max_uses != 0 && i.uses >= i.max_uses {
            "used".to_string()
        } else if i.expires_at.is_some_and(|t| t < now) {
            "expired".to_string()
        } else {
            let left = if i.max_uses == 0 { "unlimited".to_string() } else { format!("{}/{} used", i.uses, i.max_uses) };
            format!("{left}{}", i.expires_at.map(|t| format!(", expires {}", when(t))).unwrap_or_default())
        };
        let with = i.channel_name.as_deref().map(|c| format!("  (and the channel {c})")).unwrap_or_default();
        let _ = writeln!(o, "  {}  {:<13} {status}{with}", &i.id[..8.min(i.id.len())], role(&i.role));
        if !i.link.is_empty() && status != "revoked" {
            let _ = writeln!(o, "    {}", i.link);
        }
    }
    let _ = write!(o, "Revoke one with: seedwell sync revoke-invite {} <id>", first_group(&l.id));
    o
}

/// `sync members`.
pub fn members(m: &SyncMembersDto) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "Devices of {}:", m.name);
    for d in &m.members {
        let name = crate::chat::with_user(&d.user, if d.name.is_empty() { "(not met yet)" } else { &d.name });
        let tail = if d.me { concat!("  (this ", seedwell_platform::computer!(), ")") } else if d.online { "  (online)" } else { "" };
        let until = d.expires_at.map(|t| format!("  ({})", shared_until(t))).unwrap_or_default();
        let _ = writeln!(o, "  {:<7}  {:<13} {name}{tail}{until}", first_group(&d.device_id), role(&d.role));
    }
    o.trim_end().to_owned()
}

/// `sync settings`.
pub fn settings(s: &SyncSettingsDto) -> String {
    let lim = |l: Option<u64>| l.map_or_else(|| "unlimited".to_owned(), human::rate);
    let yn = |b: bool| if b { "on" } else { "off" };
    let mut o = String::new();
    if !s.changed.is_empty() {
        let _ = writeln!(o, "changed: {}{}", s.changed.join(", "), if s.note.is_empty() { String::new() } else { format!(" ({})", s.note) });
    }
    let _ = writeln!(o, "device name       {}", if s.device_name.is_empty() { "(the computer's name)" } else { &s.device_name });
    let _ = writeln!(o, "user name         {}", if s.user_name.is_empty() { "(none)" } else { &s.user_name });
    let _ = writeln!(o, "port              {}", if s.port == 0 { "automatic".to_owned() } else { s.port.to_string() });
    let _ = writeln!(o, "find on the LAN   {}", yn(s.lan_discovery));
    let _ = writeln!(o, "find on Internet  {}", yn(s.dht_discovery));
    let _ = writeln!(o, "relay own devices {}   relay everyone {}", yn(s.relay_own_devices), yn(s.relay_everyone));
    let _ = writeln!(o, "Internet limits   down {}, up {} (the LAN is never limited)", lim(s.down_limit), lim(s.up_limit));
    let _ = writeln!(o, "joined folders go {}", if s.default_location.is_empty() { "~/Seedwell" } else { &s.default_location });
    let r = &s.rendezvous;
    if r.url.is_empty() {
        let _ = write!(o, "rendezvous        off (set up in the app: Settings › Folder Sync)");
    } else {
        let _ = writeln!(o, "rendezvous        {}", r.url);
        let _ = write!(o, "  last publish    {}", ago(r.last_publish_at));
        if !r.last_error.is_empty() {
            let _ = write!(o, "\n  last error      {} ({})", r.last_error, ago(r.last_error_at));
        }
        if r.found > 0 {
            let _ = write!(o, "\n  devices found   {} (last {})", r.found, ago(r.last_found_at));
        }
    }
    o
}

/// `sync read-only`: the folder's Read only as this computer has it.
fn read_only_text(d: &SyncReadOnlyDto) -> String {
    let state = if d.read_only { "is Read only: only its owners' changes count" } else { "is not Read only" };
    let mine = match (d.may_switch, d.held) {
        (true, _) => concat!("this ", seedwell_platform::computer!(), " is an owner and may switch it"),
        (false, true) => concat!("changes made on this ", seedwell_platform::computer!(), " stay here until an owner turns it off"),
        (false, false) => "only an owner of the folder may switch it",
    };
    format!("{} {state}; {mine}.", d.name)
}

fn removed(r: &SyncRemovedDto) -> String {
    match &r.trashed_to {
        Some(t) => format!(concat!("{} no longer syncs on this ", seedwell_platform::computer!(), "; the folder is in the ", seedwell_platform::trash!(), " ({t})."), r.name, t = t),
        // The Recycle Bin has no path to show.
        None if r.files == "trashed" => format!(concat!("{} no longer syncs on this ", seedwell_platform::computer!(), "; the folder is in the ", seedwell_platform::trash!(), "."), r.name),
        None => format!(concat!("{} no longer syncs on this ", seedwell_platform::computer!(), "; its files stay in {}."), r.name, r.path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<String> {
        crate::cmd::shell_words(s)
    }

    #[test]
    fn parses_every_sync_command() {
        assert_eq!(parse(w("list")).unwrap(), Cmd::List);
        assert_eq!(parse(w("status MFZWI3D")).unwrap(), Cmd::Status { folder: "MFZWI3D".into() });
        assert_eq!(parse(w("add ~/Documents/Shared")).unwrap(), Cmd::Add { path: "~/Documents/Shared".into(), on_demand: false });
        assert_eq!(parse(w("add ~/Movies --on-demand")).unwrap(), Cmd::Add { path: "~/Movies".into(), on_demand: true });
        assert_eq!(parse(w("join seedwell://sync/ABC --to /tmp/x")).unwrap(), Cmd::Join { on_demand: false, key: "seedwell://sync/ABC".into(), to: Some("/tmp/x".into()) });
        assert_eq!(parse(w("join -")).unwrap(), Cmd::Join { key: "-".into(), to: None, on_demand: false });
        assert_eq!(parse(w("join - --on-demand")).unwrap(), Cmd::Join { key: "-".into(), to: None, on_demand: true });
        assert_eq!(parse(w("mode Docs on-demand")).unwrap(), Cmd::Mode { folder: "Docs".into(), on_demand: true, to: None, free_space: false });
        assert_eq!(parse(w("mode Docs on-demand --free-space")).unwrap(), Cmd::Mode { folder: "Docs".into(), on_demand: true, to: None, free_space: true });
        assert!(parse(w("mode Docs full --free-space")).is_err(), "freeing space goes with on-demand only");
        assert_eq!(parse(w("mode Docs full --to /tmp/d")).unwrap(), Cmd::Mode { folder: "Docs".into(), on_demand: false, to: Some("/tmp/d".into()), free_space: false });
        assert!(parse(w("mode Docs sometimes")).is_err());
        assert_eq!(parse(w("items Docs")).unwrap(), Cmd::Items { folder: "Docs".into(), path: String::new(), cursor: None });
        assert_eq!(parse(w("items Docs /a/b/")).unwrap(), Cmd::Items { folder: "Docs".into(), path: "a/b".into(), cursor: None });
        assert_eq!(parse(w("fetch Docs a/b.txt")).unwrap(), Cmd::Fetch { folder: "Docs".into(), path: "a/b.txt".into(), wait_s: 600 });
        assert_eq!(parse(w("fetch Docs a --no-wait")).unwrap(), Cmd::Fetch { folder: "Docs".into(), path: "a".into(), wait_s: 0 });
        assert_eq!(parse(w("pin Docs /")).unwrap(), Cmd::Pin { folder: "Docs".into(), path: String::new(), on: true });
        assert_eq!(parse(w("unpin Docs a")).unwrap(), Cmd::Pin { folder: "Docs".into(), path: "a".into(), on: false });
        assert_eq!(parse(w("evict Docs .")).unwrap(), Cmd::Evict { folder: "Docs".into(), path: String::new() });
        assert_eq!(parse(w("share Docs")).unwrap(), Cmd::Share { folder: "Docs".into(), role: None, uses: None, days: None, chat: None });
        assert_eq!(
            parse(w("share Docs --role ro --uses unlimited --days never")).unwrap(),
            Cmd::Share { folder: "Docs".into(), role: Some("ro".into()), uses: Some(0), days: Some(0), chat: None }
        );
        // --read-only is --role read_only; with another --role it is refused below.
        assert_eq!(parse(w("share Docs --read-only")).unwrap(), Cmd::Share { folder: "Docs".into(), role: Some("read_only".into()), uses: None, days: None, chat: None });
        assert_eq!(parse(w("share Docs --role ro --read-only")).unwrap(), Cmd::Share { folder: "Docs".into(), role: Some("read_only".into()), uses: None, days: None, chat: None });
        assert_eq!(
            parse(w("share Docs --uses 3 --days 2 --chat new")).unwrap(),
            Cmd::Share { folder: "Docs".into(), role: None, uses: Some(3), days: Some(2), chat: Some("new".into()) }
        );
        assert_eq!(parse(w("members Docs")).unwrap(), Cmd::Members { folder: "Docs".into() });
        assert_eq!(parse(w("share-until Docs 7")).unwrap(), Cmd::ShareUntil { folder: "Docs".into(), days: 7, extend: false });
        assert_eq!(parse(w("share-until Docs never")).unwrap(), Cmd::ShareUntil { folder: "Docs".into(), days: 0, extend: false });
        assert_eq!(parse(w("share-until Docs 7 --extend")).unwrap(), Cmd::ShareUntil { folder: "Docs".into(), days: 7, extend: true });
        assert_eq!(parse(w("invites Docs")).unwrap(), Cmd::Invites { folder: "Docs".into() });
        assert_eq!(parse(w("revoke-invite Docs ab12")).unwrap(), Cmd::RevokeInvite { folder: "Docs".into(), invite: "ab12".into() });
        assert_eq!(parse(w("role Docs MFZWI3D admin")).unwrap(), Cmd::Role { folder: "Docs".into(), device: "MFZWI3D".into(), role: "admin".into() });
        assert_eq!(parse(w("remove-device Docs MFZWI3D")).unwrap(), Cmd::RemoveDevice { folder: "Docs".into(), device: "MFZWI3D".into() });
        assert_eq!(parse(w("reshare Docs")).unwrap(), Cmd::Reshare { folder: "Docs".into() });
        assert!(parse(w("reshare")).is_err() && parse(w("reshare Docs extra")).is_err());
        assert_eq!(parse(w("rename Docs 'Work Docs'")).unwrap(), Cmd::Rename { folder: "Docs".into(), name: "Work Docs".into() });
        assert_eq!(parse(w("move Docs /tmp/y")).unwrap(), Cmd::Move { folder: "Docs".into(), path: "/tmp/y".into() });
        assert_eq!(parse(w("pause Docs")).unwrap(), Cmd::Pause { folder: "Docs".into() });
        assert_eq!(parse(w("resume Docs")).unwrap(), Cmd::Resume { folder: "Docs".into() });
        assert_eq!(parse(w("rescan Docs")).unwrap(), Cmd::Rescan { folder: "Docs".into() });
        assert_eq!(parse(w("lan-only Docs on")).unwrap(), Cmd::LanOnly { folder: "Docs".into(), on: true });
        assert_eq!(parse(w("lan-only Docs off")).unwrap(), Cmd::LanOnly { folder: "Docs".into(), on: false });
        assert_eq!(parse(w("read-only Docs on")).unwrap(), Cmd::ReadOnly { folder: "Docs".into(), on: Some(true) });
        assert_eq!(parse(w("read-only Docs off")).unwrap(), Cmd::ReadOnly { folder: "Docs".into(), on: Some(false) });
        assert_eq!(parse(w("read-only Docs status")).unwrap(), Cmd::ReadOnly { folder: "Docs".into(), on: None });
        assert_eq!(parse(w("conflicts Docs")).unwrap(), Cmd::Conflicts { folder: "Docs".into() });
        assert_eq!(
            parse(w("resolve Docs 'a (Mac, 2026-10-25 14.32).txt' --keep both")).unwrap(),
            Cmd::Resolve { folder: "Docs".into(), copy: "a (Mac, 2026-10-25 14.32).txt".into(), keep: "both".into() }
        );
        assert_eq!(parse(w("address Docs 192.168.1.20:22000")).unwrap(), Cmd::Address { folder: "Docs".into(), address: "192.168.1.20:22000".into() });
        assert_eq!(parse(w("remove Docs --delete-files -y")).unwrap(), Cmd::Remove { folder: "Docs".into(), delete_files: true, yes: true });
        assert_eq!(parse(w("remove-confirm tok")).unwrap(), Cmd::RemoveConfirm { token: "tok".into() });
        assert_eq!(parse(w("settings")).unwrap(), Cmd::Settings);
        let Cmd::SetSettings(p) = parse(w("settings --device-name 'Studio Mac' --lan off --up 1MB/s --down unlimited")).unwrap() else { panic!() };
        assert_eq!((p.device_name.as_deref(), p.lan_discovery, p.up_limit, p.down_limit), (Some("Studio Mac"), Some(false), Some(1_000_000), Some(0)));
        let Cmd::SetSettings(p) = parse(w("settings --user-name Kari")).unwrap() else { panic!() };
        assert_eq!((p.user_name.as_deref(), p.device_name), (Some("Kari"), None));
        for bad in ["share Docs --access-days 30", "share-until Docs", "share-until Docs 0", "share-until Docs never --extend", "share-until Docs soon", "share Docs --role boss", "share Docs --role admin --read-only", "share Docs --uses 0", "share Docs --uses 1001", "share Docs --days 0", "role Docs X chief", "role Docs X", "remove-device Docs", "", "frob", "status", "status a b", "rename Docs", "move Docs", "address Docs", "remove", "settings --lan maybe", "settings extra", "list x", "join", "lan-only Docs", "lan-only Docs maybe", "read-only Docs", "read-only Docs maybe", "read-only", "conflicts", "resolve Docs x", "resolve Docs x --keep neither", "resolve Docs --keep copy"] {
            assert!(parse(w(bad)).is_err(), "`sync {bad}` should be a usage error");
        }
    }

    #[test]
    fn relay_parses() {
        assert_eq!(parse_relay(w("")).unwrap(), RelayArgs::default());
        assert_eq!(parse_relay(w("--port 22067")).unwrap().port, Some(22067));
        assert_eq!(parse_relay(w("--bind 127.0.0.1 --key-file /tmp/k")).unwrap(), RelayArgs { port: None, bind: Some("127.0.0.1".into()), key_file: Some("/tmp/k".into()) });
        assert!(parse_relay(w("--port x")).is_err());
        assert!(parse_relay(w("extra")).is_err());
    }

    #[test]
    fn texts_never_hide_what_matters() {
        let i = SyncInviteDto { id: "ab".repeat(16), link: "seedwell://sync/LINK".into(), role: "read_only".into(), max_uses: 1, ..Default::default() };
        let t = invite(&i);
        assert!(t.contains("seedwell://sync/LINK") && t.contains("Read only") && t.contains("one device"), "{t}");
        let used = SyncInvitesDto { id: "MFZWI3D-X".into(), name: "Docs".into(), invites: vec![SyncInviteDto { uses: 1, ..i }] };
        assert!(invites(&used).contains("used"), "{}", invites(&used));
        let l = SyncListDto { device_name: "Mac".into(), device_id: "AAAAAAA-B".into(), port: 22000, ..Default::default() };
        assert!(list(&l).contains("No synced folders"));
    }

    /// The bug: `mode <folder> full --to` said "every file is on its way" when the files were moved back from the
    /// cache by rename and nothing was fetched.
    #[test]
    fn mode_says_files_are_back_in_place_and_only_what_is_fetched_is_on_its_way() {
        let f = SyncFolderDto { name: "Movies".into(), path: "/d/Movies".into(), fetching: Some(0), ..Default::default() };
        let back = mode_words(&f, false);
        assert!(back.contains("back in place") && !back.contains("on its way") && !back.contains("on their way"), "{back}");
        let some = mode_words(&SyncFolderDto { fetching: Some(3), ..f.clone() }, false);
        assert!(some.contains("back in place") && some.contains("3 files that were online only are on their way"), "{some}");
        let others = mode_words(&SyncFolderDto { on_demand_others: true, fetching: None, ..f.clone() }, false);
        // Only the devices that get it through On all my devices get placeholders (the review: it said every joiner did).
        assert!(others.contains("keeps every file where it is") && !others.contains("cache"), "{others}");
        assert!(others.contains("through On all my devices") && others.contains("joins with a link chooses"), "{others}");
        let freed = mode_words(&SyncFolderDto { on_demand: true, fetching: None, ..f }, true);
        assert!(freed.contains("moved to this"), "{freed}");
    }

    /// The failure: a folder whose deletes are held reading like any other in `sync status` and `sync list` (an agent
    /// would not know it waits for an answer, or how to give one), or the answers not parsing.
    /// The failure: Restore Files letting go of files only this computer had without a word (they were recorded
    /// deleted: nothing can bring them back from the other devices).
    #[test]
    fn restore_says_which_files_cannot_come_back() {
        let pc = seedwell_platform::computer!();
        let text = seedwell_control::display::restored(12, 3, pc);
        assert_eq!(text, format!("Downloading 12 files again from your other devices. 3 files only this {pc} had can't come back from other devices; they may be in the Trash."));
        assert!(seedwell_control::display::restored(1, 1, pc).contains("1 file only this"));
        assert!(!seedwell_control::display::restored(4, 0, pc).contains("Trash"));
        let d = SyncFolderDto { name: "Docs".into(), restored: Some(SyncRestoredDto { fetching: 12, only_here: 3, text: text.clone() }), ..Default::default() };
        assert_eq!(d.restored.unwrap().text, text);
    }

    #[test]
    fn held_deletes_say_what_waits_and_each_answer_parses() {
        assert_eq!(parse(w("delete-everywhere Docs")).unwrap(), Cmd::DeleteEverywhere { folder: "Docs".into() });
        assert_eq!(parse(w("restore Docs")).unwrap(), Cmd::Restore { folder: "Docs".into() });
        assert!(parse(w("restore")).is_err());
        let f = SyncFolderDto {
            id: "MFZWI3D-BONSGYC".into(),
            name: "Docs".into(),
            state: "deletes-held".into(),
            deletes_held: Some(seedwell_control::sync::deletes_held_dto("MFZWI3D-BONSGYC", 1234, 1800)),
            ..Default::default()
        };
        let t = status(&f);
        assert!(t.contains("Waiting for you: 1234 of 1800 files deleted here"), "{t}");
        for cmd in ["seedwell sync delete-everywhere MFZWI3D", "seedwell sync restore MFZWI3D", "seedwell sync remove MFZWI3D"] {
            assert!(t.contains(cmd), "{cmd} missing in {t}");
        }
        let l = list(&SyncListDto { folders: vec![f], ..Default::default() });
        assert!(l.contains("Waiting for you: 1234 of 1800"), "{l}");
    }

    #[test]
    fn a_folder_says_whom_it_waits_for_what_is_gone_and_how_to_share_it_again() {
        let waiting = "Waiting for Mac mini (last seen 3 days ago: nothing answers at 192.168.68.57:55799)";
        let mut f = SyncFolderDto { id: "MFZWI3D-X".into(), name: "Docs".into(), path: "/d".into(), state: "up-to-date".into(), role: Some("owner".into()), ..Default::default() };
        f.waiting = Some(waiting.into());
        f.gone = vec![GoneDeviceDto { device_id: "BONSGYC-Y".into(), name: "Mac mini".into(), last_seen_at: None }];
        let l = SyncListDto { device_name: "Mac".into(), device_id: "AAAAAAA-B".into(), folders: vec![f.clone()], ..Default::default() };
        let t = list(&l);
        assert!(t.contains(waiting), "{t}");
        assert!(t.contains("gone: Mac mini (never connected here); remove it with `seedwell sync remove-device MFZWI3D BONSGYC`"), "{t}");
        assert!(!t.contains("reshare"), "{t}");
        f.gone.clear();
        f.can_reshare = true;
        let s = status(&f);
        assert!(s.contains("  away\n    Waiting for Mac mini") && s.contains("`seedwell sync reshare MFZWI3D`"), "{s}");
    }
}
