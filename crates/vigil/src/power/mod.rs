//! Power state machine — Rust port of `lib/pmset.sh` (Phase 5.5).
//!
//! DEAD-FROM-RUST until 5.7: library-only. Nothing here is wired into the live
//! bash daemon. The privileged pmset transitions go through the [`crate::ipc`]
//! `HelperClient` (the file-based IPC client); this module never runs pmset
//! itself — only the helper (root side) does.
//!
//! ## Pure vs side-effecting
//! PURE (unit-testable without root/pmset):
//! - [`caffeinate::is_stale_display`] (in [`crate::power::caffeinate`]),
//! - [`baseline_value_from_json`] (FAIL-SAFE to 0),
//! - [`reconcile_decision`],
//! - [`recover_decision`] (the [`RecoverAction`] truth table).
//!
//! SIDE-EFFECTING orchestration over the seams ([`HelperClient`],
//! [`CaffeinateAssertion`], [`SleepReader`]):
//! - [`PowerMachine::capture_baseline`] (idempotent, byte-identical JSON),
//! - [`PowerMachine::engage`] / [`PowerMachine::full_release`] /
//!   [`PowerMachine::soft_release`] / [`PowerMachine::reconcile_engaged`] /
//!   [`PowerMachine::recover_startup`].

pub mod assertions;
pub mod caffeinate;
pub mod lid;
pub mod platform;
pub mod pmset;

use std::cell::Cell;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::ipc::{HelperClient, IpcError, Response};
use caffeinate::CaffeinateAssertion;
use pmset::SleepReader;

/// How often the daemon asks again for a hold it has. The root helper lets go
/// [`HOLD_LEASE`](crate::helper::HOLD_LEASE) after the last `engage`, so two in
/// a row can fail before a hold is at risk.
pub const RENEW_EVERY: Duration = Duration::from_secs(15);

/// Parse the `SleepDisabled` value out of the daemon `baseline.json`. FAIL-SAFE:
/// returns `0` (sleep-enabled = release target 0) on missing/corrupt/non-(0|1).
/// Never panics, never reports a stuck `1`.
///
/// Mirrors the bash `_vigil_pidfile_field`/parameter-expansion parse, but is
/// total. The byte format is `{"SleepDisabled":N,"captured_at":TS}`.
pub fn baseline_value_from_json(text: &str) -> u8 {
    // Find `"SleepDisabled":` then the first 0|1 token after it.
    let key = "\"SleepDisabled\":";
    let Some(pos) = text.find(key) else {
        return 0;
    };
    let after = &text[pos + key.len()..];
    // Skip whitespace, then read the next char(s) up to a non-digit.
    let trimmed = after.trim_start();
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    match digits.as_str() {
        "0" => 0,
        "1" => 1,
        _ => 0,
    }
}

/// What [`recover_decision`] tells the caller to do at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverAction {
    /// Neither baseline.json nor caffeinate pidfile exist => not engaged.
    NotEngaged,
    /// Active refs remain AND can_hold => reconcile + report engaged.
    Reconcile,
    /// No active refs (or cannot hold) => full release + report not engaged.
    Release,
}

/// PURE startup-recovery decision. Ports the bash `vigil_pmset_recover_startup`
/// branch structure (the side-effecting recapture-baseline-when-pidfile-only is
/// handled by [`PowerMachine::recover_startup`]; THIS fn decides the terminal
/// action).
///
/// - `baseline_present || pidfile_present == false` => [`RecoverAction::NotEngaged`].
/// - `active_count > 0 && can_hold` => [`RecoverAction::Reconcile`].
/// - else => [`RecoverAction::Release`].
pub fn recover_decision(
    active_count: u32,
    can_hold: bool,
    baseline_present: bool,
    pidfile_present: bool,
) -> RecoverAction {
    if !baseline_present && !pidfile_present {
        return RecoverAction::NotEngaged;
    }
    if active_count > 0 && can_hold {
        RecoverAction::Reconcile
    } else {
        RecoverAction::Release
    }
}

/// PURE reconcile decision: given the live SleepDisabled and whether caffeinate
/// is alive-by-identity, decide whether to reassert (helper engage) and/or
/// respawn caffeinate. Never touches baseline.
///
/// Returns `(reassert, respawn)`.
pub fn reconcile_decision(sleep_disabled: u8, caffeinate_alive: bool) -> (bool, bool) {
    (sleep_disabled != 1, !caffeinate_alive)
}

/// The power state machine over the three seams. Side-effecting; the pure
/// decisions above are tested independently.
pub struct PowerMachine<'a, I: HelperClient, C: CaffeinateAssertion, S: SleepReader> {
    pub ipc: &'a I,
    pub caffeinate: &'a C,
    pub sleep: &'a S,
    /// Daemon-side `baseline.json` path.
    pub baseline_file: PathBuf,
    /// `caffeinate.pid` path. Content is the bare pid, byte-identical to bash.
    pub caffeinate_pidfile: PathBuf,
    /// When this process last sent the helper an `engage`.
    pub engage_sent: &'a Cell<Option<Instant>>,
}

impl<I: HelperClient, C: CaffeinateAssertion, S: SleepReader> PowerMachine<'_, I, C, S> {
    /// Capture the current SleepDisabled into `baseline.json` IDEMPOTENTLY (if
    /// the file already exists, leave it). Byte-identical JSON to bash:
    /// `{"SleepDisabled":N,"captured_at":TS}\n`.
    pub fn capture_baseline(&self, now_unix: i64) -> std::io::Result<()> {
        if self.baseline_file.exists() {
            return Ok(());
        }
        let prior = self.sleep.read();
        let json = format!("{{\"SleepDisabled\":{prior},\"captured_at\":{now_unix}}}\n");
        std::fs::write(&self.baseline_file, json)
    }

    /// Read the baseline value from `baseline.json` (FAIL-SAFE to 0).
    pub fn baseline_value(&self) -> u8 {
        match std::fs::read_to_string(&self.baseline_file) {
            Ok(s) => baseline_value_from_json(&s),
            Err(_) => 0,
        }
    }

    /// True iff the daemon `baseline.json` exists (we hold — or recently held — a
    /// captured baseline). Used by the partial-engage reconcile to tell an
    /// orphaned owned hold apart from a never-engaged idle state.
    pub fn baseline_present(&self) -> bool {
        self.baseline_file.exists()
    }

    /// The OBSERVABLE privileged state: `true` iff `SleepDisabled` is currently 1.
    /// Read directly from the seam — needs NO helper round-trip — so it stays
    /// trustworthy even when the IPC path is degraded. This is the anchor for
    /// partial-engage recovery: trust what pmset actually reports over what the
    /// (possibly-timed-out) IPC client could confirm.
    pub fn sleep_disabled(&self) -> bool {
        self.sleep.read() == 1
    }

    /// Clear the daemon baseline.json.
    pub fn clear_baseline(&self) {
        let _ = std::fs::remove_file(&self.baseline_file);
    }

    /// Read the caffeinate pid from the pidfile (None if absent/unparseable).
    fn caffeinate_pid(&self) -> Option<u32> {
        let s = std::fs::read_to_string(&self.caffeinate_pidfile).ok()?;
        s.trim().parse::<u32>().ok()
    }

    /// True iff the recorded caffeinate pid is alive BY IDENTITY.
    pub fn caffeinate_alive(&self) -> bool {
        match self.caffeinate_pid() {
            Some(pid) => self.caffeinate.is_alive_by_identity(pid),
            None => false,
        }
    }

    /// Spawn a fresh `caffeinate -i -t N`, replacing a stale/display-holding one.
    /// Writes the BARE pid to the pidfile (byte-identical to bash `echo $!`).
    pub fn spawn_caffeinate(&self) -> std::io::Result<()> {
        if self.caffeinate_alive() {
            return Ok(());
        }
        // Replace a stale-but-caffeinate pid (kill it first), mirroring bash.
        if let Some(old) = self.caffeinate_pid() {
            // Bash gates the kill on `[[ "$old_base" == "caffeinate" ]]`: it
            // kills a stale display-holding caffeinate (alive but not
            // alive-by-identity) yet REFUSES to kill a pid the OS has recycled
            // onto an unrelated, live, non-caffeinate process. We mirror that
            // exactly via the basename-only identity check — NEVER an
            // unconditional SIGTERM to whatever pid the pidfile holds.
            if self.caffeinate.is_caffeinate_basename(old) {
                self.caffeinate.kill(old);
            }
        }
        let _ = std::fs::remove_file(&self.caffeinate_pidfile);
        let pid = self.caffeinate.spawn()?;
        // Record the pid; if we cannot, KILL the just-spawned assertion rather
        // than leak it untracked — a future reconcile/release could never find a
        // caffeinate whose pid we failed to persist. (The `-t` self-timeout is a
        // further backstop for a hard daemon kill inside this same spawn→write
        // gap, which no in-process guard can cover.)
        if let Err(e) = std::fs::write(&self.caffeinate_pidfile, format!("{pid}\n")) {
            self.caffeinate.kill(pid);
            return Err(e);
        }
        Ok(())
    }

    /// Kill + clear the caffeinate child (best-effort). Used by both releases.
    /// Only a `caffeinate` is killed: the pid may be one that a daemon since
    /// gone wrote down, and another process's by now. This daemon's own child
    /// keeps its pid, and is known for one without `ps`.
    fn kill_caffeinate(&self) {
        if let Some(pid) = self.caffeinate_pid()
            && self.caffeinate.is_caffeinate_basename(pid)
        {
            self.caffeinate.kill(pid);
        }
        let _ = std::fs::remove_file(&self.caffeinate_pidfile);
    }

    /// 0 → >0 transition: capture-baseline-idempotent → helper engage → ONLY
    /// THEN spawn `caffeinate -i -t N`. Returns Err if the helper engage fails
    /// (the caffeinate child is NOT spawned in that case, matching bash's early
    /// return).
    pub fn engage(&self, now_unix: i64) -> Result<(), String> {
        self.capture_baseline(now_unix)
            .map_err(|e| format!("capture baseline: {e}"))?;
        self.helper_engage()
            .map_err(|e| format!("helper engage: {e}"))?;
        self.spawn_caffeinate()
            .map_err(|e| format!("spawn caffeinate: {e}"))?;
        Ok(())
    }

    /// Ask the helper to engage, and note when. Noted before the answer: a
    /// request that times out is tried again a [`RENEW_EVERY`] after it was
    /// sent, not after it was given up on.
    fn helper_engage(&self) -> Result<(), IpcError> {
        self.engage_sent.set(Some(Instant::now()));
        self.ipc.engage().map(|_| ())
    }

    /// Full release: helper release → ALWAYS kill caffeinate even if release
    /// failed → clear daemon baseline.json. Mirrors bash `vigil_pmset_release`,
    /// which does not return early on a failed helper release. Returns the
    /// helper's answer, if one came.
    pub fn full_release(&self) -> Option<Response> {
        let answer = self.helper_release();
        self.kill_caffeinate();
        self.clear_baseline();
        answer
    }

    /// Ask the helper to release. A failure does not stop the caller's cleanup,
    /// but it is logged: the helper may not have let the Mac sleep again.
    fn helper_release(&self) -> Option<Response> {
        match self.ipc.release() {
            Ok(answer) => Some(answer),
            Err(e) => {
                tracing::warn!("helper release failed: {e}");
                match e {
                    IpcError::HelperError(answer) => Some(answer),
                    _ => None,
                }
            }
        }
    }

    /// Soft release (thermal path): helper release → kill caffeinate → KEEP
    /// baseline.json so a later re-engage can still restore the original state.
    pub fn soft_release(&self) {
        self.helper_release();
        self.kill_caffeinate();
        // baseline.json intentionally kept.
    }

    /// Reassert the live engaged state after drift (per-tick / crash recovery).
    /// Re-reads SleepDisabled; if != 1 → helper engage; if caffeinate not
    /// alive-by-identity → respawn. NEVER captures/clears baseline.
    pub fn reconcile_engaged(&self) -> Result<(), String> {
        let sd = self.sleep.read();
        let (reassert, respawn) = reconcile_decision(sd, self.caffeinate_alive());
        if reassert {
            self.helper_engage()
                .map_err(|e| format!("reconcile helper engage: {e}"))?;
            // The helper ends a hold nobody renewed, and logs it where only
            // root can read. A read that failed looks the same from here.
            tracing::warn!("hold not seen (SleepDisabled {sd}): engaged again");
        }
        if respawn {
            self.spawn_caffeinate()
                .map_err(|e| format!("reconcile respawn: {e}"))?;
        }
        Ok(())
    }

    /// Ask the helper to keep an engaged hold, unless it was asked less than
    /// [`RENEW_EVERY`] ago. A daemon that recovered an intact hold has not asked
    /// yet, and the lease it found may be nearly over. The answer is not waited
    /// for: [`Self::reconcile_engaged`] sees every tick whether the hold is there.
    pub fn renew(&self, now: Instant) -> Result<(), String> {
        let asked = self.engage_sent.get();
        if asked.is_some_and(|sent| now.duration_since(sent) < RENEW_EVERY) {
            return Ok(());
        }
        self.engage_sent.set(Some(now));
        self.ipc.renew().map_err(|e| format!("helper engage: {e}"))
    }

    /// Startup recovery for an unclean daemon restart. Returns `true` iff the
    /// caller should treat the daemon as engaged.
    ///
    /// - neither baseline.json nor pidfile => not engaged (`false`).
    /// - pidfile present WITHOUT baseline => recapture baseline first.
    /// - then the [`recover_decision`] terminal action: Reconcile (engaged) or
    ///   Release (not engaged).
    ///
    /// `can_hold` is the startup thermal+battery verdict (neither guard cuts).
    pub fn recover_startup(&self, active_count: u32, can_hold: bool, now_unix: i64) -> bool {
        let baseline_present = self.baseline_file.exists();
        let pidfile_present = self.caffeinate_pidfile.exists();

        match recover_decision(active_count, can_hold, baseline_present, pidfile_present) {
            RecoverAction::NotEngaged => false,
            RecoverAction::Reconcile => {
                // pidfile-without-baseline => recapture baseline first (bash).
                if !baseline_present && pidfile_present {
                    let _ = self.capture_baseline(now_unix);
                }
                self.reconcile_engaged().is_ok()
            }
            RecoverAction::Release => {
                if !baseline_present && pidfile_present {
                    let _ = self.capture_baseline(now_unix);
                }
                self.full_release();
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    // ── PURE: baseline_value_from_json (FAIL-SAFE) ────────────────────────────

    #[test]
    fn baseline_value_from_json_cases() {
        // Pure parser, FAIL-SAFE: only an explicit SleepDisabled 0|1 parses; every
        // corrupt / out-of-range / wrong-key / empty input falls back to 0;
        // whitespace around the value is tolerated.
        let cases: &[(&str, u8)] = &[
            ("{\"SleepDisabled\":0,\"captured_at\":1700000000}\n", 0),
            ("{\"SleepDisabled\":1,\"captured_at\":1700000000}\n", 1),
            ("", 0),                        // empty
            ("not json", 0),                // garbage
            ("{\"SleepDisabled\":}", 0),    // no value
            ("{\"SleepDisabled\":2}", 0),   // out of range => fail-safe
            ("{\"Other\":1}", 0),           // wrong key
            ("{\"SleepDisabled\": 1 }", 1), // whitespace-padded
        ];
        for (input, want) in cases {
            assert_eq!(baseline_value_from_json(input), *want, "input {input:?}");
        }
    }

    // ── PURE: recover_decision truth table ────────────────────────────────────

    #[test]
    fn recover_decision_table() {
        // neither present => not engaged
        assert_eq!(
            recover_decision(1, true, false, false),
            RecoverAction::NotEngaged
        );
        // active + can_hold => reconcile
        assert_eq!(
            recover_decision(1, true, true, false),
            RecoverAction::Reconcile
        );
        // active but cannot hold => release
        assert_eq!(
            recover_decision(1, false, true, false),
            RecoverAction::Release
        );
        // no active refs => release
        assert_eq!(
            recover_decision(0, true, true, false),
            RecoverAction::Release
        );
        // pidfile-only still counts as "something present"
        assert_eq!(
            recover_decision(1, true, false, true),
            RecoverAction::Reconcile
        );
    }

    #[test]
    fn reconcile_decision_table() {
        // drifted to 0, caffeinate alive => reassert only
        assert_eq!(reconcile_decision(0, true), (true, false));
        // at 1, caffeinate dead => respawn only
        assert_eq!(reconcile_decision(1, false), (false, true));
        // both wrong
        assert_eq!(reconcile_decision(0, false), (true, true));
        // both right
        assert_eq!(reconcile_decision(1, true), (false, false));
    }

    // ── Fakes for the side-effecting machine ──────────────────────────────────

    struct FakeIpc {
        sleep_file: PathBuf,
        baseline_file: PathBuf,
        events: RefCell<Vec<String>>,
    }
    impl FakeIpc {
        fn read_sd(&self) -> u8 {
            std::fs::read_to_string(&self.sleep_file)
                .ok()
                .map(|s| if s.trim() == "1" { 1 } else { 0 })
                .unwrap_or(0)
        }
        fn baseline_value(&self) -> u8 {
            std::fs::read_to_string(&self.baseline_file)
                .ok()
                .map(|s| baseline_value_from_json(&s))
                .unwrap_or(0)
        }
    }
    impl HelperClient for FakeIpc {
        fn request(&self, action: crate::helper::validate::Action) -> Result<Response, IpcError> {
            use crate::helper::validate::Action;
            self.events
                .borrow_mut()
                .push(format!("helper {}", action.as_str()));
            match action {
                Action::Engage => {
                    std::fs::write(&self.sleep_file, "1\n").unwrap();
                    Ok(Response {
                        status: "ok".into(),
                        action: "engage".into(),
                        baseline: "0".into(),
                        current: "1".into(),
                        message: "ok".into(),
                    })
                }
                Action::Release => {
                    let target = self.baseline_value();
                    std::fs::write(&self.sleep_file, format!("{target}\n")).unwrap();
                    Ok(Response {
                        status: "ok".into(),
                        action: "release".into(),
                        baseline: "none".into(),
                        current: target.to_string(),
                        message: "ok".into(),
                    })
                }
                Action::Status => Ok(Response {
                    status: "ok".into(),
                    action: "status".into(),
                    baseline: "none".into(),
                    current: self.read_sd().to_string(),
                    message: "ok".into(),
                }),
            }
        }
    }

    struct FakeCaffeinate {
        next_pid: RefCell<u32>,
        /// Pids that are alive AND are a live, non-stale `caffeinate` (our own
        /// spawns) — alive-by-identity AND basename==caffeinate.
        alive: RefCell<std::collections::HashSet<u32>>,
        /// Pids that are alive but are NOT caffeinate (a recycled impostor the
        /// OS reassigned). These are alive-by-NOTHING here, and crucially
        /// `is_caffeinate_basename` returns false — so bash (and now Rust) must
        /// refuse to SIGTERM them.
        impostors: RefCell<std::collections::HashSet<u32>>,
        killed: RefCell<Vec<u32>>,
        spawns: RefCell<Vec<u32>>,
    }
    impl FakeCaffeinate {
        fn new() -> Self {
            FakeCaffeinate {
                next_pid: RefCell::new(1000),
                alive: RefCell::new(std::collections::HashSet::new()),
                impostors: RefCell::new(std::collections::HashSet::new()),
                killed: RefCell::new(Vec::new()),
                spawns: RefCell::new(Vec::new()),
            }
        }
        /// Plant a LIVE, non-caffeinate impostor pid (PID-reuse victim). It is
        /// not alive-by-identity and not caffeinate-by-basename, so the spawn
        /// path must spare it.
        fn plant_impostor(&self, pid: u32) {
            self.impostors.borrow_mut().insert(pid);
        }
    }
    impl CaffeinateAssertion for FakeCaffeinate {
        fn spawn(&self) -> std::io::Result<u32> {
            let mut p = self.next_pid.borrow_mut();
            *p += 1;
            let pid = *p;
            self.alive.borrow_mut().insert(pid);
            self.spawns.borrow_mut().push(pid);
            Ok(pid)
        }
        fn is_alive_by_identity(&self, pid: u32) -> bool {
            self.alive.borrow().contains(&pid)
        }
        fn is_caffeinate_basename(&self, pid: u32) -> bool {
            // Our own spawns are caffeinate; planted impostors are NOT. (A stale
            // display-holding caffeinate would be in `alive`-by-basename but not
            // alive-by-identity; the fake's spawns model the not-stale case,
            // which suffices for the kill-gating tests.)
            self.alive.borrow().contains(&pid)
        }
        fn kill(&self, pid: u32) {
            self.alive.borrow_mut().remove(&pid);
            self.impostors.borrow_mut().remove(&pid);
            self.killed.borrow_mut().push(pid);
        }
    }

    struct FakeSleep {
        sleep_file: PathBuf,
    }
    impl SleepReader for FakeSleep {
        fn read(&self) -> u8 {
            std::fs::read_to_string(&self.sleep_file)
                .ok()
                .map(|s| if s.trim() == "1" { 1 } else { 0 })
                .unwrap_or(0)
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        sleep_file: PathBuf,
        baseline_file: PathBuf,
        caffeinate_pidfile: PathBuf,
        ipc: FakeIpc,
        caffeinate: FakeCaffeinate,
        sleep: FakeSleep,
        engage_sent: Cell<Option<Instant>>,
    }
    impl Harness {
        fn new(initial_sd: u8) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let sleep_file = dir.path().join("sleepdisabled");
            let baseline_file = dir.path().join("baseline.json");
            let caffeinate_pidfile = dir.path().join("caffeinate.pid");
            std::fs::write(&sleep_file, format!("{initial_sd}\n")).unwrap();
            Harness {
                ipc: FakeIpc {
                    sleep_file: sleep_file.clone(),
                    baseline_file: baseline_file.clone(),
                    events: RefCell::new(Vec::new()),
                },
                caffeinate: FakeCaffeinate::new(),
                sleep: FakeSleep {
                    sleep_file: sleep_file.clone(),
                },
                sleep_file,
                baseline_file,
                caffeinate_pidfile,
                engage_sent: Cell::new(None),
                _dir: dir,
            }
        }
        fn machine(&self) -> PowerMachine<'_, FakeIpc, FakeCaffeinate, FakeSleep> {
            PowerMachine {
                ipc: &self.ipc,
                caffeinate: &self.caffeinate,
                sleep: &self.sleep,
                baseline_file: self.baseline_file.clone(),
                caffeinate_pidfile: self.caffeinate_pidfile.clone(),
                engage_sent: &self.engage_sent,
            }
        }
        fn sd(&self) -> u8 {
            std::fs::read_to_string(&self.sleep_file)
                .map(|s| if s.trim() == "1" { 1 } else { 0 })
                .unwrap_or(0)
        }
        fn events(&self) -> Vec<String> {
            self.ipc.events.borrow().clone()
        }
    }

    #[test]
    fn engage_then_full_release_restores_baseline() {
        // Engage captures the pre-existing SleepDisabled as the baseline, sets
        // SleepDisabled=1 + a live caffeinate hold; full_release restores the
        // captured baseline (0 or 1) and clears the hold. Parameterized over the
        // initial/restored SleepDisabled — the post-release sd + baseline_value are
        // the row's own restored value (the helper-release-restores-1 distinction).
        // The caffeinate-pidfile asserts (written on engage regardless of baseline,
        // cleared on release) hold for both rows, so they strengthen the SD=1 case.
        for initial in [0u8, 1u8] {
            let h = Harness::new(initial);
            let m = h.machine();
            m.engage(1700000000).unwrap();
            assert_eq!(h.sd(), 1, "engage sets SleepDisabled=1 (initial={initial})");
            assert_eq!(
                m.baseline_value(),
                initial,
                "baseline captures pre-existing SleepDisabled={initial}"
            );
            assert!(
                h.caffeinate_pidfile.exists(),
                "engage writes caffeinate pidfile (initial={initial})"
            );
            assert!(
                m.caffeinate_alive(),
                "caffeinate alive after engage (initial={initial})"
            );
            assert!(h.events().contains(&"helper engage".to_string()));

            m.full_release();
            assert_eq!(
                h.sd(),
                initial,
                "release restores SleepDisabled={initial} baseline"
            );
            assert!(
                !h.baseline_file.exists(),
                "release clears baseline.json (initial={initial})"
            );
            assert!(
                !h.caffeinate_pidfile.exists(),
                "release clears caffeinate pidfile (initial={initial})"
            );
            assert!(h.events().contains(&"helper release".to_string()));
        }
    }

    #[test]
    fn reconcile_reasserts_sleepdisabled_drift() {
        let h = Harness::new(0);
        let m = h.machine();
        m.engage(1700000000).unwrap();
        std::fs::write(&h.sleep_file, "0\n").unwrap(); // drift
        m.reconcile_engaged().unwrap();
        assert_eq!(h.sd(), 1, "reconcile restores SleepDisabled=1");
        // helper engage requested at least twice (engage + reconcile reassert).
        assert!(
            h.events().iter().filter(|e| *e == "helper engage").count() >= 2,
            "reconcile requested helper engage"
        );
    }

    /// The helper ends a hold nobody renews, and says so only in its own
    /// root-owned log.
    #[test]
    fn a_hold_taken_again_is_logged() {
        let h = Harness::new(0);
        let m = h.machine();
        m.engage(1700000000).unwrap();

        let intact = crate::testutil::logged(|| m.reconcile_engaged().unwrap());
        assert_eq!(intact, "", "a hold that is there is not news");

        std::fs::write(&h.sleep_file, "0\n").unwrap();
        let log = crate::testutil::logged(|| m.reconcile_engaged().unwrap());
        assert_eq!(log.matches("WARN").count(), 1, "{log}");
        assert!(log.contains("hold not seen (SleepDisabled 0)"), "{log}");
    }

    #[test]
    fn three_renewals_fit_in_a_lease() {
        // The helper takes the third one a poll later.
        let taken = RENEW_EVERY * 3 + Duration::from_secs(1);
        assert!(taken < crate::helper::HOLD_LEASE);
    }

    #[test]
    fn any_engage_sent_counts_as_a_renewal() {
        let h = Harness::new(0);
        let m = h.machine();
        let engages = || h.events().iter().filter(|e| *e == "helper engage").count();
        m.engage(1700000000).unwrap();
        let sent = h.engage_sent.get().expect("engage is noted");
        let just_short = RENEW_EVERY - Duration::from_millis(1);
        m.renew(sent + just_short).unwrap();
        assert_eq!(engages(), 1, "not due: the engage was the renewal");
        m.renew(sent + RENEW_EVERY).unwrap();
        assert_eq!(engages(), 2, "due");
        m.renew(sent + RENEW_EVERY + just_short).unwrap();
        assert_eq!(engages(), 2, "a renewal counts too");

        // A restarted daemon found the hold intact and sent nothing yet.
        h.engage_sent.set(None);
        m.reconcile_engaged().unwrap();
        m.renew(Instant::now()).unwrap();
        assert_eq!(engages(), 3, "the lease may be old: due at once");

        // It found the hold gone and engaged again: that was the renewal.
        h.engage_sent.set(None);
        std::fs::write(&h.sleep_file, "0\n").unwrap();
        m.reconcile_engaged().unwrap();
        m.renew(Instant::now()).unwrap();
        assert_eq!(engages(), 4, "one round trip, not two");
    }

    #[test]
    fn reconcile_restarts_missing_caffeinate() {
        let h = Harness::new(0);
        let m = h.machine();
        m.engage(1700000000).unwrap();
        let old_pid: u32 = std::fs::read_to_string(&h.caffeinate_pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // simulate caffeinate death
        h.caffeinate.kill(old_pid);
        m.reconcile_engaged().unwrap();
        let new_pid: u32 = std::fs::read_to_string(&h.caffeinate_pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_ne!(old_pid, new_pid, "reconcile respawned a new caffeinate");
        assert!(m.caffeinate_alive());
    }

    /// The pidfile may be older than this daemon, and the pid in it another
    /// process's by the time a release comes.
    #[test]
    fn a_release_does_not_kill_a_reused_non_caffeinate_pid() {
        const IMPOSTOR: u32 = 424242;
        for soft in [false, true] {
            let h = Harness::new(1);
            let m = h.machine();
            h.caffeinate.plant_impostor(IMPOSTOR);
            std::fs::write(&h.caffeinate_pidfile, format!("{IMPOSTOR}\n")).unwrap();
            if soft {
                m.soft_release();
            } else {
                m.full_release();
            }
            assert!(!h.caffeinate.killed.borrow().contains(&IMPOSTOR));
            assert!(!h.caffeinate_pidfile.exists(), "the stale pid is forgotten");
        }
    }

    #[test]
    fn reconcile_rejects_reused_non_caffeinate_pid() {
        let h = Harness::new(1);
        let m = h.machine();
        // Plant a pidfile pointing at a LIVE, non-caffeinate process the OS has
        // recycled onto our old recorded pid (an impostor). caffeinate_alive()
        // is false (not alive-by-identity) AND is_caffeinate_basename() is false.
        // Bash's `basename==caffeinate` guard spares this innocent process; the
        // Rust spawn path must NOT SIGTERM it.
        const IMPOSTOR: u32 = 424242;
        h.caffeinate.plant_impostor(IMPOSTOR);
        std::fs::write(&h.caffeinate_pidfile, format!("{IMPOSTOR}\n")).unwrap();
        assert!(
            !m.caffeinate_alive(),
            "impostor pid is not alive-by-identity"
        );
        m.reconcile_engaged().unwrap();
        let new_pid: u32 = std::fs::read_to_string(&h.caffeinate_pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_ne!(new_pid, IMPOSTOR, "reconcile replaced the impostor pid");
        assert!(m.caffeinate_alive());
        // The crux: the live recycled non-caffeinate process was NEVER SIGTERMed.
        assert!(
            !h.caffeinate.killed.borrow().contains(&IMPOSTOR),
            "spawn path must NOT kill a live, recycled non-caffeinate pid (bash basename guard)"
        );
    }

    #[test]
    fn startup_recovery_keeps_hold_when_refs_remain() {
        let h = Harness::new(0);
        let m = h.machine();
        std::fs::write(
            &h.baseline_file,
            "{\"SleepDisabled\":0,\"captured_at\":1700000000}\n",
        )
        .unwrap();
        let engaged = m.recover_startup(1, true, 1700000000);
        assert!(engaged, "recovery reports engaged");
        assert_eq!(h.sd(), 1, "startup recovery reasserts SleepDisabled");
        assert!(
            h.baseline_file.exists(),
            "recovery preserves baseline while active"
        );
        assert!(m.caffeinate_alive());
    }

    #[test]
    fn startup_recovery_releases_when_no_refs() {
        let h = Harness::new(1);
        let m = h.machine();
        std::fs::write(
            &h.baseline_file,
            "{\"SleepDisabled\":0,\"captured_at\":1700000000}\n",
        )
        .unwrap();
        let engaged = m.recover_startup(0, true, 1700000000);
        assert!(!engaged, "recovery should not report engaged with no refs");
        assert_eq!(h.sd(), 0, "startup recovery restores baseline when idle");
        assert!(!h.baseline_file.exists(), "idle recovery clears baseline");
    }

    #[test]
    fn startup_recovery_not_engaged_when_nothing_present() {
        let h = Harness::new(0);
        let m = h.machine();
        let engaged = m.recover_startup(1, true, 1700000000);
        assert!(!engaged, "no baseline + no pidfile => not engaged");
    }

    #[test]
    fn capture_baseline_is_idempotent_and_byte_identical() {
        let h = Harness::new(1);
        let m = h.machine();
        m.capture_baseline(1700000000).unwrap();
        let first = std::fs::read_to_string(&h.baseline_file).unwrap();
        assert_eq!(first, "{\"SleepDisabled\":1,\"captured_at\":1700000000}\n");
        // second call leaves it untouched even if SleepDisabled changed.
        std::fs::write(&h.sleep_file, "0\n").unwrap();
        m.capture_baseline(1700009999).unwrap();
        let second = std::fs::read_to_string(&h.baseline_file).unwrap();
        assert_eq!(second, first, "idempotent: baseline.json untouched");
    }

    #[test]
    fn soft_release_keeps_baseline() {
        let h = Harness::new(0);
        let m = h.machine();
        m.engage(1700000000).unwrap();
        m.soft_release();
        assert_eq!(h.sd(), 0, "soft release restores baseline value");
        assert!(h.baseline_file.exists(), "soft release KEEPS baseline.json");
        assert!(
            !h.caffeinate_pidfile.exists(),
            "soft release kills caffeinate"
        );
    }

    // ── G6: anti-leak / failure-arm tests ─────────────────────────────────────

    /// A helper that ALWAYS errors (mirrors daemon/tests.rs `FailingIpc`). It
    /// never touches the sleep_file, so SleepDisabled stays at its prior value.
    struct FailingIpc;
    impl HelperClient for FailingIpc {
        fn request(&self, _action: crate::helper::validate::Action) -> Result<Response, IpcError> {
            Err(IpcError::Timeout)
        }
    }

    #[test]
    fn engage_helper_failure_propagates_and_spawns_nothing() {
        // engage(): capture_baseline -> ipc.engage() -> spawn_caffeinate(). A
        // failing helper engage returns Err BEFORE spawn_caffeinate is reached
        // (mirrors bash's early return), so NO caffeinate is ever spawned and the
        // pidfile is never written — yet capture_baseline ran first, so
        // baseline.json IS present (captured the pre-existing SleepDisabled).
        // The error string is `format!("helper engage: {e}")` where `{e}` is
        // IpcError::Timeout's Display => "root helper timed out".
        let h = Harness::new(1);
        let failing = FailingIpc;
        let m = PowerMachine {
            ipc: &failing,
            caffeinate: &h.caffeinate,
            sleep: &h.sleep,
            baseline_file: h.baseline_file.clone(),
            caffeinate_pidfile: h.caffeinate_pidfile.clone(),
            engage_sent: &h.engage_sent,
        };
        let err = m.engage(1700000000).unwrap_err();
        assert_eq!(
            err, "helper engage: root helper timed out",
            "engage propagates the helper Display error verbatim"
        );
        // capture_baseline ran first => baseline.json present, recording SD=1.
        assert!(
            h.baseline_file.exists(),
            "capture_baseline runs before the failing engage"
        );
        assert_eq!(
            m.baseline_value(),
            1,
            "baseline captured the pre-existing SleepDisabled=1"
        );
        // spawn_caffeinate was NEVER reached: no spawn, no kill, no pidfile.
        assert!(
            h.caffeinate.spawns.borrow().is_empty(),
            "no caffeinate spawned when helper engage fails"
        );
        assert!(
            h.caffeinate.killed.borrow().is_empty(),
            "no caffeinate killed when helper engage fails"
        );
        assert!(
            !h.caffeinate_pidfile.exists(),
            "no caffeinate pidfile written when helper engage fails"
        );
        assert!(
            !m.caffeinate_alive(),
            "no live caffeinate hold after failed engage"
        );
    }

    #[test]
    fn a_full_release_returns_the_helpers_answer() {
        struct Answers(fn() -> Result<Response, IpcError>);
        impl HelperClient for Answers {
            fn request(&self, _: crate::helper::validate::Action) -> Result<Response, IpcError> {
                (self.0)()
            }
        }
        fn answer(status: &str) -> Response {
            Response {
                status: status.into(),
                action: "release".into(),
                baseline: "0".into(),
                current: "1".into(),
                message: String::new(),
            }
        }
        let h = Harness::new(1);
        let release = |ipc: Answers| {
            PowerMachine {
                ipc: &ipc,
                caffeinate: &h.caffeinate,
                sleep: &h.sleep,
                baseline_file: h.baseline_file.clone(),
                caffeinate_pidfile: h.caffeinate_pidfile.clone(),
                engage_sent: &h.engage_sent,
            }
            .full_release()
        };
        assert_eq!(release(Answers(|| Ok(answer("ok")))), Some(answer("ok")));
        assert_eq!(
            release(Answers(|| Err(IpcError::HelperError(answer("error"))))),
            Some(answer("error")),
            "a refusal is an answer too"
        );
        assert_eq!(release(Answers(|| Err(IpcError::Timeout))), None);
    }

    #[test]
    fn a_failed_helper_release_is_logged() {
        let h = Harness::new(1);
        let failing = FailingIpc;
        let m = PowerMachine {
            ipc: &failing,
            caffeinate: &h.caffeinate,
            sleep: &h.sleep,
            baseline_file: h.baseline_file.clone(),
            caffeinate_pidfile: h.caffeinate_pidfile.clone(),
            engage_sent: &h.engage_sent,
        };
        let log = crate::testutil::logged(|| {
            m.full_release();
            m.soft_release();
        });
        assert_eq!(log.matches("WARN").count(), 2, "{log}");
        assert_eq!(log.matches("helper release failed").count(), 2, "{log}");
    }

    #[test]
    fn full_release_cleans_up_even_when_helper_release_fails() {
        // full_release(): helper release (failure only logged) -> kill_caffeinate
        // -> clear_baseline. A failing helper release does NOT short-circuit the
        // cleanup (mirrors bash `vigil_pmset_release`, which never returns early on
        // a failed release): the recorded caffeinate is still SIGTERMed, the pidfile
        // and baseline.json are still removed. Because the failing helper never
        // writes the sleep_file, SleepDisabled stays stuck at 1 — proving the file
        // cleanup is independent of (and survives) the helper-release failure.
        let h = Harness::new(1);
        // Manually stand up the engaged on-disk state WITHOUT going through the
        // (failing) helper: a live caffeinate pid in the pidfile + a baseline.json.
        let live = h.caffeinate.spawn().unwrap();
        std::fs::write(&h.caffeinate_pidfile, format!("{live}\n")).unwrap();
        std::fs::write(
            &h.baseline_file,
            "{\"SleepDisabled\":0,\"captured_at\":1700000000}\n",
        )
        .unwrap();
        let failing = FailingIpc;
        let m = PowerMachine {
            ipc: &failing,
            caffeinate: &h.caffeinate,
            sleep: &h.sleep,
            baseline_file: h.baseline_file.clone(),
            caffeinate_pidfile: h.caffeinate_pidfile.clone(),
            engage_sent: &h.engage_sent,
        };
        assert!(
            m.caffeinate_alive(),
            "precondition: live caffeinate before release"
        );
        m.full_release();
        // cleanup happened despite the failing helper release:
        assert!(
            h.caffeinate.killed.borrow().contains(&live),
            "full_release SIGTERMs the recorded caffeinate even when helper release fails"
        );
        assert!(
            !h.caffeinate_pidfile.exists(),
            "full_release clears the pidfile even when helper release fails"
        );
        assert!(
            !h.baseline_file.exists(),
            "full_release clears baseline.json even when helper release fails"
        );
        assert!(
            !m.caffeinate_alive(),
            "no live caffeinate after full_release"
        );
        // The failing helper never wrote the sleep_file => SD remains 1.
        assert_eq!(
            h.sd(),
            1,
            "failing helper release leaves SleepDisabled untouched (cleanup is fs-only)"
        );
    }

    #[test]
    fn spawn_caffeinate_pidfile_write_failure_kills_the_orphan() {
        // spawn_caffeinate(): after a successful spawn it writes the bare pid to the
        // pidfile; if THAT write errors it kills the just-spawned assertion rather
        // than leak an untracked caffeinate, and returns Err. We force the write to
        // fail by pointing caffeinate_pidfile inside a non-existent directory
        // (ENOENT on the parent), so spawn() succeeds but std::fs::write() fails.
        let h = Harness::new(0);
        let bad_pidfile = h._dir.path().join("missing-subdir").join("caffeinate.pid");
        let m = PowerMachine {
            ipc: &h.ipc,
            caffeinate: &h.caffeinate,
            sleep: &h.sleep,
            baseline_file: h.baseline_file.clone(),
            caffeinate_pidfile: bad_pidfile.clone(),
            engage_sent: &h.engage_sent,
        };
        let err = m.spawn_caffeinate().unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::NotFound,
            "pidfile write fails with ENOENT (missing parent dir)"
        );
        // Exactly one spawn occurred, and that same pid was killed: no orphan.
        let spawns = h.caffeinate.spawns.borrow().clone();
        assert_eq!(spawns.len(), 1, "spawn_caffeinate spawned exactly once");
        let orphan = spawns[0];
        assert!(
            h.caffeinate.killed.borrow().contains(&orphan),
            "the just-spawned caffeinate is SIGTERMed when the pidfile write fails"
        );
        assert!(
            !h.caffeinate.is_alive_by_identity(orphan),
            "the orphaned assertion is not left alive"
        );
        assert!(
            !bad_pidfile.exists(),
            "no pidfile is left behind on the write-failure path"
        );
    }

    #[test]
    fn spawn_caffeinate_replaces_stale_caffeinate_by_basename() {
        // spawn_caffeinate() kill-gating: a recorded pid that is NOT
        // alive-by-identity but IS a caffeinate-by-basename (a STALE
        // display-holding caffeinate) must be SIGTERMed and replaced — bash's
        // `[[ "$old_base" == "caffeinate" ]]` guard. The existing FakeCaffeinate
        // ties basename to alive, so we model the stale case with a dedicated
        // fake: identity=false but basename=true for the planted stale pid.
        struct StaleCaffeinate {
            stale_pid: u32,
            next_pid: RefCell<u32>,
            alive: RefCell<std::collections::HashSet<u32>>,
            killed: RefCell<Vec<u32>>,
        }
        impl CaffeinateAssertion for StaleCaffeinate {
            fn spawn(&self) -> std::io::Result<u32> {
                let mut p = self.next_pid.borrow_mut();
                *p += 1;
                let pid = *p;
                self.alive.borrow_mut().insert(pid);
                Ok(pid)
            }
            fn is_alive_by_identity(&self, pid: u32) -> bool {
                // The stale pid is explicitly NOT alive-by-identity.
                self.alive.borrow().contains(&pid)
            }
            fn is_caffeinate_basename(&self, pid: u32) -> bool {
                // The stale pid IS a caffeinate by basename (display-holding),
                // as are our own live spawns.
                pid == self.stale_pid || self.alive.borrow().contains(&pid)
            }
            fn kill(&self, pid: u32) {
                self.alive.borrow_mut().remove(&pid);
                self.killed.borrow_mut().push(pid);
            }
        }

        const STALE: u32 = 777;
        let h = Harness::new(1);
        let caff = StaleCaffeinate {
            stale_pid: STALE,
            next_pid: RefCell::new(2000),
            alive: RefCell::new(std::collections::HashSet::new()),
            killed: RefCell::new(Vec::new()),
        };
        let m = PowerMachine {
            ipc: &h.ipc,
            caffeinate: &caff,
            sleep: &h.sleep,
            baseline_file: h.baseline_file.clone(),
            caffeinate_pidfile: h.caffeinate_pidfile.clone(),
            engage_sent: &h.engage_sent,
        };
        // Record the stale caffeinate pid as the current hold.
        std::fs::write(&h.caffeinate_pidfile, format!("{STALE}\n")).unwrap();
        assert!(
            !m.caffeinate_alive(),
            "stale display-holding caffeinate is not alive-by-identity"
        );
        m.spawn_caffeinate().unwrap();
        // The stale caffeinate was SIGTERMed (basename guard passed)...
        assert!(
            caff.killed.borrow().contains(&STALE),
            "stale caffeinate (basename==caffeinate) is replaced"
        );
        // ...and a fresh, live, distinct assertion took its place.
        let new_pid: u32 = std::fs::read_to_string(&h.caffeinate_pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_ne!(new_pid, STALE, "a new caffeinate replaced the stale one");
        assert!(
            caff.is_alive_by_identity(new_pid),
            "the replacement caffeinate is alive-by-identity"
        );
    }

    #[test]
    fn recover_startup_recaptures_baseline_when_pidfile_only() {
        // recover_startup(): a pidfile present WITHOUT a baseline (an unclean
        // restart where the hold survived but the baseline file did not) must
        // recapture the baseline BEFORE reconciling. With active_count>0 and
        // can_hold, recover_decision => Reconcile; the
        // `!baseline_present && pidfile_present` guard then recaptures the baseline
        // from the CURRENT SleepDisabled (read by capture_baseline) before
        // reconcile_engaged reasserts. Initial SD=1 here, so the recaptured
        // baseline records SleepDisabled=1.
        let h = Harness::new(1);
        let m = h.machine();
        // Plant a pidfile-only engaged remnant: a live caffeinate pid, no baseline.
        let live = h.caffeinate.spawn().unwrap();
        std::fs::write(&h.caffeinate_pidfile, format!("{live}\n")).unwrap();
        assert!(!h.baseline_file.exists(), "precondition: no baseline file");
        assert!(
            h.caffeinate_pidfile.exists(),
            "precondition: pidfile present"
        );

        let engaged = m.recover_startup(1, true, 1700000000);
        assert!(
            engaged,
            "pidfile + active refs + can_hold => reconcile (engaged)"
        );
        // The baseline was RECAPTURED from the current SleepDisabled (1), byte-exact.
        assert!(
            h.baseline_file.exists(),
            "recover_startup recaptures the missing baseline"
        );
        assert_eq!(
            std::fs::read_to_string(&h.baseline_file).unwrap(),
            "{\"SleepDisabled\":1,\"captured_at\":1700000000}\n",
            "recaptured baseline records the current SleepDisabled byte-identically"
        );
        // reconcile_engaged kept the live caffeinate (alive-by-identity) and SD==1,
        // so no respawn and no reassert were needed.
        assert_eq!(h.sd(), 1, "SleepDisabled stays asserted after reconcile");
        assert!(
            m.caffeinate_alive(),
            "the surviving caffeinate is still the hold"
        );
    }
}
