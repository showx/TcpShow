//! Nu Html Checker is run as an offline CLI. The response only crosses a
//! private stdin pipe. Never pass a request URL, a file path from a response,
//! or any options supplied by a server to the validator.
use super::{Issue, Kind};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::File,
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const SHA256: &str = "8698214009140805a6eecaebd0f978489814c7c7def7948fcbfa7fa4913c089b";
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
static RUNNING: Mutex<()> = Mutex::new(());

fn jar() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let parent = exe.parent().context("程序路径无效")?;
    let mut candidates = vec![
        parent.join("../Resources/validator/vnu.jar"),
        parent.join("build/validator/vnu.jar"),
        parent.join("TcpShow.app/Contents/Resources/validator/vnu.jar"),
    ];
    if parent
        .ancestors()
        .take(3)
        .any(|p| p.file_name().is_some_and(|s| s == "target"))
    {
        candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build/validator/vnu.jar"));
    }
    let path=candidates.into_iter().find(|p|p.is_file()).context("找不到 Nu Html Checker。请使用完整的 TcpShow.app，源码运行可先执行 scripts/prepare-validator.sh。")?;
    let file = File::open(&path)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file.take(40 * 1024 * 1024), &mut hash)?;
    ensure!(
        format!("{:x}", hash.finalize()) == SHA256,
        "校验器版本不匹配或文件损坏，请重新安装 Nu Html Checker。"
    );
    Ok(path)
}

fn java() -> Result<PathBuf> {
    let exe = if cfg!(windows) { "java.exe" } else { "java" };
    if let Some(path) = env::var_os("JAVA_HOME")
        .map(|p| PathBuf::from(p).join("bin").join(exe))
        .filter(|p| p.is_file())
    {
        return Ok(path);
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("/usr/libexec/java_home")
            .args(["-F", "-v", "17+"])
            .output()
        {
            let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).join("bin/java");
            if out.status.success() && path.is_file() {
                return Ok(path);
            }
        }
        for home in [
            "/opt/homebrew/opt/openjdk",
            "/usr/local/opt/openjdk",
            "/Applications/Android Studio.app/Contents/jbr/Contents/Home",
        ] {
            let path = PathBuf::from(home).join("bin/java");
            if path.is_file() {
                return Ok(path);
            }
        }
        bail!("HTML、CSS 和 SVG 校验需要本机 Java 17 或以上版本，可通过 JAVA_HOME 指定。")
    }
    #[cfg(not(target_os = "macos"))]
    Ok(PathBuf::from(exe))
}

#[derive(Deserialize)]
struct Output {
    messages: Vec<Message>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    #[serde(rename = "type")]
    kind: String,
    sub_type: Option<String>,
    first_line: Option<usize>,
    first_column: Option<usize>,
    last_line: Option<usize>,
    last_column: Option<usize>,
    message: String,
}

fn parse(bytes: &[u8]) -> Result<Vec<Issue>> {
    let out: Output =
        serde_json::from_slice(bytes).context("无法读取 Nu Html Checker 的校验结果")?;
    let mut issues = Vec::new();
    for m in out.messages {
        let line = m.first_line.or(m.last_line).unwrap_or(1).max(1);
        let column = m.first_column.or(m.last_column).unwrap_or(1).max(1);
        let warning = m.kind == "info" && m.sub_type.as_deref() == Some("warning");
        if m.kind == "info" && !warning {
            continue;
        }
        issues.push(if warning {
            Issue::warning(line, column, m.message)
        } else {
            Issue::error(line, column, m.message)
        });
        if issues.len() >= 100 {
            break;
        }
    }
    Ok(issues)
}

pub(super) fn check(text: &str, kind: Kind, cancel: &AtomicBool) -> Result<Vec<Issue>> {
    let format = match kind {
        Kind::Html => "--html",
        Kind::Css => "--css",
        Kind::Svg => "--svg",
        _ => bail!("校验类型无效"),
    };
    // Serialise JVM starts. Switching rows cancels both queued and running jobs.
    let _permit = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    ensure!(!cancel.load(Ordering::Relaxed), "已取消校验");
    let path = jar()?;
    let mut child = Command::new(java()?)
        .env_remove("JAVA_TOOL_OPTIONS")
        .env_remove("_JAVA_OPTIONS")
        .env_remove("JDK_JAVA_OPTIONS")
        .args([
            "-Xmx192m",
            "-Djava.awt.headless=true",
            "-Dfile.encoding=UTF-8",
            "-Duser.language=en",
            "-Djavax.xml.accessExternalDTD=",
            "-Djavax.xml.accessExternalSchema=",
            "-Djavax.xml.accessExternalStylesheet=",
            "-XX:-UsePerfData",
            "-jar",
        ])
        .arg(path)
        .args([
            "--stdout",
            "--format",
            "json",
            "--exit-zero-always",
            "--no-langdetect",
            format,
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("无法启动 Nu Html Checker，请检查 Java 17 或以上版本")?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let started = Instant::now();
    thread::scope(|scope| -> Result<Vec<Issue>> {
        let send = scope.spawn(move || stdin.write_all(text.as_bytes()));
        let receive = scope.spawn(move || {
            let mut out = Vec::new();
            stdout
                .take(MAX_OUTPUT + 1)
                .read_to_end(&mut out)
                .map(|_| out)
        });
        loop {
            if cancel.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(20) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("校验已取消或超过 20 秒");
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    ensure!(
                        status.success(),
                        "Nu Html Checker 未正常完成。请检查 Java 版本或减小响应大小。"
                    );
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(30)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error.into());
                }
            }
        }
        send.join().map_err(|_| anyhow::anyhow!("校验输入中断"))??;
        let out = receive
            .join()
            .map_err(|_| anyhow::anyhow!("校验输出中断"))??;
        ensure!(
            out.len() as u64 <= MAX_OUTPUT,
            "校验结果超过 4 MiB，请先处理大量重复错误"
        );
        parse(&out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_nu_locations_and_does_not_lose_warning_severity() {
        let out=parse(br#"{"messages":[{"type":"info","message":"hint"},{"type":"info","subType":"warning","lastLine":3,"firstColumn":5,"message":"warn"},{"type":"error","firstLine":5,"lastLine":6,"lastColumn":7,"message":"bad"}]}"#).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].line, out[0].column), (3, 5));
        assert_eq!((out[1].line, out[1].column), (5, 7));
        assert!(parse(b"{}").is_err());
    }

    #[test]
    #[ignore = "requires scripts/prepare-validator.sh and a Java 17+ runtime"]
    fn pinned_checker_runs_locally() {
        let cancel = AtomicBool::new(false);
        for (kind, valid, invalid) in [
            (
                Kind::Html,
                "<!doctype html><html lang=en><meta charset=utf-8><title>Test</title><p>Ok",
                "<!doctype html><html lang=en><title>T</title>\n<img src=x>",
            ),
            (Kind::Css, "p { color: #fff }", "p {\n color: notacolor; }"),
            (
                Kind::Svg,
                r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
                r#"<svg xmlns="http://www.w3.org/2000/svg">
<not-a-tag/></svg>"#,
            ),
        ] {
            let valid_issues = check(valid, kind, &cancel).unwrap();
            assert!(
                valid_issues
                    .iter()
                    .all(|i| i.severity != super::super::Severity::Error),
                "{valid_issues:?}"
            );
            let errors = check(invalid, kind, &cancel).unwrap();
            assert!(
                errors
                    .iter()
                    .any(|i| i.line == 2 && i.severity == super::super::Severity::Error),
                "{errors:?}"
            );
        }
    }
}
