//! PID-file refcount — the Rust port of `lib/refcount.sh`.
//!
//! The on-disk pidfile body is BYTE-IDENTICAL to bash so the 5.7 cutover reads
//! either side. count/list parse ONLY the filename (the bash refcount tests
//! create empty-body pidfiles), while field extraction reads the body.

use std::path::{Path, PathBuf};

use serde_json::Value;

// ── filename model ─────────────────────────────────────────────────────────────

/// Parse a pidfile BASENAME (without `.pid`) into `(name, pid)`.
///
/// bash: `pid=${base##*-}` (after last `-`), `name=${base%-*}` (before last `-`).
/// So `app-vscode-copilot-chat-22222` -> `("app-vscode-copilot-chat", 22222)`,
/// `wrapper-1004` -> `("wrapper", 1004)`. Split on the LAST `-`. Returns None if
/// there is no `-` or the tail is not a u32.
pub fn parse_pidfile_basename(base: &str) -> Option<(String, u32)> {
    let idx = base.rfind('-')?;
    let name = &base[..idx];
    let pid_str = &base[idx + 1..];
    let pid = pid_str.parse::<u32>().ok()?;
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), pid))
}

/// Whether a pidfile `prefix` (== name) counts given the four activity flags.
///
/// `cli-claude`/`cli-codex`/`cli-copilot` gate on the matching flag; `app-codex`
/// gates on `codex` (shares `~/.codex/sessions`); `app-vscode-copilot-chat` gates
/// on `vscode`; `wrapper` ALWAYS counts; anything else never counts.
pub fn prefix_counts(prefix: &str, claude: bool, codex: bool, copilot: bool, vscode: bool) -> bool {
    match prefix {
        "cli-claude" => claude,
        "cli-codex" => codex,
        "cli-copilot" => copilot,
        "app-codex" => codex,
        "app-vscode-copilot-chat" => vscode,
        "wrapper" => true,
        _ => false,
    }
}

/// The `state` column for `list`: "active" if the prefix is gated on a true flag
/// (wrapper always active), else "idle".
fn prefix_state(
    prefix: &str,
    claude: bool,
    codex: bool,
    copilot: bool,
    vscode: bool,
) -> &'static str {
    let active = match prefix {
        "cli-claude" => claude,
        "cli-codex" => codex,
        "cli-copilot" => copilot,
        "app-codex" => codex,
        "app-vscode-copilot-chat" => vscode,
        "wrapper" => true,
        _ => false,
    };
    if active { "active" } else { "idle" }
}

// ── on-disk body (BYTE-IDENTICAL) ──────────────────────────────────────────────

/// Agent pidfile body, byte-identical to bash `vigil_refcount_touch`:
/// `{"pid":<n>,"comm":"<exe>","start_ts":<unix>,"name":"<name>"}\n`
/// with all `"` chars STRIPPED from `<exe>` (bash `${exe//\"/}` — removed, not
/// escaped). Hand-formatted (NOT serde_json) to preserve byte-identity.
pub fn pidfile_body(name: &str, pid: u32, exe: &str, start_ts: i64) -> String {
    let safe_exe = exe.replace('"', "");
    format!(
        "{{\"pid\":{pid},\"comm\":\"{safe_exe}\",\"start_ts\":{start_ts},\"name\":\"{name}\"}}\n"
    )
}

/// Wrapper pidfile body, byte-identical to bash `vigil_refcount_touch_wrapper`:
/// `{"pid":<n>,"comm":"wrapper","start_ts":<now>,"cmd":"<cmd>"}\n`
/// with all `"` chars stripped from `<cmd>`.
pub fn wrapper_pidfile_body(pid: u32, cmd: &str, now: i64) -> String {
    let safe_cmd = cmd.replace('"', "");
    format!("{{\"pid\":{pid},\"comm\":\"wrapper\",\"start_ts\":{now},\"cmd\":\"{safe_cmd}\"}}\n")
}

// ── field extraction (mirror _vigil_pidfile_field, pinned by parser_test) ───────

/// Extract a field from a pidfile JSON body as a STRING.
///
/// The files are real JSON, so we parse with serde_json and look up `key`:
///   - JSON integer -> its canonical integer string (no trailing `.0`)
///   - JSON string  -> the string content
///   - missing key  -> None
///
/// Reproduces the bash `_vigil_pidfile_field` results exactly: `field("start_ts")`
/// returns "1700000000" (NOT the pid), `field("name")` -> "cli-claude",
/// `field("nope")` on `{"pid":1234}` -> None, `field("SleepDisabled")` -> "1".
pub fn field(json_body: &str, key: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json_body.trim()).ok()?;
    let val = v.get(key)?;
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i.to_string())
            } else if let Some(u) = n.as_u64() {
                Some(u.to_string())
            } else {
                // Non-integral number: fall back to its canonical JSON repr.
                Some(n.to_string())
            }
        }
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

// ── directory operations ───────────────────────────────────────────────────────

/// One parsed pidfile entry from the active dir.
#[derive(Debug, Clone)]
pub struct PidEntry {
    pub path: PathBuf,
    pub name: String,
    pub pid: u32,
    pub mtime: i64,
    pub body: String,
}

/// Whole-second mtime for a path, or 0 (mirrors bash `stat -f %m || echo 0`).
fn mtime_secs_or_zero(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// List `*.pid` in `active_dir` (non-recursive, maxdepth 1), parse each basename
/// and read each body. Entries whose basename does not parse are skipped.
pub fn read_entries(active_dir: &Path) -> Vec<PidEntry> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(active_dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(base) = fname.strip_suffix(".pid") else {
            continue;
        };
        let Some((name, pid)) = parse_pidfile_basename(base) else {
            continue;
        };
        let mtime = mtime_secs_or_zero(&path);
        let body = std::fs::read_to_string(&path).unwrap_or_default();
        out.push(PidEntry {
            path,
            name,
            pid,
            mtime,
            body,
        });
    }
    out
}

/// Activity-filtered count (`vigil_refcount_count`). Missing dir -> 0.
pub fn count(active_dir: &Path, claude: bool, codex: bool, copilot: bool, vscode: bool) -> u32 {
    read_entries(active_dir)
        .iter()
        .filter(|e| prefix_counts(&e.name, claude, codex, copilot, vscode))
        .count() as u32
}

/// Raw count of all `*.pid` (`vigil_refcount_count_total`). Missing dir -> 0.
pub fn count_total(active_dir: &Path) -> u32 {
    read_entries(active_dir).len() as u32
}

/// List rows `<pid>\t<name>\t<age_secs>\t<state>` (`vigil_refcount_list`).
/// `state`: per prefix gated by the matching flag -> "active" else "idle";
/// wrapper -> "active".
pub fn list(
    active_dir: &Path,
    now: i64,
    claude: bool,
    codex: bool,
    copilot: bool,
    vscode: bool,
) -> Vec<(u32, String, i64, &'static str)> {
    read_entries(active_dir)
        .into_iter()
        .map(|e| {
            let state = prefix_state(&e.name, claude, codex, copilot, vscode);
            (e.pid, e.name, now - e.mtime, state)
        })
        .collect()
}

/// `kill(pid, 0) == 0` — true iff the PID exists (and we may signal it).
pub(crate) fn pid_alive(pid: u32) -> bool {
    // SAFETY: kill with signal 0 performs no signal delivery, only existence /
    // permission checking; always safe to call.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basename_last_dash() {
        assert_eq!(
            parse_pidfile_basename("app-vscode-copilot-chat-22222"),
            Some(("app-vscode-copilot-chat".into(), 22222))
        );
        assert_eq!(
            parse_pidfile_basename("wrapper-1004"),
            Some(("wrapper".into(), 1004))
        );
        assert_eq!(parse_pidfile_basename("nodash"), None);
    }
}
