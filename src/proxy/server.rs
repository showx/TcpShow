//! The protocol negotiated with the client is independent of the upstream
//! connection pool. Only cleartext sockets need HTTP/2 preface detection.
use super::*;
use hyper::server::conn::http2;
use hyper::service::Service;
use hyper_util::server::conn::auto;
use std::convert::Infallible;
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Clone, Copy)]
pub(super) enum Protocol {
    Plain,
    Http1,
    Http2,
}

pub(super) fn acceptor(mut config: rustls::ServerConfig) -> TlsAcceptor {
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    TlsAcceptor::from(Arc::new(config))
}

pub(super) fn negotiated<S>(tls: &tokio_rustls::server::TlsStream<S>) -> Protocol {
    match tls.get_ref().1.alpn_protocol() {
        Some(b"h2") => Protocol::Http2,
        _ => Protocol::Http1,
    }
}

pub(super) async fn serve<I, S>(io: I, protocol: Protocol, service: S) -> Result<(), DynErr>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Service<Request<Incoming>, Response = Response<OutBody>, Error = Infallible>
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    let io = TokioIo::new(io);
    match protocol {
        Protocol::Plain => {
            auto::Builder::new(TokioExecutor::new())
                .preserve_header_case(true)
                .title_case_headers(true)
                .serve_connection_with_upgrades(io, service)
                .await?;
        }
        Protocol::Http1 => {
            http1::Builder::new()
                .preserve_header_case(true)
                .title_case_headers(true)
                .serve_connection(io, service)
                .with_upgrades()
                .await?;
        }
        Protocol::Http2 => {
            http2::Builder::new(TokioExecutor::new())
                .serve_connection(io, service)
                .await?;
        }
    }
    Ok(())
}

// Hyper puts :authority in Uri. Never let a second Host field override it
// when converting a request to HTTP/1.1. RFC 9113 also permits splitting a
// Cookie across fields and requires joining them before an HTTP/1.1 hop.
pub(super) fn normalize(headers: &mut HeaderMap, uri: &Uri) -> Result<(), &'static str> {
    if !crate::rules::rewrite::valid_url(uri) {
        return Err("HTTP/2 请求缺少有效的目标地址");
    }
    let authority = uri.authority().unwrap().as_str();
    let host = HeaderValue::from_str(authority).map_err(|_| "HTTP/2 目标主机无效")?;
    headers.insert(header::HOST, host);
    if headers.get_all(header::COOKIE).iter().nth(1).is_some() {
        let mut joined = Vec::new();
        for field in headers.get_all(header::COOKIE) {
            if !joined.is_empty() {
                joined.extend_from_slice(b"; ");
            }
            joined.extend_from_slice(field.as_bytes());
        }
        let mut value = HeaderValue::from_bytes(&joined).map_err(|_| "Cookie 无效")?;
        value.set_sensitive(true);
        headers.insert(header::COOKIE, value);
    }
    Ok(())
}

// Pin the upstream socket to CONNECT. A coalesced HTTP/2 request for another
// origin must be retried on its own tunnel, never sent to the wrong server.
pub(super) fn tunnel_uri(
    req: &mut Request<Incoming>,
    authority: &http::uri::Authority,
    secure: bool,
) -> Result<(), StatusCode> {
    let scheme = if secure { "https" } else { "http" };
    if req.method() == Method::CONNECT {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.version() == http::Version::HTTP_2 {
        let default_port = if secure { 443 } else { 80 };
        let host = req
            .uri()
            .authority()
            .cloned()
            .or_else(|| req.headers().get(header::HOST)?.to_str().ok()?.parse().ok());
        if req.uri().scheme_str().is_some_and(|s| s != scheme)
            || !host.is_some_and(|h| {
                !h.as_str().contains('@')
                    && h.host().eq_ignore_ascii_case(authority.host())
                    && (h.as_str() == h.host() || h.port_u16().is_some())
                    && h.port_u16().unwrap_or(default_port)
                        == authority.port_u16().unwrap_or(default_port)
            })
        {
            return Err(StatusCode::MISDIRECTED_REQUEST);
        }
    }
    *req.uri_mut() = Uri::builder()
        .scheme(scheme)
        .authority(authority.clone())
        .path_and_query(path_of(req.uri()))
        .build()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(())
}
