//! What Vigil asks of Homebrew, when Homebrew installed it.
//!
//! A formula has no uninstall step: `brew uninstall vigil` only deletes the
//! keg, and would leave the root helper, the LaunchAgent and the newsyslog rule
//! in place with no `vigil` to remove them. Homebrew does refuse to remove a
//! formula that another installed one depends on. So `vigil setup` installs a
//! second formula from the tap, `vigil-uninstall-first`: it depends on `vigil`
//! and holds one README. `vigil uninstall` removes it, and then `vigil` too.
//! Homebrew's refusal names it, which is why its name says what to do.
//!
//! `vigil upgrade` has Homebrew build the newest `vigil`.
//!
//! `brew` is run by its path in the prefix the keg is in, never looked up on
//! `PATH`, and never left to update itself on the way. The marker needs no
//! update: the tap that brought this `vigil` has its formula. `vigil upgrade`
//! does, and asks for one by itself, with `brew update`.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use vigil::config::VigilConfig;

/// The formula that keeps `brew uninstall vigil` from going through.
pub(crate) const MARKER: &str = "vigil-uninstall-first";
const TAP: &str = "thangaram611/tap";

/// The Homebrew a `vigil` belongs to.
pub(crate) struct Homebrew {
    prefix: PathBuf,
}

impl Homebrew {
    /// Homebrew, if `dir` is in its keg of Vigil: `<prefix>/Cellar/vigil/…`.
    /// The keg need not be there any more.
    pub(crate) fn of(dir: &Path) -> Option<Self> {
        let prefix = vigil::origin::rack(dir)?.parent()?.parent()?;
        Some(Self {
            prefix: prefix.to_path_buf(),
        })
    }

    /// Homebrew, if the `vigil` that installed or the running one is in a keg of
    /// it. The record comes first, and gives the keg even when Homebrew has
    /// removed it.
    pub(crate) fn find(cfg: &VigilConfig) -> Option<Self> {
        let recorded_dir = vigil::origin::recorded(cfg).map(|(_, dir)| dir);
        let running_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| vigil::origin::beside(&exe).ok());
        [recorded_dir, running_dir]
            .iter()
            .flatten()
            .find_map(|dir| Self::of(dir))
    }

    /// True if `formula` is installed.
    pub(crate) fn has(&self, formula: &str) -> bool {
        self.prefix.join("Cellar").join(formula).is_dir()
    }

    fn brew(&self, args: &[&str]) -> Command {
        let mut brew = Command::new(self.prefix.join("bin/brew"));
        brew.args(args)
            .env("HOMEBREW_NO_AUTO_UPDATE", "1")
            .env("HOMEBREW_NO_ENV_HINTS", "1");
        brew
    }

    /// Install the marker: from then on Homebrew refuses `brew uninstall vigil`.
    pub(crate) fn mark(&self) -> Result<(), String> {
        quietly(self.brew(&["install", &format!("{TAP}/{MARKER}")]))
    }

    /// Remove the marker.
    pub(crate) fn unmark(&self) -> Result<(), String> {
        quietly(self.brew(&["uninstall", MARKER]))
    }

    /// Fetch what is new, the tap included. Shows what `brew` prints.
    pub(crate) fn update(&self) -> bool {
        shown(self.brew(&["update"]))
    }

    /// Whether the tap has a newer `vigil` than the one installed. Asked about
    /// one by name, `brew outdated` prints the name and exits 1 when it is
    /// outdated. It exits 1 for a formula it cannot find too, and prints only
    /// an error then (measured 2026-12-24, Homebrew 7.0.22): that is an `Err`,
    /// with the last thing it said.
    pub(crate) fn has_newer_vigil(&self) -> Result<bool, String> {
        let vigil = format!("{TAP}/vigil");
        let out = self
            .brew(&["outdated", &vigil])
            .output()
            .map_err(|e| format!("brew did not run: {e}"))?;
        let named = String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line.split_whitespace().next() == Some(&vigil));
        match (out.status.success(), named) {
            (true, _) => Ok(false),
            (false, true) => Ok(true),
            (false, false) => Err(last_words(&out.stderr)),
        }
    }

    /// Build and link the newer `vigil`. Shows what `brew` prints.
    pub(crate) fn upgrade_vigil(&self) -> bool {
        shown(self.brew(&["upgrade", &format!("{TAP}/vigil")]))
    }

    /// The `vigil` of the keg Homebrew has now: its link in `bin`, or the one
    /// in `opt` for a keg that is not linked. An upgrade leaves such a keg
    /// unlinked (`upgrade/installer.rb`, `formula_installer.rb`, 7.0.22), and
    /// whatever else is at `bin/vigil` then is not ours to run.
    pub(crate) fn vigil(&self) -> PathBuf {
        let link = self.prefix.join("bin/vigil");
        let ours = vigil::origin::beside(&link)
            .ok()
            .and_then(|dir| Self::of(&dir))
            .is_some_and(|brew| brew.prefix == self.prefix);
        if ours {
            link
        } else {
            self.prefix.join("opt/vigil/bin/vigil")
        }
    }

    /// Become `brew uninstall vigil`. This process may be the `vigil` in the
    /// keg that goes, so it does not wait for it. Returns only if `brew` could
    /// not be run.
    pub(crate) fn uninstall_vigil(&self) -> std::io::Error {
        self.brew(&["uninstall", "vigil"]).exec()
    }
}

/// Run `brew` with what it prints. True if it succeeded.
fn shown(mut brew: Command) -> bool {
    brew.status().is_ok_and(|status| status.success())
}

/// Run `brew` without showing what it prints. On failure, the last thing it said.
fn quietly(mut brew: Command) -> Result<(), String> {
    let out = brew
        .output()
        .map_err(|e| format!("brew did not run: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(last_words(&out.stderr))
}

/// The last thing a `brew` that failed said.
fn last_words(stderr: &[u8]) -> String {
    let said = String::from_utf8_lossy(stderr);
    let last = said.lines().rev().find(|line| !line.trim().is_empty());
    last.unwrap_or("brew failed").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A prefix whose `brew` writes down how it was called, and fails if asked.
    fn prefix(fails: bool) -> (tempfile::TempDir, Homebrew) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("Cellar/vigil/0.1.3/libexec/bin")).unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$HOMEBREW_NO_AUTO_UPDATE $*\" >> '{}'\n{}",
            root.join("calls").display(),
            if fails {
                "echo 'Warning: something' >&2\necho 'Error: no such formula' >&2\necho >&2\nexit 1\n"
            } else {
                ""
            }
        );
        std::fs::write(root.join("bin/brew"), script).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(root.join("bin/brew"), mode).unwrap();
        let brew = Homebrew::of(&root.join("Cellar/vigil/0.1.3/libexec/bin")).unwrap();
        (dir, brew)
    }

    #[test]
    fn homebrew_is_found_from_a_keg_of_vigil_even_one_that_is_gone() {
        let at = |dir: &str| Homebrew::of(Path::new(dir)).map(|brew| brew.prefix);
        assert_eq!(
            at("/opt/homebrew/Cellar/vigil/0.1.3/libexec/bin"),
            Some("/opt/homebrew".into())
        );
        assert_eq!(
            at("/usr/local/Cellar/vigil/0.1.3/libexec/bin"),
            Some("/usr/local".into())
        );
        // A checkout named `vigil`, and another formula's keg, are not it.
        assert_eq!(at("/Users/me/vigil/target/release"), None);
        assert_eq!(at("/opt/homebrew/Cellar/rust/1.100.1/bin"), None);
    }

    #[test]
    fn the_marker_is_installed_and_removed_by_this_prefixs_brew_without_an_update() {
        let (dir, brew) = prefix(false);
        assert!(brew.has("vigil"));
        assert!(!brew.has(MARKER));

        assert_eq!(brew.mark(), Ok(()));
        assert_eq!(brew.unmark(), Ok(()));
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(
            calls,
            "1 install thangaram611/tap/vigil-uninstall-first\n1 uninstall vigil-uninstall-first\n"
        );
    }

    #[test]
    fn a_brew_that_fails_says_why_in_its_last_words() {
        let (_dir, brew) = prefix(true);
        assert_eq!(brew.mark(), Err("Error: no such formula".to_string()));

        let nowhere = Homebrew::of(Path::new("/nonexistent/Cellar/vigil/1/libexec/bin")).unwrap();
        let error = nowhere.unmark().unwrap_err();
        assert!(error.starts_with("brew did not run"), "{error}");
    }
}
