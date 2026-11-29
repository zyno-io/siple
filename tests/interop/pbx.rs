//! Shared helper for the interop tests (see CONTRIBUTING.md, "Interop tests"): PBX settings and
//! the few PBX-side CLI checks that differ between FreeSWITCH and Asterisk. Std only.
//!
//! Each interop test file includes it with
//! `#[path = "../../../tests/interop/pbx.rs"] mod pbx;`.
//!
//! PBX-side checks (registrations, channel counts, hangup on panic) run only when `PBX_SSH` is
//! set in the env file: `PBX_SSH=local` runs `docker exec` on this machine (the CI fixtures),
//! any other value is an ssh destination whose host runs docker. Unset or empty: the checks are
//! skipped (`None`), which is the default for a developer without a private PBX.
//!
//! `PBX_CLI_REQUIRED=1` (written by the CI fixtures) turns a failing PBX CLI into a panic, so a
//! broken `docker exec` cannot silently skip every PBX-side assertion.
#![allow(dead_code)]

use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    FreeSwitch,
    Asterisk,
}

/// The env file: `$SIPLE_INTEROP_PBX_ENV`, else `tests/interop/pbx.env` at the repo root.
pub fn env() -> HashMap<String, String> {
    let path = std::env::var("SIPLE_INTEROP_PBX_ENV")
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| {
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/interop/pbx.env").to_string()
        });
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            l.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

/// `PBX_KIND`: `freeswitch` (default) or `asterisk`. Panics on anything else.
pub fn kind() -> Kind {
    match env().get("PBX_KIND").map(String::as_str) {
        None | Some("") | Some("freeswitch") => Kind::FreeSwitch,
        Some("asterisk") => Kind::Asterisk,
        Some(other) => panic!("PBX_KIND must be freeswitch or asterisk, got {other:?}"),
    }
}

/// Runs `cmd` in the PBX's CLI (`fs_cli -x` / `asterisk -rx`); `Some(stdout)` on exit 0.
/// With `PBX_CLI_REQUIRED=1`, panics instead of returning `None`.
pub fn cli(cmd: &str) -> Option<String> {
    let out = try_cli(cmd);
    if out.is_none() && env().get("PBX_CLI_REQUIRED").is_some_and(|v| v == "1") {
        panic!(
            "PBX_CLI_REQUIRED=1 but the PBX CLI failed for {cmd:?} (check PBX_SSH / PBX_CONTAINER)"
        );
    }
    out
}

/// [`cli`] without the `PBX_CLI_REQUIRED` panic (safe to call while unwinding).
fn try_cli(cmd: &str) -> Option<String> {
    let env = env();
    let ssh = env.get("PBX_SSH").map_or("", String::as_str);
    if ssh.is_empty() {
        return None;
    }
    let (default_container, tool, flag) = match kind() {
        Kind::FreeSwitch => ("siple-fs", "fs_cli", "-x"),
        Kind::Asterisk => ("siple-asterisk", "asterisk", "-rx"),
    };
    let container = env
        .get("PBX_CONTAINER")
        .filter(|c| !c.is_empty())
        .map_or(default_container, String::as_str);
    let out = if ssh == "local" {
        Command::new("docker")
            .args(["exec", container, tool, flag, cmd])
            .output()
    } else {
        Command::new("ssh")
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                ssh,
                &format!("docker exec {container} {tool} {flag} '{cmd}'"),
            ])
            .output()
    }
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Best effort: hang up every channel on the PBX.
pub fn hangup_all() {
    let _ = try_cli(match kind() {
        Kind::FreeSwitch => "hupall NORMAL_CLEARING",
        Kind::Asterisk => "channel request hangup all",
    });
}

/// Polls the PBX's channel list until it is empty, for up to `max`. `None` when the PBX CLI is
/// not available; `Some(false)` when channels remain at the deadline.
pub fn channels_drained(max: Duration) -> Option<bool> {
    let cmd = match kind() {
        Kind::FreeSwitch => "show channels",
        Kind::Asterisk => "core show channels count",
    };
    let deadline = Instant::now() + max;
    loop {
        let out = cli(cmd)?;
        println!("{cmd}: {}", out.trim().replace('\n', " | "));
        let empty = match kind() {
            Kind::FreeSwitch => out.lines().any(|l| l.trim() == "0 total."),
            Kind::Asterisk => out.lines().any(|l| l.trim() == "0 active channels"),
        };
        if empty {
            return Some(true);
        }
        if Instant::now() > deadline {
            return Some(false);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// One registration as the PBX reports it.
#[derive(Debug, Clone)]
pub struct Binding {
    /// `UDP`, `TCP` or `TLS`.
    pub transport: String,
    /// The contact's network port.
    pub port: String,
    /// The PBX's own text for the binding.
    pub raw: String,
}

/// The PBX's registration dump (`sofia status profile internal reg` / `database show registrar`).
pub fn registrations() -> Option<String> {
    cli(match kind() {
        Kind::FreeSwitch => "sofia status profile internal reg",
        // `pjsip show contacts` truncates the URI column (cutting `transport=TCP` to `TC`).
        Kind::Asterisk => "database show registrar",
    })
}

/// `user`'s binding in a [`registrations`] dump, if any.
pub fn binding(dump: &str, user: &str) -> Option<Binding> {
    match kind() {
        Kind::FreeSwitch => {
            // Blocks start at `Call-ID:`.
            let raw = dump
                .split("Call-ID:")
                .skip(1)
                .find(|b| field(b, "Auth-User").is_some_and(|v| v == user))
                .map(|b| format!("Call-ID:{b}"))?;
            let transport = raw
                .split_once("Registered(")
                .and_then(|(_, r)| r.split_once(')'))
                .map(|(t, _)| t.to_string())
                .unwrap_or_default();
            let port = field(&raw, "Port").unwrap_or_default().to_string();
            Some(Binding {
                transport,
                port,
                raw,
            })
        }
        // One AstDB line per contact: `/registrar/contact/<aor>;@<hash>: {"endpoint":"..","uri":"..",..}`.
        Kind::Asterisk => dump.lines().map(str::trim).find_map(|l| {
            let json = l.strip_prefix("/registrar/contact/")?;
            if json_str(json, "endpoint")? != user {
                return None;
            }
            let uri = json_str(json, "uri")?;
            let transport = uri
                .to_ascii_lowercase()
                .split(';')
                .skip(1)
                .find_map(|p| p.strip_prefix("transport=").map(str::to_ascii_uppercase))
                .unwrap_or_else(|| "UDP".to_string());
            let port = uri
                .split('@')
                .nth(1)
                .and_then(|h| h.split([';', '>']).next())
                .and_then(|h| h.rsplit(':').next())
                .unwrap_or_default()
                .to_string();
            Some(Binding {
                transport,
                port,
                raw: l.to_string(),
            })
        }),
    }
}

/// The string value of `"key":"value"` in a flat JSON object.
fn json_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":\"");
    let rest = &json[json.find(&pat)? + pat.len()..];
    rest.split('"').next()
}

fn field<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    block.lines().find_map(|l| {
        l.split_once(':')
            .filter(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim())
    })
}

/// Hangs up every PBX channel if the test panics, so a failed run doesn't leave calls (and
/// their RTP streams) running on the test PBX.
pub struct HangupOnPanic;

impl Drop for HangupOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            hangup_all();
        }
    }
}
