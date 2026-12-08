//! `vigil stop` — boot out the user LaunchAgent (§4.5, §2.2.3).
//!
//! `bootout` → up-to-50×100ms poll until `launchctl print` fails → remove
//! `daemon.tick` → quit SwiftBar when Vigil's plugin is installed → done.
//! Idempotent: a "not loaded" agent prints the soft path and still removes the
//! tick file (best-effort) and quits SwiftBar.
//!
//! The 50×100ms poll lives in [`crate::service`]'s `stop_user_agent` (the seam
//! that is unit-tested against a scripted `Launchctl` fake). This command is the
//! thin CLI wrapper that prints the bash-exact strings and routes the exit code.

use std::ffi::OsString;

use vigil::service::{MacosLaunchdInstaller, ServiceInstaller, StopState};

use super::tui::Tui;
use super::{die, interactive, load_config_or_exit};

/// `vigil stop [--yes|--non-interactive]`. Run the bootout-poll and print the
/// bash strings.
pub fn run(args: Vec<OsString>) -> ! {
    let mut yes = false;
    for a in &args {
        match a.to_str() {
            Some("--yes") | Some("--non-interactive") => yes = true,
            _ => die("usage: vigil stop [--yes|--non-interactive]"),
        }
    }
    let cfg = load_config_or_exit();
    let installer = MacosLaunchdInstaller::new();

    // The clack-style UI, bound once to the interactive gate. When false (--yes,
    // piped, CI) the rail is never drawn: the plain path prints only the
    // `launchd:` line and the menu-bar line. The rail (intro / step header / `✓`
    // / outro) is added ONLY in interactive mode.
    let ui = Tui::new(interactive(yes));
    let interactive = ui.is_interactive();

    // Resolve the stop state up front; only the PRINTING differs by mode.
    let state = match installer.stop_user_agent(&cfg) {
        Ok(s) => s,
        Err(e) => die(&format!("stop failed: {e}")),
    };
    // The menu goes with Vigil: SwiftBar is quit last (below).
    let menu = vigil::swiftbar::plugin_dir().is_some_and(|dir| vigil::swiftbar::installed(&dir));

    if interactive {
        ui.intro("vigil: stopping");
        ui.rail_space();
        let pb = ui.step("stopping user LaunchAgent", "stopping user LaunchAgent");
        match state {
            StopState::BootedOut => pb.detail(
                &format!("launchd: booted out {}", vigil::service::USER_AGENT_LABEL),
                "",
            ),
            StopState::NotLoaded => pb.detail("launchd: not loaded", ""),
        }
        if menu {
            pb.detail("menu bar: SwiftBar quit", "");
        }
        pb.done("user LaunchAgent stopped");
        ui.outro("vigil: stop complete");
    } else {
        // Plain path: the `launchd:` line `stop` always printed, then the menu.
        match state {
            StopState::BootedOut => {
                anstream::println!("  launchd: booted out {}", vigil::service::USER_AGENT_LABEL);
            }
            StopState::NotLoaded => {
                anstream::println!("  launchd: not loaded");
            }
        }
        if menu {
            anstream::println!("  menu bar: SwiftBar quit");
        }
    }
    // Last, once every line is out: the menu's Quit runs this command under
    // SwiftBar, and its output pipe goes with it.
    if menu {
        vigil::swiftbar::quit();
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;

    use vigil::service::ServiceError;
    use vigil::service::{
        BOOTOUT_POLL_MAX, Launchctl, MacosLaunchdInstaller, ServiceInstaller, StopState,
    };

    /// Shared observation state so we can inspect the poll after the fake is moved
    /// into the installer.
    #[derive(Default)]
    struct Obs {
        print_calls: usize,
        sleeps: usize,
        booted_out: bool,
    }

    /// A scripted `launchctl` that reports "loaded" for the first `loaded_for`
    /// `print` calls, then "unloaded", so the bootout poll spins until a `print`
    /// returns false. Records every call into a shared `Obs`.
    struct ScriptedLaunchctl {
        obs: Rc<RefCell<Obs>>,
        loaded_for: usize,
    }

    impl Launchctl for ScriptedLaunchctl {
        fn print_ok(&self, _domain: &str, _label: &str) -> bool {
            let mut o = self.obs.borrow_mut();
            let loaded = o.print_calls < self.loaded_for;
            o.print_calls += 1;
            loaded
        }
        fn bootout(&self, _domain: &str, _label: &str) {
            self.obs.borrow_mut().booted_out = true;
        }
        fn bootstrap(&self, _domain: &str, _plist: &Path) -> Result<(), ServiceError> {
            Ok(())
        }
        fn enable(&self, _domain: &str, _label: &str) {}
        fn sleep_poll(&self) {
            self.obs.borrow_mut().sleeps += 1;
        }
    }

    fn test_cfg() -> vigil::config::VigilConfig {
        // Hermetic config: a temp state dir so the tick-file removal is safe.
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("vigil.conf");
        std::fs::write(&conf, "").unwrap();
        let cfg = vigil::config::load(conf.to_str().unwrap(), None).unwrap();
        std::mem::forget(dir);
        cfg
    }

    /// Table-driven bootout-poll coverage. One row per scenario:
    /// - polls until `print` fails (loaded_for=4): 1 initial + 4 poll prints
    ///   (3 loaded + 1 unloaded) ⇒ 3 sleeps, booted out, print_calls==5.
    /// - always-loaded (loaded_for=usize::MAX): bounded at exactly
    ///   BOOTOUT_POLL_MAX sleeps, booted out.
    /// - never-loaded (loaded_for=0): idempotent — no bootout, no poll.
    ///
    /// The non-uniform extra assertions are modeled as per-row `Option` fields:
    /// `expect_print_calls` (only checked for the first scenario) and
    /// `expect_sleeps_is_poll_max` (the second scenario, where sleeps must equal
    /// BOOTOUT_POLL_MAX rather than a fixed count). The `BOOTOUT_POLL_MAX == 50`
    /// literal assertion is kept once, after the loop.
    #[test]
    fn bootout_poll_table() {
        // (label, loaded_for, expect_state, expect_booted_out, expect_sleeps,
        //  expect_sleeps_is_poll_max, expect_print_calls)
        struct Case {
            label: &'static str,
            loaded_for: usize,
            expect_state: StopState,
            expect_booted_out: bool,
            // Fixed sleep count when known; None when the count is the dynamic
            // BOOTOUT_POLL_MAX (see expect_sleeps_is_poll_max).
            expect_sleeps: Option<usize>,
            // True iff sleeps must equal BOOTOUT_POLL_MAX (always-loaded bound).
            expect_sleeps_is_poll_max: bool,
            // Only the polls-until-fail case pins the exact print_calls total.
            expect_print_calls: Option<usize>,
        }

        let cases = [
            // print#0 = initial load check (loaded). bootout. Then poll:
            // print#1..#3 loaded (3 sleeps), print#4 unloaded → break.
            Case {
                label: "polls until print fails",
                loaded_for: 4,
                expect_state: StopState::BootedOut,
                expect_booted_out: true,
                expect_sleeps: Some(3),
                expect_sleeps_is_poll_max: false,
                // 5 prints: 1 initial + 4 poll iterations (3 loaded + 1 unloaded).
                expect_print_calls: Some(5),
            },
            // Always-loaded: the poll must stop after exactly BOOTOUT_POLL_MAX
            // sleeps (50×100ms).
            Case {
                label: "bounded at BOOTOUT_POLL_MAX",
                loaded_for: usize::MAX,
                expect_state: StopState::BootedOut,
                expect_booted_out: true,
                expect_sleeps: None,
                expect_sleeps_is_poll_max: true,
                expect_print_calls: None,
            },
            // Never loaded → idempotent: no bootout, no poll.
            Case {
                label: "not loaded is idempotent",
                loaded_for: 0,
                expect_state: StopState::NotLoaded,
                expect_booted_out: false,
                expect_sleeps: Some(0),
                expect_sleeps_is_poll_max: false,
                expect_print_calls: None,
            },
        ];

        for c in &cases {
            let obs = Rc::new(RefCell::new(Obs::default()));
            let lc = ScriptedLaunchctl {
                obs: Rc::clone(&obs),
                loaded_for: c.loaded_for,
            };
            let installer = MacosLaunchdInstaller::with_launchctl(lc);
            let cfg = test_cfg();
            let state = installer.stop_user_agent(&cfg).unwrap();
            assert_eq!(state, c.expect_state, "{}: state", c.label);
            let o = obs.borrow();
            assert_eq!(o.booted_out, c.expect_booted_out, "{}: booted_out", c.label);
            if let Some(sleeps) = c.expect_sleeps {
                assert_eq!(o.sleeps, sleeps, "{}: sleeps", c.label);
            }
            if c.expect_sleeps_is_poll_max {
                assert_eq!(
                    o.sleeps, BOOTOUT_POLL_MAX,
                    "{}: always-loaded poll must be bounded at 50×100ms",
                    c.label
                );
            }
            if let Some(print_calls) = c.expect_print_calls {
                assert_eq!(o.print_calls, print_calls, "{}: print_calls", c.label);
            }
        }

        // The BOOTOUT_POLL_MAX literal assertion (kept once, from the original
        // bootout_poll_is_bounded_at_50 test).
        assert_eq!(BOOTOUT_POLL_MAX, 50);
    }
}
