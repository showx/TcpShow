//! Map Local and Map Remote operate on a location already chosen by the rule engine.
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use http::{header, Method, Response, Uri};
use percent_encoding::percent_decode_str;

use super::location::{valid_host, Location};

const FILE_LIMIT: u64 = 16 * 1024 * 1024;

pub fn validate_target(target: &str) -> Result<(), String> {
    destination(target).map(drop)
}

fn destination(target: &str) -> Result<Uri, String> {
    let invalid = "目标应为完整的 HTTP 或 HTTPS 地址，不能包含账号、查询参数、片段或通配符";
    if target.contains(['?', '#', '\\', '*']) {
        return Err(invalid.into());
    }
    let uri = target.parse::<Uri>().map_err(|_| invalid)?;
    let authority = uri.authority().ok_or(invalid)?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || authority.as_str().contains('@')
        || !valid_host(authority.host())
    {
        return Err(invalid.into());
    }
    let suffix = authority
        .as_str()
        .strip_prefix(authority.host())
        .ok_or(invalid)?;
    if !suffix.is_empty() {
        let port = suffix.strip_prefix(':').ok_or(invalid)?;
        if !port.bytes().all(|c| c.is_ascii_digit()) || !matches!(port.parse::<u16>(), Ok(1..)) {
            return Err("目标地址的端口应为 1 到 65535".into());
        }
    }
    Ok(uri)
}

// For "/api/*.json", map relative to "/api/", including nested directories.
// An exact file mapped to a local directory uses its last path component.
fn relative<'a>(location: &Location, path: &'a str) -> &'a str {
    let fixed = location.path.split('*').next().unwrap_or_default();
    let directory = fixed.rfind('/').map_or("/", |i| &fixed[..=i]);
    path.strip_prefix(directory)
        .unwrap_or_else(|| path.trim_start_matches('/'))
}

pub fn remote(location: &Location, target: &str, uri: &Uri) -> Result<Uri, String> {
    let base = destination(target)?;
    // Uri normalizes an omitted path to "/". The distinction matters when
    // mapping just a host (keep the whole path) versus a file to the root.
    let has_path = target
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains('/'));
    let source_directory =
        location.path.is_empty() || location.path.contains('*') || location.path.ends_with('/');
    let mut path = if !has_path {
        uri.path().to_owned()
    } else if source_directory && base.path().ends_with('/') {
        format!("{}{}", base.path(), relative(location, uri.path()))
    } else {
        base.path().to_owned()
    };
    if let Some(query) = uri.query() {
        path.push('?');
        path.push_str(query);
    }
    let mut parts = base.into_parts();
    parts.path_and_query = Some(path.parse().map_err(|_| "映射后的路径无效")?);
    Uri::from_parts(parts).map_err(|_| "映射后的地址无效".into())
}

pub async fn local(
    location: &Location,
    file: &Path,
    uri: &Uri,
    method: &Method,
) -> Result<Option<Response<Bytes>>, String> {
    if !file.is_absolute() {
        return Err("请选择本地文件或目录的绝对路径".into());
    }
    let root = file.to_owned();
    let suffix = relative(location, uri.path()).to_owned();
    let head = method == Method::HEAD;
    let result = tokio::task::spawn_blocking(move || read_local(&root, &suffix, head))
        .await
        .map_err(|_| "无法启动本地映射任务")?;
    match result {
        Ok(response) => Ok(Some(response)),
        // A missing file is a cache miss, not a synthetic 404.
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(format!("读取本地映射失败 · {err}")),
    }
}

fn read_local(root: &Path, suffix: &str, head: bool) -> io::Result<Response<Bytes>> {
    let kind = root.symlink_metadata()?.file_type();
    let relative = if kind.is_dir() {
        local_path(suffix)?
    } else if kind.is_file() {
        PathBuf::new()
    } else {
        return Err(io::Error::other("请直接选择普通文件或目录，不支持符号链接"));
    };
    let file = open_file(root, &relative)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("只能映射普通文件"));
    }
    if metadata.len() > FILE_LIMIT {
        return Err(io::Error::other("映射文件不能超过 16 MiB"));
    }
    let mut data = Vec::new();
    if !head {
        file.take(FILE_LIMIT + 1).read_to_end(&mut data)?;
        if data.len() as u64 > FILE_LIMIT {
            return Err(io::Error::other("映射文件不能超过 16 MiB"));
        }
    }
    let length = if head {
        metadata.len()
    } else {
        data.len() as u64
    };
    let name = if relative.as_os_str().is_empty() {
        root
    } else {
        &relative
    };
    let mime = mime_guess2::from_path(name)
        .first_raw()
        .unwrap_or("application/octet-stream");
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Bytes::from(data))
        .map_err(io::Error::other)
}

fn local_path(suffix: &str) -> io::Result<PathBuf> {
    let mut path = PathBuf::new();
    for part in suffix.split('/').filter(|s| !s.is_empty()) {
        let name = percent_decode_str(part)
            .decode_utf8()
            .map_err(|_| io::Error::other("无法解码本地映射路径"))?;
        if matches!(name.as_ref(), "." | "..")
            || name.contains(['/', '\\', ':', '\0'])
            || name.chars().any(char::is_control)
        {
            return Err(io::Error::other("本地映射路径无效"));
        }
        path.push(name.as_ref());
    }
    if suffix.is_empty() || suffix.ends_with('/') {
        path.push("index.html");
    }
    Ok(path)
}

// Pin the selected directory and open each component relative to its parent
// descriptor. A concurrent symlink swap cannot redirect the final file open.
#[cfg(unix)]
fn open_file(root: &Path, relative: &Path) -> io::Result<File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let mut fd = open(root, flags, Mode::empty())?;
    for part in relative {
        fd = openat(&fd, part, flags, Mode::empty())?;
    }
    Ok(fd.into())
}

#[cfg(not(unix))]
fn open_file(root: &Path, relative: &Path) -> io::Result<File> {
    let root = root.canonicalize()?;
    let mut file = root.clone();
    for part in relative {
        file.push(part);
        if file.symlink_metadata()?.is_symlink() {
            return Err(io::Error::other("本地映射不支持符号链接"));
        }
    }
    let file = file.canonicalize()?;
    if !file.starts_with(root) {
        return Err(io::Error::other("文件不在映射目录中"));
    }
    File::open(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn maps_files_directories_and_origins_preserving_wire_query() {
        let uri: Uri = "https://api.example.test/p/data/a%20b.json?id=1&id=2+3&flag&q=%2F"
            .parse()
            .unwrap();
        let mut location = Location::from_uri(&uri);
        let map = |rule: &Location, target| remote(rule, target, &uri).unwrap().to_string();
        assert_eq!(
            map(&location, "http://[::1]:8080"),
            "http://[::1]:8080/p/data/a%20b.json?id=1&id=2+3&flag&q=%2F"
        );
        assert_eq!(
            map(&location, "http://dev/"),
            "http://dev/?id=1&id=2+3&flag&q=%2F"
        );
        assert_eq!(
            map(&location, "https://dev/test.json"),
            "https://dev/test.json?id=1&id=2+3&flag&q=%2F"
        );
        for path in ["/p/", "/p/*", "/p/*.json"] {
            location.path = path.into();
            assert_eq!(
                map(&location, "http://dev/v2/"),
                "http://dev/v2/data/a%20b.json?id=1&id=2+3&flag&q=%2F"
            );
        }
    }

    #[test]
    fn rejects_invalid_destinations() {
        for value in [
            "",
            "/relative",
            "ftp://dev",
            "https://",
            "http://abc:0",
            "http://abc:65536",
            "http://abc:",
            "http://host:bad",
            "https://a@b/",
            "https://*.test/",
            "https://a/b?a",
            "http://test/#f",
        ] {
            assert!(validate_target(value).is_err(), "{value}");
        }
    }

    #[tokio::test]
    async fn maps_files_directories_head_and_cache_misses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let subdir = root.join("nested");
        fs::create_dir(&subdir).unwrap();
        let file = subdir.join("a b+c.json");
        fs::write(&file, b"{}").unwrap();
        let uri: Uri = "https://example.test/api/nested/a%20b+c.json?ignored=1"
            .parse()
            .unwrap();
        let mut rule = Location::from_uri(&uri);
        let direct = local(&rule, &file, &uri, &Method::POST)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(direct.body(), "{}");
        assert_eq!(direct.headers()[header::CONTENT_TYPE], "application/json");
        rule.path = "/api/*".into();
        let head = local(&rule, root, &uri, &Method::HEAD)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "2");
        assert!(head.body().is_empty());
        fs::write(&file, b"[]").unwrap();
        let hit = local(&rule, root, &uri, &Method::GET)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hit.body(), "[]");
        fs::remove_file(&file).unwrap();
        assert!(local(&rule, root, &uri, &Method::GET)
            .await
            .unwrap()
            .is_none());
        let large = File::create(&file).unwrap();
        large.set_len(FILE_LIMIT + 1).unwrap();
        assert!(local(&rule, root, &uri, &Method::GET).await.is_err());
    }

    #[test]
    fn rejects_dot_segments_and_encoded_separators() {
        for path in ["..", "a/../b", "a/%2E%2e/b", "a%2Fb", "%5c", "a%00b", "C:"] {
            assert!(local_path(path).is_err(), "{path}");
        }
        assert_eq!(local_path("").unwrap(), Path::new("index.html"));
        assert_eq!(local_path("a/").unwrap(), Path::new("a/index.html"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_directory_and_leaf_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mapped");
        fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("text"), b"contents").unwrap();
        symlink(&outside, root.join("linked")).unwrap();
        symlink(outside.join("text"), root.join("text")).unwrap();
        for path in ["/linked/text", "/text"] {
            let uri: Uri = format!("http://dev{path}").parse().unwrap();
            let mut rule = Location::from_uri(&uri);
            rule.path = "/*".into();
            assert!(local(&rule, &root, &uri, &Method::GET).await.is_err());
        }
    }
}
