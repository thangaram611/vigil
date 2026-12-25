//! Where the installed copy came from, and whether that still stands.
//!
//! `vigil setup` and `reload` copy the three binaries that sit beside the
//! `vigil` that ran them, and record a path to that `vigil` and the directory
//! it was really in. Nothing replaces the copy afterwards: `brew upgrade` puts
//! a new keg behind `/opt/homebrew/opt/vigil` and leaves the daemon, the lock
//! helper and the root helper as they were. So the menu, `status` and `doctor`
//! ask two things:
//!
//! - Does the recorded path still lead to the recorded directory? Another
//!   directory is an upgrade, waiting for `vigil setup`. Nothing at all, with
//!   the package gone too, is a package removed before `vigil uninstall`.
//! - Is the root helper that runs the one that was staged? `reload` stages it
//!   and cannot install it.
//!
//! Only installed files are read. The package is looked at by its path, never
//! opened: the menu runs under SwiftBar, and macOS asks the user before an app
//! reads a file in `~/Documents`, where a checkout may be. Looking at a path
//! there asks nothing (measured 2026-12-24, macOS 27.2). The price: binaries
//! replaced in place, by a rebuild or `brew reinstall`, go unnoticed.
//!
//! An upgrade keeps the old keg, and the link in `opt` to it, until the new one
//! is built. A reinstall moves the keg aside, to `0.1.0.reinstall`, and the link
//! leads nowhere for as long as it builds. Only `brew uninstall` leaves
//! `Cellar/vigil` empty, and removes it. So a path that leads nowhere is a
//! removal only when the package has no folder left: `Cellar/vigil` for a keg,
//! the recorded directory for anything else.
//!
//! Read-only apart from [`record`].

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::config::VigilConfig;

/// How the installed copy stands to the `vigil` it was installed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// No record: nothing is installed, or a Vigil that kept none installed it.
    Unknown,
    /// That `vigil` is where it was, and the root helper is the one staged.
    Current(PathBuf),
    /// That `vigil` is another one now, or the root helper is not the one
    /// staged: its `setup` is due.
    Changed(PathBuf),
    /// That `vigil` is gone, and what it installed is still here.
    Gone(PathBuf),
}

/// The directory `vigil` really is in, with its two helpers: a Homebrew `vigil`
/// is reached through links.
pub fn beside(vigil: &Path) -> io::Result<PathBuf> {
    let real = std::fs::canonicalize(vigil)?;
    Ok(real.parent().unwrap_or(&real).to_path_buf())
}

/// The folder Homebrew keeps the versions of Vigil in, `<prefix>/Cellar/vigil`,
/// if `dir` is in a keg: what `brew uninstall vigil` removes.
pub fn rack(dir: &Path) -> Option<&Path> {
    let named = |at: &Path, name: &str| at.file_name().is_some_and(|it| it == name);
    dir.ancestors()
        .find(|at| named(at, "vigil") && at.parent().is_some_and(|up| named(up, "Cellar")))
}

fn record_file(cfg: &VigilConfig) -> PathBuf {
    Path::new(&cfg.install_dir).join("installed-from")
}

/// Homebrew's link to the `vigil` of the newest keg. Every keg has one in
/// `opt`, linked into `bin` or not, and an upgrade moves it to the keg it built
/// (`keg.rb`, `formula_installer.rb`, 7.0.22). `<prefix>/bin/vigil` may be
/// missing, an older keg's, or not Vigil at all.
pub fn opt_link(prefix: &Path) -> PathBuf {
    prefix.join("opt/vigil/bin/vigil")
}

/// Record `vigil` as what the installed copy was made from: a path that will
/// lead to the next version too, then the directory it is in today. For a keg
/// that is the [`opt_link`], whichever path was run, unless it leads to another
/// keg. For anything else it is the path as given.
pub fn record(cfg: &VigilConfig, vigil: &Path) -> io::Result<()> {
    let dir = beside(vigil)?;
    let vigil = rack(&dir)
        .and_then(|rack| rack.parent()?.parent())
        .map(opt_link)
        .filter(|link| beside(link).is_ok_and(|leads_to| leads_to == dir))
        .unwrap_or_else(|| vigil.to_path_buf());
    std::fs::write(
        record_file(cfg),
        format!("{}\n{}\n", vigil.display(), dir.display()),
    )
}

/// The recorded `vigil` and the directory it was in, if there is a record.
pub fn recorded(cfg: &VigilConfig) -> Option<(PathBuf, PathBuf)> {
    let text = std::fs::read_to_string(record_file(cfg)).ok()?;
    let mut lines = text.lines().filter(|line| !line.is_empty());
    Some((lines.next()?.into(), lines.next()?.into()))
}

/// [`of`], with the comparison of the staged root helper and the running one
/// left to the caller.
fn judge(cfg: &VigilConfig, same_helper: impl FnOnce(&Path, &Path) -> bool) -> Origin {
    let Some((vigil, dir)) = recorded(cfg) else {
        return Origin::Unknown;
    };
    let leads_to = match beside(&vigil) {
        Ok(leads_to) => leads_to,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !rack(&dir).unwrap_or(&dir).is_dir() => {
            return Origin::Gone(vigil);
        }
        // It leads nowhere while the package stands: Homebrew is building. Any
        // other error says nothing about the package.
        Err(_) => dir.clone(),
    };
    let staged = Path::new(&cfg.install_dir).join("bin/vigil-root-helper");
    if leads_to == dir && same_helper(&staged, Path::new(&cfg.root_helper)) {
        Origin::Current(vigil)
    } else {
        Origin::Changed(vigil)
    }
}

/// How the installed copy stands to the `vigil` it was installed from.
pub fn of(cfg: &VigilConfig) -> Origin {
    judge(cfg, same_contents)
}

/// True if both files can be read and hold the same bytes.
fn same_contents(a: &Path, b: &Path) -> bool {
    let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    len(a).is_some()
        && len(a) == len(b)
        && matches!((std::fs::read(a), std::fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

/// [`of`], asked once a second by the menu: the two root helpers are read again
/// only when one of them was replaced.
#[derive(Default)]
pub struct Watch {
    seen: Option<([Option<Stamp>; 2], bool)>,
}

/// Enough of a file to tell that it was replaced, or made readable: the time
/// its inode last changed moves with its contents, its owner and its mode.
type Stamp = (u64, u64, i64, i64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.ino(), m.len(), m.ctime(), m.ctime_nsec()))
}

impl Watch {
    pub fn origin(&mut self, cfg: &VigilConfig) -> Origin {
        judge(cfg, |staged, running| {
            let stamps = [stamp(staged), stamp(running)];
            match self.seen {
                Some((seen, same)) if seen == stamps => same,
                _ => {
                    let same = same_contents(staged, running);
                    self.seen = Some((stamps, same));
                    same
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Mac as Homebrew leaves it: a keg per version under `Cellar/vigil`,
    /// links to the current one in `bin` and `opt`, the installed copy and the
    /// root tree.
    struct Mac {
        _dir: tempfile::TempDir,
        root: PathBuf,
        cfg: VigilConfig,
        /// `bin/vigil`, which `PATH` finds.
        link: PathBuf,
        /// `opt/vigil/bin/vigil`, which the record names.
        opt: PathBuf,
    }

    impl Mac {
        fn keg(&self, version: &str) -> PathBuf {
            let keg = self.root.join("Cellar/vigil").join(version);
            let binaries = keg.join("libexec/bin");
            std::fs::create_dir_all(&binaries).unwrap();
            for name in ["vigil", "vigil-root-helper", "vigil-lock-helper"] {
                std::fs::write(binaries.join(name), format!("{name} {version}")).unwrap();
            }
            std::fs::create_dir_all(keg.join("bin")).unwrap();
            let _ = std::fs::remove_file(keg.join("bin/vigil"));
            std::os::unix::fs::symlink("../libexec/bin/vigil", keg.join("bin/vigil")).unwrap();
            binaries
        }
        /// What an upgrade does with an unlinked keg: `opt` moves, `bin` does not.
        fn opt_to(&self, keg: &Path) {
            let opt = self.root.join("opt/vigil");
            let _ = std::fs::remove_file(&opt);
            std::os::unix::fs::symlink(keg.ancestors().nth(2).unwrap(), opt).unwrap();
        }
        fn link_to(&self, keg: &Path) {
            self.opt_to(keg);
            let _ = std::fs::remove_file(&self.link);
            std::os::unix::fs::symlink(keg.join("vigil"), &self.link).unwrap();
        }
        fn staged(&self) -> PathBuf {
            Path::new(&self.cfg.install_dir).join("bin/vigil-root-helper")
        }
        /// What `setup` does: stage the helper from `keg`, install it, record.
        fn setup(&self, keg: &Path) {
            std::fs::copy(keg.join("vigil-root-helper"), self.staged()).unwrap();
            std::fs::copy(self.staged(), &self.cfg.root_helper).unwrap();
            record(&self.cfg, &self.link).unwrap();
        }
    }

    fn mac() -> Mac {
        let dir = tempfile::tempdir().unwrap();
        // The record holds real directories, and `/var` is a link.
        let root = dir.path().canonicalize().unwrap();
        let path = |name: &str| root.join(name).to_str().unwrap().to_string();
        let mut cfg = crate::config::load(&path("absent"), None).unwrap();
        cfg.install_dir = path("install");
        cfg.root_helper = path("root/vigil-root-helper");
        for folder in ["install/bin", "root", "bin", "opt"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        Mac {
            _dir: dir,
            cfg,
            link: root.join("bin/vigil"),
            opt: root.join("opt/vigil/bin/vigil"),
            root,
        }
    }

    #[test]
    fn an_install_without_a_record_is_unknown() {
        let mac = mac();
        mac.link_to(&mac.keg("1"));
        assert_eq!(of(&mac.cfg), Origin::Unknown);
    }

    #[test]
    fn an_upgrade_waits_for_setup_and_is_not_a_removal_while_it_builds() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);
        // Homebrew's `opt` link, and the directory it leads to.
        assert_eq!(recorded(&mac.cfg), Some((mac.opt.clone(), one.clone())));
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));

        // `brew upgrade` takes the link in `bin` away for as long as it builds.
        std::fs::remove_file(&mac.link).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));
        // Then it links the new keg, and removes the old one.
        let two = mac.keg("2");
        mac.link_to(&two);
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.opt.clone()));
        std::fs::remove_dir_all(one.ancestors().nth(2).unwrap()).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.opt.clone()));

        mac.setup(&two);
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));
    }

    #[test]
    fn the_record_names_the_opt_link_whichever_path_setup_was_run_by() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        for vigil in [&mac.link, &mac.opt, &one.join("vigil")] {
            record(&mac.cfg, vigil).unwrap();
            assert_eq!(recorded(&mac.cfg), Some((mac.opt.clone(), one.clone())));
        }

        // An older keg's `vigil`, still there, is not where `opt` leads: the
        // path stands as given.
        let two = mac.keg("2");
        mac.link_to(&two);
        record(&mac.cfg, &one.join("vigil")).unwrap();
        assert_eq!(recorded(&mac.cfg), Some((one.join("vigil"), one)));

        // So does a checkout's.
        let built = mac.root.join("vigil/target/release");
        std::fs::create_dir_all(&built).unwrap();
        std::fs::write(built.join("vigil"), "").unwrap();
        record(&mac.cfg, &built.join("vigil")).unwrap();
        assert_eq!(recorded(&mac.cfg), Some((built.join("vigil"), built)));
    }

    /// `brew unlink vigil`: no link in `bin`, or another program's `vigil`
    /// there. Neither hides an upgrade, and the other one is never named.
    #[test]
    fn an_upgrade_of_an_unlinked_package_is_seen() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);
        std::fs::remove_file(&mac.link).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));
        std::fs::write(&mac.link, "a stranger").unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));

        mac.opt_to(&mac.keg("2"));
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.opt.clone()));
    }

    #[test]
    fn a_package_removed_first_is_gone() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);

        // `brew uninstall`: the keg and its links. A link left dangling counts.
        std::fs::remove_dir_all(mac.root.join("Cellar")).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Gone(mac.opt.clone()));
        std::fs::remove_file(mac.root.join("opt/vigil")).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Gone(mac.opt.clone()));
    }

    #[test]
    fn a_reinstall_is_not_a_removal_while_it_builds() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);

        // `brew reinstall` takes the link in `bin` away and moves the keg aside.
        let keg = one.ancestors().nth(2).unwrap();
        std::fs::remove_file(&mac.link).unwrap();
        std::fs::rename(keg, keg.with_extension("reinstall")).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));
        // Then it builds the keg again, links it, and drops the one aside.
        mac.link_to(&mac.keg("1"));
        std::fs::remove_dir_all(keg.with_extension("reinstall")).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));
    }

    #[test]
    fn a_root_helper_that_is_not_the_one_staged_is_a_change() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);

        // A `reload` from a build with another helper: staged, not installed.
        std::fs::write(mac.staged(), "vigil-root-helper 1b").unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.opt.clone()));
        // None installed at all is no match either.
        std::fs::remove_file(&mac.cfg.root_helper).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.opt.clone()));
    }

    #[test]
    fn the_package_is_never_opened() {
        use std::os::unix::fs::PermissionsExt;
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);
        // As for a process that may not read `~/Documents`: looking is allowed.
        for name in ["vigil", "vigil-root-helper", "vigil-lock-helper"] {
            let none = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(one.join(name), none).unwrap();
        }
        assert_eq!(of(&mac.cfg), Origin::Current(mac.opt.clone()));
    }

    #[test]
    fn the_watch_reads_the_helpers_again_only_when_one_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        let mut watch = Watch::default();
        assert_eq!(watch.origin(&mac.cfg), Origin::Unknown);
        mac.setup(&one);
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(mac.opt.clone()));

        // Not read again while both stand: an answer planted here comes back.
        let (stamps, _) = watch.seen.unwrap();
        watch.seen = Some((stamps, false));
        assert_eq!(watch.origin(&mac.cfg), Origin::Changed(mac.opt.clone()));
        watch.seen = Some((stamps, true));

        // Replaced as `setup` does it, by a rename. Same length: the contents tell.
        let replace = |path: &Path, text: &str| {
            std::fs::write(path.with_extension("new"), text).unwrap();
            std::fs::rename(path.with_extension("new"), path).unwrap();
        };
        replace(&mac.staged(), "vigil-root-helper 2");
        assert_eq!(watch.origin(&mac.cfg), Origin::Changed(mac.opt.clone()));
        replace(Path::new(&mac.cfg.root_helper), "vigil-root-helper 2");
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(mac.opt.clone()));

        // One that could not be read is read again once it can be.
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&mac.cfg.root_helper, mode(0o000)).unwrap();
        assert_eq!(watch.origin(&mac.cfg), Origin::Changed(mac.opt.clone()));
        std::fs::set_permissions(&mac.cfg.root_helper, mode(0o755)).unwrap();
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(mac.opt.clone()));
    }
}
