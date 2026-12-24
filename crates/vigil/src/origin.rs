//! Where the installed copy came from, and whether that still stands.
//!
//! `vigil setup` and `reload` copy the three binaries that sit beside the
//! `vigil` that ran them, and record that `vigil`'s path and the directory it
//! was really in. Nothing replaces the copy afterwards: `brew upgrade` puts a
//! new keg behind `/opt/homebrew/bin/vigil` and leaves the daemon, the lock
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
//! Homebrew removes its link for as long as it builds. An upgrade keeps the
//! old keg until the new one is linked; a reinstall moves the keg aside, to
//! `0.1.0.reinstall`. Only `brew uninstall` leaves `Cellar/vigil` empty, and
//! removes it. So a path that leads nowhere is a removal only when the package
//! has no folder left: `Cellar/vigil` for a keg, the recorded directory for
//! anything else.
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

/// Record `vigil` as what the installed copy was made from: its path as given,
/// links and all (`/opt/homebrew/bin/vigil` outlives the keg it points into),
/// or that link for a path in the keg ([`lasting`]), then the directory it is
/// in today.
pub fn record(cfg: &VigilConfig, vigil: &Path) -> io::Result<()> {
    let dir = beside(vigil)?;
    let vigil = lasting(vigil, &dir);
    std::fs::write(
        record_file(cfg),
        format!("{}\n{}\n", vigil.display(), dir.display()),
    )
}

/// Homebrew's link, `<prefix>/bin/vigil`, for a `vigil` given by its path in
/// the keg, if the link leads into that keg. The path in the keg is gone after
/// the next upgrade, and a path that leads nowhere while the package stands
/// reads as Homebrew building: the upgrade was never seen.
fn lasting(vigil: &Path, dir: &Path) -> PathBuf {
    let link = rack(vigil)
        .and_then(|rack| rack.parent()?.parent())
        .map(|prefix| prefix.join("bin/vigil"));
    match link {
        Some(link) if beside(&link).is_ok_and(|leads_to| leads_to == dir) => link,
        _ => vigil.to_path_buf(),
    }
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
        // No link while the package stands: Homebrew is building. Any other
        // error says nothing about the package.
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

    /// A Mac as Homebrew leaves it: a keg per version under `Cellar/vigil`, a
    /// link to the current one in `bin`, the installed copy and the root tree.
    struct Mac {
        dir: tempfile::TempDir,
        cfg: VigilConfig,
        link: PathBuf,
    }

    impl Mac {
        fn keg(&self, version: &str) -> PathBuf {
            let keg = self.dir.path().join("Cellar/vigil").join(version);
            let keg = keg.join("libexec/bin");
            std::fs::create_dir_all(&keg).unwrap();
            for name in ["vigil", "vigil-root-helper", "vigil-lock-helper"] {
                std::fs::write(keg.join(name), format!("{name} {version}")).unwrap();
            }
            keg
        }
        fn link_to(&self, keg: &Path) {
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
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let mut cfg = crate::config::load(&path("absent"), None).unwrap();
        cfg.install_dir = path("install");
        cfg.root_helper = path("root/vigil-root-helper");
        for folder in ["install/bin", "root", "bin"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let link = dir.path().join("bin/vigil");
        Mac { dir, cfg, link }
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
        // The path as given, and the directory it really was in.
        let real = one.canonicalize().unwrap();
        assert_eq!(recorded(&mac.cfg), Some((mac.link.clone(), real)));
        assert_eq!(of(&mac.cfg), Origin::Current(mac.link.clone()));

        // `brew upgrade` takes the link away for as long as it builds.
        std::fs::remove_file(&mac.link).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.link.clone()));
        // Then it links the new keg, and removes the old one.
        let two = mac.keg("2");
        mac.link_to(&two);
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.link.clone()));
        std::fs::remove_dir_all(one.ancestors().nth(2).unwrap()).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.link.clone()));

        mac.setup(&two);
        assert_eq!(of(&mac.cfg), Origin::Current(mac.link.clone()));
    }

    #[test]
    fn a_setup_run_by_the_kegs_own_path_records_the_link() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        // By the path in the keg, which the next upgrade removes.
        std::fs::copy(one.join("vigil-root-helper"), mac.staged()).unwrap();
        std::fs::copy(mac.staged(), &mac.cfg.root_helper).unwrap();
        record(&mac.cfg, &one.join("vigil")).unwrap();
        let real = one.canonicalize().unwrap();
        assert_eq!(recorded(&mac.cfg), Some((mac.link.clone(), real)));
        assert_eq!(of(&mac.cfg), Origin::Current(mac.link.clone()));

        // So the upgrade is seen: the new keg linked, the old one removed.
        let two = mac.keg("2");
        mac.link_to(&two);
        std::fs::remove_dir_all(one.ancestors().nth(2).unwrap()).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.link.clone()));

        // A link that leads elsewhere is not this keg's: the path stands as given.
        let other = mac.keg("3");
        record(&mac.cfg, &other.join("vigil")).unwrap();
        assert_eq!(recorded(&mac.cfg).unwrap().0, other.join("vigil"));
    }

    #[test]
    fn a_package_removed_first_is_gone() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);

        // `brew uninstall`: the keg and the link. A link left dangling counts.
        std::fs::remove_dir_all(mac.dir.path().join("Cellar")).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Gone(mac.link.clone()));
        std::fs::remove_file(&mac.link).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Gone(mac.link.clone()));
    }

    #[test]
    fn a_reinstall_is_not_a_removal_while_it_builds() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);

        // `brew reinstall` takes the link away and moves the keg aside.
        let keg = one.ancestors().nth(2).unwrap();
        std::fs::remove_file(&mac.link).unwrap();
        std::fs::rename(keg, keg.with_extension("reinstall")).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.link.clone()));
        // Then it builds the keg again, links it, and drops the one aside.
        mac.link_to(&mac.keg("1"));
        std::fs::remove_dir_all(keg.with_extension("reinstall")).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(mac.link.clone()));
    }

    #[test]
    fn a_root_helper_that_is_not_the_one_staged_is_a_change() {
        let mac = mac();
        let one = mac.keg("1");
        mac.link_to(&one);
        mac.setup(&one);

        // A `reload` from a build with another helper: staged, not installed.
        std::fs::write(mac.staged(), "vigil-root-helper 1b").unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.link.clone()));
        // None installed at all is no match either.
        std::fs::remove_file(&mac.cfg.root_helper).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(mac.link.clone()));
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
        assert_eq!(of(&mac.cfg), Origin::Current(mac.link.clone()));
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
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(mac.link.clone()));

        // Not read again while both stand: an answer planted here comes back.
        let (stamps, _) = watch.seen.unwrap();
        watch.seen = Some((stamps, false));
        assert_eq!(watch.origin(&mac.cfg), Origin::Changed(mac.link.clone()));
        watch.seen = Some((stamps, true));

        // Replaced as `setup` does it, by a rename. Same length: the contents tell.
        let replace = |path: &Path, text: &str| {
            std::fs::write(path.with_extension("new"), text).unwrap();
            std::fs::rename(path.with_extension("new"), path).unwrap();
        };
        replace(&mac.staged(), "vigil-root-helper 2");
        assert_eq!(watch.origin(&mac.cfg), Origin::Changed(mac.link.clone()));
        replace(Path::new(&mac.cfg.root_helper), "vigil-root-helper 2");
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(mac.link.clone()));

        // One that could not be read is read again once it can be.
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&mac.cfg.root_helper, mode(0o000)).unwrap();
        assert_eq!(watch.origin(&mac.cfg), Origin::Changed(mac.link.clone()));
        std::fs::set_permissions(&mac.cfg.root_helper, mode(0o755)).unwrap();
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(mac.link.clone()));
    }
}
