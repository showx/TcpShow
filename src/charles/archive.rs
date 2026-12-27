use super::*;
use std::collections::BTreeMap;
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

#[derive(Default)]
struct Members {
    meta: Option<usize>,
    req: Option<usize>,
    res: Option<usize>,
}
pub(super) fn read(file: File, add: &mut Add<'_>) -> Result<()> {
    let mut archive = ZipArchive::new(file).context("Charles 压缩会话无效")?;
    ensure!(archive.len() <= MAX_SESSIONS * 6, "压缩会话条目过多");
    let mut entries = BTreeMap::<u32, Members>::new();
    for i in 0..archive.len() {
        let file = archive.by_index_raw(i)?;
        let name = file.name();
        // Files never leave memory. Only use the three members for a given id.
        let Some((id, suffix)) = name.split_once('-') else {
            continue;
        };
        let Ok(id) = id.parse::<u32>() else { continue };
        let entry = entries.entry(id).or_default();
        let slot = if suffix == "meta.json" {
            &mut entry.meta
        } else if suffix.starts_with("req.") {
            &mut entry.req
        } else if suffix.starts_with("res.") {
            &mut entry.res
        } else {
            continue;
        };
        ensure!(
            file.is_file()
                && !file.is_symlink()
                && !name.contains(['/', '\\'])
                && slot.replace(i).is_none(),
            "压缩会话含重复或无效条目"
        );
    }
    let mut remaining = LIMIT;
    let mut read = |i: usize, cap: u64| -> Result<Vec<u8>> {
        let file = archive.by_index(i)?;
        let bound = cap.min(remaining);
        ensure!(file.size() <= bound, "会话解压后超过上限");
        let expected = file.size();
        let mut bytes = Vec::new();
        file.take(bound + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == expected, "压缩会话长度不符");
        remaining -= expected;
        Ok(bytes)
    };
    for (_, item) in entries {
        let Some(i) = item.meta else {
            ensure!(item.req.is_none() && item.res.is_none(), "缺少事务元数据");
            continue;
        };
        let mut record: Record = serde_json::from_slice(&read(i, 4 * 1024 * 1024)?)?;
        if let Some(i) = item.req {
            record.request.bytes = read(i, LIMIT)?;
        }
        if let Some(i) = item.res {
            record.response.get_or_insert_default().bytes = read(i, LIMIT)?;
        }
        add(record)?;
    }
    Ok(())
}
pub(super) fn write(store: &Store, ids: &[u64], output: &mut File) -> Result<usize> {
    let mut zip = ZipWriter::new(output);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut remaining = LIMIT;
    let mut part = |name: String, bytes: &[u8]| -> Result<()> {
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .context("会话原始数据超过 128 MiB，请分批导出")?;
        zip.start_file(name, options)?;
        zip.write_all(bytes)?;
        Ok(())
    };
    let count = each(store, ids, |i, r| {
        part(format!("{i}-meta.json"), &serde_json::to_vec(&r)?)?;
        for (kind, entity) in [("req", Some(&r.request)), ("res", r.response.as_ref())] {
            if let Some(entity) = entity.filter(|p| !p.bytes.is_empty()) {
                part(format!("{i}-{kind}.bin"), &entity.bytes)?;
            }
        }
        Ok(())
    })?;
    zip.finish()?;
    Ok(count)
}
