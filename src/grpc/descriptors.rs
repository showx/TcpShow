//! One descriptor set per application window. Only the egui context owns
//! the active pool. Replacing it re-renders even already open file tabs.
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{ensure, Context as _, Result};
use egui::{Context, Id, Ui};
use prost_reflect::prost::{decode_length_delimiter, Message};
use prost_reflect::prost_types::{FileDescriptorProto, FileDescriptorSet};
use prost_reflect::{DescriptorPool, DynamicMessage, Kind, MapKey, MessageDescriptor, Value};

use super::Preview;

mod sources;

const FILE_LIMIT: u64 = 4 * 1024 * 1024;
const COMMAND: &str =
    "protoc --include_imports --descriptor_set_out=service.protoset service.proto";

struct Loaded {
    pool: DescriptorPool,
    path: PathBuf,
    sources: Option<sources::Selection>,
    names: Vec<String>,
    methods: usize,
}

// Check imports before asking the reflection library to resolve them.
// A cyclic chain of public imports must not recurse through the pool.
fn parse_set(mut bytes: &[u8]) -> Result<DescriptorPool> {
    let mut files = Vec::new();
    while !bytes.is_empty() {
        ensure!(files.len() < 2048, "描述文件集包含过多文件");
        ensure!(bytes[0] == 10, "不是有效的 FileDescriptorSet");
        bytes = &bytes[1..];
        let len = decode_length_delimiter(&mut bytes)?;
        let (data, rest) = bytes.split_at_checked(len).context("描述文件不完整")?;
        let file = FileDescriptorProto::decode(data)?;
        ensure!(!file.name().is_empty(), "描述文件缺少文件名");
        files.push(file);
        bytes = rest;
    }
    build_pool(files)
}

fn build_pool(mut files: Vec<FileDescriptorProto>) -> Result<DescriptorPool> {
    let public: HashMap<_, _> = files
        .iter()
        .map(|f| {
            let mut indexes = HashSet::new();
            ensure!(
                f.public_dependency.iter().all(|i| indexes.insert(*i)),
                "重复的公开依赖索引"
            );
            let edges = f
                .public_dependency
                .iter()
                .map(|&i| {
                    f.dependency
                        .get(i as usize)
                        .cloned()
                        .context("描述文件依赖索引无效")
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((f.name().to_owned(), edges))
        })
        .collect::<Result<_>>()?;
    ensure!(public.len() == files.len(), "描述文件名重复");
    // Flatten public imports once per file. Dependencies are resolved only
    // against the supplied descriptors, never opened from paths in a set.
    let mut budget = 8 * 1024 * 1024usize;
    for file in &mut files {
        let mut seen: HashSet<_> = file.dependency.iter().cloned().collect();
        ensure!(seen.len() == file.dependency.len(), "重复的描述文件依赖");
        let mut i = 0;
        while i < file.dependency.len() {
            let name = &file.dependency[i];
            ensure!(name != file.name(), "描述文件存在循环依赖");
            let edges = public
                .get(name)
                .context("依赖缺失，请使用 --include_imports")?;
            for edge in edges {
                budget = budget
                    .checked_sub(edge.len() + 64)
                    .context("描述文件依赖过多")?;
                if seen.insert(edge.clone()) {
                    file.dependency.push(edge.clone());
                }
            }
            i += 1;
        }
        file.public_dependency.clear();
    }
    let pool = DescriptorPool::from_file_descriptor_set(FileDescriptorSet { file: files })
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    // Dynamic map decoders assume a key/value entry of this exact shape.
    for ty in pool.all_messages().filter(|m| m.is_map_entry()) {
        let key = ty.get_field(1).context("map 条目缺少键")?;
        let value = ty.get_field(2).context("map 条目缺少值")?;
        ensure!(
            !key.is_list()
                && !value.is_list()
                && !value.is_map()
                && !matches!(
                    key.kind(),
                    Kind::Double | Kind::Float | Kind::Bytes | Kind::Enum(_) | Kind::Message(_)
                ),
            "map 条目无效"
        );
    }
    Ok(pool)
}

impl Loaded {
    fn load(path: &Path) -> Result<Self> {
        if sources::is_source(path) {
            return Self::compile(sources::Selection::new(vec![path.into()], None)?);
        }
        ensure!(path.symlink_metadata()?.is_file(), "请选择普通文件");
        let file = File::open(path).context("无法读取描述文件")?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= FILE_LIMIT,
            "请选择不超过 4 MiB 的普通文件"
        );
        let mut data = Vec::new();
        file.take(FILE_LIMIT + 1).read_to_end(&mut data)?;
        ensure!(
            !data.is_empty() && data.len() as u64 <= FILE_LIMIT,
            "描述文件为空或超过 4 MiB"
        );
        let pool = parse_set(data.as_slice())
            .context("需要二进制 FileDescriptorSet，请使用 protoc --include_imports 生成")?;
        Self::new(pool, path, None)
    }

    fn compile(selection: sources::Selection) -> Result<Self> {
        let pool = selection.compile()?;
        let path = selection.files[0].clone();
        Self::new(pool, &path, Some(selection))
    }

    fn reload(&self) -> Result<Self> {
        match &self.sources {
            Some(selection) => Self::compile(selection.clone()),
            None => Self::load(&self.path),
        }
    }

    fn new(pool: DescriptorPool, path: &Path, sources: Option<sources::Selection>) -> Result<Self> {
        let methods = pool.services().map(|s| s.methods().len()).sum();
        let mut names: Vec<_> = pool
            .all_messages()
            .filter(|m| !m.is_map_entry())
            .map(|m| m.full_name().to_owned())
            .collect();
        ensure!(
            !names.is_empty() || methods > 0,
            "文件中没有消息定义或 gRPC 服务方法"
        );
        names.sort_unstable();
        Ok(Self {
            pool,
            path: path.into(),
            sources,
            names,
            methods,
        })
    }

    fn resolve(&self, path: &str, response: bool) -> Option<MessageDescriptor> {
        let path = path.split('?').next()?;
        let mut segments = path.rsplit('/');
        let method = segments.next()?;
        let service = self.pool.get_service_by_name(segments.next()?)?;
        let method = service.methods().find(|m| m.name() == method)?;
        Some(if response {
            method.output()
        } else {
            method.input()
        })
    }
}

#[derive(Clone, Default)]
pub struct Current {
    loaded: Option<Arc<Loaded>>,
    pub revision: u64,
}

impl Current {
    pub fn get(ctx: &Context) -> Self {
        ctx.data_mut(|data| {
            data.get_temp(Id::new("grpc-descriptors"))
                .unwrap_or_default()
        })
    }

    fn replace(&mut self, ctx: &Context, loaded: Option<Loaded>) {
        self.loaded = loaded.map(Arc::new);
        self.revision += 1;
        ctx.data_mut(|data| data.insert_temp(Id::new("grpc-descriptors"), self.clone()));
        ctx.request_repaint();
    }

    pub fn active(&self) -> bool {
        self.loaded.is_some()
    }

    pub fn message(&self, name: &str) -> Option<MessageDescriptor> {
        self.loaded
            .as_ref()?
            .pool
            .get_message_by_name(name.trim().trim_start_matches('.'))
            .filter(|m| !m.is_map_entry())
    }

    pub fn message_names(&self) -> Vec<String> {
        self.loaded
            .as_ref()
            .map_or_else(Vec::new, |s| s.names.clone())
    }

    pub fn resolve(&self, path: &str, response: bool) -> Option<MessageDescriptor> {
        self.loaded.as_ref()?.resolve(path, response)
    }
}

fn pick_sources(select_root: bool) -> Option<Result<Loaded>> {
    let mut picker = rfd::FileDialog::new()
        .set_title("选择一个或多个 .proto 文件")
        .add_filter("Protobuf 源文件", &["proto"]);
    let root = if select_root {
        let root = rfd::FileDialog::new()
            .set_title("选择项目的导入根目录（-I），再选择其中的源文件")
            .pick_folder()?;
        picker = picker.set_directory(&root);
        Some(root)
    } else {
        None
    };
    let files = picker.pick_files()?;
    Some(sources::Selection::new(files, root).and_then(Loaded::compile))
}

fn pick_set() -> Option<Result<Loaded>> {
    rfd::FileDialog::new()
        .set_title("导入 Protobuf FileDescriptorSet")
        .add_filter(
            "Protobuf 描述文件",
            &["protoset", "pb", "desc", "bin", "fds", "pbdesc"],
        )
        .add_filter("所有文件", &["*"])
        .pick_file()
        .map(|path| Loaded::load(&path))
}

pub fn menu(ui: &mut Ui) {
    let mut state = Current::get(ui.ctx());
    let label = if state.active() {
        "● Protobuf 描述文件"
    } else {
        "Protobuf 描述文件"
    };
    ui.menu_button(label, |ui| {
        ui.set_max_width(300.0);
        if let Some(set) = &state.loaded {
            let mut name = set
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let mut detail = set.path.display().to_string();
            if let Some(selection) = &set.sources {
                if selection.files.len() > 1 {
                    name.push_str(&format!(" 等 {} 个文件", selection.files.len()));
                }
                detail.push_str(&format!("\n导入根目录  {}", selection.root.display()));
            }
            ui.add(egui::Label::new(name).truncate())
                .on_hover_text(detail);
            ui.weak(format!(
                "{} 个消息 · {} 个服务 · {} 个方法",
                set.names.len(),
                set.pool.services().len(),
                set.methods
            ));
            ui.weak("覆盖全部会话标签，仅本次运行有效。");
            ui.separator();
        }
        ui.weak("可多选同目录的 .proto 源文件，自动载入依赖和 Google 标准类型。");
        let selected = if ui
            .button(if state.active() {
                "替换 .proto…"
            } else {
                "导入 .proto…"
            })
            .clicked()
        {
            ui.close_menu();
            pick_sources(false)
        } else if ui
            .button("指定导入根目录…")
            .on_hover_text("先选择 import 路径对应的目录，再选其中的 .proto 文件。")
            .clicked()
        {
            ui.close_menu();
            pick_sources(true)
        } else if ui
            .button(if state.active() {
                "替换描述文件…"
            } else {
                "导入描述文件…"
            })
            .clicked()
        {
            ui.close_menu();
            pick_set()
        } else if let Some(loaded) = &state.loaded {
            if ui.button("重新加载").clicked() {
                ui.close_menu();
                Some(loaded.reload())
            } else {
                None
            }
        } else {
            None
        };
        match selected {
            Some(Ok(set)) => state.replace(ui.ctx(), Some(set)),
            Some(Err(error)) => {
                let details = format!("{error:#}");
                let short: String = details.chars().take(1000).collect();
                rfd::MessageDialog::new()
                    .set_title("无法导入 Protobuf 定义")
                    .set_level(rfd::MessageLevel::Error)
                    .set_description(short)
                    .show();
            }
            None => {}
        }
        if state.active() && ui.button("清除描述文件").clicked() {
            state.replace(ui.ctx(), None);
            ui.close_menu();
        }
        ui.separator();
        if ui
            .button("复制 protoc 生成命令")
            .on_hover_text(COMMAND)
            .clicked()
        {
            ui.ctx().copy_text(COMMAND.to_owned());
            ui.close_menu();
        }
    });
}

// Bound pretty printing separately from the wire size. Do not recursively
// expand Any or guess unknown field types when a descriptor is active.
#[derive(Default)]
struct Text {
    text: String,
    fields: usize,
    unknown: bool,
}

impl Write for Text {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.text.len() + s.len() > 256 * 1024 {
            return Err(fmt::Error);
        }
        self.text.push_str(s);
        Ok(())
    }
}

impl Text {
    fn message(&mut self, msg: &DynamicMessage, depth: usize) -> fmt::Result {
        for (field, value) in msg.fields() {
            write!(self, "{:width$}{}: ", "", field.name(), width = depth * 2)?;
            self.value(&field.kind(), value, depth)?;
            writeln!(self)?;
        }
        for (field, value) in msg.extensions() {
            write!(
                self,
                "{:width$}[{}]: ",
                "",
                field.full_name(),
                width = depth * 2
            )?;
            self.value(&field.kind(), value, depth)?;
            writeln!(self)?;
        }
        for field in msg.unknown_fields() {
            self.unknown = true;
            writeln!(
                self,
                "{:width$}#{}  未定义",
                "",
                field.number(),
                width = depth * 2
            )?;
        }
        Ok(())
    }

    fn value(&mut self, kind: &Kind, value: &Value, depth: usize) -> fmt::Result {
        self.fields += 1;
        if depth > 16 || self.fields > 4096 {
            return Err(fmt::Error);
        }
        match value {
            Value::Message(msg) => {
                writeln!(self, "{{")?;
                self.message(msg, depth + 1)?;
                write!(self, "{:width$}}}", "", width = depth * 2)
            }
            Value::EnumNumber(n) => {
                if let Kind::Enum(desc) = kind {
                    if let Some(symbol) = desc.get_value(*n) {
                        return write!(self, "{} ({n})", symbol.name());
                    }
                }
                write!(self, "{n}")
            }
            Value::List(list) => {
                write!(self, "[")?;
                for (i, item) in list.iter().enumerate() {
                    if i != 0 {
                        write!(self, ", ")?;
                    }
                    self.value(kind, item, depth + 1)?;
                }
                write!(self, "]")
            }
            Value::Map(map) => {
                let field = kind
                    .as_message()
                    .and_then(|m| m.get_field(2))
                    .ok_or(fmt::Error)?;
                writeln!(self, "{{")?;
                let mut pairs = map.iter().collect::<Vec<_>>();
                pairs.sort_unstable_by_key(|(key, _)| *key);
                for (k, v) in pairs {
                    write!(self, "{:width$}", "", width = (depth + 1) * 2)?;
                    match k {
                        MapKey::Bool(k) => write!(self, "{k}")?,
                        MapKey::I32(k) => write!(self, "{k}")?,
                        MapKey::I64(k) => write!(self, "{k}")?,
                        MapKey::U32(k) => write!(self, "{k}")?,
                        MapKey::U64(k) => write!(self, "{k}")?,
                        MapKey::String(k) => write!(self, "{k:?}")?,
                    }
                    write!(self, ": ")?;
                    self.value(&field.kind(), v, depth + 1)?;
                    writeln!(self)?;
                }
                write!(self, "{:width$}}}", "", width = depth * 2)
            }
            _ => write!(self, "{value}"),
        }
    }
}

pub(super) fn render(descriptor: MessageDescriptor, bytes: &[u8]) -> Result<Preview, &'static str> {
    if bytes.len() > 256 * 1024 {
        return Err("消息超过 256 KiB，改按字段编号显示");
    }
    let msg = DynamicMessage::decode(descriptor, bytes)
        .map_err(|_| "消息与描述文件不匹配，改按字段编号显示")?;
    let mut body = Text::default();
    let warning = if body.message(&msg, 0).is_err() {
        Some("已达到描述文件预览上限，内容有省略")
    } else if body.unknown {
        Some("有字段未在描述文件中定义，可切到「字段编号」查看")
    } else {
        None
    };
    if body.text.is_empty() {
        body.text = "消息为空或全部字段为默认值".into();
    }
    Ok(Preview {
        kind: "Protobuf · 已匹配",
        text: body.text,
        warning: warning.map(str::to_string),
    })
}

#[cfg(test)]
#[path = "descriptor_tests.rs"]
mod tests;
