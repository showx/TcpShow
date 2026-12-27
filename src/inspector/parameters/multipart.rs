//! Read only complete MIME parts. Never use a client-supplied filename as a path.
use super::{headers, Field, List, MAX_FIELDS};
use crate::inspector::payload;
use percent_encoding::percent_decode_str;

fn parameter(line: &str, wanted: &str) -> Option<String> {
    let (_, mut rest) = line.split_once(';')?;
    while !rest.is_empty() {
        let (key, tail) = rest.split_once('=')?;
        let tail = tail.trim_start();
        let mut value = String::new();
        if let Some(quoted) = tail.strip_prefix('"') {
            let mut chars = quoted.chars();
            loop {
                match chars.next()? {
                    '\\' => value.push(chars.next()?),
                    '"' => break,
                    c => value.push(c),
                }
            }
            let next = chars.as_str().trim_start();
            rest = if next.is_empty() {
                ""
            } else {
                next.strip_prefix(';')?
            };
        } else {
            let (raw, next) = tail.split_once(';').unwrap_or((tail, ""));
            value.push_str(raw.trim());
            rest = next;
        }
        if key.trim().eq_ignore_ascii_case(wanted) {
            return Some(value);
        }
    }
    None
}

fn field(part: &[u8]) -> Option<Field> {
    let offset = part[..part.len().min(16 * 1024)]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&part[..offset]).ok()?;
    let bytes = &part[offset + 4..];
    let get = |wanted: &str| {
        head.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case(wanted).then(|| v.trim())
        })
    };
    let disposition = get("content-disposition")?;
    if !disposition
        .split(';')
        .next()?
        .trim()
        .eq_ignore_ascii_case("form-data")
    {
        return None;
    }
    let name = parameter(disposition, "name")?;
    let file = parameter(disposition, "filename*")
        .and_then(|raw| {
            let mut fields = raw.splitn(3, '\'');
            if !fields.next()?.eq_ignore_ascii_case("utf-8") {
                return None;
            }
            fields.next()?;
            Some(
                percent_decode_str(fields.next()?)
                    .decode_utf8_lossy()
                    .into_owned(),
            )
        })
        .or_else(|| parameter(disposition, "filename"));
    let (source, value) = if let Some(filename) = file {
        let mime = get("content-type").unwrap_or("application/octet-stream");
        (
            "文件",
            format!("{filename}  ·  {mime}  ·  {} B", bytes.len()),
        )
    } else if let Some(value) = std::str::from_utf8(bytes)
        .ok()
        .filter(|_| !bytes.contains(&0))
    {
        ("表单", value.to_owned())
    } else {
        ("表单", format!("二进制 · {} B", bytes.len()))
    };
    Some(Field {
        source,
        name,
        value: Some(value),
        attributes: String::new(),
    })
}

pub(super) fn append(list: &mut List, head: &str, body: &[u8]) {
    let Some(mime) = headers(head, "content-type").find(|v| {
        v.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("multipart/form-data")
    }) else {
        return;
    };
    let Some(boundary) = parameter(mime, "boundary").filter(|s| {
        !s.is_empty() && s.len() <= 70 && s.is_ascii() && !s.chars().any(char::is_control)
    }) else {
        list.note.push_str("缺少有效的 Multipart 边界。");
        return;
    };
    let data = match payload::decode(head, body, false) {
        Ok(d) => d,
        Err(e) => {
            list.note.push_str(e);
            return;
        }
    };
    let pattern = format!(
        r"(?-u)(?:\A|\r\n)--{}(--)?[ \t]*(?:\r\n|\z)",
        regex::escape(&boundary)
    );
    let Ok(markers) = regex::bytes::Regex::new(&pattern) else {
        return;
    };
    let mut start = None;
    let mut invalid = 0;
    let mut closed = false;
    for (i, cap) in markers.captures_iter(&data).enumerate() {
        if i > MAX_FIELDS || list.rows.len() >= MAX_FIELDS {
            list.note.push_str("表单字段超过显示上限。");
            return;
        }
        let marker = cap.get(0).unwrap();
        if let Some(at) = start {
            if let Some(f) = field(&data[at..marker.start()]) {
                list.rows.push(f);
            } else {
                invalid += 1;
            }
        }
        if cap.get(1).is_some() {
            closed = true;
            break;
        }
        start = Some(marker.end());
    }
    if !closed {
        list.note
            .push_str("Multipart 缺少结束边界，只展示已完整捕获的字段。");
    }
    if invalid > 0 {
        list.note
            .push_str(&format!("有 {invalid} 个分段无法解析。"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const HEAD: &str =
        "POST / HTTP/1.1\r\nContent-Type: multipart/form-data; boundary=\"xyz\"\r\n\r\n";
    #[test]
    fn preserves_duplicates_and_quoted_filenames_without_file_payload() {
        let data=b"--xyz\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\na+b\r\n--xyz\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\n\r\n--xyz\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"a;b.bin\"\r\n\r\n\x00\xff\r\n--xyz--\r\n";
        let mut list = List::default();
        append(&mut list, HEAD, data);
        assert_eq!(list.rows.len(), 3);
        assert_eq!(list.rows[0].value.as_deref(), Some("a+b"));
        assert_eq!(list.rows[1].value.as_deref(), Some(""));
        assert_eq!(
            list.rows[2].value.as_deref(),
            Some("a;b.bin  ·  application/octet-stream  ·  2 B")
        );
        assert!(list.note.is_empty());
    }
    #[test]
    fn truncated_and_false_boundaries_never_complete_a_field() {
        let mut list = List::default();
        append(
            &mut list,
            HEAD,
            b"--xyz\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\nab\r\n--xyzmore\r\n",
        );
        assert!(list.rows.is_empty());
        assert!(!list.note.is_empty());
    }
}
