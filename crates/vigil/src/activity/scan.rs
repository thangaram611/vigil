//! PURE per-agent session-mtime activity scan — the Rust port of the
//! `vigil_agent_*` functions in `lib/activity.sh`.
//!
//! IO happens only through paths passed in by the caller; there is no env read.
//! The `find -mmin -N` whole-minute round-up is reproduced exactly (see §6 of
//! the 5.3 spec and the formula on [`is_active`]).

use std::path::{Path, PathBuf};

use walkdir::WalkDir;

/// The three CLI agents with a session-dir activity signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Agent {
    Claude,
    Codex,
    Copilot,
}

impl Agent {
    /// `"claude" | "codex" | "copilot"`.
    pub fn token(&self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Copilot => "copilot",
        }
    }

    /// The session subdir appended under the provider home:
    /// claude -> `projects`, codex -> `sessions`, copilot -> `session-state`.
    pub fn session_subdir(&self) -> &'static str {
        match self {
            Agent::Claude => "projects",
            Agent::Codex => "sessions",
            Agent::Copilot => "session-state",
        }
    }

    /// The whole-name glob for the agent's per-turn file.
    pub fn pattern(&self) -> AgentGlob {
        match self {
            Agent::Claude => AgentGlob::Suffix(".jsonl"),
            Agent::Codex => AgentGlob::PrefixSuffix("rollout-", ".jsonl"),
            Agent::Copilot => AgentGlob::Exact("events.jsonl"),
        }
    }
}

/// A tiny whole-name glob matcher (so the pure scan fn takes no shell string).
///
/// claude: `Suffix(".jsonl")`; codex: `PrefixSuffix("rollout-", ".jsonl")`;
/// copilot: `Exact("events.jsonl")`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AgentGlob {
    Exact(&'static str),
    Suffix(&'static str),
    PrefixSuffix(&'static str, &'static str),
}

impl AgentGlob {
    pub fn matches(&self, file_name: &str) -> bool {
        match self {
            AgentGlob::Exact(s) => file_name == *s,
            AgentGlob::Suffix(s) => file_name.ends_with(s),
            AgentGlob::PrefixSuffix(p, s) => file_name.starts_with(p) && file_name.ends_with(s),
        }
    }
}

/// resolved-provider-home form (daemon): `VigilConfig.<provider>_home` is
/// already `.../.claude`, so this just joins the subdir.
pub fn session_dir_from_provider_home(provider_home: &Path, agent: Agent) -> PathBuf {
    provider_home.join(agent.session_subdir())
}

/// The `find -mmin -N` window, in whole seconds. See [`is_active`].
fn window_secs(idle_after_sec: u32) -> i64 {
    // mins = ceil(secs / 60), floored at 1 (BSD `find -mmin` is whole-minute).
    let secs = idle_after_sec as i64;
    let mut mins = (secs + 59) / 60;
    if mins < 1 {
        mins = 1;
    }
    mins * 60
}

/// Whole-second mtime (st_mtime truncated to seconds) for a path, or None.
///
/// Uses whole seconds — NOT nanosecond precision — to match BSD `find -mmin`
/// granularity.
fn mtime_secs(path: &Path) -> Option<i64> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let dur = mtime.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(dur.as_secs() as i64)
}
/// Exact-file fallback eligibility, without borrowing a sibling's activity.
pub fn recent_file(path: &Path, idle_after_sec: u32, now: i64) -> bool {
    mtime_secs(path).is_some_and(|mtime| now - mtime < window_secs(idle_after_sec))
}

/// Every entry under `dir` that can hold or be one of `agent`'s transcripts.
///
/// A Claude project directory also holds whatever an agent leaves there, so
/// below a session only its `subagents` directory is entered
/// (`<project>/<session>.jsonl`, `<project>/<session>/subagents/..`). Walked in
/// full, 62,817 files for 231 transcripts cost each caller 1.3 s: a daemon tick
/// with a Claude host not yet identified, `vigil status`, `vigil doctor`
/// (measured 2026-12-23).
fn walk(dir: &Path, agent: Agent) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(dir)
        .into_iter()
        .filter_entry(move |e| {
            !(agent == Agent::Claude && e.depth() == 3 && e.file_name() != "subagents")
        })
        .filter_map(Result::ok)
}

/// True iff any transcript of `agent` under `dir` (by name, like
/// `find -type f -name PAT`, wherever [`walk`] goes) was modified within the
/// idle window measured from `now`. Missing/unreadable/empty dir -> false.
///
/// ```text
///   secs        = idle_after_sec
///   mins        = max(1, ceil(secs / 60))           // ceil to whole minutes, floor 1
///   window_secs = mins * 60
///   active iff exists matching file with (now - mtime_secs) < window_secs   // STRICT <
/// ```
///
/// We use STRICT `<` (the BSD `find -mmin -N` selects files strictly newer than
/// N minutes). Short-circuits on the first matching recent file (mirrors
/// `find ... -print -quit`).
pub fn is_active(dir: &Path, agent: Agent, idle_after_sec: u32, now: i64) -> bool {
    is_active_where(dir, agent, idle_after_sec, now, |_| true)
}

/// The same bounded fallback, restricted to evidence the caller has not resolved.
pub fn is_active_where(
    dir: &Path,
    agent: Agent,
    idle_after_sec: u32,
    now: i64,
    eligible: impl Fn(&Path) -> bool,
) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let window = window_secs(idle_after_sec);
    let pattern = agent.pattern();
    for entry in walk(dir, agent) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        if !pattern.matches(name) || !eligible(entry.path()) {
            continue;
        }
        if let Some(m) = mtime_secs(entry.path())
            && (now - m) < window
        {
            return true; // short-circuit, like find -print -quit
        }
    }
    false
}

/// Newest matching file mtime (unix secs) under `dir`, or None.
pub fn latest_activity_mtime(dir: &Path, agent: Agent) -> Option<i64> {
    if !dir.is_dir() {
        return None;
    }
    let mut latest: Option<i64> = None;
    let pattern = agent.pattern();
    for entry in walk(dir, agent) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        if !pattern.matches(name) {
            continue;
        }
        if let Some(m) = mtime_secs(entry.path()) {
            latest = Some(latest.map_or(m, |l| l.max(m)));
        }
    }
    latest
}

/// `now - latest_mtime`, or None when no matching file (diagnostics).
pub fn latest_activity_age_secs(dir: &Path, agent: Agent, now: i64) -> Option<i64> {
    latest_activity_mtime(dir, agent).map(|m| now - m)
}

/// Tri-state for status: None = dir absent; else Active/Idle from [`is_active`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AgentState {
    None,
    Active,
    Idle,
}

/// `vigil_agent_state`: `none` if dir absent, else active/idle.
pub fn agent_state(dir: &Path, agent: Agent, idle_after_sec: u32, now: i64) -> AgentState {
    if !dir.is_dir() {
        return AgentState::None;
    }
    if is_active(dir, agent, idle_after_sec, now) {
        AgentState::Active
    } else {
        AgentState::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_rounds_up_to_whole_minutes() {
        assert_eq!(window_secs(300), 300); // 5 min
        assert_eq!(window_secs(1), 60); // ceil(1/60)=1 -> 60
        assert_eq!(window_secs(0), 60); // floored at 1
        assert_eq!(window_secs(61), 120); // ceil(61/60)=2 -> 120
    }

    #[test]
    fn glob_matchers() {
        assert!(Agent::Claude.pattern().matches("abc.jsonl"));
        assert!(!Agent::Claude.pattern().matches("abc.txt"));
        assert!(Agent::Codex.pattern().matches("rollout-x.jsonl"));
        assert!(!Agent::Codex.pattern().matches("other-x.jsonl"));
        assert!(Agent::Copilot.pattern().matches("events.jsonl"));
        assert!(!Agent::Copilot.pattern().matches("notes.txt"));
    }

    /// Set a file's mtime to `secs` unix epoch (whole seconds; no new dependency).
    fn set_mtime(path: &Path, secs: i64) {
        use std::fs::{File, FileTimes};
        use std::time::{Duration, SystemTime};
        let f = File::options().write(true).open(path).unwrap();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64);
        f.set_times(FileTimes::new().set_accessed(t).set_modified(t))
            .unwrap();
    }

    #[test]
    fn claude_transcripts_are_a_sessions_file_and_its_subagents() {
        let now = 1_000_000;
        let tree = |files: &[&str]| {
            let projects = tempfile::tempdir().unwrap();
            for rel in files {
                let f = projects.path().join(rel);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, b"x").unwrap();
                set_mtime(&f, now);
            }
            projects
        };
        // What an agent leaves in a project directory is not a transcript.
        let left = [
            "p/scratch/step1/out.jsonl",
            "p/scratch/out.jsonl",
            "p/s1/tool-results/rows.jsonl",
        ];
        let projects = tree(&left);
        assert!(!is_active(projects.path(), Agent::Claude, 300, now));
        assert_eq!(latest_activity_mtime(projects.path(), Agent::Claude), None);
        for transcript in [
            "p/s1.jsonl",
            "p/s1/subagents/agent-a.jsonl",
            "p/s1/subagents/workflows/w1/agent-b.jsonl",
        ] {
            let projects = tree(&[&left[..], &[transcript]].concat());
            assert!(
                is_active(projects.path(), Agent::Claude, 300, now),
                "{transcript}"
            );
        }
        // Codex files its sessions by date, three directories down.
        let sessions = tree(&["2026/12/23/rollout-a.jsonl"]);
        assert!(is_active(sessions.path(), Agent::Codex, 300, now));
    }

    #[test]
    fn is_active_strict_less_than_window_boundary() {
        // window_secs(300) == 300; is_active uses STRICT `(now - m) < window`.
        // Place ONE matching file at a fixed mtime, then sweep `now` across the
        // boundary. Expecteds derived from `(now - m) < 300`:
        //   now - m = 299 -> 299 < 300 == true  (active)
        //   now - m = 300 -> 300 < 300 == false (idle: equal is NOT recent)
        //   now - m = 301 -> 301 < 300 == false (idle: older)
        //   now - m = 0   -> 0 < 300   == true  (active: just modified)
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let f = dir.join("a.jsonl"); // matches Claude Suffix(".jsonl")
        std::fs::write(&f, b"x").unwrap();
        let m: i64 = 1_000_000;
        set_mtime(&f, m);
        let cases: &[(i64, bool, &str)] = &[
            (m, true, "now==mtime -> age 0 < 300"),
            (m + 299, true, "age 299 < 300"),
            (m + 300, false, "age 300 NOT < 300 (strict boundary)"),
            (m + 301, false, "age 301 NOT < 300"),
        ];
        for &(now, want, label) in cases {
            assert_eq!(
                is_active(dir, Agent::Claude, 300, now),
                want,
                "is_active boundary: {label}"
            );
        }
    }
}
