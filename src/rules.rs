//! Rule edits are staged in the UI. A request sees one immutable configuration
//! from arrival until the response leaves, even across asynchronous breakpoints.
pub mod location;
pub mod mapping;
mod persistence;
pub mod rewrite;

use std::path::Path;
use std::sync::Arc;

use http::Uri;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::breakpoints::Breakpoints;
use location::Location;
use persistence::Storage;
pub(crate) use persistence::MAX_FILE;
use rewrite::Rewrite;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Breakpoint,
    Local,
    Remote,
    Rewrite,
    Block,
    Recording,
}

impl Kind {
    pub const COUNT: usize = 6;
    pub const ALL: [Self; Self::COUNT] = [
        Self::Breakpoint,
        Self::Local,
        Self::Remote,
        Self::Rewrite,
        Self::Block,
        Self::Recording,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Breakpoint => "断点",
            Self::Local => "Map Local",
            Self::Remote => "Map Remote",
            Self::Rewrite => "Rewrite",
            Self::Block => "拦截列表",
            Self::Recording => "录制范围",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Action {
    Stop { request: bool, response: bool },
    Local(String),
    Remote(String),
    Rewrite(Vec<Rewrite>),
    Block,
    Recording { include: bool },
}

impl Action {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Stop { .. } => Kind::Breakpoint,
            Self::Local(_) => Kind::Local,
            Self::Remote(_) => Kind::Remote,
            Self::Rewrite(_) => Kind::Rewrite,
            Self::Block => Kind::Block,
            Self::Recording { .. } => Kind::Recording,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Rule {
    pub enabled: bool,
    pub name: String,
    pub locations: Vec<Location>,
    pub action: Action,
}

impl Rule {
    pub fn new(kind: Kind, uri: Option<&Uri>) -> Self {
        Self {
            enabled: true,
            name: String::new(),
            locations: vec![uri.map(Location::from_uri).unwrap_or_default()],
            action: match kind {
                Kind::Breakpoint => Action::Stop {
                    request: true,
                    response: true,
                },
                Kind::Local => Action::Local(String::new()),
                Kind::Remote => Action::Remote(String::new()),
                Kind::Rewrite => Action::Rewrite(vec![Rewrite::default()]),
                Kind::Block => Action::Block,
                Kind::Recording => Action::Recording { include: true },
            },
        }
    }

    pub fn label(&self) -> String {
        let name = if self.name.trim().is_empty() {
            match self.locations.first() {
                Some(loc) if !loc.host.is_empty() => format!("{}{}", loc.host, loc.path),
                _ => format!("新建 {}", self.action.kind().label()),
            }
        } else {
            self.name.clone()
        };
        match self.action {
            Action::Recording { include: true } => format!("包含 · {name}"),
            Action::Recording { include: false } => format!("排除 · {name}"),
            _ => name,
        }
    }

    fn validate(&mut self, kind: Kind) -> Result<(), String> {
        if self.action.kind() != kind || self.locations.is_empty() || self.locations.len() > 64 {
            return Err("规则类型或匹配位置数量无效".into());
        }
        for loc in &self.locations {
            loc.validate()?;
        }
        match &mut self.action {
            Action::Stop {
                request: false,
                response: false,
            } => Err("至少选择一个断点阶段".into()),
            Action::Local(file) if !Path::new(file).is_absolute() => {
                Err("请选择本地文件或目录".into())
            }
            Action::Remote(target) => mapping::validate_target(target),
            Action::Rewrite(ops) => {
                if ops.is_empty() || ops.len() > 64 {
                    return Err("每组需包含 1 到 64 条重写操作".into());
                }
                for (i, op) in ops.iter_mut().enumerate() {
                    op.prepare().map_err(|e| format!("第 {} 项 · {e}", i + 1))?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Group {
    pub enabled: bool,
    pub rules: Vec<Rule>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(deserialize_with = "deserialize_groups")]
    pub groups: [Group; Kind::COUNT],
}

fn deserialize_groups<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<[Group; Kind::COUNT], D::Error> {
    let mut groups = Vec::<Group>::deserialize(deserializer)?;
    // Exports from the original four-tool panel omit the trailing groups.
    if groups.len() == 4 {
        groups.resize_with(Kind::COUNT, Group::default);
    }
    groups
        .try_into()
        .map_err(|_| serde::de::Error::custom("不支持的代理规则分组数量"))
}

impl Config {
    pub fn group(&self, kind: Kind) -> &Group {
        &self.groups[kind as usize]
    }

    pub fn group_mut(&mut self, kind: Kind) -> &mut Group {
        &mut self.groups[kind as usize]
    }

    pub fn active(&self, kind: Kind) -> bool {
        let group = self.group(kind);
        group.enabled && group.rules.iter().any(|r| r.enabled)
    }

    pub fn disable(&mut self) {
        for group in &mut self.groups {
            group.enabled = false;
        }
    }

    pub fn prepare(&mut self) -> Result<(), String> {
        // Limit total regex compilation work before processing imported sets.
        let total: usize = self
            .group(Kind::Rewrite)
            .rules
            .iter()
            .map(|r| match &r.action {
                Action::Rewrite(ops) => ops.len(),
                _ => 0,
            })
            .sum();
        if total > 256 {
            return Err("全部规则合计最多 256 条重写操作".into());
        }
        for kind in Kind::ALL {
            let group = self.group_mut(kind);
            if group.rules.len() > 128 {
                return Err(format!("{} 最多 128 条规则", kind.label()));
            }
            for (i, rule) in group.rules.iter_mut().enumerate() {
                rule.validate(kind)
                    .map_err(|err| format!("{} 第 {} 条 · {err}", kind.label(), i + 1))?;
            }
        }
        Ok(())
    }

    pub fn matches<'a>(
        &'a self,
        kind: Kind,
        uri: &'a Uri,
    ) -> impl Iterator<Item = (&'a Action, &'a Location)> {
        let group = self.group(kind);
        group
            .rules
            .iter()
            .filter(move |r| group.enabled && r.enabled)
            .filter_map(move |r| {
                r.locations
                    .iter()
                    .find(|l| l.matches(uri))
                    .map(|loc| (&r.action, loc))
            })
    }

    pub fn stops(&self, uri: &Uri, on_response: bool) -> bool {
        self.matches(Kind::Breakpoint, uri).any(|(a, _)| match a {
            Action::Stop { request, response } => {
                if on_response {
                    *response
                } else {
                    *request
                }
            }
            _ => false,
        })
    }

    pub fn blocked(&self, uri: &Uri) -> bool {
        self.matches(Kind::Block, uri).next().is_some()
    }

    pub fn should_record(&self, uri: &Uri) -> bool {
        let group = self.group(Kind::Recording);
        if !group.enabled {
            return true;
        }
        let mut has_includes = false;
        let mut included = false;
        for rule in group.rules.iter().filter(|r| r.enabled) {
            let Action::Recording { include } = rule.action else {
                continue;
            };
            has_includes |= include;
            if rule.locations.iter().any(|loc| loc.matches(uri)) {
                if !include {
                    return false;
                }
                included = true;
            }
        }
        !has_includes || included
    }

    pub fn rewrites<'a>(
        &'a self,
        uri: &'a Uri,
        on_response: bool,
    ) -> impl Iterator<Item = &'a Rewrite> {
        self.matches(Kind::Rewrite, uri)
            .flat_map(|(action, _)| match action {
                Action::Rewrite(ops) => ops.as_slice(),
                _ => &[],
            })
            .filter(move |op| op.applies(on_response))
    }
}

#[derive(Default, Clone)]
pub struct Runtime {
    config: Arc<RwLock<Arc<Config>>>,
    pub breaks: Breakpoints,
    storage: Option<Arc<Mutex<Storage>>>,
}

impl Runtime {
    pub fn snapshot(&self) -> Arc<Config> {
        Arc::clone(&self.config.read())
    }

    fn publish(&self, config: Config) {
        let mut current = self.config.write();
        self.breaks.set_enabled(config.active(Kind::Breakpoint));
        *current = Arc::new(config);
    }
}
