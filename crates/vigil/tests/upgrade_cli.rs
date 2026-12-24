//! `vigil upgrade`, run as the real binary against a Homebrew made of scripts.
//!
//! No test may reach this Mac's Homebrew, `sudo` or install. Every `vigil` here
//! gets an empty environment, a temp `HOME`, temp Vigil folders and a `PATH`
//! that starts with the fake `sudo` and has no Homebrew in it; `brew` is only
//! ever the script in the temp prefix. If a bug ran the real `setup`, its guard
//! would refuse the temp `VIGIL_ROOT_DIR` before it touched anything.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `brew`: writes down each call, and plays the three that `upgrade` makes.
const BREW: &str = r#"#!/bin/sh
root='ROOT'
echo "brew $* (HOMEBREW_NO_AUTO_UPDATE=$HOMEBREW_NO_AUTO_UPDATE)" >> "$root/calls"
cellar="$root/prefix/Cellar/vigil"
link="$root/prefix/bin/vigil"
case "$1" in
update)
    echo "brew says update"
    test ! -e "$root/update-fails"
    ;;
outdated)
    # As Homebrew does it (7.0.22): exit 1 and the name for an outdated formula,
    # exit 1 and only an error for one it cannot find.
    if test -e "$root/outdated-fails"; then
        echo 'Warning: something' >&2
        echo 'Error: No available formula' >&2
        exit 1
    fi
    if test -e "$root/newer"; then
        echo thangaram611/tap/vigil
        exit 1
    fi
    ;;
upgrade)
    echo "brew says upgrade"
    # As Homebrew does it (7.0.22): the link in `bin` goes for as long as it
    # builds, and `opt` stays. Then `opt` leads to the new keg, and `bin` does
    # if the old keg was linked. The old keg goes unless cleanup is off.
    test -e "$root/unlinked" || rm "$link"
    if test -e "$root/build-fails"; then
        ln -s "$cellar/1/bin/vigil" "$link"
        exit 1
    fi
    mkdir -p "$cellar/2/libexec" "$cellar/2/bin"
    cp -R "$root/built" "$cellar/2/libexec/bin"
    ln -s ../libexec/bin/vigil "$cellar/2/bin/vigil"
    ln -sfn "$cellar/2" "$root/prefix/opt/vigil"
    test -e "$root/unlinked" || ln -s "$cellar/2/bin/vigil" "$link"
    test -e "$root/no-cleanup" || rm -r "$cellar/1"
    ;;
*) exit 99 ;;
esac
"#;

const SUDO: &str = r#"#!/bin/sh
echo "sudo $*" >> 'ROOT/calls'
test ! -e 'ROOT/sudo-refuses'
"#;

/// The `vigil` of a version: writes down what it was asked, and who it is.
const VIGIL: &str = r#"#!/bin/sh
echo "vigil VERSION: $*" >> 'ROOT/calls'
echo $$ > 'ROOT/pid'
"#;

const UPDATE: &str = "brew update (HOMEBREW_NO_AUTO_UPDATE=1)";
const OUTDATED: &str = "brew outdated thangaram611/tap/vigil (HOMEBREW_NO_AUTO_UPDATE=1)";
const UPGRADE: &str = "brew upgrade thangaram611/tap/vigil (HOMEBREW_NO_AUTO_UPDATE=1)";

/// A Mac on which Homebrew has version 1 and Vigil was set up from it. Version 2
/// is what an upgrade builds.
struct Mac {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

/// How a `vigil` ended.
struct Ran {
    pid: u32,
    code: Option<i32>,
    out: String,
    err: String,
}

impl Mac {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // `installed-from` holds the real directory, and `/var` is a link.
        let root = dir.path().canonicalize().unwrap();
        let mac = Mac { _dir: dir, root };
        for folder in [
            "home",
            "stub-bin",
            "prefix/bin",
            "prefix/opt",
            "install/bin",
            "root/bin",
        ] {
            std::fs::create_dir_all(mac.path(folder)).unwrap();
        }
        mac.script("prefix/bin/brew", BREW);
        mac.script("stub-bin/sudo", SUDO);
        mac.package("built", "2");
        mac.keg("1");
        mac.link_to("1");
        // What `setup` leaves: the staged helper, the one that runs, the record.
        std::fs::write(mac.path("install/bin/vigil-root-helper"), "helper 1").unwrap();
        std::fs::write(mac.path("root/bin/vigil-root-helper"), "helper 1").unwrap();
        mac.record("prefix/bin/vigil", "prefix/Cellar/vigil/1/libexec/bin");
        mac
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn script(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let body = body.replace("ROOT", self.root.to_str().unwrap());
        std::fs::write(self.path(name), body).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(self.path(name), mode).unwrap();
    }

    /// The three binaries of `version`, in `folder`.
    fn package(&self, folder: &str, version: &str) {
        std::fs::create_dir_all(self.path(folder)).unwrap();
        self.script(
            &format!("{folder}/vigil"),
            &VIGIL.replace("VERSION", version),
        );
        for helper in ["vigil-root-helper", "vigil-lock-helper"] {
            std::fs::write(self.path(folder).join(helper), version).unwrap();
        }
    }

    /// The keg of `version`, as Homebrew lays it out.
    fn keg(&self, version: &str) {
        let keg = format!("prefix/Cellar/vigil/{version}");
        self.package(&format!("{keg}/libexec/bin"), version);
        std::fs::create_dir_all(self.path(&keg).join("bin")).unwrap();
        let vigil = self.path(&keg).join("bin/vigil");
        std::os::unix::fs::symlink("../libexec/bin/vigil", vigil).unwrap();
    }

    /// Homebrew's two links to the keg of `version`: `bin/vigil`, and `opt/vigil`.
    fn link_to(&self, version: &str) {
        use std::os::unix::fs::symlink;
        let keg = self.path("prefix/Cellar/vigil").join(version);
        for (link, to) in [
            ("prefix/bin/vigil", keg.join("bin/vigil")),
            ("prefix/opt/vigil", keg),
        ] {
            let _ = std::fs::remove_file(self.path(link));
            symlink(to, self.path(link)).unwrap();
        }
    }

    fn record(&self, vigil: &str, dir: &str) {
        let [vigil, dir] = [vigil, dir].map(|name| self.path(name));
        std::fs::write(
            self.path("install/installed-from"),
            format!("{}\n{}\n", vigil.display(), dir.display()),
        )
        .unwrap();
    }

    fn never_set_up(&self) {
        std::fs::remove_file(self.path("install/installed-from")).unwrap();
    }

    /// Put the binary under test where `name` is.
    fn put_real_vigil(&self, name: &str) -> PathBuf {
        let vigil = self.path(name);
        let _ = std::fs::remove_file(&vigil);
        std::fs::create_dir_all(vigil.parent().unwrap()).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_vigil"), &vigil).unwrap();
        vigil
    }

    /// Something the scripts look for: `newer`, `update-fails`, `outdated-fails`,
    /// `build-fails`, `unlinked`, `no-cleanup`, `sudo-refuses`.
    fn given(&self, what: &str) {
        std::fs::write(self.path(what), "").unwrap();
    }

    fn run(&self, vigil: &Path, args: &[&str]) -> Ran {
        let child = Command::new(vigil)
            .args(args)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("stub-bin").display()),
            )
            .env("HOME", self.path("home"))
            .env("VIGIL_INSTALL_DIR", self.path("install"))
            .env("VIGIL_ROOT_DIR", self.path("root"))
            .env("VIGIL_STATE_DIR", self.path("state"))
            .env("VIGIL_LOG_DIR", self.path("logs"))
            .env("VIGIL_CONFIG_FILE", self.path("no.conf"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let out = child.wait_with_output().unwrap();
        Ran {
            pid,
            code: out.status.code(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }

    /// `vigil upgrade`, as the binary under test in cargo's own folder.
    fn upgrade(&self) -> Ran {
        self.run(Path::new(env!("CARGO_BIN_EXE_vigil")), &["upgrade"])
    }

    /// Every call of `brew`, `sudo` and a scripted `vigil`, in order.
    fn calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.path("calls")).unwrap_or_default();
        calls.lines().map(String::from).collect()
    }

    /// The process that a scripted `vigil` ran as.
    fn pid(&self) -> u32 {
        let pid = std::fs::read_to_string(self.path("pid")).unwrap();
        pid.trim().parse().unwrap()
    }
}

#[test]
fn a_newer_version_is_built_after_the_password_and_becomes_its_own_setup() {
    let mac = Mac::new();
    mac.given("newer");
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert_eq!(
        mac.calls(),
        [UPDATE, OUTDATED, "sudo -v", UPGRADE, "vigil 2: setup"]
    );
    // The new version did not run under the old one: it took its place.
    assert_eq!(mac.pid(), ran.pid);
    // A heading before each phase, and what `brew` prints except its answer.
    let lines: Vec<&str> = ran.out.lines().collect();
    assert_eq!(
        lines,
        [
            "vigil: checking for a newer version (brew update)",
            "brew says update",
            "vigil: there is a newer version; your password first, then the build",
            "vigil: building it (brew upgrade, a minute or more)",
            "brew says upgrade",
            "vigil: installing the copy that runs (vigil setup)",
        ]
    );
}

#[test]
fn an_upgrade_that_deletes_the_vigil_running_it_still_finishes() {
    let mac = Mac::new();
    mac.given("newer");
    let old = mac.put_real_vigil("prefix/Cellar/vigil/1/libexec/bin/vigil");
    // Found from the running `vigil` alone.
    mac.never_set_up();
    let ran = mac.run(&mac.path("prefix/bin/vigil"), &["upgrade"]);
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert!(!old.exists(), "the fake upgrade removes the old keg");
    assert_eq!(
        mac.calls(),
        [UPDATE, OUTDATED, "sudo -v", UPGRADE, "vigil 2: setup"]
    );
    assert_eq!(mac.pid(), ran.pid);
}

#[test]
fn nothing_newer_and_a_current_copy_is_the_end_of_it() {
    let mac = Mac::new();
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert_eq!(mac.calls(), [UPDATE, OUTDATED]);
    let said = format!(
        "vigil: nothing to upgrade. Homebrew has no newer version, and the installed copy is current (from {})\n",
        mac.path("prefix/bin/vigil").display()
    );
    assert!(ran.out.ends_with(&said), "{}", ran.out);
}

#[test]
fn a_copy_behind_the_package_goes_straight_to_setup() {
    // `brew upgrade` was run by hand: the link leads to another keg now.
    let upgraded = Mac::new();
    upgraded.keg("2");
    upgraded.link_to("2");
    let ran = upgraded.upgrade();
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    // `setup` asks for the password itself.
    assert_eq!(upgraded.calls(), [UPDATE, OUTDATED, "vigil 2: setup"]);
    assert_eq!(upgraded.pid(), ran.pid);

    // Never set up. The real binary is in a keg of its own here: were it the
    // linked one, the real `setup` would follow.
    let fresh = Mac::new();
    fresh.never_set_up();
    let vigil = fresh.put_real_vigil("prefix/Cellar/vigil/0/libexec/bin/vigil");
    let ran = fresh.run(&vigil, &["upgrade"]);
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert_eq!(fresh.calls(), [UPDATE, OUTDATED, "vigil 1: setup"]);
}

#[test]
fn a_failed_update_ends_it_before_anything_changes() {
    let mac = Mac::new();
    mac.given("newer");
    mac.given("update-fails");
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(1));
    assert_eq!(mac.calls(), [UPDATE]);
    assert_eq!(
        ran.err,
        "vigil: brew update failed, so it could not be checked whether a newer version exists. Nothing was changed.\n"
    );
}

#[test]
fn a_brew_that_cannot_say_whether_there_is_one_ends_it() {
    let mac = Mac::new();
    mac.given("outdated-fails");
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(1));
    assert_eq!(mac.calls(), [UPDATE, OUTDATED]);
    assert_eq!(
        ran.err,
        "vigil: Homebrew could not say whether there is a newer version (Error: No available formula). Nothing was changed.\n"
    );
}

#[test]
fn a_refused_password_costs_no_build() {
    let mac = Mac::new();
    mac.given("newer");
    mac.given("sudo-refuses");
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(1));
    assert_eq!(mac.calls(), [UPDATE, OUTDATED, "sudo -v"]);
    assert!(ran.err.contains("nothing was changed"), "{}", ran.err);
}

#[test]
fn a_failed_build_does_not_reach_setup() {
    let mac = Mac::new();
    mac.given("newer");
    mac.given("build-fails");
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(1));
    assert_eq!(mac.calls(), [UPDATE, OUTDATED, "sudo -v", UPGRADE]);
    assert_eq!(
        ran.err,
        "vigil: brew upgrade failed. The Vigil that runs was not touched.\n"
    );
}

#[test]
fn a_vigil_that_homebrew_did_not_install_is_not_upgraded() {
    // Nothing installed: the running one is named.
    let mac = Mac::new();
    mac.never_set_up();
    let running = mac.put_real_vigil("checkout/target/release/vigil");
    let ran = mac.run(&running, &["upgrade"]);
    let refusal = |vigil: &Path| {
        format!(
            "vigil: this Vigil was not installed by Homebrew, so there is nothing to upgrade. To install a newer build: '{}' setup\n",
            vigil.display()
        )
    };
    assert_eq!((ran.code, ran.err), (Some(1), refusal(&running)));

    // Installed from a checkout: that one is, whichever was typed.
    mac.record("checkout/target/release/vigil", "checkout/target/release");
    let ran = mac.upgrade();
    assert_eq!((ran.code, ran.err), (Some(1), refusal(&running)));
    assert_eq!(mac.calls(), [""; 0]);
}

#[test]
fn a_package_that_is_gone_is_not_upgraded() {
    let mac = Mac::new();
    std::fs::remove_dir_all(mac.path("prefix/Cellar/vigil")).unwrap();
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(1));
    assert_eq!(mac.calls(), [""; 0]);
    assert_eq!(
        ran.err,
        "vigil: Homebrew no longer has vigil, so there is nothing to upgrade. To install it again: brew install thangaram611/tap/vigil, then vigil setup\n"
    );
}

/// `brew unlink vigil`, and something else named `vigil` where the link was.
/// Homebrew upgrades the keg and leaves it unlinked.
#[test]
fn an_unlinked_package_is_set_up_from_its_own_keg_and_no_stranger_is_run() {
    let mac = Mac::new();
    mac.given("newer");
    mac.given("unlinked");
    std::fs::remove_file(mac.path("prefix/bin/vigil")).unwrap();
    let stranger = "#!/bin/sh\necho \"a stranger: $*\" >> 'ROOT/calls'\n";
    mac.script("prefix/bin/vigil", stranger);
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert_eq!(
        mac.calls(),
        [UPDATE, OUTDATED, "sudo -v", UPGRADE, "vigil 2: setup"]
    );
    assert_eq!(mac.pid(), ran.pid);
}

/// The same with cleanup switched off, and a link made by hand to the old keg,
/// which stays: the new one is set up.
#[test]
fn an_old_keg_that_stays_is_not_the_one_set_up() {
    let mac = Mac::new();
    mac.given("newer");
    mac.given("unlinked");
    mac.given("no-cleanup");
    let ran = mac.upgrade();
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert!(mac.path("prefix/Cellar/vigil/1").is_dir());
    assert_eq!(mac.calls().last().unwrap(), "vigil 2: setup");
}

#[test]
fn a_setup_that_cannot_be_started_is_named() {
    let mac = Mac::new();
    mac.never_set_up();
    let vigil = mac.put_real_vigil("prefix/Cellar/vigil/1/libexec/bin/vigil");
    // A prefix that has lost its links. With them, this would run the binary
    // under test as `setup`.
    std::fs::remove_file(mac.path("prefix/bin/vigil")).unwrap();
    std::fs::remove_file(mac.path("prefix/opt/vigil")).unwrap();
    let ran = mac.run(&vigil, &["upgrade"]);
    assert_eq!(ran.code, Some(1));
    let run_this = format!(
        "To finish the upgrade: '{}' setup\n",
        mac.path("prefix/opt/vigil/bin/vigil").display()
    );
    assert!(ran.err.ends_with(&run_this), "{}", ran.err);
}

#[test]
fn an_argument_is_a_usage_error() {
    let mac = Mac::new();
    mac.given("newer");
    let vigil = Path::new(env!("CARGO_BIN_EXE_vigil"));
    let ran = mac.run(vigil, &["upgrade", "--yes"]);
    assert_eq!(ran.code, Some(64));
    assert!(ran.err.contains("--yes"), "{}", ran.err);
    assert_eq!(mac.calls(), [""; 0]);
}
