//! `seedwell send` and `seedwell receive`: quick single-use peer-to-peer file transfers over LAN or online.
//!
//! * `seedwell send <file> [--copy] [--expires <dur|none>] [--wait] [--timeout <dur>]`: opens a single-use tunnel
//!   for `<file>` and prints its `seedwell://send/…` link. By default reads the file in place; `--copy` stages a
//!   temporary copy inside Seedwell's state folder that is deleted automatically once the download finishes or is
//!   cancelled.
//! * `seedwell receive <link>|- [--to <dir>] [--wait] [--timeout <dur>]`: activates a single-use download into
//!   `--to` (default: Seedwell's configured download folder). When verified and saved, sends a completion command that
//!   automatically removes the tunnel from both apps.
//! * `seedwell send list` / `seedwell send cancel <id>` / `seedwell send inspect <link>|-`.
#![allow(missing_docs)]

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use seedwell_control::proto::{
    Empty, Request, SendCancelParams, SendCreateParams, SendInspectParams, SendReceiveParams, SendWaitParams,
};
use seedwell_control::types::{QuickSendDto, QuickSendInspectDto, QuickSendListDto, QuickSendWaitDto};

use crate::args::{Opts, Usage, parse_duration};
use crate::commands::{CliError, Global, R, ask, connect, show};
use seedwell_control::human::{bytes, rate};

/// A `send` or `receive` subcommand.
#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    /// `seedwell send <file> [--copy] [--expires D|none] [--wait] [--timeout D]`
    Create {
        path: String,
        copy: bool,
        expires_secs: Option<u64>,
        wait: bool,
        timeout_secs: Option<u64>,
    },
    /// `seedwell receive <link>|- [--to DIR] [--wait] [--timeout D]`
    Receive {
        link: String,
        to: Option<String>,
        wait: bool,
        timeout_secs: Option<u64>,
    },
    /// `seedwell send list`
    List,
    /// `seedwell send cancel <id>`
    Cancel { id: String },
    /// `seedwell send inspect <link>|-`
    Inspect { link: String },
}

const SEND_USAGE: &str = "usage: seedwell send <file> [--copy] [--expires <dur>|none] [--wait] [--timeout <dur>] | send list | send cancel <id> | send inspect <link>|-";
const RECEIVE_USAGE: &str = "usage: seedwell receive <link>|- [--to <dir>] [--wait] [--timeout <dur>]";

/// Parses words after `send`.
pub fn parse_send(args: Vec<String>) -> Result<Cmd, Usage> {
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "list" => {
                let o = Opts::new(args[1..].to_vec());
                let pos = o.finish()?;
                if !pos.is_empty() {
                    return Err(Usage("usage: seedwell send list".into()));
                }
                return Ok(Cmd::List);
            }
            "cancel" => {
                let o = Opts::new(args[1..].to_vec());
                let pos = o.finish()?;
                if pos.len() != 1 {
                    return Err(Usage("usage: seedwell send cancel <id>".into()));
                }
                return Ok(Cmd::Cancel { id: pos[0].clone() });
            }
            "inspect" => {
                let o = Opts::new(args[1..].to_vec());
                let pos = o.finish()?;
                if pos.len() != 1 {
                    return Err(Usage("usage: seedwell send inspect <link>|-".into()));
                }
                return Ok(Cmd::Inspect { link: pos[0].clone() });
            }
            _ => {}
        }
    }
    let mut o = Opts::new(args);
    let copy = o.flag(&["--copy"]);
    let wait = o.flag(&["--wait"]);
    let expires_raw = o.value(&["--expires"])?;
    let timeout_raw = o.value(&["--timeout"])?;
    let pos = o.finish()?;
    if pos.len() != 1 {
        return Err(Usage(SEND_USAGE.into()));
    }
    let expires_secs = match expires_raw.as_deref().map(str::trim) {
        None => None,
        Some("none" | "never" | "0") => Some(0),
        Some(v) => Some(parse_duration(v)?),
    };
    let timeout_secs = match timeout_raw.as_deref() {
        None => None,
        Some(v) => Some(parse_duration(v)?),
    };
    Ok(Cmd::Create { path: pos[0].clone(), copy, expires_secs, wait, timeout_secs })
}

/// Parses words after `receive`.
pub fn parse_receive(args: Vec<String>) -> Result<Cmd, Usage> {
    let mut o = Opts::new(args);
    let to = o.value(&["--to"])?;
    let wait = o.flag(&["--wait"]);
    let timeout_raw = o.value(&["--timeout"])?;
    let pos = o.finish()?;
    if pos.len() != 1 {
        return Err(Usage(RECEIVE_USAGE.into()));
    }
    let timeout_secs = match timeout_raw.as_deref() {
        None => None,
        Some(v) => Some(parse_duration(v)?),
    };
    Ok(Cmd::Receive { link: pos[0].clone(), to, wait, timeout_secs })
}

fn abs_path(raw: &str) -> Result<String, CliError> {
    let p = PathBuf::from(raw);
    if p.is_absolute() || raw.starts_with("~/") || raw == "~" {
        return Ok(raw.to_owned());
    }
    let cwd = std::env::current_dir().map_err(|e| CliError::plain(1, format!("cannot read working folder: {e}")))?;
    Ok(cwd.join(p).display().to_string())
}

fn clean_link(raw: &str) -> Result<String, CliError> {
    let link = crate::chat::without_bom(raw.trim()).trim().to_owned();
    if link.is_empty() {
        return Err(CliError::plain(2, "no link on standard input"));
    }
    Ok(link)
}

fn read_link(raw: &str) -> Result<String, CliError> {
    if raw.trim() != "-" {
        return clean_link(raw);
    }
    if std::io::stdin().is_terminal() {
        return Err(CliError::plain(2, "pipe the seedwell://send/ link on standard input when using `-`"));
    }
    let mut buf = Vec::new();
    std::io::stdin()
        .take(16_384)
        .read_to_end(&mut buf)
        .map_err(|e| CliError::plain(1, format!("cannot read standard input: {e}")))?;
    let text = String::from_utf8(buf).map_err(|_| CliError::plain(2, "link on standard input is not UTF-8"))?;
    clean_link(&text)
}

/// Runs a `send` or `receive` command.
pub async fn run(cmd: Cmd, g: &Global) -> R {
    match cmd {
        Cmd::Create { path, copy, expires_secs, wait, timeout_secs } => {
            let path = abs_path(&path)?;
            let mut c = connect(g).await?;
            let (raw, d): (_, QuickSendDto) =
                ask(&mut c, Request::SendCreate(SendCreateParams { path, copy, expires_secs })).await?;
            if !wait {
                show(g, &raw, || created_words(&d));
                return Ok(());
            }
            if !g.json {
                println!("{}", created_words(&d));
                println!("Waiting for recipient to finish downloading…");
                let _ = std::io::stdout().flush();
            }
            let (wraw, w): (_, QuickSendWaitDto) =
                ask(&mut c, Request::SendWait(SendWaitParams { id: d.id.clone(), timeout_secs })).await?;
            finish_wait(g, &wraw, &w)
        }
        Cmd::Receive { link, to, wait, timeout_secs } => {
            let link = read_link(&link)?;
            let to = match to {
                Some(dir) => Some(abs_path(&dir)?),
                None => None,
            };
            let mut c = connect(g).await?;
            let (raw, d): (_, QuickSendDto) =
                ask(&mut c, Request::SendReceive(SendReceiveParams { link, to })).await?;
            if !wait {
                show(g, &raw, || receiving_words(&d));
                return Ok(());
            }
            if !g.json {
                println!("{}", receiving_words(&d));
                let _ = std::io::stdout().flush();
            }
            let (wraw, w): (_, QuickSendWaitDto) =
                ask(&mut c, Request::SendWait(SendWaitParams { id: d.id.clone(), timeout_secs })).await?;
            finish_wait(g, &wraw, &w)
        }
        Cmd::List => {
            let mut c = connect(g).await?;
            let (raw, list): (_, QuickSendListDto) = ask(&mut c, Request::SendList(Empty {})).await?;
            show(g, &raw, || list_words(&list));
            Ok(())
        }
        Cmd::Cancel { id } => {
            let mut c = connect(g).await?;
            let (raw, d): (_, QuickSendDto) = ask(&mut c, Request::SendCancel(SendCancelParams { id })).await?;
            show(g, &raw, || format!("Cancelled {} ({})", d.file_name, short_id(&d.id)));
            Ok(())
        }
        Cmd::Inspect { link } => {
            let link = read_link(&link)?;
            let mut c = connect(g).await?;
            let (raw, d): (_, QuickSendInspectDto) =
                ask(&mut c, Request::SendInspect(SendInspectParams { link })).await?;
            show(g, &raw, || inspect_words(&d));
            Ok(())
        }
    }
}

fn finish_wait(g: &Global, raw: &serde_json::Value, w: &QuickSendWaitDto) -> R {
    match w.outcome.as_str() {
        "completed" => {
            show(g, raw, || {
                if w.direction == "receiving" {
                    format!("Downloaded {} ({}) → {} (tunnel removed)", w.file_name, bytes(w.size), w.path)
                } else {
                    format!("Sent {} ({}) — tunnel removed from both devices", w.file_name, bytes(w.size))
                }
            });
            Ok(())
        }
        "timeout" => {
            if g.json {
                println!("{raw}");
            }
            Err(CliError::plain(6, format!("timed out waiting for {}", w.file_name)))
        }
        "cancelled" => {
            if g.json {
                println!("{raw}");
            }
            Err(CliError::plain(1, format!("transfer {} was cancelled", w.file_name)))
        }
        "expired" => {
            if g.json {
                println!("{raw}");
            }
            Err(CliError::plain(1, format!("transfer {} expired", w.file_name)))
        }
        _ => {
            if g.json {
                println!("{raw}");
            }
            Err(CliError::plain(
                1,
                w.error.clone().unwrap_or_else(|| format!("transfer {} failed", w.file_name)),
            ))
        }
    }
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn created_words(d: &QuickSendDto) -> String {
    let mut lines = Vec::new();
    let mode = if d.temp_copy { "temporary copy" } else { "in place" };
    lines.push(format!("Ready to send {} ({}, {}, id {})", d.file_name, bytes(d.size), mode, short_id(&d.id)));
    if let Some(link) = &d.link {
        lines.push(link.clone());
    }
    lines.push("Single-use link: opens once in Seedwell and removes itself from both apps when done.".into());
    lines.join("\n")
}

fn receiving_words(d: &QuickSendDto) -> String {
    format!("Receiving {} ({}) → {} (id {})", d.file_name, bytes(d.size), d.path, short_id(&d.id))
}

fn list_words(list: &QuickSendListDto) -> String {
    if list.transfers.is_empty() {
        return format!("No active quick transfers (default download folder: {}).", list.default_download_dir);
    }
    let mut lines = Vec::new();
    for t in &list.transfers {
        let dir = if t.direction == "sending" { "↑" } else { "↓" };
        let pct = t.transferred.saturating_mul(100).checked_div(t.size).map_or(100, |p| p.min(100));
        let mut status = format!("{} {}%", t.state, pct);
        if t.rate_bps > 0 {
            status.push_str(&format!(" · {}", rate(t.rate_bps)));
        }
        if !t.peer_name.is_empty() {
            status.push_str(&format!(" · {}", t.peer_name));
        }
        if let Some(err) = &t.error {
            status.push_str(&format!(" · {err}"));
        }
        lines.push(format!("{dir} {}  {} ({})  {}  [{}]", short_id(&t.id), t.file_name, bytes(t.size), status, t.path));
    }
    lines.join("\n")
}

fn inspect_words(d: &QuickSendInspectDto) -> String {
    let mut lines = Vec::new();
    lines.push(format!("File: {} ({})", d.file_name, bytes(d.size)));
    if !d.sender_name.is_empty() {
        lines.push(format!("From: {}", d.sender_name));
    }
    if d.expired {
        lines.push("Status: expired".into());
    }
    lines.push(format!("Default download folder: {}", d.default_download_dir));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ps(s: &str) -> Result<Cmd, Usage> {
        parse_send(crate::cmd::shell_words(s))
    }

    fn pr(s: &str) -> Result<Cmd, Usage> {
        parse_receive(crate::cmd::shell_words(s))
    }

    /// Every `seedwell send` and `seedwell receive` form parses cleanly and rejects malformed flags;
    /// fails if flags or subcommands misparse.
    #[test]
    fn send_and_receive_commands_parse() {
        assert_eq!(
            ps("/tmp/a.zip").unwrap(),
            Cmd::Create { path: "/tmp/a.zip".into(), copy: false, expires_secs: None, wait: false, timeout_secs: None }
        );
        assert_eq!(
            ps("/tmp/a.zip --copy --expires 2h --wait --timeout 10m").unwrap(),
            Cmd::Create {
                path: "/tmp/a.zip".into(),
                copy: true,
                expires_secs: Some(7200),
                wait: true,
                timeout_secs: Some(600),
            }
        );
        assert_eq!(
            ps("/tmp/a.zip --expires none").unwrap(),
            Cmd::Create { path: "/tmp/a.zip".into(), copy: false, expires_secs: Some(0), wait: false, timeout_secs: None }
        );
        assert_eq!(ps("list").unwrap(), Cmd::List);
        assert_eq!(ps("cancel 1a2b3c4d").unwrap(), Cmd::Cancel { id: "1a2b3c4d".into() });
        assert_eq!(ps("inspect seedwell://send/ABC").unwrap(), Cmd::Inspect { link: "seedwell://send/ABC".into() });
        assert_eq!(
            pr("seedwell://send/ABC --to ~/Downloads --wait").unwrap(),
            Cmd::Receive {
                link: "seedwell://send/ABC".into(),
                to: Some("~/Downloads".into()),
                wait: true,
                timeout_secs: None,
            }
        );
        assert_eq!(
            pr("-").unwrap(),
            Cmd::Receive { link: "-".into(), to: None, wait: false, timeout_secs: None }
        );
        assert!(ps("").is_err());
        assert!(ps("cancel").is_err());
        assert!(pr("").is_err());
    }

    /// Failure: PowerShell on Windows pipes strings with a leading UTF-8 BOM (`\u{feff}`) and CRLF;
    /// `seedwell send inspect -` / `seedwell receive -` must strip the BOM instead of failing link parsing.
    #[test]
    fn piped_send_link_strips_utf8_bom_and_crlf() {
        assert_eq!(clean_link("\u{feff}seedwell://send/ABC\r\n").unwrap(), "seedwell://send/ABC");
        assert_eq!(clean_link("  \u{feff}seedwell://send/ABC  \n").unwrap(), "seedwell://send/ABC");
        assert!(clean_link("\u{feff}   \r\n").is_err());
    }
}
