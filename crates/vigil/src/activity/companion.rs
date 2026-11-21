//! Jobs delegated through agent-companion.
//!
//! Its bridge (an MCP server child of the host agent) spawns one runtime per
//! job — `codex app-server`, `claude -p`, `opencode serve`, an ACP agent — and
//! records the job under `<host home>/agent-companion/executions/<id>.json`.
//! The host session can be idle while the job runs, and only some runtimes are
//! agents Vigil can read natively, so the record is the evidence: a job is work
//! while its record is live and names a live child of a live bridge. Bridge
//! loss ends the job (the bridge is its only observer), so an orphaned runtime
//! or a record left `running` by a crash is not work.
use super::collector::{native_json_bounded, ps_start, safe_id};
use super::text;
use crate::procscan::ProcRecord;
use std::collections::BTreeSet;
use std::path::Path;

/// The process census inside a record grows with every command the job runs.
const RECORD_BYTES: u64 = 8 * 1024 * 1024;
/// Record states with work outstanding. `stopping`, `cleanup_pending`,
/// `closed` and `unknown` are teardown or finished.
const LIVE: [&str; 3] = ["starting", "delivering", "running"];

#[derive(Debug, PartialEq, Eq)]
pub struct Job {
    /// The companion doing the work, as agent-companion names it.
    pub provider: String,
    /// The companion's own session id once known, else the execution id.
    pub id: String,
    /// The folder the job works in.
    pub project: Option<String>,
    /// The bridge that owns the runtime.
    pub bridge: u32,
    /// The session that delegated the job, as its agent names it.
    pub host_session: Option<String>,
    /// Who in that session owns the job: for a Claude host, the subagent's id.
    pub owner: Option<String>,
}

/// Live jobs under `homes`, judged against `records`. `bridges` are the PIDs of
/// running agent-companion bridges. Reads nothing unless a bridge has a child.
pub fn jobs(records: &[ProcRecord], bridges: &BTreeSet<u32>, homes: &[&Path]) -> Vec<Job> {
    let runtimes: Vec<_> = records
        .iter()
        .filter(|r| {
            r.same_user
                && !r.zombie
                && r.start_time > 0
                && r.parent.is_some_and(|parent| bridges.contains(&parent))
        })
        .collect();
    let Some(oldest) = runtimes.iter().map(|r| r.start_time).min() else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for home in homes {
        let Ok(dir) = std::fs::read_dir(home.join("agent-companion/executions")) else {
            continue;
        };
        for entry in dir.flatten() {
            let path = entry.path();
            // The bridge rewrites a live record after its runtime is born, so
            // a record finished before the oldest running job costs one stat.
            let written = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|t| t.as_secs() as i64);
            if path.extension().is_none_or(|e| e != "json") || written.is_none_or(|t| t < oldest) {
                continue;
            }
            let Some(v) = native_json_bounded(&path, RECORD_BYTES) else {
                continue;
            };
            let root = &v["processes"];
            let Some(runtime) = runtimes.iter().find(|r| {
                root["pid"].as_u64() == Some(r.pid.into())
                    && ps_start(text(root, "birthTime")) == Some(r.start_time)
            }) else {
                continue;
            };
            let id = [text(&v, "historyId"), text(&v, "executionId")]
                .into_iter()
                .find(|id| safe_id(id));
            let (Some(id), true, true) = (
                id,
                LIVE.contains(&text(&v, "state")),
                safe_id(text(&v, "provider")),
            ) else {
                continue;
            };
            let known = |key: &str| Some(text(&v, key).to_owned()).filter(|id| safe_id(id));
            jobs.push(Job {
                provider: text(&v, "provider").into(),
                id: id.into(),
                project: super::project(text(&v, "cwd")),
                bridge: runtime.parent.unwrap_or_default(),
                host_session: known("hostSessionId"),
                owner: known("owner"),
            });
        }
    }
    jobs
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HOST: u32 = 10;
    const BRIDGE: u32 = 11;
    const RUNTIME: u32 = 12;
    /// Sat Nov 7 2026 05:47:46 UTC: a single-digit day, as `ps` prints it once
    /// agent-companion has collapsed the padding.
    const BORN: i64 = 1_794_030_466;
    const BORN_PS: &str = "Sat Nov 7 05:47:46 2026";

    fn process(pid: u32, parent: u32, cmdline: &str) -> ProcRecord {
        ProcRecord {
            pid,
            parent: Some(parent),
            start_time: BORN,
            same_user: true,
            zombie: false,
            exe: cmdline.split(' ').next().unwrap().into(),
            cmdline: cmdline.into(),
        }
    }
    /// An idle host, its bridge and one runtime the bridge spawned.
    fn tree(runtime: &str) -> Vec<ProcRecord> {
        vec![
            process(HOST, 1, "claude"),
            process(
                BRIDGE,
                HOST,
                "node /agent-companion/bridge-server/server.mjs",
            ),
            process(RUNTIME, BRIDGE, runtime),
        ]
    }
    fn record(provider: &str, state: &str) -> serde_json::Value {
        json!({
            "executionId": "exec-1", "provider": provider, "state": state,
            "cwd": "/work/atlas-api", "historyId": "history-1",
            "hostSessionId": "host-session", "owner": "subagent-1",
            "processes": {"pid": RUNTIME, "pgid": RUNTIME, "birthTime": BORN_PS, "processes": []},
        })
    }
    fn home(record: &serde_json::Value) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("agent-companion/executions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("exec-1.json"), record.to_string()).unwrap();
        home
    }
    fn found(records: &[ProcRecord], record: &serde_json::Value) -> Vec<Job> {
        let home = home(record);
        jobs(records, &BTreeSet::from([BRIDGE]), &[home.path()])
    }

    #[test]
    fn a_running_job_is_work_whatever_the_companion_and_however_idle_its_host() {
        for (provider, runtime) in [
            ("codex", "/opt/homebrew/bin/codex app-server"),
            ("claude", "claude -p --input-format stream-json"),
            ("opencode", "opencode serve --hostname 127.0.0.1 --port 0"),
            ("copilot", "copilot --acp"),
        ] {
            assert_eq!(
                found(&tree(runtime), &record(provider, "running")),
                [Job {
                    provider: provider.into(),
                    id: "history-1".into(),
                    project: Some("atlas-api".into()),
                    bridge: BRIDGE,
                    host_session: Some("host-session".into()),
                    owner: Some("subagent-1".into()),
                }],
                "{provider}"
            );
        }
    }

    #[test]
    fn a_job_counts_from_its_first_recorded_process_until_teardown() {
        for (state, live) in [
            ("starting", true),
            ("delivering", true),
            ("running", true),
            ("stopping", false),
            ("cleanup_pending", false),
            ("closed", false),
            ("unknown", false),
        ] {
            let jobs = found(&tree("codex app-server"), &record("codex", state));
            assert_eq!(jobs.len(), usize::from(live), "{state}");
        }
    }

    #[test]
    fn the_execution_id_names_a_job_whose_companion_session_is_not_open_yet() {
        let mut starting = record("codex", "starting");
        starting["historyId"] = json!(null);
        let jobs = found(&tree("codex app-server"), &starting);
        assert_eq!(jobs[0].id, "exec-1");
    }

    #[test]
    fn a_record_without_its_live_bridge_child_is_not_work() {
        let live = record("codex", "running");
        let runtime = |edit: fn(&mut ProcRecord)| {
            let mut records = tree("codex app-server");
            edit(&mut records[2]);
            records
        };
        for (why, records) in [
            ("runtime exited", tree("codex app-server")[..2].to_vec()),
            ("pid reused", runtime(|r| r.start_time += 1)),
            ("bridge died", runtime(|r| r.parent = Some(1))),
            ("zombie", runtime(|r| r.zombie = true)),
            ("another user", runtime(|r| r.same_user = false)),
        ] {
            assert_eq!(found(&records, &live), [], "{why}");
        }
        // A sibling the bridge also spawned is not the recorded runtime.
        let mut other = live.clone();
        other["processes"]["pid"] = json!(RUNTIME + 1);
        assert_eq!(found(&tree("codex app-server"), &other), []);
    }

    #[test]
    fn a_record_last_written_before_the_runtime_was_born_is_not_read() {
        let home = home(&record("codex", "running"));
        let path = home.path().join("agent-companion/executions/exec-1.json");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(BORN as u64 - 60);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        let records = tree("codex app-server");
        assert_eq!(
            jobs(&records, &BTreeSet::from([BRIDGE]), &[home.path()]),
            []
        );
    }
}
