//! `src/commands/` — the native command ports (Phase 5.7 §4).
//!
//! This module owns the security-sensitive lifecycle + lock commands that 5.7
//! cuts over from bash to Rust: `setup`, `uninstall`, `reload`, `start`, `stop`,
//! and `lock`. Each `run(args)` returns `!` — it either prints + `std::process::
//! exit(code)` (mirroring the bash `die`/exit-code discipline) or, for the lock
//! path, exec-spawns the helper and propagates its status.
//!
//! Exit codes follow the existing `exit.rs` contract: `EX_USAGE = 64` for a
//! usage/argument violation, `EX_ERROR = 1` for an operational failure, `0` on
//! success.
//!
//! The single privileged choke point is `crate::exit::admin_allowed()` (honors
//! `VIGIL_TEST_NO_ADMIN=1`): every sudo / launchctl / root-file touch in setup,
//! uninstall, and reload routes through `require_admin_allowed()` BEFORE any
//! privileged action.

pub mod conf_writer;
pub mod doctor;
mod homebrew;
pub mod lock;
pub mod log;
pub mod menubar;
pub mod mode;
pub mod refresh;
pub mod reload;
pub mod run;
pub mod setup;
pub mod start;
pub mod status;
pub mod stop;
pub mod tui;
pub mod uninstall;
pub mod upgrade;

/// Re-exported so the read-only commands (status/doctor/run/log) reach the
/// operational-failure exit code via `super::EX_ERROR` (they were authored as
/// library modules; the merged tree places `commands` in the binary crate).
pub use crate::exit::EX_ERROR;

use vigil::config::{self, VigilConfig};

/// Resolve the config file path the same way the binary's read-only commands do:
/// `$VIGIL_CONFIG_FILE` or `$HOME/.config/vigil/vigil.conf`.
fn config_file_path() -> String {
    std::env::var("VIGIL_CONFIG_FILE").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        format!("{home}/.config/vigil/vigil.conf")
    })
}

/// Load the fully-resolved config, exiting `EX_USAGE` on a malformed conf (same
/// behavior as `main::load_config_or_exit`). No side effects.
fn load_config_or_exit() -> VigilConfig {
    match config::load(&config_file_path(), None) {
        Ok(c) => c,
        Err(e) => {
            anstream::eprintln!("{e}");
            std::process::exit(crate::exit::EX_USAGE);
        }
    }
}

/// Print a `die`-style message to stderr and exit `EX_ERROR` (mirrors bash
/// `die`, which prints `vigil: <msg>` and exits 1). The bash `die` prefixes
/// `vigil: `; callers pass the bare message.
fn die(msg: &str) -> ! {
    anstream::eprintln!("vigil: {msg}");
    std::process::exit(crate::exit::EX_ERROR);
}

// ── interactive TUI seam (setup / uninstall) ──────────────────────────────────
//
// The crux of the elegant-TUI slice: a SINGLE gate decides whether `tui::Tui`
// renders the clack rail (dialoguer confirm + static `◇`/`✓` steps + styled
// glyphs), or falls back to the EXACT plain `anstream::println!` path that
// scripts/CI/golden-oracle have always seen. When the gate is false the `Tui`
// touches NONE of the new crates — so NO_COLOR / --color / the byte-frozen
// dry-run output are unaffected, and a piped/CI run can never hang on a prompt.
//
// `tui::Tui::new(interactive(yes))` is constructed once per command and threaded
// through every step (see `commands::tui`).

use std::io::IsTerminal;

/// True iff we should render the interactive TUI (confirm prompts + spinners).
///
/// FALSE when `--yes`/`--non-interactive` was passed (`yes == true`) OR either of
/// stdin/stdout is not a terminal. In that case callers proceed with defaults and
/// emit today's plain lines verbatim. The `yes` short-circuit is first so a
/// non-interactive flag always wins regardless of TTY state.
pub(super) fn interactive(yes: bool) -> bool {
    !yes && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Enforce the admin guard or terminate with the exact bash message
/// (`die "admin operation blocked by VIGIL_TEST_NO_ADMIN"`). This is the single
/// choke point every privileged path calls BEFORE touching sudo/launchctl/root
/// files.
fn require_admin_allowed_or_die() {
    if let Err(_msg) = crate::exit::admin_allowed() {
        die("admin operation blocked by VIGIL_TEST_NO_ADMIN");
    }
}

/// Ask `sudo` for the password before anything is changed, or die saying that
/// nothing was. Asked at the first privileged step, a refusal (a wrong
/// password, an account that may not use `sudo`) left the daemon stopped and
/// half of an install or an uninstall done. The answer holds for the steps
/// that follow.
fn require_sudo_or_die(unchanged: &str) {
    require_admin_allowed_or_die();
    let asked = std::process::Command::new("sudo").arg("-v").status();
    if !asked.is_ok_and(|status| status.success()) {
        die(&format!(
            "sudo refused, so {unchanged}. This needs an account that may use sudo."
        ));
    }
}

/// The `assert_vigil_tree_path` guard (bash `cmd_assert_vigil_tree_path`,
/// `bin/vigil:82-90`) plus the Q4 hardening delta: reject paths under
/// `~/Documents` (TCC). Returns `Err(message)` on rejection.
///
/// Rules (in bash order):
/// 1. absolute (starts with `/`)
/// 2. no newline / carriage return
/// 3. not `/`
/// 4. not `$HOME`
/// 5. basename == `vigil`
/// 6. NOT under `$HOME/Documents` — NEW hardening (Q4), flagged as a delta, not
///    parity. The copy-out (§4.7) enforces this structurally too; this is a
///    belt-and-suspenders refusal before any privileged write.
fn assert_vigil_tree_path(label: &str, path: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!(
            "refusing unsafe {label} path (not absolute): {path}"
        ));
    }
    if path.contains('\n') || path.contains('\r') {
        return Err(format!("refusing unsafe {label} path containing a newline"));
    }
    if path == "/" {
        return Err(format!("refusing unsafe {label} path: /"));
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() && path == home {
        return Err(format!(
            "refusing unsafe {label} path equal to HOME: {path}"
        ));
    }
    let base = path.rsplit('/').next().unwrap_or("");
    if base != "vigil" {
        return Err(format!(
            "refusing unsafe {label} path (must end in /vigil): {path}"
        ));
    }
    // Q4 hardening delta: not under ~/Documents (TCC). NOT in the bash 5-rule set.
    if !home.is_empty() {
        let documents = format!("{home}/Documents");
        if path == documents || path.starts_with(&format!("{documents}/")) {
            return Err(format!(
                "refusing unsafe {label} path under ~/Documents (TCC): {path}"
            ));
        }
    }
    Ok(())
}

/// The standard helper-plist path (bash `VIGIL_HELPER_PLIST`). Hardcoded — the
/// label is never overridable. Re-exported from the config allowlist constant.
fn helper_plist_path() -> &'static str {
    config::HELPER_PLIST_FILE
}

/// The legacy sudoers file path (bash `VIGIL_LEGACY_SUDOERS_FILE`). Hardcoded.
const LEGACY_SUDOERS_FILE: &str = config::LEGACY_SUDOERS_FILE;

/// The user LaunchAgent plist path (`$HOME/Library/LaunchAgents/
/// com.thangaram.vigil.plist`). Hardcoded label.
fn user_plist_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    std::path::PathBuf::from(home)
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", vigil::service::USER_AGENT_LABEL))
}

/// Current epoch seconds (the command layer's clock; bash `vigil_now_unix`).
fn now_unix() -> i64 {
    chrono::Local::now().timestamp()
}

// ── where the binaries come from ──────────────────────────────────────────────
//
// `setup` and `reload` install the three binaries that sit beside the running
// `vigil`: `libexec/bin` in a Homebrew keg, `target/release` in a checkout. A
// `vigil` in a checkout builds them first, so that it installs the source as it
// is now; any other `vigil` is installed as it is, and never calls cargo.
//
// Nothing puts `vigil` on `PATH`: Homebrew does that for a release, and a dev
// build is run by its path.

/// The checkout the running `vigil` was built in, if any: the first directory
/// above it that is the workspace root (`Cargo.toml` and
/// `native/vigil-lock-helper/`). The executable is canonicalized first, because
/// `current_exe()` does not resolve symlinks on macOS.
fn resolve_repo_root() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.ancestors()
        .skip(1)
        .find(|a| a.join("Cargo.toml").is_file() && a.join("native/vigil-lock-helper").is_dir())
        .map(|a| a.to_path_buf())
}

/// Release-build the workspace: `vigil`, the privileged `vigil-root-helper` and
/// `vigil-lock-helper`, in one build. Returns cargo's target directory.
///
/// Building the helpers with `vigil` is what makes a re-`setup` deploy the
/// current ones: all three are installed from the same directory.
fn build_vigil(repo_root: &std::path::Path) -> Result<String, String> {
    let manifest = repo_root.join("Cargo.toml");
    let status = std::process::Command::new("cargo")
        .args(["build", "--release", "--manifest-path"])
        .arg(&manifest)
        .status()
        .map_err(|e| format!("could not run cargo build: {e}"))?;
    if !status.success() {
        return Err("failed to build vigil (see above)".to_string());
    }
    Ok(cargo_target_dir(&manifest)
        .unwrap_or_else(|| repo_root.join("target").to_string_lossy().into_owned()))
}

/// Set on the process [`continue_as_built`] starts, so that it builds once.
const BUILT_ENV: &str = "VIGIL_BUILT";

/// True in the process [`continue_as_built`] started.
fn is_built() -> bool {
    std::env::var_os(BUILT_ENV).is_some()
}

/// In a checkout: build, then carry on as the `vigil` just built, with the same
/// arguments. `setup` and `reload` are run from a build older than the source
/// they install, and that old code went on to render the plist and write the
/// menu-bar shim, so a change to either took a second run to arrive (the
/// `ProcessType` change did, 2026-12-23). Cargo's progress shows, since nothing
/// else has been printed yet. Anywhere else there is nothing to build.
fn continue_as_built() {
    use std::os::unix::process::CommandExt;
    if is_built() {
        return;
    }
    let Some(repo_root) = resolve_repo_root() else {
        return;
    };
    let target_dir = build_vigil(&repo_root).unwrap_or_else(|e| die(&e));
    let vigil = format!("{target_dir}/release/vigil");
    let error = std::process::Command::new(&vigil)
        .args(std::env::args_os().skip(1))
        .env(BUILT_ENV, "1")
        .exec();
    die(&format!("could not run {vigil}: {error}"));
}

/// What `doctor` and `status` say about an installed copy that needs its user,
/// in the menu's words, and what to do about it. `None` when it does not.
fn install_notice(origin: &vigil::origin::Origin, cfg: &VigilConfig) -> Option<String> {
    use vigil::origin::Origin;
    match origin {
        // By its path: `vigil` on `PATH` may be another one than was installed.
        Origin::Changed(vigil) => Some(format!(
            "an update is ready; to finish it: '{}' setup",
            vigil.display()
        )),
        Origin::Gone(_) => Some(format!(
            "the vigil command was removed; to remove what it installed: '{}/bin/vigil' uninstall",
            cfg.install_dir
        )),
        Origin::Current(_) | Origin::Unknown => None,
    }
}

/// The running `vigil`, by the path it was started with.
fn running_vigil() -> Result<std::path::PathBuf, String> {
    std::env::current_exe()
        .and_then(std::path::absolute)
        .map_err(|e| format!("could not find the running vigil: {e}"))
}

/// The three binaries of a package, by file name.
const BINARIES: [&str; 3] = ["vigil", "vigil-root-helper", "vigil-lock-helper"];

/// The directory `vigil` is in, if both helpers are there with it.
fn package(vigil: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let from = vigil::origin::beside(vigil)
        .map_err(|e| format!("could not find the directory of {}: {e}", vigil.display()))?;
    match BINARIES.iter().find(|name| !from.join(name).is_file()) {
        Some(name) => Err(format!(
            "{} is missing: vigil installs the three binaries of its package, and this one is incomplete",
            from.join(name).display()
        )),
        None => Ok(from),
    }
}

/// Die unless the running `vigil` is a whole package. `setup` and `reload` ask
/// before they stop or replace anything.
fn require_package() {
    if let Err(e) = running_vigil().and_then(|vigil| package(&vigil)) {
        die(&e);
    }
}

/// Copy the three binaries beside the running `vigil` into `{install}/bin`,
/// BEFORE the plist points at them (§4.7), and record where they came from.
///
/// The copy is what launchd runs. It is outside `~/Documents`, where launchd may
/// not execute, and it stays as it is when the checkout is rebuilt or Homebrew
/// replaces the keg: an install changes only when `setup` or `reload` runs.
///
/// Non-privileged (no sudo), but it writes the install dir, so it runs only
/// AFTER the admin guard in setup/reload.
fn cmd_sync_install(cfg: &VigilConfig, ui: tui::Tui) -> Result<(), String> {
    sync_install(cfg, &running_vigil()?, ui)
}

/// [`cmd_sync_install`] from the binaries beside `vigil`.
fn sync_install(cfg: &VigilConfig, vigil: &std::path::Path, ui: tui::Tui) -> Result<(), String> {
    let from = package(vigil)?;
    let install_bin = format!("{}/bin", cfg.install_dir);
    let install_lib = format!("{}/lib", cfg.install_dir);
    std::fs::create_dir_all(&install_bin)
        .map_err(|e| format!("could not create {install_bin}: {e}"))?;
    // `lib/` retained for layout parity (the bash install dir has bin + lib);
    // the Rust port writes no files into it.
    let _ = std::fs::create_dir_all(&install_lib);

    // The root helper is only staged here: `cmd_install_root_helper`
    // sudo-installs the staged copy into the root tree.
    let said = [
        ("daemon", "installed to"),
        ("root helper", "staged to"),
        ("lock helper", "installed to"),
    ];
    for (name, (what, done)) in BINARIES.into_iter().zip(said) {
        let src = from.join(name);
        let dst = format!("{install_bin}/{name}");
        install_binary(&src, &dst, 0o755).map_err(|e| format!("failed to install {name}: {e}"))?;
        ui.detail(
            &format!("{what}: {done} {dst}"),
            &format!("  {what}: {done} {dst}"),
        );
    }

    // The installed copy run by hand repairs itself: where it came from stands.
    if std::fs::canonicalize(&install_bin).ok().as_ref() != Some(&from) {
        vigil::origin::record(cfg, vigil)
            .map_err(|e| format!("could not record where vigil was installed from: {e}"))?;
    }
    ui.detail(
        &format!("installed from: {}", from.display()),
        &format!("  installed from: {}", from.display()),
    );
    Ok(())
}

/// Resolve a manifest's cargo `target_directory` via `cargo metadata` (bash
/// `cmd_cargo_target_dir`). Returns `None` on any failure (caller falls back to
/// `<repo>/target`).
fn cargo_target_dir(manifest: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("cargo")
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--no-deps")
        .arg("--manifest-path")
        .arg(manifest)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    // Minimal extraction without a JSON dep: find "target_directory":"...".
    let needle = "\"target_directory\":\"";
    let start = text.find(needle)? + needle.len();
    let rest = &text[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Copy `src` → `dst` with `mode` (atomic-ish: write to a temp then rename), like
/// `install -m`.
fn install_binary(src: &std::path::Path, dst: &str, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if !src.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} is missing", src.display()),
        ));
    }
    let tmp = format!("{dst}.tmp.{}", std::process::id());
    std::fs::copy(src, &tmp)?;
    let mut perms = std::fs::metadata(&tmp)?.permissions();
    perms.set_mode(mode);
    std::fs::set_permissions(&tmp, perms)?;
    std::fs::rename(&tmp, dst)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The non-interactive guarantee: `--yes`/`--non-interactive` (yes == true)
    /// short-circuits BEFORE any TTY check, so the interactive TUI is NEVER
    /// rendered regardless of whether stdin/stdout happen to be terminals. This
    /// locks the "CI/scripts must never hang and stay byte-identical" contract.
    #[test]
    fn interactive_is_false_when_yes() {
        assert!(
            !interactive(true),
            "--yes must always force the non-interactive (plain) path"
        );
        // The `Tui` built from this gate must select the inert (plain) path: a
        // non-interactive spinner is inert and confirm returns the default
        // without prompting (caller keeps its plain println lines, never hangs).
        let ui = super::tui::Tui::new(interactive(true));
        assert!(
            !ui.is_interactive(),
            "--yes must always force the non-interactive Tui"
        );
        assert!(
            ui.confirm("anything", true),
            "--yes confirm must return the default without prompting"
        );
    }

    /// Table-driven guard coverage for `assert_vigil_tree_path` — one row per
    /// bash rule plus the Q4 ~/Documents hardening delta. HOME is pinned to
    /// `/Users/x` (save/restore) so the HOME-equality (rule #4) and ~/Documents
    /// (rule #6) branches are deterministic.
    #[test]
    fn vigil_tree_path_guard_rules() {
        // SAFETY: single-threaded unit test; HOME set/restored locally.
        let saved = std::env::var("HOME").ok();
        unsafe { std::env::set_var("HOME", "/Users/x") };

        // (label, path, expect_ok)
        let cases: &[(&str, &str, bool)] = &[
            // rule 1: must be absolute.
            ("non-absolute", "relative/vigil", false),
            // rule 2: no newline / carriage return.
            ("newline", "/opt/vi\ngil/vigil", false),
            // rule 3: not `/`.
            ("root", "/", false),
            // rule 4: not `$HOME` (HOME pinned to /Users/x above).
            ("equals HOME", "/Users/x", false),
            // rule 5: basename must be `vigil`.
            ("non-vigil basename", "/opt/notvigil", false),
            // rule 6 (Q4 delta): not under ~/Documents (TCC).
            ("under ~/Documents", "/Users/x/Documents/vigil", false),
            // accepts a standard install path.
            (
                "standard install dir",
                "/Users/x/Library/Application Support/vigil",
                true,
            ),
        ];
        for (label, path, expect_ok) in cases {
            let r = assert_vigil_tree_path("install dir", path);
            assert_eq!(
                r.is_ok(),
                *expect_ok,
                "{label}: {path} expected ok={expect_ok}, got {r:?}"
            );
        }

        match saved {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    #[test]
    fn helper_plist_is_hardcoded_label() {
        assert_eq!(
            helper_plist_path(),
            "/Library/LaunchDaemons/com.thangaram.vigil.helper.plist"
        );
    }

    #[test]
    fn legacy_sudoers_is_hardcoded() {
        assert_eq!(LEGACY_SUDOERS_FILE, "/etc/sudoers.d/vigil");
    }

    /// A package as Homebrew lays it out: the binaries in one directory, and
    /// `vigil` reached through a link elsewhere. No cargo, no checkout.
    #[test]
    fn sync_installs_the_whole_package_beside_vigil_and_records_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let mut cfg = vigil::config::load(path("absent").to_str().unwrap(), None).unwrap();
        cfg.install_dir = path("install").to_str().unwrap().to_string();
        cfg.root_helper = path("root/vigil-root-helper").to_str().unwrap().to_string();
        let package = path("keg/libexec/bin");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir_all(path("prefix/bin")).unwrap();
        let names = ["vigil", "vigil-root-helper", "vigil-lock-helper"];
        for name in names {
            std::fs::write(package.join(name), name).unwrap();
        }
        let vigil = path("prefix/bin/vigil");
        std::os::unix::fs::symlink(package.join("vigil"), &vigil).unwrap();
        let ui = tui::Tui::new(false);

        sync_install(&cfg, &vigil, ui).unwrap();
        for name in names {
            let installed = path("install/bin").join(name);
            assert_eq!(std::fs::read_to_string(&installed).unwrap(), name);
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&installed).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "{name}");
        }
        assert_eq!(
            vigil::origin::recorded(&cfg).map(|(from, _)| from),
            Some(vigil.clone())
        );
        // The root helper is staged, not installed: that takes `setup`.
        assert_eq!(
            vigil::origin::of(&cfg),
            vigil::origin::Origin::Changed(vigil.clone())
        );

        // The installed copy, run by hand, keeps the record of its package.
        sync_install(&cfg, &path("install/bin/vigil"), ui).unwrap();
        assert_eq!(
            vigil::origin::recorded(&cfg).map(|(from, _)| from),
            Some(vigil.clone())
        );

        // A package without one of its helpers installs nothing at all.
        std::fs::write(package.join("vigil"), "another vigil").unwrap();
        std::fs::remove_file(package.join("vigil-lock-helper")).unwrap();
        let error = sync_install(&cfg, &vigil, ui).unwrap_err();
        assert!(
            error.contains("vigil-lock-helper") && error.contains("is missing"),
            "{error}"
        );
        let installed = std::fs::read_to_string(path("install/bin/vigil")).unwrap();
        assert_eq!(installed, "vigil");
    }
}
