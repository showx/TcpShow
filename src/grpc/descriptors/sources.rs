//! Offline source import. Only the selected entry points and their explicitly
//! named imports are read. Never search the current directory or run protoc.
use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use prost_reflect::{prost_types::FileDescriptorProto, DescriptorPool};
use protox::file::{File as ProtoFile, FileResolver, GoogleFileResolver};

use super::{build_pool, FILE_LIMIT};

const MAX_FILES: usize = 256;
const MAX_DEPTH: usize = 64;

#[derive(Clone)]
pub(super) struct Selection {
    pub files: Vec<PathBuf>,
    pub root: PathBuf,
}

pub(super) fn is_source(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("proto"))
}

impl Selection {
    pub fn new(files: Vec<PathBuf>, root: Option<PathBuf>) -> Result<Self> {
        ensure!(
            !files.is_empty() && files.len() <= MAX_FILES,
            "一次请选择 1 至 {MAX_FILES} 个 .proto 文件"
        );
        let root = root.unwrap_or_else(|| files[0].parent().unwrap_or(Path::new(".")).into());
        Ok(Self { files, root })
    }

    pub fn compile(&self) -> Result<DescriptorPool> {
        let mut graph = Graph {
            root: &self.root,
            builtin: GoogleFileResolver::new(),
            remaining: FILE_LIMIT,
            finished: HashSet::new(),
            visiting: HashSet::new(),
            files: Vec::new(),
        };
        ensure!(
            self.root.symlink_metadata()?.is_dir(),
            "导入根目录必须是普通目录"
        );
        // All file names are relative to the same project root, as with -I.
        // Resolve explicit inputs first so a selected service imported by
        // another input cannot be silently shadowed by a built-in file.
        let mut inputs = BTreeSet::new();
        for path in &self.files {
            let relative = path
                .strip_prefix(&self.root)
                .context("请选择导入根目录内的 .proto 文件")?;
            let name = relative.to_str().context("文件名不是 UTF-8")?.to_owned();
            #[cfg(windows)]
            let name = name.replace(std::path::MAIN_SEPARATOR, "/");
            validate_name(&name)?;
            inputs.insert(name);
        }
        for name in &inputs {
            graph.visit(name, &inputs)?;
        }
        build_pool(graph.files)
    }
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 1024
            && !name.contains(['\\', ':'])
            && !name.chars().any(char::is_control)
            && name.split('/').all(|p| !matches!(p, "" | "." | ".."))
            && is_source(Path::new(name)),
        "只允许根目录内的相对 .proto 路径，不能包含上级目录"
    );
    Ok(())
}

// Use directory-relative opens on macOS and Unix. NOFOLLOW applies to each
// path segment so replacing a checked directory with a link cannot escape -I.
#[cfg(unix)]
fn open_relative(root: &Path, name: &str) -> Result<File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut dir = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        let needed = if parts.peek().is_some() {
            flags | OFlags::DIRECTORY
        } else {
            flags
        };
        dir = openat(&dir, part, needed, Mode::empty())?;
    }
    Ok(File::from(dir))
}

#[cfg(not(unix))]
fn open_relative(root: &Path, name: &str) -> Result<File> {
    let mut file = root.to_owned();
    for part in name.split('/') {
        file.push(part);
        ensure!(!file.symlink_metadata()?.is_symlink(), "不能导入符号链接");
    }
    ensure!(
        file.canonicalize()?.starts_with(root.canonicalize()?),
        "文件超出导入根目录"
    );
    Ok(File::open(file)?)
}

struct Graph<'a> {
    root: &'a Path,
    builtin: GoogleFileResolver,
    remaining: u64,
    finished: HashSet<String>,
    visiting: HashSet<String>,
    files: Vec<FileDescriptorProto>,
}

impl Graph<'_> {
    fn visit(&mut self, name: &str, inputs: &BTreeSet<String>) -> Result<()> {
        if self.finished.contains(name) {
            return Ok(());
        }
        validate_name(name)?;
        ensure!(
            self.visiting.len() < MAX_DEPTH,
            "依赖层级超过 {MAX_DEPTH} 层"
        );
        ensure!(
            self.files.len() + self.visiting.len() < MAX_FILES,
            "含依赖最多 {MAX_FILES} 个文件"
        );
        ensure!(self.visiting.insert(name.into()), "循环导入了 {name}");
        let descriptor = if !inputs.contains(name) {
            self.builtin.open_file(name).ok()
        } else {
            None
        };
        let source = match descriptor {
            Some(builtin) => builtin,
            None => self.read(name)?,
        };
        let descriptor: FileDescriptorProto = source.into();
        for dep in &descriptor.dependency {
            self.visit(dep, inputs)
                .with_context(|| format!("{name} 导入依赖失败"))?;
        }
        self.files.push(descriptor);
        self.visiting.remove(name);
        self.finished.insert(name.to_owned());
        Ok(())
    }

    fn read(&mut self, name: &str) -> Result<ProtoFile> {
        let file = open_relative(self.root, name).with_context(|| {
            format!("无法读取 {name}，请检查导入根目录和文件路径，不能使用符号链接")
        })?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "{name} 必须是普通文件");
        ensure!(
            meta.len() <= self.remaining,
            ".proto 源码和依赖合计不能超过 4 MiB"
        );
        let mut text = String::new();
        let used = file
            .take(self.remaining + 1)
            .read_to_string(&mut text)
            .with_context(|| format!("无法读取 {name}，请使用 UTF-8"))?;
        self.remaining = self
            .remaining
            .checked_sub(used as u64)
            .context(".proto 源码和依赖合计不能超过 4 MiB")?;
        ProtoFile::from_source(name, text.trim_start_matches('\u{feff}')).map_err(|e| {
            // An unexpected EOF can have no source span. Keep the failing
            // imported file identifiable even when line/column are absent.
            let detail = format!("{e:?}");
            let reason = detail
                .strip_prefix(name)
                .and_then(|s| s.strip_prefix(':'))
                .unwrap_or(&detail);
            anyhow::anyhow!("{name} 语法错误 · {reason}")
        })
    }
}
