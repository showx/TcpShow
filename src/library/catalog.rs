//! The original requests/*.json files are the ungrouped collection. A group
//! is an ordinary subdirectory with its own namespace. Opening the library
//! never deserializes request bodies or writes/migrates existing files.
use super::*;

const SUFFIX: &str = ".collection";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Entry {
    pub group: String,
    pub name: String,
}

pub(super) fn group_label(name: &str) -> &str {
    if name.is_empty() {
        "未分组"
    } else {
        name
    }
}

fn group_path(root: &Path, name: &str) -> Result<PathBuf> {
    let _ = entry_path(root, name)?;
    ensure!(
        name.trim() == name && !matches!(name, "全部接口" | "未分组"),
        "请填写有效的分组名称"
    );
    Ok(root.join(format!("{name}{SUFFIX}")))
}

fn check_root(root: &Path) -> Result<()> {
    match root.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_dir(), "接口集合目录不可用"),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn group_dir(root: &Path, name: &str) -> Result<PathBuf> {
    check_root(root)?;
    if name.is_empty() {
        return Ok(root.to_owned());
    }
    let path = group_path(root, name)?;
    ensure!(path.symlink_metadata()?.is_dir(), "分组目录不存在或不可用");
    Ok(path)
}

fn rename(old: &Path, new: &Path) -> Result<()> {
    if old == new {
        return Ok(());
    }
    ensure!(!new.try_exists()?, "目标已存在，请换个名称");
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        use rustix::fs::{renameat_with, RenameFlags, CWD};
        renameat_with(CWD, old, CWD, new, RenameFlags::NOREPLACE)?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    fs::rename(old, new)?;
    Ok(())
}

impl Entry {
    pub fn load(&self, root: &Path) -> Result<Draft> {
        load(&group_dir(root, &self.group)?, &self.name)
    }
    pub fn save(&self, root: &Path, draft: &Draft, replace: bool) -> Result<()> {
        save(&group_dir(root, &self.group)?, &self.name, draft, replace)
    }
    fn path(&self, root: &Path) -> Result<PathBuf> {
        let path = entry_path(&group_dir(root, &self.group)?, &self.name)?;
        ensure!(path.symlink_metadata()?.is_file(), "只支持普通请求文件");
        Ok(path)
    }
    pub fn move_to(&self, root: &Path, target: &Self) -> Result<()> {
        let dest = entry_path(&group_dir(root, &target.group)?, &target.name)?;
        rename(&self.path(root)?, &dest)
    }
    pub fn remove(&self, root: &Path) -> Result<()> {
        fs::remove_file(self.path(root)?)?;
        Ok(())
    }
}

/// The run dialog snapshots files before asking the user to confirm the
/// destinations. Never reread an entry between approval and dispatch.
pub(super) fn read_batch(
    root: &Path,
    entries: &[&Entry],
) -> Result<Vec<crate::composer::BatchItem>> {
    ensure!(
        !entries.is_empty(),
        "没有可运行的接口。请先保存接口或调整筛选。"
    );
    ensure!(
        entries.len() <= 200,
        "一次最多运行 200 项，请先选择分组或搜索接口。"
    );
    let mut remaining = 16 * 1024 * 1024;
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let label = format!("{} / {}", group_label(&entry.group), entry.name);
        let result = (|| -> Result<Draft> {
            use std::io::Read;
            let file = fs::File::open(entry.path(root)?)?;
            let mut raw = Vec::new();
            file.take(remaining + 1).read_to_end(&mut raw)?;
            if raw.len() as u64 > remaining {
                remaining = 0;
                bail!("集合文件合计超过 16 MiB，请缩小范围");
            }
            remaining -= raw.len() as u64;
            Ok(serde_json::from_slice(&raw)?)
        })();
        items.push((
            label,
            result.map_err(|_| "读取接口失败，请检查文件格式或缩小范围（上限 16 MiB）".to_owned()),
        ));
    }
    Ok(items)
}

#[derive(Default)]
pub(super) struct Catalog {
    pub groups: Vec<String>,
    pub entries: Vec<Entry>,
}

impl Catalog {
    pub fn read(root: &Path) -> Result<Self> {
        check_root(root)?;
        let mut groups = vec![String::new()];
        if root.try_exists()? {
            for file in fs::read_dir(root)? {
                let file = file?;
                if file.file_type()?.is_dir() {
                    if let Some(group) = file
                        .file_name()
                        .to_str()
                        .and_then(|n| n.strip_suffix(SUFFIX))
                    {
                        if group_path(root, group).is_ok() {
                            groups.push(group.to_owned());
                        }
                    }
                }
            }
        }
        groups.sort();
        let mut entries = Vec::new();
        for group in &groups {
            let names = list(&group_dir(root, group)?)?;
            entries.extend(names.into_iter().map(|name| Entry {
                group: group.clone(),
                name,
            }));
        }
        Ok(Self { groups, entries })
    }

    pub fn create(root: &Path, name: &str) -> Result<()> {
        let path = group_path(root, name)?;
        check_root(root)?;
        fs::create_dir_all(root)?;
        ensure!(!path.try_exists()?, "已有同名分组");
        fs::create_dir(path)?;
        Ok(())
    }

    pub fn rename(root: &Path, old: &str, new: &str) -> Result<()> {
        ensure!(!old.is_empty(), "未分组不能重命名");
        rename(&group_dir(root, old)?, &group_path(root, new)?)
    }

    pub fn delete_empty(root: &Path, name: &str) -> Result<()> {
        ensure!(!name.is_empty(), "不能删除未分组目录");
        fs::remove_dir(group_dir(root, name)?).context("只可删除空分组，请先移出所有请求")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_legacy_files_and_independent_group_namespaces() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let first = Entry {
            group: String::new(),
            name: "获取用户".into(),
        };
        fs::write(
            root.join("获取用户.json"),
            r#"{"method":"GET","url":"{{baseUrl}}/me","headers":"","body":""}"#,
        )?;
        assert_eq!(Catalog::read(root)?.entries, vec![first.clone()]);
        let draft = first.load(root)?;
        assert!(draft.assertions.is_empty());
        Catalog::create(root, "用户")?;
        Catalog::create(root, "订单")?;
        let grouped = Entry {
            group: "用户".into(),
            ..first.clone()
        };
        grouped.save(root, &draft, false)?;
        assert!(first.move_to(root, &grouped).is_err());
        assert_eq!(first.load(root)?, draft);
        assert!(Catalog::delete_empty(root, "用户").is_err());
        assert!(Catalog::rename(root, "用户", "订单").is_err());
        let renamed = Entry {
            group: "订单".into(),
            name: "用户信息".into(),
        };
        grouped.move_to(root, &renamed)?;
        Catalog::delete_empty(root, "用户")?;
        Catalog::rename(root, "订单", "会员")?;
        let entry = Entry {
            group: "会员".into(),
            ..renamed
        };
        assert_eq!(entry.load(root)?, draft);
        entry.remove(root)?;
        assert_eq!(Catalog::read(root)?.entries, vec![first]);
        Ok(())
    }
    #[test]
    fn saving_keeps_template_and_assertions_in_the_group() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("requests");
        let draft: Draft = serde_json::from_str(
            r#"{"method":"GET","url":"{{baseUrl}}/items","headers":"X-Key: {{key}}","body":"","assertions":[{"enabled":true,"kind":"json_equals","field":"$.items[0].id","expected":"42"}]}"#,
        )?;
        let entry = Entry {
            group: "查询接口".into(),
            name: "商品".into(),
        };
        Catalog::create(&root, &entry.group)?;
        entry.save(&root, &draft, false)?;
        assert_eq!(entry.load(&root)?, draft);
        assert_eq!(Catalog::read(&root)?.entries, vec![entry]);
        Ok(())
    }

    #[test]
    fn batch_snapshots_the_selected_files_without_rereading_changed_targets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let item = Entry {
            group: String::new(),
            name: "Item".to_string(),
        };
        let mut draft = Draft {
            url: "http://local.test/first".into(),
            ..Draft::default()
        };
        item.save(tmp.path(), &draft, false)?;
        let missing = Entry {
            name: "Missing".to_string(),
            ..item.clone()
        };
        let snapshot = read_batch(tmp.path(), &[&missing, &item])?;
        draft.url = "http://local.test/second".into();
        item.save(tmp.path(), &draft, true)?;
        assert!(snapshot[0].1.is_err());
        assert_eq!(
            snapshot[1].1.as_ref().unwrap().url,
            "http://local.test/first"
        );
        assert!(read_batch(tmp.path(), &[]).is_err());
        assert!(read_batch(tmp.path(), &[&item; 201]).is_err());
        Ok(())
    }

    #[test]
    fn invalid_group_paths_and_symlinks_are_rejected() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for invalid in ["..", "../bad", "a:b", "a/b", ".x", "未分组", ""] {
            assert!(Catalog::create(tmp.path(), invalid).is_err());
        }
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir()?;
            std::os::unix::fs::symlink(outside.path(), tmp.path().join("link.collection"))?;
            let entry = Entry {
                group: "link".into(),
                name: "x".into(),
            };
            assert!(entry.save(tmp.path(), &Draft::default(), false).is_err());
            assert!(!outside.path().join("x.json").exists());
            assert_eq!(Catalog::read(tmp.path())?.groups.len(), 1);
            let linked_root = tmp.path().join("link.collection");
            assert!(Catalog::create(&linked_root, "外部").is_err());
            assert!(Catalog::read(&linked_root).is_err());
        }
        Ok(())
    }
}
