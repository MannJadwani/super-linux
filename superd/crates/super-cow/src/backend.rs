use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io,
    os::unix::{
        fs::{symlink, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::Path,
    process::Command,
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum CowBackend {
    BtrfsSnapshot,
    FuseOverlayFs,
    ParallelReflink,
}

#[derive(Default)]
pub(crate) struct Stats {
    pub links: u64,
    pub copies: u64,
}

pub(crate) fn clone_file(src: &Path, dst: &Path) -> io::Result<bool> {
    let input = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(src)?;
    let output = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    // Both descriptors remain open for the duration of FICLONE.
    let linked = unsafe { libc::ioctl(output.as_raw_fd(), 0x4004_9409, input.as_raw_fd()) } == 0;
    let result = if linked {
        input
            .metadata()
            .and_then(|m| output.set_permissions(m.permissions()))
    } else {
        fs::copy(src, dst).map(|_| ())
    };
    if result.is_err() {
        let _ = fs::remove_file(dst);
    }
    result.map(|_| linked)
}

fn parallel(src: &Path, dst: &Path) -> io::Result<Stats> {
    fs::create_dir(dst)?;
    let entries = fs::read_dir(src)?.collect::<io::Result<Vec<_>>>()?;
    let stats = entries
        .into_par_iter()
        .map(|entry| {
            let mut stats = Stats::default();
            if entry.file_name() == ".superd" {
                return Ok(stats);
            }
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                return parallel(&from, &to);
            }
            if kind.is_symlink() {
                symlink(fs::read_link(from)?, to)?;
            } else if kind.is_file() {
                if clone_file(&from, &to)? {
                    stats.links = 1;
                } else {
                    stats.copies = 1;
                }
            }
            Ok(stats)
        })
        .try_reduce(Stats::default, |a, b| {
            Ok(Stats {
                links: a.links + b.links,
                copies: a.copies + b.copies,
            })
        })?;
    fs::set_permissions(dst, fs::metadata(src)?.permissions())?;
    Ok(stats)
}

fn run(cmd: &mut Command) -> io::Result<()> {
    let out = cmd.output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        )))
    }
}

fn unmount_tool() -> io::Result<&'static str> {
    ["fusermount3", "fusermount"]
        .into_iter()
        .find(|s| run(Command::new(s).arg("-V")).is_ok())
        .ok_or_else(|| io::Error::other("fusermount unavailable"))
}

pub(crate) fn mounted(root: &Path) -> io::Result<bool> {
    Ok(root.metadata()?.dev() != root.parent().unwrap().metadata()?.dev())
}

fn overlay(src: &Path, base: &Path) -> io::Result<()> {
    if base.starts_with(src) {
        return Err(io::Error::other(
            "overlay state must be outside its lower directory",
        ));
    }
    unmount_tool()?;
    run(Command::new("fuse-overlayfs").arg("--version"))?;
    for dir in [src, base] {
        if dir.to_str().is_none_or(|s| s.contains([',', ':', '\\'])) {
            return Err(io::Error::other("unsupported overlay path"));
        }
    }
    for part in ["upper", "work", "merged"] {
        fs::create_dir(base.join(part))?;
    }
    let opts = format!(
        "lowerdir={},upperdir={}/upper,workdir={}/work",
        src.display(),
        base.display(),
        base.display()
    );
    let root = base.join("merged");
    // The background daemon must not keep a captured output pipe open.
    let status = Command::new("fuse-overlayfs")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .arg("-o")
        .arg(opts)
        .arg(&root)
        .status()?;
    if !status.success() || !mounted(&root)? {
        return Err(io::Error::other("overlay did not mount"));
    }
    Ok(())
}

impl CowBackend {
    pub(crate) fn directory(self) -> &'static str {
        if self == Self::FuseOverlayFs {
            "merged"
        } else {
            "root"
        }
    }

    pub(crate) fn create(
        src: &Path,
        base: &Path,
        preferred: Option<Self>,
    ) -> io::Result<(Self, Stats)> {
        let root = base.join("root");
        if preferred.is_none() || preferred == Some(Self::BtrfsSnapshot) {
            let result = run(Command::new("btrfs").args(["subvolume", "show"]).arg(src))
                // Unprivileged "show" can fail on the tree search even when
                // snapshot is allowed. Btrfs subvolume roots use inode 256.
                .or_else(|err| {
                    if src.metadata()?.ino() == 256 {
                        Ok(())
                    } else {
                        Err(err)
                    }
                })
                .and_then(|_| {
                    run(Command::new("btrfs")
                        .args(["subvolume", "snapshot"])
                        .arg(src)
                        .arg(&root))
                });
            if result.is_ok() {
                return Ok((Self::BtrfsSnapshot, Stats::default()));
            }
            if preferred.is_some() {
                result?;
            }
        }
        if preferred.is_none() || preferred == Some(Self::FuseOverlayFs) {
            match overlay(src, base) {
                Ok(()) => return Ok((Self::FuseOverlayFs, Stats::default())),
                Err(e) => {
                    let merged = base.join("merged");
                    if merged.try_exists()? && mounted(&merged)? {
                        Self::FuseOverlayFs.release(&merged)?;
                    }
                    if preferred.is_some() {
                        return Err(e);
                    }
                    for part in ["merged", "work", "upper"] {
                        let path = base.join(part);
                        if path.try_exists()? {
                            fs::remove_dir_all(path)?;
                        }
                    }
                }
            }
        }
        parallel(src, &root).map(|s| (Self::ParallelReflink, s))
    }

    pub(crate) fn release(self, root: &Path) -> io::Result<()> {
        match self {
            Self::BtrfsSnapshot if root.try_exists()? => run(Command::new("btrfs")
                .args(["subvolume", "delete"])
                .arg(root))
            .or_else(|_| fs::remove_dir_all(root)),
            Self::FuseOverlayFs if root.try_exists()? && mounted(root)? => {
                run(Command::new(unmount_tool()?).arg("-u").arg(root))
            }
            _ => Ok(()),
        }
    }
}
