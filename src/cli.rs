//! Run offline commands before starting eframe, opening listeners, or loading
//! signing keys. Command output is separate from human-readable diagnostics.
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};

use crate::{ca::Ca, charles, export, filter::Query};

const HELP: &str = "TcpShow 离线工具

  TcpShow convert <输入文件> <输出文件> [--filter <筛选条件>]
  TcpShow validate <本地文件>
  TcpShow ssl export <输出文件>
  TcpShow ssl export - [pem|crt]
  TcpShow --help

输入支持 .tcpshow、HAR 1.2 和 Charles 会话，按输出后缀选择格式。
Charles 支持 .chlz、.chlsj、.chlsx/.xml、.trace 和 .chls，保留敏感内容。
旧版 .chls 导出依赖本机 Charles，其他读写均可独立完成。
.tcpshow 保留抓包内容，文件未加密。建议妥善保管。
.har 仅含 HTTP(S) 元数据。.csv 和 .json 为会话摘要，含 TCP 和 UDP。
元数据和摘要省略查询参数、正文及凭据值，分享前请检查域名与路径。
筛选语法与会话列表一致，例如 --filter \"method:GET status:2xx\"。
validate 本机校验 HTML、CSS、SVG、RSS、Atom、JSON 或 XML，输出 JSON 报告。
ssl export 仅导出现有的公开根证书，.pem 为 PEM 文本，.crt 和 .der 为 DER 二进制。
使用 - 写入标准输出，默认 PEM。所有命令均拒绝覆盖现有文件。";

pub(crate) fn dispatch() -> Option<i32> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let first = args.first()?.to_string_lossy();
    // Launch Services may supply process serial numbers and defaults.
    if first.starts_with("-psn_") || first.starts_with("-NS") || first.starts_with("-Apple") {
        return None;
    }
    let command = match Command::parse(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("TcpShow · {e}\n\n{HELP}");
            return Some(2);
        }
    };
    let result = match command {
        Command::Help => writeln!(io::stdout().lock(), "{HELP}").map_err(Into::into),
        Command::Validate(input) => crate::inspector::validate_file(input, io::stdout().lock()),
        Command::Convert(input, output, filter) => {
            convert(input, output, filter).map(|(count, total)| {
                eprintln!("已转换 {count} / {total} 条会话");
            })
        }
        Command::Certificate(output, pem) => dirs::config_dir()
            .context("找不到配置目录")
            .and_then(|base| certificate(&base.join("TcpShow"), output, pem, io::stdout().lock())),
    };
    Some(match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("TcpShow · {err:#}");
            1
        }
    })
}

#[derive(Debug)]
enum Command<'a> {
    Help,
    Validate(&'a Path),
    Convert(&'a Path, &'a Path, &'a str),
    Certificate(Option<&'a Path>, bool),
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

impl<'a> Command<'a> {
    fn parse(args: &'a [OsString]) -> Result<Self> {
        let help = |s: &OsString| s == "--help" || s == "-h";
        match args {
            [arg] if help(arg) || arg == "help" => Ok(Self::Help),
            [cmd, arg] if (cmd == "convert" || cmd == "ssl" || cmd == "validate") && help(arg) => {
                Ok(Self::Help)
            }
            [cmd, sub, arg] if cmd == "ssl" && sub == "export" && help(arg) => Ok(Self::Help),
            [cmd, input] if cmd == "validate" => Ok(Self::Validate(input.as_ref())),
            [cmd, input, output, options @ ..] if cmd == "convert" => {
                let filter = match options {
                    [] => "",
                    [flag, value] if flag == "--filter" => {
                        value.to_str().context("筛选条件需要 UTF-8 文本")?
                    }
                    _ => bail!("convert 可选参数为 --filter <筛选条件>"),
                };
                Query::parse(filter).map_err(anyhow::Error::msg)?;
                Ok(Self::Convert(input.as_ref(), output.as_ref(), filter))
            }
            [cmd, sub, output, options @ ..] if cmd == "ssl" && sub == "export" => {
                let dest = (output != "-").then(|| Path::new(output));
                let kind = match (dest, options) {
                    (Some(path), []) => extension(path),
                    (None, []) => "pem".into(),
                    (None, [kind]) => kind.to_string_lossy().to_ascii_lowercase(),
                    _ => bail!("导出证书的文件格式由后缀决定"),
                };
                match kind.as_str() {
                    "pem" => Ok(Self::Certificate(dest, true)),
                    "crt" | "der" => Ok(Self::Certificate(dest, false)),
                    _ => bail!("公开根证书支持 .pem、.crt 或 .der"),
                }
            }
            _ => bail!("命令或参数无效"),
        }
    }
}

// Stage in the destination directory. Public CLI commands never replace an
// existing destination, including one created after the conversion began.
fn create_new<T>(out: &Path, write: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    ensure!(!out.try_exists()?, "输出文件已存在，请换个文件名");
    let temp =
        tempfile::NamedTempFile::new_in(out.parent().context("输出位置无效")?)?.into_temp_path();
    let result = write(&temp)?;
    temp.persist_noclobber(out)
        .context("无法创建输出文件，请检查名称和目录权限")?;
    Ok(result)
}

fn convert(input: &Path, output: &Path, filter: &str) -> Result<(usize, usize)> {
    ensure!(
        input.metadata().context("无法读取输入文件")?.is_file(),
        "请选择普通会话文件"
    );
    let store = charles::open(input)?;
    let ids: Vec<_> = store.filtered(filter).iter().map(|s| s.id).collect();
    ensure!(!ids.is_empty(), "没有匹配的会话");
    let written = create_new(output, |temp| match extension(output).as_str() {
        "tcpshow" => store.save_archive(&ids, temp),
        "har" => export::save_har(&store, &ids, temp),
        "csv" => export::save(&store, &ids, temp, export::Format::Csv),
        "json" => export::save(&store, &ids, temp, export::Format::Json),
        ext => charles::save(
            &store,
            &ids,
            temp,
            charles::Format::parse(ext).context("不支持的输出文件后缀")?,
        ),
    })?;
    Ok((written, ids.len()))
}

fn certificate(dir: &Path, dest: Option<&Path>, pem: bool, mut stdout: impl Write) -> Result<()> {
    let der = Ca::public_der(dir)?;
    let mut bytes = Vec::new();
    // Re-encode the certificate instead of copying unrelated PEM blocks.
    if pem {
        bytes.extend_from_slice(b"-----BEGIN CERTIFICATE-----\n");
        for line in STANDARD.encode(&der).as_bytes().chunks(64) {
            bytes.extend_from_slice(line);
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(b"-----END CERTIFICATE-----\n");
    } else {
        bytes.extend_from_slice(&der);
    }
    if let Some(path) = dest {
        let mut file = tempfile::NamedTempFile::new_in(path.parent().context("输出位置无效")?)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)
            .context("无法创建证书文件，请检查名称和目录权限")?;
    } else {
        stdout.write_all(&bytes)?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
