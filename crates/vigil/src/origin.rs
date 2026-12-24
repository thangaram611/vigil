//! Where the installed copy came from, and whether it still matches.
//!
//! `vigil setup` and `reload` copy the three binaries that sit beside the
//! `vigil` that ran them, and record that `vigil`'s path. Nothing replaces the
//! copy afterwards: `brew upgrade` puts a new `vigil` at the recorded path and
//! leaves the daemon, the lock helper and the root helper as they were. So what
//! runs is compared with what sits beside the recorded path. A difference says
//! that `vigil setup` is due; a path that is gone says that the package was
//! removed before `vigil uninstall`.
//!
//! Read-only apart from [`record`]: the menu, `status` and `doctor` all ask.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::config::VigilConfig;

/// The three binaries of an install, by file name.
const BINARIES: [&str; 3] = ["vigil", "vigil-root-helper", "vigil-lock-helper"];

/// How the installed copy stands to the `vigil` it was installed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// No record: nothing is installed, or a Vigil that kept none installed it.
    Unknown,
    /// What runs is what sits beside that `vigil`.
    Current(PathBuf),
    /// What runs differs from what sits beside it: `vigil setup` is due.
    Changed(PathBuf),
    /// That `vigil` is gone, and what it installed is still here.
    Gone(PathBuf),
}

/// The directory `vigil` really is in, with its two helpers: a Homebrew `vigil`
/// is reached through links.
pub fn beside(vigil: &Path) -> Option<PathBuf> {
    Some(std::fs::canonicalize(vigil).ok()?.parent()?.to_path_buf())
}

fn record_file(cfg: &VigilConfig) -> PathBuf {
    Path::new(&cfg.install_dir).join("installed-from")
}

/// Record `vigil` as what the installed copy was made from. The path is kept as
/// given, links and all: `/opt/homebrew/bin/vigil` outlives the keg it points
/// into.
pub fn record(cfg: &VigilConfig, vigil: &Path) -> io::Result<()> {
    std::fs::write(record_file(cfg), format!("{}\n", vigil.display()))
}

/// The recorded `vigil`, if there is a record.
pub fn recorded(cfg: &VigilConfig) -> Option<PathBuf> {
    let text = std::fs::read_to_string(record_file(cfg)).ok()?;
    let path = text.trim_end_matches('\n');
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// What runs: the daemon and the lock helper in the install dir, and the root
/// helper in the root tree. In the order of [`BINARIES`].
fn running(cfg: &VigilConfig) -> [PathBuf; 3] {
    let bin = Path::new(&cfg.install_dir).join("bin");
    [
        bin.join(BINARIES[0]),
        PathBuf::from(&cfg.root_helper),
        bin.join(BINARIES[2]),
    ]
}

/// Compare what runs with what sits beside the recorded `vigil`.
pub fn of(cfg: &VigilConfig) -> Origin {
    let Some(vigil) = recorded(cfg) else {
        return Origin::Unknown;
    };
    let Some(from) = beside(&vigil) else {
        return Origin::Gone(vigil);
    };
    let same = BINARIES
        .iter()
        .zip(running(cfg))
        .all(|(name, installed)| same_contents(&from.join(name), &installed));
    if same {
        Origin::Current(vigil)
    } else {
        Origin::Changed(vigil)
    }
}

/// True if both files can be read and hold the same bytes.
fn same_contents(a: &Path, b: &Path) -> bool {
    let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    len(a).is_some()
        && len(a) == len(b)
        && matches!((std::fs::read(a), std::fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

/// [`of`], asked once a second by the menu: the files are read again only when
/// one of them has changed.
#[derive(Default)]
pub struct Watch {
    seen: Option<(Stamps, Origin)>,
}

/// Enough of each file to tell that it was replaced.
type Stamps = Vec<Option<(u64, u64, i64, i64)>>;

fn stamp(path: &Path) -> Option<(u64, u64, i64, i64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

impl Watch {
    pub fn origin(&mut self, cfg: &VigilConfig) -> Origin {
        let vigil = recorded(cfg);
        let from = vigil.as_deref().and_then(beside);
        let mut stamps: Stamps = vec![stamp(&record_file(cfg))];
        stamps.extend(running(cfg).iter().map(|path| stamp(path)));
        stamps.extend(
            BINARIES
                .iter()
                .map(|name| from.as_ref().and_then(|from| stamp(&from.join(name)))),
        );
        match &self.seen {
            Some((seen, origin)) if *seen == stamps => origin.clone(),
            _ => {
                let origin = of(cfg);
                self.seen = Some((stamps, origin.clone()));
                origin
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An install dir, a root tree and a package dir, each with its binaries.
    struct Mac {
        _dir: tempfile::TempDir,
        cfg: VigilConfig,
        package: PathBuf,
    }

    fn mac() -> Mac {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let mut cfg = crate::config::load(&path("absent"), None).unwrap();
        cfg.install_dir = path("install");
        cfg.root_helper = path("root/vigil-root-helper");
        let package = dir.path().join("package");
        for folder in ["install/bin", "root", "package"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        for (name, installed) in BINARIES.iter().zip(running(&cfg)) {
            std::fs::write(package.join(name), format!("{name} 1")).unwrap();
            std::fs::write(installed, format!("{name} 1")).unwrap();
        }
        Mac {
            _dir: dir,
            cfg,
            package,
        }
    }

    #[test]
    fn an_install_without_a_record_is_unknown() {
        let mac = mac();
        assert_eq!(of(&mac.cfg), Origin::Unknown);
    }

    #[test]
    fn any_of_the_three_binaries_makes_it_changed() {
        let mac = mac();
        let vigil = mac.package.join("vigil");
        record(&mac.cfg, &vigil).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Current(vigil.clone()));

        // An upgrade replaces the package; a `reload` leaves the old root helper.
        for name in BINARIES {
            let packaged = mac.package.join(name);
            std::fs::write(&packaged, format!("{name} 2")).unwrap();
            assert_eq!(of(&mac.cfg), Origin::Changed(vigil.clone()), "{name}");
            std::fs::write(&packaged, format!("{name} 1")).unwrap();
        }
        // Not yet installed, as after a `setup` that never got its password.
        std::fs::remove_file(&mac.cfg.root_helper).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(vigil));
    }

    #[test]
    fn the_package_is_followed_through_its_links() {
        // As Homebrew does it: `bin/vigil` links into the keg of one version.
        let mac = mac();
        let bin = mac.package.parent().unwrap().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let link = bin.join("vigil");
        std::os::unix::fs::symlink(mac.package.join("vigil"), &link).unwrap();
        record(&mac.cfg, &link).unwrap();
        assert_eq!(recorded(&mac.cfg), Some(link.clone()));
        assert_eq!(of(&mac.cfg), Origin::Current(link.clone()));

        // An upgrade: a new keg, and the link moved to it.
        let upgraded = mac.package.parent().unwrap().join("package-2");
        std::fs::create_dir_all(&upgraded).unwrap();
        for name in BINARIES {
            std::fs::write(upgraded.join(name), format!("{name} 2")).unwrap();
        }
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(upgraded.join("vigil"), &link).unwrap();
        std::fs::remove_dir_all(&mac.package).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Changed(link.clone()));

        // Uninstalled before `vigil uninstall`: the link is gone, or dangles.
        std::fs::remove_dir_all(&upgraded).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Gone(link.clone()));
        std::fs::remove_file(&link).unwrap();
        assert_eq!(of(&mac.cfg), Origin::Gone(link));
    }

    #[test]
    fn the_watch_sees_a_file_replaced() {
        let mac = mac();
        let vigil = mac.package.join("vigil");
        let mut watch = Watch::default();
        assert_eq!(watch.origin(&mac.cfg), Origin::Unknown);
        record(&mac.cfg, &vigil).unwrap();
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(vigil.clone()));
        assert_eq!(watch.origin(&mac.cfg), Origin::Current(vigil.clone()));

        // Same length, so only the contents tell.
        std::fs::write(mac.package.join("vigil-lock-helper"), "vigil-lock-helper 2").unwrap();
        assert_eq!(watch.origin(&mac.cfg), Origin::Changed(vigil.clone()));

        std::fs::remove_dir_all(&mac.package).unwrap();
        assert_eq!(watch.origin(&mac.cfg), Origin::Gone(vigil));
    }
}
