//! Persist applied rules only. Requests never wait for disk I/O, and loading
//! settings cannot publish a partly validated rule group.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{Config, Kind, Runtime};

const VERSION: u32 = 1;
pub(crate) const MAX_FILE: u64 = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved<T> {
    version: u32,
    config: T,
}

fn decode(bytes: &[u8]) -> Result<Config, String> {
    let saved: Saved<Config> =
        serde_json::from_slice(bytes).map_err(|_| "文件格式错误或版本不兼容")?;
    if saved.version != VERSION {
        return Err(format!("不支持的规则版本 {}", saved.version));
    }
    Ok(saved.config)
}

impl Config {
    pub fn imported(bytes: &[u8]) -> Result<Self, String> {
        // Both legacy exports and the automatic settings file are portable.
        // Importing either into a draft always requires explicit activation.
        let mut config = serde_json::from_slice::<Self>(bytes).or_else(|_| decode(bytes))?;
        config.disable();
        config.prepare()?;
        Ok(config)
    }
}

fn temporary_file(dir: &Path, prefix: &str, data: &[u8]) -> io::Result<NamedTempFile> {
    let mut tmp = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".json")
        .tempfile_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

fn read_existing(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !metadata.is_file() {
        return Err("规则路径不是普通文件".into());
    }
    let mut data = Vec::new();
    File::open(path)
        .and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > MAX_FILE {
        return Err("规则文件超过 2 MiB".into());
    }
    Ok(Some(data))
}

pub(super) struct Storage {
    path: PathBuf,
    previous: Option<Vec<u8>>,
    invalid: bool,
}

impl Storage {
    fn read(&mut self) -> Result<Config, String> {
        self.previous = read_existing(&self.path)?;
        let Some(bytes) = &self.previous else {
            return Ok(Config::default());
        };
        self.invalid = true;
        let mut config = decode(bytes)?;
        config.prepare()?;
        self.invalid = false;
        Ok(config)
    }

    fn write(&mut self, config: &Config) -> Result<(), String> {
        let bytes = serde_json::to_vec(&Saved {
            version: VERSION,
            config,
        })
        .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_FILE {
            return Err("规则文件超过 2 MiB，请精简后重试".into());
        }
        let dir = self.path.parent().ok_or("保存位置无效")?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .recursive(true)
            .create(dir)
            .map_err(|e| e.to_string())?;
        if let Some(current) = read_existing(&self.path)? {
            if self.previous.as_ref() != Some(&current) {
                return Err("规则文件已在外部更改，请重启后重试".into());
            }
            if self.invalid {
                // Preserve the exact unreadable bytes, including newer versions,
                // before an explicit Apply can replace them.
                temporary_file(dir, "proxy-rules-backup-", &current)
                    .and_then(|tmp| tmp.keep().map_err(|e| e.error))
                    .map_err(|e| format!("无法备份旧规则 · {e}"))?;
                self.invalid = false;
            }
        }
        temporary_file(dir, ".proxy-rules-", &bytes)
            .and_then(|tmp| tmp.persist(&self.path).map_err(|e| e.error))
            .map_err(|e| e.to_string())?;
        self.previous = Some(bytes);
        self.invalid = false;
        Ok(())
    }
}

impl Runtime {
    pub fn load_default() -> (Self, Option<String>) {
        match dirs::config_dir() {
            Some(dir) => Self::load(dir.join("TcpShow").join("proxy-rules.json")),
            None => (
                Self::default(),
                Some("找不到配置目录。本次运行无法自动保存代理规则。".into()),
            ),
        }
    }

    pub(crate) fn load(path: PathBuf) -> (Self, Option<String>) {
        let mut storage = Storage {
            path,
            previous: None,
            invalid: false,
        };
        let runtime = Self::default();
        let warning = match storage.read() {
            Ok(config) => {
                runtime.publish(config);
                None
            }
            Err(error) => {
                let help = if storage.invalid {
                    "原文件未改动。下次应用规则时将先在同目录备份为 proxy-rules-backup-*.json。"
                } else {
                    "请检查文件路径、大小和访问权限。"
                };
                Some(format!(
                    "无法加载代理规则，未启用任何规则。{error}。{help}\n{}",
                    storage.path.display()
                ))
            }
        };
        (
            Self {
                storage: Some(Arc::new(Mutex::new(storage))),
                ..runtime
            },
            warning,
        )
    }

    pub fn autosaves(&self) -> bool {
        self.storage.is_some()
    }

    pub fn install(&self, mut config: Config) -> Result<(), String> {
        config.prepare()?;
        let mut storage = self.storage.as_ref().map(|s| s.lock());
        if !Kind::ALL.into_iter().any(|kind| config.active(kind)) {
            return self.disable(config, storage.as_deref_mut());
        }
        if let Some(storage) = &mut storage {
            storage
                .write(&config)
                .map_err(|e| format!("未应用，自动保存失败 · {e}"))?;
        }
        self.publish(config);
        Ok(())
    }

    pub fn disable_all(&self) -> Result<(), String> {
        let mut storage = self.storage.as_ref().map(|s| s.lock());
        let mut config = (*self.snapshot()).clone();
        config.disable();
        self.disable(config, storage.as_deref_mut())
    }

    // Always release waiting sessions immediately, even on a read-only disk.
    fn disable(&self, config: Config, storage: Option<&mut Storage>) -> Result<(), String> {
        self.publish(config);
        if let Some(storage) = storage {
            storage
                .write(&self.snapshot())
                .map_err(|e| format!("本次已停用，保存失败，重启可能恢复旧规则 · {e}"))?;
        }
        Ok(())
    }

    pub fn export(&self, config: &Config, path: &Path) -> Result<(), String> {
        config.clone().prepare()?;
        let dir = path.parent().ok_or("保存位置无效")?;
        if let Some(storage) = &self.storage {
            let saved = &storage.lock().path;
            if path == saved
                || path
                    .canonicalize()
                    .is_ok_and(|target| saved.canonicalize().is_ok_and(|current| current == target))
            {
                return Err("请选择其他位置，不能覆盖自动保存的规则".into());
            }
        }
        let data = serde_json::to_vec_pretty(config).map_err(|e| e.to_string())?;
        if data.len() as u64 > MAX_FILE {
            return Err("规则文件超过 2 MiB".into());
        }
        temporary_file(dir, ".rules-export-", &data)
            .and_then(|tmp| tmp.persist(path).map_err(|e| e.error))
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{Action, Rule};
    use http::Uri;

    fn setup() -> Config {
        let mut config = Config::default();
        for kind in [Kind::Breakpoint, Kind::Block, Kind::Recording] {
            let group = config.group_mut(kind);
            group.enabled = true;
            let uri = "https://api.test/orders/*".parse().unwrap();
            group.rules.push(Rule::new(kind, Some(&uri)));
        }
        config
    }

    #[test]
    fn scope_exclusions_override_inclusions_and_disabled_rules_do_nothing() {
        let mut config = setup();
        let uri: Uri = "https://api.test/orders/42".parse().unwrap();
        let private = "https://api.test/orders/private".parse().unwrap();
        let other = "https://api.test/catalog".parse().unwrap();
        let mut excluded = Rule::new(Kind::Recording, Some(&private));
        excluded.action = Action::Recording { include: false };
        config.group_mut(Kind::Recording).rules.push(excluded);
        config.prepare().unwrap();
        assert!(config.blocked(&uri));
        assert!(!config.blocked(&other));
        assert!(config.should_record(&uri));
        assert!(!config.should_record(&private));
        assert!(!config.should_record(&other));
        config.group_mut(Kind::Recording).rules.swap(0, 1);
        assert!(!config.should_record(&private));
        config.group_mut(Kind::Recording).rules[1].enabled = false;
        assert!(!config.should_record(&private));
        assert!(config.should_record(&other));
        config.disable();
        assert!(config.should_record(&private));
        assert!(!config.blocked(&uri));
    }

    #[test]
    fn applied_rules_survive_restart_and_disable_all_keeps_definitions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings/proxy-rules.json");
        let (runtime, warning) = Runtime::load(path.clone());
        assert!(!path.exists());
        assert!(warning.is_none());
        let mut config = setup();
        config.group_mut(Kind::Block).rules[0].enabled = false;
        runtime.install(config).unwrap();
        let before = fs::read(&path).unwrap();
        let imported = Config::imported(&before).unwrap();
        assert!(!imported.active(Kind::Breakpoint));
        assert!(!imported.active(Kind::Recording));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let (runtime, warning) = Runtime::load(path.clone());
        assert!(warning.is_none());
        assert!(runtime.snapshot().active(Kind::Breakpoint));
        assert!(runtime.snapshot().active(Kind::Recording));
        assert!(!runtime.snapshot().active(Kind::Block));
        assert!(runtime.export(&Config::default(), &path).is_err());
        let mut invalid = setup();
        invalid.group_mut(Kind::Recording).rules[0]
            .locations
            .clear();
        assert!(runtime.install(invalid).is_err());
        assert_eq!(before, fs::read(&path).unwrap());
        runtime.clone().disable_all().unwrap();
        let (runtime, warning) = Runtime::load(path);
        assert!(warning.is_none());
        let config = runtime.snapshot();
        assert!(!config.active(Kind::Breakpoint));
        assert!(!config.active(Kind::Recording));
        assert_eq!(config.group(Kind::Block).rules.len(), 1);
        assert!(config.group(Kind::Recording).rules[0].enabled);
    }

    #[test]
    fn four_group_exports_preserve_rules_and_migrate_disabled() {
        let legacy = serde_json::json!({"groups": &setup().groups[..4]});
        let imported = Config::imported(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(imported.group(Kind::Breakpoint).rules.len(), 1);
        assert!(!imported.active(Kind::Breakpoint));
        assert!(imported.group(Kind::Block).rules.is_empty());
        assert!(imported.group(Kind::Recording).rules.is_empty());
        let invalid = serde_json::json!({"groups": &setup().groups[..5]});
        assert!(Config::imported(&serde_json::to_vec(&invalid).unwrap()).is_err());
    }

    #[test]
    fn reloading_rebuilds_compiled_rules_and_keeps_their_order() {
        use crate::rules::rewrite::Mode;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy-rules.json");
        let (runtime, _) = Runtime::load(path.clone());
        let uri = "https://api.test/orders".parse().unwrap();
        let mut config = Config::default();
        let group = config.group_mut(Kind::Rewrite);
        group.enabled = true;
        let mut rule = Rule::new(Kind::Rewrite, Some(&uri));
        let Action::Rewrite(ops) = &mut rule.action else {
            unreachable!()
        };
        let op = &mut ops[0];
        op.key = "x-test".into();
        op.mode = Mode::Replace;
        op.regex = true;
        op.find = "zone-([0-9]+)".into();
        op.value = "dev-$1".into();
        let mut second = op.clone();
        second.find = "dev-".into();
        second.value = "local-".into();
        ops.push(second);
        group.rules.push(rule);
        runtime.install(config).unwrap();
        let (reopened, warning) = Runtime::load(path);
        assert!(warning.is_none());
        let mut msg = crate::breakpoints::Message {
            method: http::Method::GET,
            uri: uri.clone(),
            headers: http::HeaderMap::new(),
            body: None,
            status: None,
        };
        msg.headers.insert("x-test", "zone-42".parse().unwrap());
        for op in reopened.snapshot().rewrites(&uri, false) {
            assert!(op.apply(&mut msg).unwrap());
        }
        assert_eq!(msg.headers["x-test"], "local-42");
    }

    #[test]
    fn damaged_or_unknown_versions_are_never_activated_or_silently_overwritten() {
        let future = serde_json::to_vec(&Saved {
            version: VERSION + 1,
            config: setup(),
        })
        .unwrap();
        for damaged in [b"{".to_vec(), future] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("proxy-rules.json");
            fs::write(&path, &damaged).unwrap();
            let (runtime, warning) = Runtime::load(path.clone());
            assert!(warning.unwrap().contains("备份"));
            assert!(!runtime.snapshot().active(Kind::Block));
            assert_eq!(fs::read(&path).unwrap(), damaged);
            runtime.install(setup()).unwrap();
            let backup = temp
                .path()
                .read_dir()
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|p| p != &path)
                .unwrap();
            assert_eq!(fs::read(backup).unwrap(), damaged);
            assert!(Runtime::load(path).0.snapshot().active(Kind::Block));
        }
    }

    #[test]
    fn external_changes_prevent_overwrite_but_cannot_prevent_disable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("proxy-rules.json");
        let (runtime, _) = Runtime::load(path.clone());
        runtime.install(setup()).unwrap();
        fs::write(&path, "another instance").unwrap();
        let mut next = setup();
        next.group_mut(Kind::Block).enabled = false;
        assert!(runtime.install(next).is_err());
        assert!(runtime.snapshot().active(Kind::Block));
        assert!(runtime.disable_all().is_err());
        assert!(!runtime.snapshot().active(Kind::Block));
        assert!(!runtime.snapshot().active(Kind::Breakpoint));
        assert_eq!(fs::read(path).unwrap(), b"another instance");
    }
}
