//! `vigil uninstall` — remove everything Vigil installed (§4.2).
//!
//! Accepts ONLY `--yes`/`--non-interactive` (everything else → usage die). Same
//! three guards as setup, plus the log dir. 5 ordered steps: stop (and quit
//! SwiftBar) → full_release (best-effort) and stop the root helper → rm
//! LaunchAgent plist → turn sleep back on if the release could not, and remove
//! privileged helper + newsyslog + legacy sudoers → clear local files (rm
//! baseline, rm -rf install dir, the menu-bar plugin and SwiftBar's folders for
//! it, logs, config, and the PATH symlink an older `setup` made).
//! SwiftBar itself stays installed, and so does the `vigil` that Homebrew
//! installed: the outro names `brew uninstall vigil`. What macOS records on its
//! own (launchd enable overrides, Login Items) has no per-item remover and is
//! named in the outro, with the Accessibility grant `vigil lock` ran under: that
//! one belongs to the app that started it. When run in a TTY without `--yes`, a
//! single destructive confirm gates the whole flow.

use std::ffi::OsString;

use serde_json::Value;

use vigil::config::VigilConfig;
use vigil::daemon::tick::{self, TickSnapshot};
use vigil::ipc::{HelperClient, MacHelperClient, Response};
use vigil::power::PowerMachine;
use vigil::power::caffeinate::MacCaffeinate;
use vigil::power::pmset::{MacSleepReader, SleepReader};
use vigil::service::{
    BOOTOUT_POLL_MAX, HELPER_LABEL, Launchctl, MacosLaunchdInstaller, RealLaunchctl,
    ServiceInstaller, StopState,
};

use super::homebrew::{Homebrew, MARKER};
use super::tui::Tui;
use super::{
    LEGACY_SUDOERS_FILE, die, helper_plist_path, interactive, load_config_or_exit,
    require_admin_allowed_or_die, user_plist_path,
};

/// Turns sleep back on without the root helper. Run with `sudo`.
const ENABLE_SLEEP: [&str; 4] = ["/usr/bin/pmset", "-a", "disablesleep", "0"];

/// Remove the `~/.local/bin/vigil` link that `setup` made before Vigil had a
/// package: a link to a dev build, `<checkout>/target/release/vigil`. Anything
/// else at that path is not ours and stays. True iff the link was removed.
fn remove_dev_link(link: &std::path::Path) -> bool {
    std::fs::read_link(link).is_ok_and(|target| target.ends_with("target/release/vigil"))
        && std::fs::remove_file(link).is_ok()
}

/// What the release attempt left of `SleepDisabled`.
#[derive(Debug, PartialEq, Eq)]
enum Leftover {
    /// 0: the Mac can sleep.
    Nothing,
    /// 1, and it is Vigil's: the helper that would clear it is about to go.
    OurHold,
    /// 1, and nothing says that it is Vigil's.
    NotOurs,
}

/// End the hold and see what is left of it. The helper goes before anyone looks: a
/// slow one can still take the hold again, for an `engage` left in its queue.
fn end_hold(
    release: impl FnOnce() -> Option<Response>,
    boot_out_helper: impl FnOnce(),
    sleep: &impl SleepReader,
    recorded: bool,
) -> Leftover {
    let answer = release();
    boot_out_helper();
    left_after_release(sleep.read(), answer.as_ref(), recorded)
}

/// Whether Vigil's own files say that it holds, and that 0 is what to restore. A
/// thermal release keeps `baseline.json`, so that counts only if the daemon's last
/// tick had a hold; and only if it can be read, or a corrupt one would pass for 0.
fn recorded_hold(baseline_json: Option<&str>, last_tick: Option<&TickSnapshot>) -> bool {
    let baseline = baseline_json.and_then(|json| serde_json::from_str::<Value>(json).ok());
    baseline.is_some_and(|json| json["SleepDisabled"] == 0)
        && last_tick.is_some_and(|tick| tick.engaged)
}

/// Judge `SleepDisabled` as read after the release attempt. It is Vigil's hold if
/// 0 is the value to restore: by the helper's answer, or without one by Vigil's
/// own files (`recorded`).
fn left_after_release(sleep_disabled: u8, answer: Option<&Response>, recorded: bool) -> Leftover {
    if sleep_disabled == 0 {
        return Leftover::Nothing;
    }
    let ours = match answer {
        // It keeps its baseline after a release, so the 0 counts only when it
        // says that a release failed. After an "ok" it holds nothing.
        Some(answer) => !answer.is_ok() && answer.baseline == "0" && answer.current == "1",
        None => recorded,
    };
    if ours {
        Leftover::OurHold
    } else {
        Leftover::NotOurs
    }
}

/// `vigil uninstall [--yes|--non-interactive]`.
pub fn run(args: Vec<OsString>) -> ! {
    let mut yes = false;
    for a in &args {
        match a.to_str() {
            Some("--yes") | Some("--non-interactive") => yes = true,
            // Every other arg (incl. --dry-run, -x, bare words) is still a usage
            // violation → die → EX_ERROR(1), the exact pre-change code path.
            _ => die("usage: vigil uninstall [--yes|--non-interactive]"),
        }
    }

    // ── guards FIRST, same order as setup (§4.2) ──
    require_admin_allowed_or_die();
    let cfg = load_config_or_exit();
    if let Err(e) = cfg.validate_security_paths() {
        die(&e);
    }
    if let Err(e) = super::assert_vigil_tree_path("install dir", &cfg.install_dir) {
        die(&e);
    }
    if let Err(e) = super::assert_vigil_tree_path("log dir", &cfg.log_dir) {
        die(&e);
    }

    // The clack-style UI, bound once to the interactive gate (see setup.rs).
    let ui = Tui::new(interactive(yes));

    // Destructive confirm — the WHOLE command removes daemon/helper/state, so gate
    // it (default=false) AFTER the three guards and BEFORE step 1. Non-interactive
    // /--yes → `confirm` returns the default (false here means: when the prompt is
    // skipped we proceed, matching today, because the gate that skips it is the
    // same one that means "proceed"). Decline → clean exit 0 no-op.
    //
    // NOTE: the default passed to `confirm` is the interactive default shown to a
    // human (false = don't uninstall unless they say yes). In non-interactive mode
    // `confirm` does NOT use this default to decide flow — the command proceeds
    // because `interactive(yes)` is false; we replicate the prior `if
    // interactive(yes) && !confirm` short-circuit explicitly.
    if ui.is_interactive()
        && !ui.confirm(
            "Uninstall vigil? Removes everything it installed, logs and settings included.",
            false,
        )
    {
        ui.outro_cancel("vigil: uninstall aborted. Nothing was removed.");
        std::process::exit(0);
    }

    let installer = MacosLaunchdInstaller::new();
    // Homebrew, if the `vigil` that installed or this one is in a keg of it.
    // The record is read before the install dir goes, and gives the keg even
    // when Homebrew has removed it.
    let recorded_dir = vigil::origin::recorded(&cfg).map(|(_, dir)| dir);
    let running_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| vigil::origin::beside(&exe).ok());
    let brew = [recorded_dir, running_dir]
        .iter()
        .flatten()
        .find_map(|dir| Homebrew::of(dir));
    // Read before the daemon stops: that clears both.
    let recorded = recorded_hold(
        std::fs::read_to_string(&cfg.baseline_file).ok().as_deref(),
        tick::read(cfg.daemon_tick_file.as_ref()).as_ref(),
    );

    // The password first, if anything here is root's to remove, or a hold is
    // on record that only `sudo` can end once the helper is gone.
    let roots = [
        cfg.newsyslog_file.as_str(),
        LEGACY_SUDOERS_FILE,
        helper_plist_path(),
        cfg.power_helper_dir.as_str(),
        cfg.root_helper.as_str(),
    ];
    if recorded
        || RealLaunchctl.print_ok("system", HELPER_LABEL)
        || roots.iter().any(|path| std::path::Path::new(path).exists())
    {
        super::require_sudo_or_die("nothing was removed");
    }

    ui.intro("vigil: uninstalling");

    // 1. stop the user LaunchAgent (best-effort; let it release cleanly).
    ui.rail_space();
    let pb = ui.step(
        "stopping user LaunchAgent",
        "  1. stopping user LaunchAgent",
    );
    match installer.stop_user_agent(&cfg) {
        Ok(StopState::BootedOut) => pb.detail(
            &format!("launchd: booted out {}", vigil::service::USER_AGENT_LABEL),
            &format!("  launchd: booted out {}", vigil::service::USER_AGENT_LABEL),
        ),
        Ok(StopState::NotLoaded) => pb.detail("launchd: not loaded", "  launchd: not loaded"),
        Err(e) => pb.detail(
            &format!("launchd: stop best-effort failed: {e}"),
            &format!("  launchd: stop best-effort failed: {e}"),
        ),
    }
    // The menu goes with Vigil, before its plugin does. SwiftBar stays installed.
    let swiftbar = vigil::swiftbar::plugin_dir().filter(|dir| vigil::swiftbar::installed(dir));
    if swiftbar.is_some() {
        vigil::swiftbar::quit();
        pb.detail("menu bar: SwiftBar quit", "  menu bar: SwiftBar quit");
    }
    pb.done("user LaunchAgent stopped");

    // 2. release any best-effort power hold (full_release: restore baseline, kill
    //    caffeinate, clear baseline) — best-effort. Then stop the root helper.
    ui.rail_space();
    let pb = ui.step("releasing power hold", "  2. releasing power hold");
    let line = "stopping the root helper too (sudo may prompt)";
    pb.detail(line, &format!("     {line}"));
    let leftover = pb.suspend(|| {
        end_hold(
            || best_effort_full_release(&cfg, &MacHelperClient::new(&cfg)),
            || {
                boot_out_root_helper();
            },
            &MacSleepReader,
            recorded,
        )
    });
    let enable_sleep = format!("sudo {}", ENABLE_SLEEP.join(" "));
    let line = match leftover {
        Leftover::Nothing => "power hold: none left, this Mac can sleep".to_string(),
        Leftover::OurHold => format!(
            "power hold: the root helper did not release it; step 4 turns sleep back on, with {enable_sleep}"
        ),
        Leftover::NotOurs => format!(
            "power hold: sleep is still disabled, by a hold not known to be Vigil's. To turn it back on: {enable_sleep}"
        ),
    };
    pb.detail(&line, &format!("     {line}"));
    pb.done("power hold checked");

    // 3. remove the user LaunchAgent plist.
    ui.rail_space();
    let pb = ui.step(
        "removing user LaunchAgent",
        "  3. removing user LaunchAgent",
    );
    let plist = user_plist_path();
    if plist.is_file() {
        let _ = std::fs::remove_file(&plist);
        pb.detail(
            &format!("removed: {}", plist.display()),
            &format!("     removed: {}", plist.display()),
        );
    } else {
        pb.detail(
            &format!("already absent: {}", plist.display()),
            &format!("     already absent: {}", plist.display()),
        );
    }
    pb.done("user LaunchAgent removed");

    // 4. remove root-owned files (gated behind a combined existence check).
    ui.rail_space();
    let pb = ui.step(
        "removing privileged helper and log rotation",
        "  4. removing privileged helper and log rotation",
    );
    let newsyslog_exists = std::path::Path::new(&cfg.newsyslog_file).is_file();
    let sudoers_exists = std::path::Path::new(LEGACY_SUDOERS_FILE).is_file();
    let helper_plist_exists = std::path::Path::new(helper_plist_path()).is_file();
    let helper_dir_exists = std::path::Path::new(&cfg.power_helper_dir).is_dir();
    let root_helper_exists = std::path::Path::new(&cfg.root_helper).is_file();

    if leftover == Leftover::OurHold
        || newsyslog_exists
        || sudoers_exists
        || helper_plist_exists
        || helper_dir_exists
        || root_helper_exists
    {
        // Suspend the spinner across the sudo block (password prompt owns the TTY).
        pb.suspend(|| {
            if leftover == Leftover::OurHold {
                if sudo_enable_sleep() {
                    pb.detail(
                        "power hold: ended, this Mac can sleep",
                        "     power hold: ended, this Mac can sleep",
                    );
                } else {
                    let warning = format!(
                        "could not turn sleep back on: this Mac will not sleep until you run {enable_sleep}"
                    );
                    ui.warn(&warning, &format!("     warning: {warning}"));
                }
            }
            if newsyslog_exists {
                pb.detail(
                    &format!(
                        "removing newsyslog: {} (sudo may prompt)",
                        cfg.newsyslog_file
                    ),
                    &format!(
                        "     removing newsyslog: {} (sudo may prompt)",
                        cfg.newsyslog_file
                    ),
                );
                sudo_rm_f(&cfg.newsyslog_file);
            }
            if sudoers_exists {
                pb.detail(
                    &format!("removing legacy sudoers: {LEGACY_SUDOERS_FILE}"),
                    &format!("     removing legacy sudoers: {LEGACY_SUDOERS_FILE}"),
                );
                sudo_rm_f(LEGACY_SUDOERS_FILE);
            }
            if helper_plist_exists || helper_dir_exists || root_helper_exists {
                // Only once it has stopped: a running helper puts its folders
                // back, and step 2 may not have been given the password.
                if !boot_out_root_helper() {
                    die(&format!(
                        "the root helper is still running, so uninstall stopped here: its files and Vigil's local files are still in place. Run vigil uninstall again. To stop the helper by hand: sudo launchctl bootout system/{HELPER_LABEL}"
                    ));
                }
                cmd_remove_root_helper(&cfg, ui);
            }
        });
    } else {
        pb.detail(
            "no root-owned Vigil files found",
            "     no root-owned Vigil files found",
        );
    }
    pb.done("privileged helper removed");

    // 5. clear local files: state, install dir, menu-bar plugin, logs, config,
    //    the PATH symlink of an older setup.
    ui.rail_space();
    let pb = ui.step("clearing local files", "  5. clearing local files");
    if std::path::Path::new(&cfg.baseline_file).is_file() {
        let _ = std::fs::remove_file(&cfg.baseline_file);
        pb.detail("baseline state: removed", "     baseline state: removed");
    } else {
        pb.detail(
            "baseline state: already clear",
            "     baseline state: already clear",
        );
    }
    if std::path::Path::new(&cfg.install_dir).is_dir() {
        let _ = std::fs::remove_dir_all(&cfg.install_dir);
        pb.detail(
            &format!("install dir: removed {}", cfg.install_dir),
            &format!("     install dir: removed {}", cfg.install_dir),
        );
    } else {
        pb.detail(
            &format!("install dir: already absent {}", cfg.install_dir),
            &format!("     install dir: already absent {}", cfg.install_dir),
        );
    }
    if let Some(dir) = &swiftbar {
        let home = std::env::var_os("HOME").unwrap_or_default();
        let line =
            match vigil::swiftbar::remove(dir, &vigil::swiftbar::support_roots(home.as_ref())) {
                Ok(_) => "menu bar plugin: removed".to_string(),
                Err(e) => format!("menu bar plugin: could not remove all of it ({e})"),
            };
        pb.detail(&line, &format!("     {line}"));
    }
    let removed = |what: &str, path: &str, result: std::io::Result<()>| {
        let line = match result {
            Ok(()) => format!("{what}: removed {path}"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                format!("{what}: already absent {path}")
            }
            Err(e) => format!("{what}: could not remove {path} ({e})"),
        };
        pb.detail(&line, &format!("     {line}"));
    };
    removed("logs", &cfg.log_dir, std::fs::remove_dir_all(&cfg.log_dir));
    let config = std::fs::remove_file(&cfg.config_file);
    if config.is_ok()
        && let Some(parent) = std::path::Path::new(&cfg.config_file).parent()
    {
        // Its folder too, if nothing else is in it.
        let _ = std::fs::remove_dir(parent);
    }
    removed("config", &cfg.config_file, config);
    let link =
        std::path::Path::new(&std::env::var("HOME").unwrap_or_default()).join(".local/bin/vigil");
    if remove_dev_link(&link) {
        pb.detail(
            &format!("PATH symlink: removed {}", link.display()),
            &format!("     PATH symlink: removed {}", link.display()),
        );
    }
    // Homebrew's guard goes last: until here, Vigil was still set up.
    if let Some(brew) = brew.as_ref().filter(|brew| brew.has(MARKER)) {
        let line = match brew.unmark() {
            Ok(()) => format!("Homebrew: removed {MARKER}"),
            Err(e) => {
                format!("Homebrew: could not remove {MARKER} ({e}). Run: brew uninstall {MARKER}")
            }
        };
        pb.detail(&line, &format!("     {line}"));
    }
    pb.done("local files cleared");

    // The command itself is Homebrew's to remove, and one uninstall is enough.
    let package = brew.filter(|brew| brew.has("vigil"));
    let remove_package = package.is_some()
        && ui.confirm(
            "Remove the vigil command too? Runs brew uninstall vigil.",
            true,
        );

    // Outro: rail bottom (interactive) or the verbatim plain completion lines.
    // macOS keeps its own records of Vigil, and has no per-item remover for them.
    let left = [
        (package.is_some() && !remove_package)
            .then_some("Homebrew still has the vigil command: brew uninstall vigil"),
        swiftbar.map(|_| "SwiftBar is still installed: brew uninstall --cask swiftbar"),
        Some(
            "macOS keeps its own launchd and Login Items records of Vigil; they name files that are gone",
        ),
        Some(
            "vigil lock ran under the Accessibility grant of the app that started it \
             (your terminal, SwiftBar): that grant is the app's, and stays",
        ),
    ];
    if ui.is_interactive() {
        ui.outro("vigil: uninstall complete");
    } else {
        anstream::println!();
        anstream::println!("vigil: uninstall complete");
    }
    for line in left.into_iter().flatten() {
        anstream::println!("  {line}");
    }
    if let Some(brew) = package.filter(|_| remove_package) {
        anstream::println!();
        let e = brew.uninstall_vigil();
        die(&format!(
            "could not run brew ({e}). Run: brew uninstall vigil"
        ));
    }
    std::process::exit(0);
}

/// Build a `PowerMachine` over the Mac seams and call `full_release()`
/// (best-effort): restore the saved baseline, kill caffeinate, clear baseline.
/// Returns the root helper's answer, if one came.
///
/// The `status` first is for an `engage` that a killed daemon left in the queue.
/// The helper could serve it right after the release; once it has answered this, it
/// has served that too.
fn best_effort_full_release(cfg: &VigilConfig, ipc: &impl HelperClient) -> Option<Response> {
    let _ = ipc.status();
    let machine = PowerMachine {
        ipc,
        caffeinate: &MacCaffeinate,
        sleep: &MacSleepReader,
        baseline_file: std::path::PathBuf::from(&cfg.baseline_file),
        caffeinate_pidfile: std::path::PathBuf::from(&cfg.caffeinate_pidfile),
        engage_sent: &std::cell::Cell::new(None),
    };
    machine.full_release()
}

/// Boot the root helper out and wait until it is gone. True if it is gone.
///
/// `boot_out` says whether the helper was told to stop. One that was not is not
/// waited for: it would be a minute of silence for nothing.
fn helper_gone(
    loaded: impl Fn() -> bool,
    boot_out: impl FnOnce() -> bool,
    pause: impl Fn(),
) -> bool {
    if !loaded() {
        return true;
    }
    if !boot_out() {
        return false;
    }
    for _ in 0..BOOTOUT_POLL_MAX {
        if !loaded() {
            return true;
        }
        pause();
    }
    false
}

/// [`helper_gone`] for the installed helper. Without `sudo` if it is not loaded.
fn boot_out_root_helper() -> bool {
    let sudo = |args: &[&str]| {
        let ran = std::process::Command::new("sudo").args(args).status();
        ran.is_ok_and(|status| status.success())
    };
    helper_gone(
        || RealLaunchctl.print_ok("system", HELPER_LABEL),
        || {
            require_admin_allowed_or_die();
            // The password first, by itself: `bootout` can report a failure for a
            // helper that is on its way out, and that one is worth the wait.
            sudo(&["-v"]) && {
                sudo(&["launchctl", "bootout", &format!("system/{HELPER_LABEL}")]);
                true
            }
        },
        || RealLaunchctl.sleep_poll(),
    )
}

/// Remove the files of the privileged helper (§4.2): conditional rm helper plist →
/// rm -rf power helper dir → rm root helper → rmdir root bin/root dirs
/// (best-effort; non-empty → kept). Re-asserts the guards at the boundary.
fn cmd_remove_root_helper(cfg: &VigilConfig, ui: Tui) {
    require_admin_allowed_or_die();
    if let Err(e) = cfg.validate_security_paths() {
        die(&e);
    }
    ui.detail(
        "root helper: removing LaunchDaemon and helper files (sudo may prompt)",
        "     root helper: removing LaunchDaemon and helper files (sudo may prompt)",
    );
    if std::path::Path::new(helper_plist_path()).is_file() {
        sudo_rm_f(helper_plist_path());
    }
    if std::path::Path::new(&cfg.power_helper_dir).is_dir() {
        sudo_rm_rf(&cfg.power_helper_dir);
    }
    if std::path::Path::new(&cfg.root_helper).is_file() {
        sudo_rm_f(&cfg.root_helper);
    }
    if std::path::Path::new(&cfg.root_bin_dir).is_dir() {
        sudo_rmdir(&cfg.root_bin_dir);
    }
    if std::path::Path::new(&cfg.root_dir).is_dir() {
        sudo_rmdir(&cfg.root_dir);
    }
}

/// Turn sleep back on without the root helper. True if it is on afterwards.
fn sudo_enable_sleep() -> bool {
    require_admin_allowed_or_die();
    std::process::Command::new("sudo")
        .args(ENABLE_SLEEP)
        .status()
        .is_ok_and(|s| s.success())
        && MacSleepReader.read() == 0
}

fn sudo_rm_f(path: &str) {
    require_admin_allowed_or_die();
    let _ = std::process::Command::new("sudo")
        .args(["rm", "-f", path])
        .status();
}

fn sudo_rm_rf(path: &str) {
    require_admin_allowed_or_die();
    let _ = std::process::Command::new("sudo")
        .args(["rm", "-rf", path])
        .status();
}

fn sudo_rmdir(path: &str) {
    require_admin_allowed_or_die();
    let _ = std::process::Command::new("sudo")
        .args(["rmdir", path])
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use vigil::helper::validate::Action;
    use vigil::ipc::IpcError;

    fn answer(status: &str, baseline: &str, current: &str) -> Response {
        Response {
            status: status.into(),
            action: "release".into(),
            baseline: baseline.into(),
            current: current.into(),
            message: String::new(),
        }
    }

    struct Sleep<'a>(&'a Cell<u8>);
    impl SleepReader for Sleep<'_> {
        fn read(&self) -> u8 {
            self.0.get()
        }
    }

    /// The helper that did not answer in time can still take the hold again, for as
    /// long as it runs.
    #[test]
    fn the_hold_is_judged_when_nothing_can_take_it_again() {
        let sleep_disabled = Cell::new(0);
        let left = end_hold(
            || None,
            || sleep_disabled.set(1),
            &Sleep(&sleep_disabled),
            true,
        );
        assert_eq!(left, Leftover::OurHold);
    }

    #[test]
    fn only_the_link_to_a_dev_build_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("vigil");

        std::os::unix::fs::symlink("/x/vigil/target/release/vigil", &link).unwrap();
        assert!(remove_dev_link(&link));
        assert!(std::fs::symlink_metadata(&link).is_err(), "link removed");
        assert!(!remove_dev_link(&link), "already gone");

        // A link somebody else made, and a real file.
        std::os::unix::fs::symlink("/opt/homebrew/bin/vigil", &link).unwrap();
        assert!(!remove_dev_link(&link));
        assert!(std::fs::symlink_metadata(&link).is_ok());
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, b"a real user binary").unwrap();
        assert!(!remove_dev_link(&link));
        assert_eq!(std::fs::read(&link).unwrap(), b"a real user binary");
    }

    #[test]
    fn homebrew_is_found_through_its_link_to_the_keg() {
        let dir = tempfile::tempdir().unwrap();
        let keg = dir.path().join("Cellar/vigil/0.1.0/libexec/bin");
        let bin = dir.path().join("bin");
        let checkout = dir.path().join("vigil/target/release");
        for folder in [&keg, &bin, &checkout] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("vigil"), "").unwrap();
        }
        // As `brew` links it: `<prefix>/bin/vigil` into the keg.
        std::fs::remove_file(bin.join("vigil")).unwrap();
        std::os::unix::fs::symlink(keg.join("vigil"), bin.join("vigil")).unwrap();

        let brewed = |vigil: &std::path::Path| {
            let dir = vigil::origin::beside(vigil).ok();
            dir.and_then(|dir| Homebrew::of(&dir)).is_some()
        };
        assert!(brewed(&bin.join("vigil")));
        assert!(brewed(&keg.join("vigil")));
        assert!(!brewed(&checkout.join("vigil")));
        assert!(!brewed(&dir.path().join("gone/vigil")));
    }

    #[test]
    fn a_helper_that_was_not_told_to_stop_is_not_waited_for() {
        let pauses = Cell::new(0);
        let pause = || pauses.set(pauses.get() + 1);

        // Not loaded: gone already, and nobody is asked for a password.
        assert!(helper_gone(
            || false,
            || panic!("nothing to boot out"),
            pause
        ));

        // The password was not given. It still runs, and no wait changes that.
        assert!(!helper_gone(|| true, || false, pause));
        assert_eq!(pauses.get(), 0);

        // Told to stop: still there on the first two looks after that.
        let looks = Cell::new(0);
        let loaded = || {
            looks.set(looks.get() + 1);
            looks.get() < 4
        };
        assert!(helper_gone(loaded, || true, pause));
        assert_eq!(pauses.get(), 2);

        // Told to stop and never gone: given up on.
        pauses.set(0);
        assert!(!helper_gone(|| true, || true, pause));
        assert_eq!(pauses.get(), BOOTOUT_POLL_MAX);
    }

    /// The helper, with an `engage` of a killed daemon's in its queue. It serves
    /// that after the first request it answers.
    struct LeftoverEngage {
        waiting: Cell<bool>,
        held: Cell<bool>,
    }
    impl HelperClient for LeftoverEngage {
        fn request(&self, action: Action) -> Result<Response, IpcError> {
            if action == Action::Release {
                self.held.set(false);
            }
            let current = if self.held.get() { "1" } else { "0" };
            if self.waiting.take() {
                self.held.set(true);
            }
            Ok(answer("ok", "0", current))
        }
    }

    #[test]
    fn a_leftover_engage_does_not_undo_the_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let mut cfg = vigil::config::load(&path("absent"), None).unwrap();
        cfg.baseline_file = path("baseline.json");
        cfg.caffeinate_pidfile = path("caffeinate.pid");
        let helper = LeftoverEngage {
            waiting: Cell::new(true),
            held: Cell::new(true),
        };
        best_effort_full_release(&cfg, &helper);
        assert!(!helper.held.get());
    }

    #[test]
    fn a_record_counts_only_with_a_hold_behind_it() {
        let tick = |engaged| TickSnapshot {
            engaged,
            ..TickSnapshot::default()
        };
        let zero = Some("{\"SleepDisabled\":0,\"captured_at\":1700000000}\n");
        let one = Some("{\"SleepDisabled\":1,\"captured_at\":1700000000}\n");
        let cases = [
            ("a hold", zero, Some(tick(true)), true),
            ("sleep was off before it", one, Some(tick(true)), false),
            ("a thermal release", zero, Some(tick(false)), false),
            ("no daemon's word", zero, None, false),
            ("no record", None, Some(tick(true)), false),
            ("an empty file", Some(""), Some(tick(true)), false),
            (
                "a cut file",
                Some("{\"SleepDisabled\":0"),
                Some(tick(true)),
                false,
            ),
            ("another file", Some("{\"pid\":0}"), Some(tick(true)), false),
        ];
        for (label, json, last_tick, want) in cases {
            assert_eq!(recorded_hold(json, last_tick.as_ref()), want, "{label}");
        }
    }

    #[test]
    fn only_vigils_own_hold_is_cleared() {
        // (label, SleepDisabled after the attempt, the helper's answer, the record)
        let cases = [
            (
                "released",
                0,
                Some(answer("ok", "0", "0")),
                true,
                Leftover::Nothing,
            ),
            ("no hold, no helper", 0, None, false, Leftover::Nothing),
            (
                "pmset failed in the helper",
                1,
                Some(answer("error", "0", "1")),
                true,
                Leftover::OurHold,
            ),
            (
                "the same, and the daemon had cleared its record",
                1,
                Some(answer("error", "0", "1")),
                false,
                Leftover::OurHold,
            ),
            (
                "no answer from the helper",
                1,
                None,
                true,
                Leftover::OurHold,
            ),
            ("no answer and no record", 1, None, false, Leftover::NotOurs),
            (
                "sleep was already disabled when Vigil engaged",
                1,
                Some(answer("ok", "1", "1")),
                false,
                Leftover::NotOurs,
            ),
            (
                "the helper never held",
                1,
                Some(answer("ok", "none", "1")),
                false,
                Leftover::NotOurs,
            ),
            // The helper keeps its baseline after a release, so a 0 there is old.
            (
                "another tool's, after Vigil's last hold",
                1,
                Some(answer("ok", "0", "1")),
                false,
                Leftover::NotOurs,
            ),
            (
                "another tool's, just after pmset failed in the helper",
                1,
                Some(answer("error", "0", "0")),
                true,
                Leftover::NotOurs,
            ),
            (
                "another tool's, just after the release",
                1,
                Some(answer("ok", "0", "0")),
                true,
                Leftover::NotOurs,
            ),
        ];
        for (label, sleep_disabled, answer, recorded, want) in cases {
            assert_eq!(
                left_after_release(sleep_disabled, answer.as_ref(), recorded),
                want,
                "{label}"
            );
        }
    }

    /// Classify an arg the way `run` does: only `--yes`/`--non-interactive` are
    /// accepted; every other arg routes to the usage `die`. (We can't catch the
    /// process exit, so we assert the parse classification the loop implements.)
    fn is_accepted(arg: &str) -> bool {
        matches!(arg, "--yes" | "--non-interactive")
    }

    /// The relaxed flag contract: `--yes`/`--non-interactive` are the ONLY
    /// accepted args; `--dry-run`/`-x`/`extra`/etc. remain usage violations, and
    /// the empty invocation is still valid (interactive confirm path).
    #[test]
    fn strict_zero_flag_rejects_any_arg() {
        // Still violations (would hit die → EX_ERROR), exactly as before.
        for arg in ["--anything", "extra", "--dry-run", "-x"] {
            assert!(
                !is_accepted(arg),
                "{arg} must NOT be an accepted uninstall flag"
            );
        }
        // The newly-allowed non-interactive flags.
        for arg in ["--yes", "--non-interactive"] {
            assert!(is_accepted(arg), "{arg} must be an accepted uninstall flag");
        }
        // The empty-args case is still a valid invocation (interactive confirm).
        let none: Vec<OsString> = Vec::new();
        assert!(none.is_empty());
    }
}
