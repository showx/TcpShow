//! Exercise hostname preservation and real wire bodies through a running proxy.
use super::*;
use crate::dns::{Entry, Table};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::convert::Infallible;
use tokio::time::{sleep, timeout};

fn mapping(name: &str) -> Table {
    Table::compile(&[Entry {
        domain: name.into(),
        ip: "127.0.0.1".into(),
        enabled: true,
    }])
    .unwrap()
}

#[tokio::test]
async fn changing_dns_evicts_idle_connections_and_rejects_proxy_loops() {
    let (proxy, store, _dir) = tests::start_proxy().await;
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let origin = tokio::spawn(async move {
        for n in 1..=2 {
            let (socket, _) = server.accept().await.unwrap();
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(move |req: Request<Incoming>| async move {
                            assert_eq!(req.headers()[header::HOST], format!("localhost:{port}"));
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(
                                n.to_string(),
                            ))))
                        }),
                    )
                    .await;
            });
        }
    });
    let client = tests::client_for(proxy.addr());
    let url = format!("http://localhost:{port}/name");
    store.dns.replace(mapping("localhost"));
    for expected in ["1", "1", "2"] {
        if expected == "2" {
            store.dns.replace(Table::default());
        }
        let value = client.get(&url).send().await.unwrap().text().await.unwrap();
        assert_eq!(value, expected);
    }
    origin.await.unwrap();
    assert!(store
        .inspect(1, |s| s.capture.tools.contains("自定义 DNS"))
        .unwrap());
    assert!(!store
        .inspect(3, |s| s.capture.tools.contains("自定义 DNS"))
        .unwrap());
    store.dns.replace(mapping("my-proxy.test"));
    let local = proxy.addr().parse::<std::net::SocketAddr>().unwrap();
    let r = client
        .get(format!("http://my-proxy.test:{}/loop", local.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 502);
    assert!(r.text().await.unwrap().contains("自定义 DNS"));
}

#[tokio::test]
async fn tls_verifies_the_original_hostname_after_mapping() {
    install_crypto();
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["upstream.test".into()])
        .unwrap()
        .self_signed(&key)
        .unwrap()
        .der()
        .clone();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let tls = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    let endpoint = tests::spawn_origin(Some(TlsAcceptor::from(Arc::new(server)))).await;
    let temp = tempfile::tempdir().unwrap();
    let ca = Arc::new(Ca::load_or_create_in(temp.path()).unwrap());
    let store = Arc::new(Store::new());
    store.dns.replace(mapping("*.test"));
    let proxy = ProxyHandle::start_with_tls(
        "127.0.0.1:0",
        Some(ca.clone()),
        store.clone(),
        tls,
        watch::channel(NetworkTools::default()).1,
        Default::default(),
    )
    .unwrap();
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{}", proxy.addr())).unwrap())
        .add_root_certificate(reqwest::Certificate::from_der(ca.cert_der()).unwrap())
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    for (host, status) in [("upstream.test", 200), ("wrong.test", 502)] {
        let r = client
            .get(format!("{}/ping", endpoint.replace("127.0.0.1", host)))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), status);
        if status == 200 {
            assert_eq!(r.text().await.unwrap(), "pong");
        }
    }
}

const DATA: &[u8] = &[0, 0, 0, 0, 2, 8, 42];

#[tokio::test]
async fn grpc_web_binary_and_chunk_padded_text_forward_and_archive_over_http1() {
    let (proxy, store, _dir) = tests::start_proxy().await;
    store.dns.replace(mapping("rpc.test"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = tests::client_for(proxy.addr());
    let service = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let _ = http1::Builder::new()
            .serve_connection(
                TokioIo::new(socket),
                service_fn(|req: Request<Incoming>| async move {
                    assert_eq!(req.version(), http::Version::HTTP_11);
                    let media = req.headers()[header::CONTENT_TYPE].clone();
                    let text = media.to_str().unwrap().contains("-text");
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let request = if text {
                        STANDARD.decode(&body).unwrap()
                    } else {
                        body.to_vec()
                    };
                    assert_eq!(request, DATA);
                    let metadata = b"grpc-status: 7\r\ngrpc-message: bad%20request\r\n";
                    let mut trailers = vec![128, 0, 0, 0, metadata.len() as u8];
                    trailers.extend_from_slice(metadata);
                    let payload = if text {
                        format!("{}{}", STANDARD.encode(DATA), STANDARD.encode(&trailers))
                            .into_bytes()
                    } else {
                        [DATA, &trailers].concat()
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .header(header::CONTENT_TYPE, media)
                            .body(Full::new(Bytes::from(payload)))
                            .unwrap(),
                    )
                }),
            )
            .await;
    });
    for text in [false, true] {
        let mime = if text {
            "application/grpc-web-text+proto"
        } else {
            "application/grpc-web+proto"
        };
        let request = if text {
            STANDARD.encode(DATA).into_bytes()
        } else {
            DATA.to_vec()
        };
        let result = client
            .post(format!(
                "http://rpc.test:{}/sample.Catalog/Read",
                addr.port()
            ))
            .header(header::CONTENT_TYPE, mime)
            .body(request.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        let response = result.bytes().await.unwrap();
        assert!(response.starts_with(&request) && response.len() > request.len());
    }
    service.abort();
    timeout(Duration::from_secs(2), async {
        while store.inspect(2, |s| s.duration.is_some()) != Some(true) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let path = _dir.path().join("web.tcpshow");
    store.save_archive(&[1, 2], &path).unwrap();
    let decoded = Store::open_archive(&path).unwrap();
    for sessions in [&*store, &decoded] {
        assert_eq!(
            sessions
                .filtered("version:1.1 grpc:true grpcweb:true grpcstatus:7 error:true")
                .len(),
            2
        );
        for id in 1..=2 {
            let e = sessions.detail(id).unwrap().grpc.unwrap();
            assert_eq!(e.message, "bad request");
            assert_eq!(e.streams[0].data, DATA);
            assert_eq!(e.streams[1].data, DATA);
        }
    }
}
