//! `vigil upgrade` — the newest version from Homebrew, and the copy that runs
//! with it.
//!
//! `brew upgrade vigil` replaces the command and leaves the copy as it was
//! until `vigil setup`. This runs both. Why in this order, and why it ends by
//! becoming the new version's `setup`: `docs/architecture.md`, "Why upgrading
//! is one command".

use std::os::unix::process::CommandExt;
use std::process::Command;

use vigil::origin::{self, Origin};

use super::homebrew::Homebrew;
use super::{die, load_config_or_exit, require_sudo_or_die, running_vigil};

/// `vigil upgrade`.
pub fn run() -> ! {
    let cfg = load_config_or_exit();
    let Some(brew) = Homebrew::find(&cfg) else {
        let vigil = match origin::recorded(&cfg) {
            Some((vigil, _)) => vigil,
            None => running_vigil().unwrap_or_else(|e| die(&e)),
        };
        die(&format!(
            "this Vigil was not installed by Homebrew, so there is nothing to upgrade. To install a newer build: '{}' setup",
            vigil.display()
        ));
    };
    if !brew.has("vigil") {
        die(
            "Homebrew no longer has vigil, so there is nothing to upgrade. To install it again: brew install thangaram611/tap/vigil, then vigil setup",
        );
    }

    anstream::println!("vigil: checking for a newer version (brew update)");
    if !brew.update() {
        die(
            "brew update failed, so it could not be checked whether a newer version exists. Nothing was changed.",
        );
    }
    let newer = brew.has_newer_vigil().unwrap_or_else(|e| {
        die(&format!(
            "Homebrew could not say whether there is a newer version ({e}). Nothing was changed."
        ))
    });
    if newer {
        anstream::println!("vigil: there is a newer version; your password first, then the build");
        require_sudo_or_die("nothing was changed");
        anstream::println!("vigil: building it (brew upgrade, a minute or more)");
        if !brew.upgrade_vigil() {
            die("brew upgrade failed. The Vigil that runs was not touched.");
        }
    } else if let Origin::Current(vigil) = origin::of(&cfg) {
        anstream::println!(
            "vigil: nothing to upgrade. Homebrew has no newer version, and the installed copy is current (from {})",
            vigil.display()
        );
        std::process::exit(0);
    }

    anstream::println!("vigil: installing the copy that runs (vigil setup)");
    // Become it: the upgrade may have deleted the file this process runs from,
    // and the new version is the one that knows how it is installed. It is the
    // `vigil` of Homebrew's keg, by whichever of its links leads there.
    let vigil = brew.vigil();
    let error = Command::new(&vigil).arg("setup").exec();
    let vigil = vigil.display();
    die(&format!(
        "could not run {vigil} ({error}). To finish the upgrade: '{vigil}' setup"
    ));
}
