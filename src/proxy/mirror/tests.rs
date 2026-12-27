use std::fs;
use std::io::Write;
use std::time::Duration;

use bytes::Bytes;
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use flate2::Compression;
use tempfile::tempdir;

use super::*;
use crate::proxy::tests::{client_for, spawn_origin};
use crate::proxy::{full_body, NetworkTools, Prefixed, ProxyHandle};
use crate::store::{Store, DISPLAY_CAP};

fn scope() -> [Location; 1] {
    [Location {
        host: "*.test".into(),
        path: "/assets/*".into(),
        ..Default::default()
    }]
}

fn target() -> Uri {
    "https://site.test/assets/main.js?token=secret"
        .parse()
        .unwrap()
}

async fn idle(mirror: &Mirror) -> Report {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let report = mirror.report();
            if report.pending == 0 {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mirror workers did not finish")
}

#[test]
fn paths_are_bounded_private_and_distinguish_origins_and_query_strings() {
    use destination::relative_path;
    let map = |url: &str| relative_path(&url.parse().unwrap()).unwrap();
    assert_eq!(
        map("https://SITE.test:443/assets/"),
        Path::new("site.test/https/assets/index.html")
    );
    let file = relative_path(&target()).unwrap();
    assert_eq!(file, relative_path(&target()).unwrap());
    assert!(file.starts_with("site.test/https/assets"));
    assert!(!file.to_string_lossy().contains("token"));
    assert!(!file.to_string_lossy().contains("secret"));
    assert_eq!(file.extension().unwrap(), "js");
    for other in [
        "https://site.test/assets/main.js?token=other",
        "https://site.test/assets/main.js",
        "http://site.test/assets/main.js?token=secret",
        "https://site.test:9443/assets/main.js?token=secret",
        "https://site.test/Assets/main.js?token=secret",
    ] {
        assert_ne!(file, map(other));
    }
    assert_ne!(
        map("https://site.test/"),
        map("https://site.test/index.html")
    );
    for path in ["/../leak", "/%2e%2E/leak", "/a%2fb", "/%5Cfoo", "/x%00y"] {
        assert!(relative_path(&format!("https://site.test{path}").parse().unwrap()).is_err());
    }
    let long = map(&format!(
        "https://[::1]:8080/{}/{}?id=1",
        "A".repeat(1024),
        "x".repeat(800)
    ));
    assert!(long.iter().all(|name| name.len() <= 255));
}

#[cfg(unix)]
#[test]
fn refuses_linked_roots_directories_and_targets_and_removes_staging_files() -> Result<()> {
    use std::os::unix::fs::symlink;
    let directory = tempdir()?;
    let external = tempdir()?;
    let root = directory.path().join(FOLDER);
    let mirror = Mirror::default();
    symlink(external.path(), &root)?;
    assert!(mirror.enable(directory.path(), &scope()).is_err());
    assert!(!mirror.active());
    fs::remove_file(&root)?;
    let pinned = Directory::open(directory.path())?;
    symlink(external.path(), root.join("site.test"))?;
    let relative = Path::new("site.test/data.txt");
    assert!(pinned.stage(relative).is_err());
    assert_eq!(fs::read_dir(external.path())?.count(), 0);
    fs::remove_file(root.join("site.test"))?;
    let mut staging = pinned.stage(relative)?;
    staging.file().write_all(b"new")?;
    let external_file = external.path().join("must-stay");
    fs::write(&external_file, b"old")?;
    symlink(&external_file, root.join(relative))?;
    assert!(staging.publish().is_err());
    assert_eq!(fs::read(&external_file)?, b"old");
    assert!(root.join(relative).is_symlink());
    assert_eq!(fs::read_dir(root.join("site.test"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn paused_proxy_streams_large_binary_and_updates_only_same_url() -> Result<()> {
    let origin = spawn_origin(None).await;
    let store = Arc::new(Store::new());
    store.set_recording(false);
    let proxy = ProxyHandle::start(
        "127.0.0.1:0",
        None,
        store.clone(),
        tokio::sync::watch::channel(NetworkTools::default()).1,
        Default::default(),
    )?;
    let client = client_for(proxy.addr());
    let mirror = &store.mirror;
    let directory = tempdir()?;
    let url = format!("{origin}/echo?token=secret");
    assert!(!mirror.active());
    assert!(mirror.enable(directory.path(), &[]).is_err());
    mirror.enable(directory.path(), &[Location::from_uri(&url.parse()?)])?;
    assert_eq!(
        client
            .get(format!("{origin}/ping"))
            .send()
            .await?
            .text()
            .await?,
        "pong"
    );
    let body: Vec<_> = (0..DISPLAY_CAP + 1_000_000).map(|n| n as u8).collect();
    assert_eq!(
        client
            .post(&url)
            .body(body.clone())
            .send()
            .await?
            .bytes()
            .await?,
        body
    );
    let report = idle(mirror).await;
    assert_eq!(report.saved, 1, "{:?}", report.error);
    let first = report.last_file.unwrap();
    assert_eq!(fs::read(&first)?, body);
    assert_eq!(report.bytes, body.len() as u64);
    assert_eq!(store.len(), 0);
    for address in [&url, &format!("{origin}/echo?token=other")] {
        assert_eq!(
            client
                .post(address)
                .body("next")
                .send()
                .await?
                .text()
                .await?,
            "next"
        );
        idle(mirror).await;
    }
    let second = mirror.report().last_file.unwrap();
    assert_ne!(first, second);
    assert_eq!(fs::read(&first)?, b"next");
    assert_eq!(fs::read(&second)?, b"next");
    mirror.disable();
    assert_eq!(
        client.post(&url).body("after").send().await?.text().await?,
        "after"
    );
    assert_eq!(idle(mirror).await.saved, 3);
    assert_eq!(fs::read(&first)?, b"next");
    Ok(())
}

async fn forward(mirror: &Mirror, encoding: &str, bytes: &[u8]) {
    let response = Response::builder()
        .header(header::CONTENT_ENCODING, encoding)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(full_body(Bytes::copy_from_slice(bytes)))
        .unwrap();
    let wrapped = mirror.wrap(&target(), &Method::GET, response);
    assert_eq!(wrapped.headers()[header::CONTENT_ENCODING], encoding);
    assert_eq!(
        wrapped.into_body().collect().await.unwrap().to_bytes(),
        bytes
    );
    idle(mirror).await;
}

#[tokio::test]
async fn decoding_changes_only_the_mirror_and_bad_streams_keep_the_last_complete_file() -> Result<()>
{
    let directory = tempdir()?;
    let mirror = Mirror::default();
    mirror.enable(directory.path(), &scope())?;
    let data = vec![42; DISPLAY_CAP + 9];
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(&data)?;
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
    zlib.write_all(&data)?;
    let mut raw = DeflateEncoder::new(Vec::new(), Compression::fast());
    raw.write_all(&data)?;
    let mut br = Vec::new();
    brotli::CompressorWriter::new(&mut br, 4096, 3, 18).write_all(&data)?;
    for (coding, bytes) in [
        ("gzip", gzip.finish()?),
        ("deflate", zlib.finish()?),
        ("deflate", raw.finish()?),
        ("br", br),
    ] {
        let before = mirror.report();
        forward(&mirror, coding, &bytes).await;
        let report = mirror.report();
        assert_eq!(
            report.saved,
            before.saved + 1,
            "{coding} {:?}",
            report.error
        );
        let path = report.last_file.unwrap();
        assert_eq!(fs::read(&path)?, data);
        forward(&mirror, coding, &bytes[..bytes.len() - 1]).await;
        assert_eq!(mirror.report().failed, before.failed + 1, "{coding}");
        assert_eq!(fs::read(&path)?, data);
    }
    forward(&mirror, "gzip, br", b"unrecognized").await;
    assert_eq!(mirror.report().failed, 5);
    Ok(())
}

#[tokio::test]
async fn short_reads_and_cancellation_never_publish_even_when_a_prefix_arrived() -> Result<()> {
    let directory = tempdir()?;
    let mirror = Mirror::default();
    mirror.enable(directory.path(), &scope())?;
    let body = Prefixed {
        prefix: Some(Bytes::from(vec![1; 200_000])),
        rest: full_body(Bytes::from_static(b"tail")),
    };
    let mut response = mirror.wrap(&target(), &Method::GET, Response::new(body.boxed()));
    let _ = response.body_mut().frame().await.unwrap().unwrap();
    drop(response);
    assert_eq!(idle(&mirror).await.failed, 1);
    let short = Response::builder()
        .header(header::CONTENT_LENGTH, 10)
        .body(full_body(Bytes::from_static(b"short")))?;
    let wrapped = mirror.wrap(&target(), &Method::GET, short);
    assert_eq!(
        wrapped.into_body().collect().await.unwrap().to_bytes(),
        "short"
    );
    let report = idle(&mirror).await;
    assert_eq!(report.failed, 2);
    assert_eq!(report.saved, 0);
    assert_eq!(
        fs::read_dir(directory.path().join(FOLDER).join("site.test/https/assets"))?.count(),
        0
    );
    Ok(())
}

#[tokio::test]
async fn bounded_workers_skip_nonrepresentative_bodies_and_pass_through_excess_traffic(
) -> Result<()> {
    let directory = tempdir()?;
    let mirror = Mirror::default();
    mirror.enable(directory.path(), &scope())?;
    let body = || full_body(Bytes::from_static(b"untouched"));
    for response in [
        Response::builder().status(206).body(body())?,
        Response::builder().status(304).body(body())?,
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .body(body())?,
    ] {
        drop(mirror.wrap(&target(), &Method::GET, response));
    }
    drop(mirror.wrap(&target(), &Method::HEAD, Response::new(body())));
    assert_eq!(mirror.report().pending, 0);
    let jobs: Vec<_> = (0..MAX_JOBS)
        .map(|_| mirror.wrap(&target(), &Method::GET, Response::new(body())))
        .collect();
    assert_eq!(mirror.report().pending, MAX_JOBS);
    let pass = mirror.wrap(&target(), &Method::GET, Response::new(body()));
    assert_eq!(
        pass.into_body().collect().await.unwrap().to_bytes(),
        "untouched"
    );
    assert_eq!(mirror.report().failed, 1);
    drop(jobs);
    assert_eq!(idle(&mirror).await.failed, MAX_JOBS as u64 + 1);
    Ok(())
}
