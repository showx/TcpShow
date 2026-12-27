//! Only names derived from the URL are used. Ignore Content-Disposition,
//! which may contain an untrusted absolute path or a client-specific filename.
use std::path::{Path, PathBuf};

use anyhow::{ensure, Result};
use http::Uri;
use percent_encoding::percent_decode_str;
use sha2::{Digest, Sha256};

use super::FOLDER;
pub(super) use os::Directory;

fn digest(value: &str) -> String {
    // Retain 128 bits, keeping long query strings out of the paths and UI.
    format!("{:x}", Sha256::digest(value.as_bytes()))[..32].to_owned()
}

fn component(raw: &str) -> Result<String> {
    let decoded = percent_decode_str(raw).decode_utf8_lossy();
    ensure!(
        !matches!(decoded.as_ref(), "." | "..")
            && !decoded.contains(['/', '\\'])
            && !decoded.chars().any(char::is_control),
        "跳过不安全的镜像路径"
    );
    // Reserve '~' for generated suffixes and encode case-sensitive variants
    // distinctly even on case-insensitive macOS volumes.
    let mut name: String = decoded
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if name.starts_with('.') || name.is_empty() {
        name.insert(0, '_');
    }
    if name.len() > 144 {
        name.truncate(name.floor_char_boundary(144));
    }
    if name != raw
        || !raw.is_ascii()
        || raw.bytes().any(|b| b.is_ascii_uppercase())
        || raw.ends_with('.')
    {
        suffix(&mut name, &format!("~{}", digest(raw)));
    }
    Ok(name)
}

fn suffix(name: &mut String, value: &str) {
    name.insert_str(name.rfind('.').unwrap_or(name.len()), value);
}

pub(super) fn relative_path(uri: &Uri) -> Result<PathBuf> {
    let host = uri.host().unwrap_or_default().to_ascii_lowercase();
    ensure!(!host.is_empty(), "缺少镜像主机名");
    let mut path = PathBuf::from(component(&host)?);
    let scheme = uri.scheme_str().unwrap_or_default();
    ensure!(
        matches!(scheme, "http" | "https"),
        "只支持 HTTP 和 HTTPS 镜像"
    );
    match uri.port_u16() {
        Some(port) if port != if scheme == "https" { 443 } else { 80 } => {
            path.push(format!("{scheme}-{port}"));
        }
        _ => path.push(scheme),
    }
    let mut parts = uri
        .path()
        .strip_prefix('/')
        .unwrap_or(uri.path())
        .split('/')
        .peekable();
    for depth in 0.. {
        let Some(raw) = parts.next() else { break };
        ensure!(depth < 48, "镜像路径超过 48 层");
        if parts.peek().is_some() {
            let mut name = component(raw)?;
            if name.contains('.') {
                name.push_str("~dir");
            }
            path.push(name);
        } else {
            let mut name = if raw.is_empty() {
                "index.html".into()
            } else {
                component(raw)?
            };
            // Keep /api and /api/ or / and /index.html from replacing one another.
            if !name.contains('.') || raw == "index.html" {
                suffix(&mut name, "~file");
            }
            if let Some(query) = uri.query() {
                suffix(&mut name, &format!("~q{}", digest(query)));
            }
            path.push(name);
        }
    }
    Ok(path)
}

#[cfg(unix)]
mod os {
    use super::*;
    use rustix::fs::{
        mkdirat, open, openat, renameat, statat, unlinkat, AtFlags, FileType, Mode, OFlags,
    };
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::fs::File;

    pub(crate) struct Directory {
        pub(crate) path: PathBuf,
        fd: File,
    }

    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    // Each lookup is relative to a pinned directory. No check-then-open by
    // absolute path, including temporary file creation, rename and cleanup.
    fn child(parent: &File, name: &OsStr) -> Result<File> {
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(err) => return Err(err.into()),
        }
        Ok(openat(parent, name, DIR, Mode::empty())?.into())
    }

    impl Directory {
        pub(crate) fn open(directory: &Path) -> Result<Self> {
            let parent = open(directory, DIR, Mode::empty())?.into();
            let root = Self {
                path: directory.join(FOLDER),
                fd: child(&parent, OsStr::new(FOLDER))?,
            };
            // Test write access before enabling. Drop removes the probe.
            root.stage(Path::new("check"))?;
            Ok(root)
        }

        pub(crate) fn stage(&self, relative: &Path) -> Result<Staging> {
            let mut parent = self.fd.try_clone()?;
            for name in relative.parent().unwrap() {
                parent = child(&parent, name)?;
            }
            let temp = format!(
                ".tcpshow-{:016x}.part",
                getrandom::u64().map_err(|_| anyhow::anyhow!("无法生成临时文件名"))?
            );
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file = openat(&parent, &temp, flags, Mode::RUSR | Mode::WUSR)?.into();
            Ok(Staging {
                parent,
                temp,
                file,
                name: relative.file_name().unwrap().into(),
            })
        }
    }

    pub(crate) struct Staging {
        parent: File,
        file: File,
        temp: String,
        name: PathBuf,
    }

    impl Staging {
        pub(crate) fn file(&mut self) -> &mut File {
            &mut self.file
        }

        pub(crate) fn publish(mut self) -> Result<()> {
            match statat(&self.parent, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => ensure!(
                    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                        && stat.st_nlink == 1,
                    "不允许替换目录、链接或特殊文件"
                ),
                Err(Errno::NOENT) => {}
                Err(err) => return Err(err.into()),
            }
            renameat(&self.parent, &self.temp, &self.parent, &self.name)?;
            self.temp.clear();
            Ok(())
        }
    }

    impl Drop for Staging {
        fn drop(&mut self) {
            if !self.temp.is_empty() {
                let _ = unlinkat(&self.parent, &self.temp, AtFlags::empty());
            }
        }
    }
}

#[cfg(not(unix))]
mod os {
    use super::*;
    use std::fs::{self, File};
    use tempfile::NamedTempFile;

    pub(crate) struct Directory {
        pub(crate) path: PathBuf,
    }

    fn child(root: &Path, path: &Path) -> Result<()> {
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        ensure!(
            path.symlink_metadata()?.is_dir() && path.canonicalize()?.starts_with(root),
            "拒绝镜像目录链接"
        );
        Ok(())
    }

    impl Directory {
        pub(crate) fn open(directory: &Path) -> Result<Self> {
            ensure!(directory.symlink_metadata()?.is_dir(), "请直接选择目录");
            let directory = directory.canonicalize()?;
            let path = directory.join(FOLDER);
            child(&directory, &path)?;
            NamedTempFile::new_in(&path)?;
            Ok(Self { path })
        }

        pub(crate) fn stage(&self, relative: &Path) -> Result<Staging> {
            let mut parent = self.path.clone();
            child(&self.path, &parent)?;
            for part in relative.parent().unwrap() {
                parent.push(part);
                child(&self.path, &parent)?;
            }
            Ok(Staging {
                file: NamedTempFile::new_in(parent)?,
                path: self.path.join(relative),
            })
        }
    }

    pub(crate) struct Staging {
        file: NamedTempFile,
        path: PathBuf,
    }

    impl Staging {
        pub(crate) fn file(&mut self) -> &mut File {
            self.file.as_file_mut()
        }

        pub(crate) fn publish(self) -> Result<()> {
            if let Ok(meta) = self.path.symlink_metadata() {
                ensure!(meta.is_file(), "拒绝替换链接或特殊文件");
            }
            self.file.persist(self.path)?;
            Ok(())
        }
    }
}
