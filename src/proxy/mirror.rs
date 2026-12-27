//! Tee matched responses on their way to the client. The capture preview,
//! recording policy and mirror have independent lifetimes and byte limits.
mod destination;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use http::{header, Method, Response, StatusCode, Uri};
use http_body::Body;
use http_body_util::BodyExt;
use parking_lot::Mutex;

use super::OutBody;
use crate::rules::location::Location;
use destination::Directory;

pub(crate) const FOLDER: &str = "TcpShow-Mirror";
pub(crate) const MAX_LOCATIONS: usize = 64;
const MAX_JOBS: usize = 8;
const LIMIT: u64 = 512 * 1024 * 1024;

#[derive(Default, Clone)]
pub(crate) struct Mirror(Arc<Mutex<State>>);

#[derive(Default, Clone)]
pub(crate) struct Report {
    pub pending: usize,
    pub saved: u64,
    pub failed: u64,
    pub bytes: u64,
    pub last_file: Option<PathBuf>,
    pub error: Option<String>,
}

struct Settings {
    root: Directory,
    locations: Vec<Location>,
}

// A slow decoder may finish after a more recent response for the same URL.
// Keep a per-path publication lock only while there are competing jobs.
type Publication = Mutex<Option<Instant>>;

#[derive(Default)]
struct State {
    settings: Option<Arc<Settings>>,
    report: Report,
    publications: HashMap<PathBuf, Weak<Publication>>,
}

impl Report {
    fn fail(&mut self, error: impl Into<String>) {
        self.failed += 1;
        self.error = Some(error.into());
    }
}

impl Mirror {
    pub(crate) fn active(&self) -> bool {
        self.0.lock().settings.is_some()
    }

    pub(crate) fn report(&self) -> Report {
        self.0.lock().report.clone()
    }

    pub(crate) fn enable(&self, directory: &Path, locations: &[Location]) -> Result<()> {
        ensure!(directory.is_absolute(), "请选择镜像目录");
        ensure!(
            (1..=MAX_LOCATIONS).contains(&locations.len()),
            "请选择匹配位置"
        );
        for location in locations {
            location.validate().map_err(anyhow::Error::msg)?;
        }
        let root = Directory::open(directory).context("无法创建镜像目录，请选择可写的普通目录")?;
        self.0.lock().settings = Some(Arc::new(Settings {
            root,
            locations: locations.to_vec(),
        }));
        Ok(())
    }

    pub(crate) fn disable(&self) {
        self.0.lock().settings = None;
    }

    pub(super) fn wrap(
        &self,
        uri: &Uri,
        method: &Method,
        response: Response<OutBody>,
    ) -> Response<OutBody> {
        let Some(settings) = self.0.lock().settings.clone() else {
            return response;
        };
        if method == Method::HEAD
            || method == Method::CONNECT
            || response.status().is_informational()
            || matches!(
                response.status(),
                StatusCode::NO_CONTENT
                    | StatusCode::RESET_CONTENT
                    | StatusCode::NOT_MODIFIED
                    | StatusCode::PARTIAL_CONTENT
            )
            || response.headers().contains_key(header::CONTENT_RANGE)
            || response.body().is_end_stream()
            || response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/event-stream"))
            || !settings
                .locations
                .iter()
                .any(|location| location.matches(uri))
        {
            return response;
        }
        let expected = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .or_else(|| response.body().size_hint().exact());
        if expected.is_some_and(|n| n > LIMIT) {
            self.0.lock().report.fail("单个响应超过 512 MiB，已跳过");
            return response;
        }
        let coding = match stream::Coding::parse(response.headers()) {
            Ok(coding) => coding,
            Err(error) => {
                self.0.lock().report.fail(error);
                return response;
            }
        };
        let relative = match destination::relative_path(uri) {
            Ok(path) => path,
            Err(error) => {
                self.0.lock().report.fail(error.to_string());
                return response;
            }
        };
        let path = settings.root.path.join(&relative);
        let publication = {
            let mut state = self.0.lock();
            if state.report.pending >= MAX_JOBS {
                state.report.fail("镜像写入繁忙，已跳过此响应");
                return response;
            }
            state.report.pending += 1;
            state
                .publications
                .retain(|_, value| value.strong_count() > 0);
            let slot = state.publications.entry(path.clone()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let publication = Arc::new(Publication::default());
                *slot = Arc::downgrade(&publication);
                publication
            })
        };
        let mirror = self.clone();
        response.map(|body| {
            let (tee, input) = stream::Tee::new(body, expected);
            tokio::task::spawn_blocking(move || {
                let result = save(&settings.root, &relative, &publication, coding, input);
                let mut state = mirror.0.lock();
                state.report.pending -= 1;
                match result {
                    Ok(Some(bytes)) => {
                        state.report.saved += 1;
                        state.report.bytes += bytes;
                        state.report.last_file = Some(path);
                    }
                    Ok(None) => {}
                    Err(error) => state.report.fail(format!("{error:#}")),
                }
            });
            tee.boxed()
        })
    }
}

fn save(
    root: &Directory,
    relative: &Path,
    publication: &Publication,
    coding: stream::Coding,
    input: stream::Input,
) -> Result<Option<u64>> {
    let mut staging = root.stage(relative).context("无法创建镜像临时文件")?;
    let (bytes, completed) = input
        .decode(coding, staging.file())
        .context("读取、解压或写入镜像失败")?;
    if bytes == 0 {
        return Ok(None);
    }
    let mut latest = publication.lock();
    if latest.is_some_and(|previous| previous > completed) {
        return Ok(None);
    }
    staging.publish().context("无法替换镜像文件")?;
    *latest = Some(completed);
    Ok(Some(bytes))
}
