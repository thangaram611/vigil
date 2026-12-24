//! End-to-end CLI tests for the native `vigil status` / `vigil doctor` commands
//! (Phase 5.7 Commit 4) driving the built binary via CARGO_BIN_EXE_vigil in a
//! hermetic sandbox.
//!
//! The byte-exact `--json` schema is proven at the snapshot level in
//! `src/check/tests.rs` against the Gate-0 golden (with `FakeSleep`/`FakeProbe`
//! seams). Driving the LIVE binary cannot pin the real `/usr/bin/pmset`
//! SleepDisabled read or the real-wall-clock `find -mmin` activity age, so these
//! tests assert the COMMAND-path wiring: the version line is present and first,
//! the schema is valid + complete, the deterministic keys match the golden, the
//! text blocks carry the machine-relevant strings, and the doctor three-state
//! exit codes are correct.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Build a `Command` for the binary under test with a clean, deterministic env.
fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_vigil"))
}

/// A throwaway sandbox dir tree mirroring the Gate-0 fixtures' shape (codex
/// session present + pinned mtime so `exists:true`).
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "vigil-sd-cli-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let codex_sessions = root.join("home/provider/codex/sessions/2026/06/12");
        std::fs::create_dir_all(&codex_sessions).unwrap();
        std::fs::create_dir_all(root.join("state/active")).unwrap();
        std::fs::create_dir_all(root.join("logs")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        let codex_file = codex_sessions.join("rollout-2026-06-12T00-00-00-test.jsonl");
        std::fs::write(&codex_file, "").unwrap();
        // Pin the codex session mtime well into the past so the real-wall-clock
        // `find -mmin` activity probe reads it as IDLE (not active) — matching the
        // Gate-0 golden capture (which used a 2023 mtime for the same reason).
        pin_old_mtime(&codex_file);

        // A PATH-prepended stub dir with a `launchctl` that always fails (= "not
        // loaded"), so launchd / scan / root-helper readings are deterministic on
        // any host (the live binary resolves `launchctl` via PATH). pmset /
        // caffeinate still resolve from the real PATH appended after it.
        let stub_bin = root.join("stub-bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        write_exec(&stub_bin.join("launchctl"), "#!/bin/sh\nexit 1\n");

        Sandbox { root }
    }

    /// The common deterministic env shared by every status capture. Pins the
    /// fixture seams so thermal/battery/assertions/vscode are reproducible and
    /// prepends the launchctl-failing stub dir to PATH; the live `/usr/bin/pmset`
    /// SleepDisabled read remains machine-dependent (asserted as a 0|1 wildcard).
    fn apply_env(&self, cmd: &mut Command) {
        let home = self.root.join("home");
        let real_path = std::env::var("PATH").unwrap_or_default();
        let path = format!("{}:{}", self.root.join("stub-bin").display(), real_path);
        cmd.env("PATH", path)
            .env("HOME", &home)
            .env("VIGIL_INSTALL_DIR", self.root.join("install"))
            // Point the privileged root tree at an absent sandbox path so the
            // helper IPC dirs are missing on ANY host → `power_helper_ok=false`
            // (the real `/Library/Application Support/vigil` may exist on a dev
            // box where vigil is actually installed). status/doctor never call
            // `validate_security_paths`, so this override is safe here.
            .env("VIGIL_ROOT_DIR", self.root.join("root"))
            .env("VIGIL_STATE_DIR", self.root.join("state"))
            .env("VIGIL_LOG_DIR", self.root.join("logs"))
            .env("VIGIL_CONFIG_FILE", self.root.join("no.conf"))
            .env("VIGIL_CLAUDE_HOME", home.join("provider/claude"))
            .env("VIGIL_CODEX_HOME", home.join("provider/codex"))
            .env("VIGIL_COPILOT_HOME", home.join("provider/copilot"))
            .env(
                "VIGIL_THERMAL_FIXTURE",
                "Note: No CPU power status has been recorded",
            )
            .env(
                "VIGIL_BATTERY_FIXTURE",
                "Now drawing from 'AC Power'\n -InternalBattery-0\t90%; charged; 0:00 remaining present: true",
            )
            .env("VIGIL_ASSERTIONS_FIXTURE", "")
            .env("VIGIL_VSCODE_PS_FIXTURE", "");
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Set a file's mtime far in the past (via `touch -t`) so `find -mmin +N` reads it
/// as idle. Uses the system `touch` to stay dependency-free in the test crate.
fn pin_old_mtime(path: &Path) {
    let _ = Command::new("touch")
        .arg("-t")
        .arg("202001010000")
        .arg(path)
        .status();
}

/// Write an executable shell stub.
fn write_exec(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    let mut perm = std::fs::metadata(path).unwrap().permissions();
    perm.set_mode(0o755);
    std::fs::set_permissions(path, perm).unwrap();
}

fn run(args: &[&str], sbx: &Sandbox) -> (i32, String, String) {
    let mut cmd = bin();
    sbx.apply_env(&mut cmd);
    cmd.args(args.iter().map(OsString::from));
    let out = cmd.output().expect("spawn vigil");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A tiny flat-JSON reader: returns the top-level `"key": value` strings (value
/// verbatim up to the line-ending comma). Sufficient for the flat status schema
/// (sub-objects are returned as their raw `{...}` / `[...]` text).
fn flat_json(s: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for line in s.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix('"')
            && let Some((k, v)) = rest.split_once("\": ")
        {
            let v = v.trim_end_matches(',').to_string();
            m.insert(k.to_string(), v);
        }
    }
    m
}

// ── status --json ─────────────────────────────────────────────────────────────

#[test]
fn status_json_version_is_first_key_and_four() {
    let sbx = Sandbox::new("jsonver");
    let (code, out, _err) = run(&["status", "--json"], &sbx);
    assert_eq!(code, 0, "status --json always exits 0");
    // The opening `{` then `"version": 4,` as the FIRST key.
    let mut lines = out.lines();
    assert_eq!(lines.next(), Some("{"));
    assert_eq!(
        lines.next(),
        Some("  \"version\": 4,"),
        "version must be the first key with value 4"
    );
}

#[test]
fn status_json_schema_is_complete_and_deterministic() {
    let sbx = Sandbox::new("jsonschema");
    let (code, out, _err) = run(&["status", "--json"], &sbx);
    assert_eq!(code, 0);
    let m = flat_json(&out);

    // Every frozen key (+ version) is present.
    for key in [
        "version",
        "launchd_loaded",
        "daemon_pid",
        "daemon_scan_state",
        "daemon_scan_age_secs",
        "activity",
        "cached_policy",
        "idle_window_minutes",
        "agents",
        "provider_roots",
        "power_hold_mode",
        "pmset_disablesleep",
        "baseline",
        "caffeinate_pid",
        "caffeinate_alive",
        "thermal",
        "battery",
        "power_helper",
        "power_assertions_state",
        "power_assertions",
    ] {
        assert!(m.contains_key(key), "missing --json key: {key}");
    }

    // The deterministic (fixture-pinned / clean-state) values.
    assert_eq!(m["version"], "4");
    assert_eq!(m["launchd_loaded"], "false");
    assert_eq!(m["daemon_pid"], "null");
    assert_eq!(m["daemon_scan_state"], "\"unloaded\"");
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    for counter in ["working", "waiting", "idle", "wrappers", "uncertain_demand"] {
        assert_eq!(value["activity"][counter], 0, "isolated fixture {counter}");
    }
    // Live process discovery can see cold orphan markers outside the isolated
    // provider roots. They must remain unknown and supply no exact work.
    assert!(
        value["activity"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|session| session["state"] == "unknown")
    );
    assert_eq!(value["cached_policy"], serde_json::Value::Null);
    assert!(
        value.get("refcount_active").is_none(),
        "legacy ratios are removed"
    );
    assert_eq!(m["idle_window_minutes"], "5");
    assert_eq!(m["power_hold_mode"], "\"best-effort\"");
    assert_eq!(m["thermal"], "\"ok\"");
    assert_eq!(m["battery"], "\"AC 90%\"");
    assert_eq!(value["power_helper"]["binary_valid"], false);
    assert_eq!(value["power_helper"]["ipc_permissions_valid"], false);
    assert_eq!(value["power_helper"]["responsiveness"], "unchecked");
    assert_eq!(m["power_assertions_state"], "\"none\"");
    assert_eq!(m["power_assertions"], "[]");
    // pmset_disablesleep is a live `/usr/bin/pmset` read (machine-dependent) →
    // assert only that it is the unquoted 0|1 the schema requires.
    assert!(
        m["pmset_disablesleep"] == "0" || m["pmset_disablesleep"] == "1",
        "pmset_disablesleep must be unquoted 0|1, got {}",
        m["pmset_disablesleep"]
    );
    // codex provider session dir exists (pinned fixture); agents object closed enum.
    assert!(out.contains("\"exists\":true"), "codex session dir exists");
    assert!(out.contains("\"vscode_copilot_chat\":\"none\""));
}

#[test]
fn status_json_is_valid_json() {
    let sbx = Sandbox::new("jsonvalid");
    let (_code, out, _err) = run(&["status", "--json"], &sbx);
    serde_json::from_str::<serde_json::Value>(&out).expect("status --json must be parseable JSON");
}

#[test]
fn status_distinguishes_fresh_activity_from_legacy_and_stale_cached_policy() {
    let sbx = Sandbox::new("cached-policy");
    let tick_file = sbx.state_dir().join("daemon.tick");
    let legacy = "pid=4242\nupdated_at=1700000000\ntick_secs=5\nrefcount_active=4\ndesired_hold=1\nengaged=1\nthermal_cut=0\nbattery_cut=0\ncooling=0\nmode=auto\n";
    std::fs::write(&tick_file, legacy).unwrap();
    let (code, out, _) = run(&["status", "--json"], &sbx);
    assert_eq!(code, 0);
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["activity"]["working"], 0);
    assert_eq!(value["cached_policy"]["version"], 1);
    assert_eq!(value["cached_policy"]["working"], serde_json::Value::Null);
    assert_eq!(value["cached_policy"]["reason"], "legacy-policy");
    assert_eq!(value["cached_policy"]["refresh_supported"], false);

    let tick = vigil::daemon::tick::TickSnapshot {
        pid: 4242,
        daemon_start: Some(1699999900),
        updated_at: 1700000000,
        working: Some(4),
        desired_hold: true,
        engaged: true,
        ..Default::default()
    };
    std::fs::write(&tick_file, vigil::daemon::tick::render(&tick)).unwrap();
    let (code, out, _) = run(&["status", "--json"], &sbx);
    assert_eq!(code, 0);
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["activity"]["working"], 0);
    assert_eq!(value["cached_policy"]["working"], 4);
    assert_eq!(value["cached_policy"]["identity_matches"], false);
    assert!(value["cached_policy"]["age_secs"].as_i64().unwrap() > 15);
    assert_eq!(
        std::fs::read_to_string(tick_file).unwrap(),
        vigil::daemon::tick::render(&tick)
    );
}

#[test]
fn status_and_debug_share_cached_vscode_gate_without_writes() {
    let sbx = Sandbox::new("cached-vscode");
    let state = sbx.state_dir().join("vscode-copilot-chat.state");
    // Far-future gate: both readers must honor it only with a present host.
    std::fs::write(
        &state,
        "active_until\t9999999999\nlast_scan\t1\nprimed\t1\n",
    )
    .unwrap();
    for (host, demand) in [
        ("", false),
        (
            "/Applications/Visual Studio Code.app/Contents/MacOS/Electron",
            true,
        ),
    ] {
        for subcommand in ["status", "debug"] {
            let before = tree_snapshot(&sbx.root);
            let mut cmd = bin();
            sbx.apply_env(&mut cmd);
            let out = cmd
                .args([subcommand, "--json"])
                .env("VIGIL_VSCODE_PS_FIXTURE", host)
                .output()
                .unwrap();
            assert!(out.status.success());
            let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                value["activity"]["vscode"], demand,
                "{subcommand}: cached gate + host"
            );
            assert_eq!(
                before,
                tree_snapshot(&sbx.root),
                "{subcommand} must not rescan or rewrite the gate"
            );
        }
    }
}

// ── status text ───────────────────────────────────────────────────────────────

#[test]
fn status_text_blocks_and_hint() {
    let sbx = Sandbox::new("text");
    let (code, out, _err) = run(&["status"], &sbx);
    assert_eq!(code, 0);
    assert!(out.starts_with("vigil status\n"));
    for needle in [
        "  Vigil is not running",
        "  Your Mac sleeps on its usual schedule",
        "  power",
        // The value is this machine's own sleep setting, not the sandbox's.
        "    sleep:         ",
        "    thermal:       ok",
        "    battery:       AC 90%",
        "  service",
        "    daemon:        not running",
        "    root helper:   not loaded",
        "    keep awake:    while agents are working",
        "  more: 'vigil status --verbose' shows the evidence behind each line",
    ] {
        assert!(
            out.contains(needle),
            "status text missing: {needle:?}\n{out}"
        );
    }
    // The summary speaks plainly; the code's own terms wait for --verbose.
    for term in [
        "cached policy",
        "hold=",
        "uncertain",
        "sessions:",
        "launchd:",
    ] {
        assert!(!out.contains(term), "default status says {term:?}\n{out}");
    }
    assert!(
        !out.contains("provider roots:"),
        "default hides provider roots"
    );
}

#[test]
fn status_verbose_adds_provider_roots_and_assertions() {
    let sbx = Sandbox::new("verbose");
    let (code, out, _err) = run(&["status", "--verbose"], &sbx);
    assert_eq!(code, 0);
    assert!(out.contains("  Vigil is not running"), "summary first");
    for needle in [
        "  evidence: service",
        "    launchd:      no",
        "    scan:          not running",
        "    root helper:   not loaded; responsiveness unchecked (asked only while a hold is on)",
        "  evidence: a scan made just now",
        "    sessions:      0 working / 0 waiting / 0 idle /",
        "  evidence: power",
        "    assertions:    none",
    ] {
        assert!(out.contains(needle), "verbose missing: {needle:?}\n{out}");
    }
    assert!(out.contains("  provider roots:"));
    assert!(
        out.contains("exists=yes state=none") || out.contains("exists=yes state=unknown"),
        "unobserved or cold-orphan Codex state is never fabricated working"
    );
    assert!(out.contains("  power assertions:"));
    assert!(out.contains("    (none)"));
}

#[test]
fn usage_error_exits_one_with_subcommand_usage() {
    // A bad flag on status/doctor is a usage violation => exit 1 (NOT 64) with that
    // subcommand's own usage line on stderr. Each row keeps its own Sandbox.
    let cases: &[(&str, &str, &str)] = &[
        ("usage", "status", "usage: vigil status [--json|--verbose]"),
        (
            "docusage",
            "doctor",
            "usage: vigil doctor [--power] [--verbose]",
        ),
    ];
    for &(label, sub, usage) in cases {
        let sbx = Sandbox::new(label);
        let (code, _out, err) = run(&[sub, "--bogus"], &sbx);
        assert_eq!(code, 1, "{sub} usage violation exits 1, not 64");
        assert!(err.contains(usage), "{sub} stderr should contain {usage:?}");
    }
}

// ── doctor ────────────────────────────────────────────────────────────────────

#[test]
fn doctor_not_installed_exits_one() {
    let sbx = Sandbox::new("docfresh");
    // Remove the state dir so no install_markers exist → not installed.
    std::fs::remove_dir_all(sbx.state_dir()).unwrap();
    let (code, out, _err) = run(&["doctor"], &sbx);
    assert_eq!(code, 1, "not-installed doctor exits 1");
    for needle in [
        "vigil doctor",
        "  platform",
        "  dependencies",
        "  privileged helper",
        "  user agent",
        "  providers",
        "state:  not installed",
        "result: setup required",
        "next:   vigil setup",
        "use 'vigil doctor --verbose'",
    ] {
        assert!(out.contains(needle), "doctor missing: {needle:?}\n{out}");
    }
    assert!(
        !out.contains("provider roots:"),
        "default doctor hides provider roots"
    );
}

#[test]
fn doctor_partial_install_needs_repair() {
    let sbx = Sandbox::new("docpartial");
    // state dir EXISTS (Sandbox::new created it) → one install marker → needs repair.
    assert!(Path::new(&sbx.state_dir()).is_dir());
    let (code, out, _err) = run(&["doctor"], &sbx);
    assert_eq!(code, 1, "needs-repair doctor exits 1");
    assert!(out.contains("state:  needs repair"), "{out}");
    assert!(out.contains("next:   vigil setup"));
}

/// The installed root helper stays until `vigil setup` replaces it, and an old
/// one never lets go of a hold by itself.
#[test]
fn doctor_warns_about_a_root_helper_without_a_lease() {
    let sbx = Sandbox::new("doclease");
    let none = "none (this root helper predates expiring holds; run vigil setup)";
    for (args, row) in [
        (&["doctor"][..], format!("    hold lease:    {none}\n")),
        (
            &["doctor", "--power"],
            format!("  hold lease:         {none}\n"),
        ),
    ] {
        let mut cmd = bin();
        sbx.apply_env(&mut cmd);
        // Root-owned, and fails when asked for its lease, as an old helper does.
        let out = cmd
            .args(args)
            .env("VIGIL_ROOT_HELPER", "/usr/bin/false")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        assert!(out.contains(&row), "{args:?}: {out}");
    }
}

#[test]
fn doctor_verbose_shows_paths_and_provider_roots() {
    let sbx = Sandbox::new("docverbose");
    std::fs::remove_dir_all(sbx.state_dir()).unwrap();
    let (code, out, _err) = run(&["doctor", "--verbose"], &sbx);
    assert_eq!(code, 1);
    assert!(out.contains("  paths"));
    assert!(out.contains("LaunchAgent:"));
    assert!(out.contains("  provider roots:"));
    assert!(
        out.contains("state=none"),
        "codex provider state in doctor verbose"
    );
}

#[test]
fn doctor_power_nonzero_when_helper_unavailable() {
    let sbx = Sandbox::new("docpower");
    let (code, out, _err) = run(&["doctor", "--power"], &sbx);
    assert_eq!(code, 1, "power doctor fails when IPC unavailable");
    for needle in [
        "vigil power doctor",
        "  power hold mode:    best-effort",
        "  display sleep:      allowed",
        "  root helper:        FAIL (missing or invalid installation)",
        "  responsiveness:     unchecked",
        "  thermal:            ok",
        "  battery:            AC 90%",
        "  power assertions:   none",
        "result: 1 power path check(s) failed",
        "next:   vigil setup",
    ] {
        assert!(
            out.contains(needle),
            "power doctor missing: {needle:?}\n{out}"
        );
    }
}

/// Diagnostics must leave provider, state and privileged IPC trees untouched,
/// including directory mtimes. Creating and deleting a helper request is still
/// a write even when no artifact remains after its timeout.
#[test]
fn diagnostics_are_read_only_including_helper_ipc() {
    let sbx = Sandbox::new("readonly-ipc");
    let uid = vigil::config::get_uid();
    for sub in [
        format!("root/helper/requests/{uid}"),
        format!("root/helper/responses/{uid}"),
        "root/helper/state".to_string(),
        "root/helper/logs".to_string(),
    ] {
        let dir = sbx.root.join(sub);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seed"), "unchanged\n").unwrap();
    }
    for args in [
        vec!["status", "--json"],
        vec!["doctor"],
        vec!["doctor", "--power"],
        vec!["debug", "--json"],
    ] {
        let before = tree_snapshot(&sbx.root);
        let _ = run(&args, &sbx);
        assert_eq!(
            before,
            tree_snapshot(&sbx.root),
            "{args:?} must not write even transient IPC requests"
        );
    }
}

/// Stands in for the daemon: the process table shows `vigil daemon`, run from the
/// sandbox's installed `vigil`. It is bash, waiting for input that never comes. It
/// ends by itself after 5 minutes, and at once when the test's end of the pipe goes.
struct StandInDaemon(std::process::Child);

impl StandInDaemon {
    fn start(sbx: &Sandbox) -> Self {
        use std::os::unix::process::CommandExt;
        // A link, not a copy: macOS kills a copy of a system binary.
        let installed = sbx.root.join("install/bin/vigil");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/bin/bash", &installed).unwrap();
        // The script that `daemon` names, in the current directory.
        std::fs::write(sbx.root.join("daemon"), "read -t 300\n").unwrap();
        let child = Command::new(installed)
            .arg0("vigil")
            .arg("daemon")
            .current_dir(&sbx.root)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = format!("{}\n", child.id());
        std::fs::write(sbx.state_dir().join("daemon.pid"), pid).unwrap();
        // It is loaded.
        write_exec(&sbx.root.join("stub-bin/launchctl"), "#!/bin/sh\nexit 0\n");
        Self(child)
    }
}

impl Drop for StandInDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// While the daemon holds, the answers the root helper left say whether it still
/// answers, and a renewal it has not taken says that it was asked. Without a hold,
/// or with a tick that is not the running daemon's, nobody asks it, and an old
/// answer says nothing.
#[test]
fn responsiveness_is_read_from_the_answers_to_a_hold() {
    use vigil::daemon::tick::{self, TickSnapshot};
    let sbx = Sandbox::new("answers");
    let uid = vigil::config::get_uid();
    let answers = sbx.root.join(format!("root/helper/responses/{uid}"));
    let requests = sbx.root.join(format!("root/helper/requests/{uid}"));
    std::fs::create_dir_all(&answers).unwrap();
    std::fs::create_dir_all(&requests).unwrap();
    let daemon = StandInDaemon::start(&sbx);
    let started = vigil::procscan::ProcScanner::process_start(daemon.0.id()).unwrap();
    let now = || chrono::Utc::now().timestamp();
    // A tick from the future is fresh, however slow the Mac that runs this test is.
    let ticked = now() + 3600;
    #[derive(Clone, Copy, PartialEq)]
    enum Answered {
        Never,
        JustNow,
        LongAgo,
    }
    use Answered::{JustNow, LongAgo, Never};
    for (label, engaged, daemon_start, answered, asked, want) in [
        ("nothing answered", true, started, Never, true, "silent"),
        ("just answered", true, started, JustNow, true, "ok"),
        ("no hold", false, started, JustNow, true, "unchecked"),
        (
            "another daemon's tick",
            true,
            started - 1,
            JustNow,
            true,
            "unchecked",
        ),
        (
            "answered long ago, and nothing asked since",
            true,
            started,
            LongAgo,
            false,
            "unchecked",
        ),
        // Last: the text below is about this one.
        ("answered long ago", true, started, LongAgo, true, "silent"),
    ] {
        let tick = TickSnapshot {
            pid: daemon.0.id(),
            daemon_start: Some(daemon_start),
            updated_at: ticked,
            engaged,
            ..Default::default()
        };
        tick::write_tick(&sbx.state_dir().join("daemon.tick"), &tick).unwrap();
        let request = requests.join("req.1");
        if asked {
            std::fs::write(&request, "engage\n").unwrap();
        } else {
            let _ = std::fs::remove_file(&request);
        }
        // A little ahead, so that it is recent even if `vigil` starts late; far
        // ahead it would be a leftover of a clock set back, and no answer.
        let at = match answered {
            Never => None,
            JustNow => Some(now() + 20),
            LongAgo => Some(now() - 1000),
        };
        if let Some(at) = at {
            let at = std::time::Duration::from_secs(at.try_into().unwrap());
            let answer = std::fs::File::create(answers.join("resp.1")).unwrap();
            answer.set_modified(std::time::UNIX_EPOCH + at).unwrap();
        }
        let (_, out, _) = run(&["status", "--json"], &sbx);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        let helper = &value["power_helper"];
        assert_eq!(helper["responsiveness"], want, "{label}: {out}");
        let age = helper["last_answer_age_secs"].as_i64();
        match answered {
            Never => assert_eq!(age, None, "{label}"),
            JustNow => assert!(age.is_some_and(|age| age < 1000), "{label}: {age:?}"),
            LongAgo => assert!(age >= Some(1000), "{label}: {age:?}"),
        }
    }

    let before = tree_snapshot(&sbx.root);
    for (args, head) in [
        (
            &["status", "--verbose"][..],
            "    root helper:   loaded; responsiveness ",
        ),
        (&["doctor"], "    responsiveness: "),
        (&["doctor", "--power"], "  responsiveness:     "),
    ] {
        let (_, out, _) = run(args, &sbx);
        let row = out.lines().find_map(|line| line.strip_prefix(head));
        let row = row.unwrap_or_else(|| panic!("{args:?}: {out}"));
        assert!(
            row.starts_with("silent (no answer for 1"),
            "{args:?}: {row}"
        );
        assert!(
            row.ends_with("s; a hold is renewed every 15s; run vigil setup)"),
            "{args:?}: {row}"
        );
    }
    assert_eq!(before, tree_snapshot(&sbx.root), "read-only");
}

fn tree_snapshot(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
    fn visit(root: &Path, result: &mut BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)>) {
        let meta = std::fs::symlink_metadata(root).unwrap();
        let bytes = if meta.is_file() {
            std::fs::read(root).unwrap()
        } else {
            Vec::new()
        };
        result.insert(root.to_path_buf(), (bytes, meta.modified().unwrap()));
        if meta.is_dir() {
            for entry in std::fs::read_dir(root).unwrap() {
                visit(&entry.unwrap().path(), result);
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, &mut result);
    result
}
