//! The SOCKS handshake ends exactly at the destination address. Do not
//! buffer past it: a client may already have pipelined application data.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use anyhow::{bail, ensure};
use p256::elliptic_curve::{subtle::ConstantTimeEq, zeroize::Zeroizing};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Copy)]
pub(super) enum Version {
    V4,
    V4a,
    V5,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum Code {
    Success = 0,
    Failure = 1,
    Forbidden = 2,
    Network = 3,
    Host = 4,
    Refused = 5,
    Command = 7,
    Address = 8,
}

impl Version {
    pub fn name(self) -> &'static str {
        match self {
            Self::V4 => "SOCKS4",
            Self::V4a => "SOCKS4a",
            Self::V5 => "SOCKS5",
        }
    }

    pub async fn reply(
        self,
        stream: &mut TcpStream,
        code: Code,
        bound: Option<SocketAddr>,
    ) -> std::io::Result<()> {
        let addr = bound.unwrap_or_else(|| (Ipv4Addr::UNSPECIFIED, 0).into());
        let mut bytes = Vec::with_capacity(22);
        match self {
            Self::V4 | Self::V4a => {
                bytes.extend([
                    0,
                    if matches!(code, Code::Success) {
                        90
                    } else {
                        91
                    },
                ]);
                bytes.extend(addr.port().to_be_bytes());
                bytes.extend(match addr.ip() {
                    IpAddr::V4(ip) => ip.octets(),
                    IpAddr::V6(_) => [0; 4],
                });
            }
            Self::V5 => {
                bytes.extend([5, code as u8, 0]);
                append_address(&mut bytes, addr);
            }
        }
        stream.write_all(&bytes).await
    }
}

pub(super) fn append_address(bytes: &mut Vec<u8>, addr: SocketAddr) {
    match addr.ip() {
        IpAddr::V4(ip) => {
            bytes.push(1);
            bytes.extend(ip.octets());
        }
        IpAddr::V6(ip) => {
            bytes.push(4);
            bytes.extend(ip.octets());
        }
    }
    bytes.extend(addr.port().to_be_bytes());
}

// RFC 1929 credentials are scoped to one loopback listener. Keep only a
// fixed-length verifier in the running configuration. No Debug or Serialize.
#[derive(Clone)]
pub(super) struct Login(Zeroizing<[u8; 32]>);

impl Login {
    pub fn new(user: &str, password: &str) -> Result<Self, &'static str> {
        if !(1..=255).contains(&user.len()) || !(1..=255).contains(&password.len()) {
            return Err("用户名和密码各需 1 至 255 个 UTF-8 字节");
        }
        Ok(Self::from_bytes(user.as_bytes(), password.as_bytes()))
    }

    fn from_bytes(user: &[u8], password: &[u8]) -> Self {
        let bytes = Sha256::new()
            .chain_update([user.len() as u8])
            .chain_update(user)
            .chain_update([password.len() as u8])
            .chain_update(password)
            .finalize();
        Self(Zeroizing::new(bytes.into()))
    }

    async fn verify(&self, stream: &mut TcpStream) -> anyhow::Result<()> {
        async fn field(stream: &mut TcpStream) -> std::io::Result<Zeroizing<Vec<u8>>> {
            let mut value = Zeroizing::new(vec![0; stream.read_u8().await? as usize]);
            stream.read_exact(&mut value).await?;
            Ok(value)
        }

        if stream.read_u8().await? == 1 {
            let user = field(stream).await?;
            let password = field(stream).await?;
            let supplied = Self::from_bytes(&user, &password);
            if bool::from(supplied.0.as_slice().ct_eq(self.0.as_slice())) {
                stream.write_all(&[1, 0]).await?;
                return Ok(());
            }
        }
        stream.write_all(&[1, 1]).await?;
        bail!("SOCKS5 用户名或密码错误")
    }
}

#[derive(Clone, Copy)]
pub(super) enum Command {
    Connect,
    Bind,
    Associate(usize),
}

pub(super) struct Destination {
    pub command: Command,
    pub version: Version,
    pub host: String,
    pub port: u16,
}

pub(super) fn domain(field: Vec<u8>) -> anyhow::Result<String> {
    let host = String::from_utf8(field)?;
    // Keep DNS names, literal addresses and URI authorities unambiguous.
    let name = host.strip_suffix('.').unwrap_or(&host);
    ensure!(
        name.len() <= 253
            && name.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            }),
        "SOCKS 目标域名无效"
    );
    Ok(host)
}

async fn v5(stream: &mut TcpStream, config: &super::Config) -> anyhow::Result<Destination> {
    let count = stream.read_u8().await?;
    let mut methods = vec![0; count as usize];
    stream.read_exact(&mut methods).await?;
    let method = if config.login.is_some() { 2 } else { 0 };
    if !methods.contains(&method) {
        stream.write_all(&[5, 255]).await?;
        bail!("客户端未提供匹配的 SOCKS5 认证方式");
    }
    stream.write_all(&[5, method]).await?;
    if let Some(login) = &config.login {
        login.verify(stream).await?;
    }
    let mut head = [0; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 5 || head[2] != 0 {
        Version::V5.reply(stream, Code::Failure, None).await?;
        bail!("SOCKS5 请求头无效");
    }
    let command = match (head[1], config.udp) {
        (1, _) => Command::Connect,
        (2, _) if config.bind => Command::Bind,
        (3, Some(size)) => Command::Associate(size),
        _ => {
            Version::V5.reply(stream, Code::Command, None).await?;
            bail!(match head[1] {
                2 => "未启用 SOCKS BIND",
                3 => "未启用 SOCKS5 UDP 转发",
                _ => "不支持的 SOCKS5 命令",
            });
        }
    };
    let host = match head[3] {
        1 => Ipv4Addr::from(stream.read_u32().await?).to_string(),
        4 => Ipv6Addr::from(stream.read_u128().await?).to_string(),
        3 => {
            let len = stream.read_u8().await? as usize;
            let mut buf = vec![0; len];
            stream.read_exact(&mut buf).await?;
            match domain(buf) {
                Ok(host) => host,
                Err(e) => {
                    Version::V5.reply(stream, Code::Address, None).await?;
                    return Err(e);
                }
            }
        }
        _ => {
            Version::V5.reply(stream, Code::Address, None).await?;
            bail!("SOCKS5 目标地址类型未知");
        }
    };
    Ok(Destination {
        command,
        version: Version::V5,
        host,
        port: stream.read_u16().await?,
    })
}

async fn terminated(stream: &mut TcpStream) -> anyhow::Result<Vec<u8>> {
    let mut field = Vec::new();
    loop {
        match stream.read_u8().await? {
            0 => return Ok(field),
            byte if field.len() < 255 => field.push(byte),
            _ => bail!("SOCKS4 字段超长"),
        }
    }
}

async fn v4(stream: &mut TcpStream, bind: bool) -> anyhow::Result<Destination> {
    let command = match stream.read_u8().await? {
        1 => Command::Connect,
        2 if bind => Command::Bind,
        2 => bail!("未启用 SOCKS BIND"),
        _ => bail!("不支持的 SOCKS4 命令"),
    };
    let port = stream.read_u16().await?;
    let addr = stream.read_u32().await?;
    // User IDs have no authentication meaning and are never recorded.
    let _ = terminated(stream).await?;
    let (version, host) = if (1..=255).contains(&addr) {
        (Version::V4a, domain(terminated(stream).await?)?)
    } else {
        (Version::V4, Ipv4Addr::from(addr).to_string())
    };
    Ok(Destination {
        command,
        version,
        host,
        port,
    })
}

pub(super) async fn negotiate(
    stream: &mut TcpStream,
    config: &super::Config,
) -> anyhow::Result<Destination> {
    let dest = match stream.read_u8().await? {
        5 => v5(stream, config).await?,
        4 if config.login.is_some() => {
            Version::V4.reply(stream, Code::Forbidden, None).await?;
            bail!("开启登录认证后需要使用 SOCKS5");
        }
        4 => match v4(stream, config.bind).await {
            Ok(target) => target,
            Err(e) => {
                Version::V4.reply(stream, Code::Failure, None).await?;
                return Err(e);
            }
        },
        _ => bail!("请使用 SOCKS4、SOCKS4a 或 SOCKS5 客户端"),
    };
    if matches!(dest.command, Command::Connect) && dest.port == 0 {
        dest.version.reply(stream, Code::Forbidden, None).await?;
        bail!("SOCKS 目标端口不能为 0");
    }
    Ok(dest)
}
