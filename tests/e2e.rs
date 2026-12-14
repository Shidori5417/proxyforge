//! End-to-end tests against local mock proxies and a mock judge.
//!
//! Every test spins up its servers on an ephemeral loopback port, so the suite
//! is completely offline.

use std::future::Future;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use clap::Parser as _;

use proxyforge::anonymity::AnonymityLevel;
use proxyforge::checker::{CheckSettings, check_proxy};
use proxyforge::cli::Cli;
use proxyforge::input;
use proxyforge::proxy::{Protocol, Proxy};
use proxyforge::serve::{self, ServeConfig};
use proxyforge::transport::{self, Target};

/// Accepts connections forever and runs `handler` for each of them.
async fn spawn<F, Fut>(handler: F) -> SocketAddr
where
    F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move { handler(stream).await });
        }
    });

    address
}

async fn read_head(stream: &mut BufReader<TcpStream>) -> (String, Vec<(String, String)>) {
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    let request_line = line.trim_end().to_string();

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.trim_end().split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }

    (request_line, headers)
}

/// Copies bytes in both directions until both peers close.
async fn relay(left: TcpStream, right: TcpStream) {
    let (mut left_read, mut left_write) = left.into_split();
    let (mut right_read, mut right_write) = right.into_split();
    let _ = tokio::join!(
        tokio::io::copy(&mut left_read, &mut right_write),
        tokio::io::copy(&mut right_read, &mut left_write),
    );
}

/// Judge that reports a fixed origin and echoes the request headers.
async fn spawn_judge(extra_headers: Vec<(String, String)>) -> SocketAddr {
    spawn(move |stream| {
        let extra_headers = extra_headers.clone();
        async move {
            let mut reader = BufReader::new(stream);
            let (_line, headers) = read_head(&mut reader).await;

            let mut echoed = serde_json::Map::new();
            for (name, value) in headers {
                echoed.insert(name, serde_json::Value::String(value));
            }
            for (name, value) in extra_headers {
                echoed.insert(name, serde_json::Value::String(value));
            }

            let body = serde_json::json!({
                "origin": "203.0.113.7",
                "headers": echoed,
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );

            let mut stream = reader.into_inner();
            let _ = stream.write_all(response.as_bytes()).await;
        }
    })
    .await
}

/// Judge that always fails with the given status, to test rotation.
async fn spawn_broken_judge() -> SocketAddr {
    spawn(move |stream| async move {
        let mut reader = BufReader::new(stream);
        let _ = read_head(&mut reader).await;
        let mut stream = reader.into_inner();
        let _ = stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    })
    .await
}

/// Serves a raw page containing proxy endpoints, like a public list site.
async fn spawn_list_page(body: &'static str) -> SocketAddr {
    spawn(move |stream| async move {
        let mut reader = BufReader::new(stream);
        let (_line, _headers) = read_head(&mut reader).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = reader.into_inner();
        let _ = stream.write_all(response.as_bytes()).await;
    })
    .await
}

/// HTTP proxy supporting absolute-form `GET` and `CONNECT`.
async fn spawn_http_proxy() -> SocketAddr {
    spawn(|stream| async move {
        let mut reader = BufReader::new(stream);
        let (request_line, headers) = read_head(&mut reader).await;
        let mut parts = request_line.split(' ');
        let method = parts.next().unwrap_or_default();
        let uri = parts.next().unwrap_or_default();
        let version = parts.next().unwrap_or("HTTP/1.1");
        let mut client = reader.into_inner();

        if method == "CONNECT" {
            match TcpStream::connect(uri).await {
                Ok(upstream) => {
                    let _ = client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await;
                    relay(client, upstream).await;
                }
                Err(_) => {
                    let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                }
            }
            return;
        }

        let url = url::Url::parse(uri).expect("absolute request URI");
        let host = url.host_str().expect("host").to_string();
        let port = url.port_or_known_default().expect("port");
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };

        let mut request = format!("{method} {path} {version}\r\n");
        for (name, value) in &headers {
            if name.eq_ignore_ascii_case("proxy-authorization") {
                continue;
            }
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("Connection: close\r\n\r\n");

        match TcpStream::connect((host.as_str(), port)).await {
            Ok(mut upstream) => {
                let _ = upstream.write_all(request.as_bytes()).await;
                relay(client, upstream).await;
            }
            Err(_) => {
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            }
        }
    })
    .await
}

/// SOCKS4a proxy that resolves the requested hostname.
async fn spawn_socks4() -> SocketAddr {
    spawn(|mut stream| async move {
        let mut head = [0u8; 8];
        stream.read_exact(&mut head).await.unwrap();
        if head[0] != 0x04 || head[1] != 0x01 {
            // Not a SOCKS4 request (protocol detection probes us too); drop it.
            return;
        }
        let port = u16::from_be_bytes([head[2], head[3]]);

        let mut user = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.unwrap();
            if byte[0] == 0 {
                break;
            }
            user.push(byte[0]);
        }

        let host = if head[4..8] == [0, 0, 0, 1] {
            let mut host = Vec::new();
            loop {
                let mut byte = [0u8; 1];
                stream.read_exact(&mut byte).await.unwrap();
                if byte[0] == 0 {
                    break;
                }
                host.push(byte[0]);
            }
            String::from_utf8(host).unwrap()
        } else {
            format!("{}.{}.{}.{}", head[4], head[5], head[6], head[7])
        };

        match TcpStream::connect((host.as_str(), port)).await {
            Ok(upstream) => {
                let _ = stream.write_all(&[0x00, 0x5a, 0, 0, 0, 0, 0, 0]).await;
                relay(stream, upstream).await;
            }
            Err(_) => {
                let _ = stream.write_all(&[0x00, 0x5b, 0, 0, 0, 0, 0, 0]).await;
            }
        }
    })
    .await
}

/// SOCKS5 proxy with optional username/password authentication.
async fn spawn_socks5(credentials: Option<(&'static str, &'static str)>) -> SocketAddr {
    spawn(move |mut stream| async move {
        let mut greeting = [0u8; 2];
        stream.read_exact(&mut greeting).await.unwrap();
        if greeting[0] != 0x05 {
            // Not a SOCKS5 greeting (protocol detection probes us too).
            return;
        }
        let mut methods = vec![0u8; greeting[1] as usize];
        stream.read_exact(&mut methods).await.unwrap();

        let wants_auth = credentials.is_some() && methods.contains(&0x02);
        let method = if wants_auth { 0x02 } else { 0x00 };
        stream.write_all(&[0x05, method]).await.unwrap();

        if wants_auth {
            let (expected_user, expected_password) = credentials.unwrap();
            let mut header = [0u8; 2];
            stream.read_exact(&mut header).await.unwrap();
            let mut user = vec![0u8; header[1] as usize];
            stream.read_exact(&mut user).await.unwrap();
            let mut password_len = [0u8; 1];
            stream.read_exact(&mut password_len).await.unwrap();
            let mut password = vec![0u8; password_len[0] as usize];
            stream.read_exact(&mut password).await.unwrap();

            let allowed =
                user == expected_user.as_bytes() && password == expected_password.as_bytes();
            stream
                .write_all(&[0x01, if allowed { 0x00 } else { 0x01 }])
                .await
                .unwrap();
            if !allowed {
                return;
            }
        }

        let mut request = [0u8; 4];
        stream.read_exact(&mut request).await.unwrap();
        if request[0] != 0x05 || request[1] != 0x01 {
            return;
        }

        let host = match request[3] {
            0x01 => {
                let mut octets = [0u8; 4];
                stream.read_exact(&mut octets).await.unwrap();
                std::net::Ipv4Addr::from(octets).to_string()
            }
            0x04 => {
                let mut octets = [0u8; 16];
                stream.read_exact(&mut octets).await.unwrap();
                Ipv6Addr::from(octets).to_string()
            }
            0x03 => {
                let mut len = [0u8; 1];
                stream.read_exact(&mut len).await.unwrap();
                let mut host = vec![0u8; len[0] as usize];
                stream.read_exact(&mut host).await.unwrap();
                String::from_utf8(host).unwrap()
            }
            other => panic!("unexpected address type {other}"),
        };
        let mut port = [0u8; 2];
        stream.read_exact(&mut port).await.unwrap();
        let port = u16::from_be_bytes(port);

        match TcpStream::connect((host.as_str(), port)).await {
            Ok(upstream) => {
                let _ = stream
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                relay(stream, upstream).await;
            }
            Err(_) => {
                let _ = stream
                    .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
            }
        }
    })
    .await
}

fn settings(judge: SocketAddr) -> CheckSettings {
    CheckSettings {
        judges: vec![Target::parse(&format!("http://{judge}/get")).unwrap()],
        timeout: Duration::from_secs(3),
        retries: 0,
        expect: None,
        detect: false,
        geo: None,
        anonymity: true,
        local_ip: Some("198.51.100.1".into()),
    }
}

fn proxy(protocol: Protocol, addr: SocketAddr) -> Proxy {
    Proxy::new(protocol, "127.0.0.1", addr.port())
}

#[tokio::test]
async fn http_proxy_is_alive_and_elite() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_http_proxy().await;
    let result = check_proxy(&proxy(Protocol::Http, address), &settings(judge)).await;

    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.status_code, Some(200));
    assert_eq!(result.exit_ip.as_deref(), Some("203.0.113.7"));
    assert_eq!(result.anonymity, Some(AnonymityLevel::Elite));
}

#[tokio::test]
async fn forwarding_headers_make_a_proxy_anonymous() {
    let judge = spawn_judge(vec![("X-Forwarded-For".into(), "203.0.113.7".into())]).await;
    let address = spawn_http_proxy().await;
    let result = check_proxy(&proxy(Protocol::Http, address), &settings(judge)).await;

    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.anonymity, Some(AnonymityLevel::Anonymous));
    assert_eq!(result.leaks.len(), 1);
}

#[tokio::test]
async fn leaking_the_client_ip_makes_a_proxy_transparent() {
    let judge = spawn_judge(vec![("X-Forwarded-For".into(), "198.51.100.1".into())]).await;
    let address = spawn_http_proxy().await;
    let result = check_proxy(&proxy(Protocol::Http, address), &settings(judge)).await;

    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.anonymity, Some(AnonymityLevel::Transparent));
}

#[tokio::test]
async fn socks5h_proxy_is_alive() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_socks5(None).await;
    let result = check_proxy(&proxy(Protocol::Socks5h, address), &settings(judge)).await;

    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.exit_ip.as_deref(), Some("203.0.113.7"));
}

#[tokio::test]
async fn socks5_proxy_resolves_the_target_locally() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_socks5(None).await;
    let result = check_proxy(&proxy(Protocol::Socks5, address), &settings(judge)).await;

    assert!(result.alive, "error: {:?}", result.error);
}

#[tokio::test]
async fn socks5_authentication_succeeds_with_credentials() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_socks5(Some(("user", "pass"))).await;
    let proxy = proxy(Protocol::Socks5h, address).with_credentials("user", Some("pass".into()));
    let result = check_proxy(&proxy, &settings(judge)).await;

    assert!(result.alive, "error: {:?}", result.error);
}

#[tokio::test]
async fn socks5_authentication_rejects_wrong_credentials() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_socks5(Some(("user", "pass"))).await;
    let proxy = proxy(Protocol::Socks5h, address).with_credentials("user", Some("wrong".into()));
    let result = check_proxy(&proxy, &settings(judge)).await;

    assert!(!result.alive);
    assert!(result.error.unwrap().contains("authentication rejected"));
}

#[tokio::test]
async fn socks4_proxy_is_alive() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_socks4().await;
    let result = check_proxy(&proxy(Protocol::Socks4, address), &settings(judge)).await;

    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.exit_ip.as_deref(), Some("203.0.113.7"));
}

#[tokio::test]
async fn refused_connection_is_dead() {
    let judge = spawn_judge(Vec::new()).await;
    let proxy = Proxy::new(Protocol::Http, "127.0.0.1", 1);
    let result = check_proxy(&proxy, &settings(judge)).await;

    assert!(!result.alive);
    assert!(result.error.unwrap().to_lowercase().contains("connect"));
}

#[tokio::test]
async fn silent_proxy_times_out() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn(|stream| async move {
        // Hold the connection open without ever answering.
        let _open = stream;
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;

    let mut settings = settings(judge);
    settings.timeout = Duration::from_millis(200);
    let result = check_proxy(&proxy(Protocol::Http, address), &settings).await;

    assert!(!result.alive);
    assert!(
        result.error.as_deref().unwrap_or("").contains("timed out"),
        "error: {:?}",
        result.error
    );
}

#[tokio::test]
async fn transport_returns_the_judge_body() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_http_proxy().await;
    let target = Target::parse(&format!("http://{judge}/get")).unwrap();
    let response = transport::get(
        &proxy(Protocol::Http, address),
        &target,
        Duration::from_secs(3),
    )
    .await
    .unwrap();

    assert_eq!(response.status, 200);
    assert!(response.text().contains("203.0.113.7"));
    assert!(response.header("content-type").is_some());
}

#[tokio::test]
async fn cli_writes_a_json_report() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_http_proxy().await;

    let args: Vec<String> = vec![
        format!("127.0.0.1:{}", address.port()),
        "--judge".into(),
        format!("http://{judge}/get"),
        "--no-anonymity".into(),
        "--no-progress".into(),
        "--alive-only".into(),
        "--format".into(),
        "json".into(),
    ];

    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_proxyforge"))
            .args(&args)
            .output()
            .expect("binary runs")
    })
    .await
    .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report[0]["alive"], true);
    assert_eq!(report[0]["status_code"], 200);
    assert_eq!(
        report[0]["proxy"],
        format!("http://127.0.0.1:{}", address.port())
    );
}

#[tokio::test]
async fn scrapes_proxies_from_a_remote_list() {
    let proxy_addr = spawn_http_proxy().await;
    let judge = spawn_judge(Vec::new()).await;
    let body: &'static str = Box::leak(
        format!(
            "<html><td>1.2.3.4:8080</td><td>http://user:pass@127.0.0.1:{}</td></html>",
            proxy_addr.port()
        )
        .into_boxed_str(),
    );
    let page = spawn_list_page(body).await;

    let cli = Cli::parse_from(["proxyforge", "--input", &format!("http://{page}/list")]);
    let outcome = input::load(&cli).await.unwrap();

    assert_eq!(outcome.scraped, 2);
    assert_eq!(outcome.proxies.len(), 2);
    assert!(
        outcome
            .proxies
            .iter()
            .any(|proxy| proxy.port == proxy_addr.port())
    );

    // The scraped proxy really works end to end.
    let mut settings = settings(judge);
    settings.anonymity = false;
    let scraped = outcome
        .proxies
        .iter()
        .find(|proxy| proxy.port == proxy_addr.port())
        .unwrap();
    let result = check_proxy(scraped, &settings).await;
    assert!(result.alive, "error: {:?}", result.error);
}

#[tokio::test]
async fn retries_rotate_to_the_next_judge() {
    let broken = spawn_broken_judge().await;
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_http_proxy().await;

    let mut settings = settings(judge);
    settings.judges = vec![
        Target::parse(&format!("http://{broken}/get")).unwrap(),
        Target::parse(&format!("http://{judge}/get")).unwrap(),
    ];
    settings.retries = 1;

    let result = check_proxy(&proxy(Protocol::Http, address), &settings).await;
    assert!(result.alive, "error: {:?}", result.error);
}

#[tokio::test]
async fn missing_expect_text_marks_the_proxy_dead() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_http_proxy().await;

    let mut settings = settings(judge);
    settings.expect = Some("203.0.113.7".into());
    let result = check_proxy(&proxy(Protocol::Http, address), &settings).await;
    assert!(result.alive, "error: {:?}", result.error);

    settings.expect = Some("this-text-is-not-there".into());
    let result = check_proxy(&proxy(Protocol::Http, address), &settings).await;
    assert!(!result.alive);
    assert!(result.error.unwrap().contains("missing"));
}

#[tokio::test]
async fn detect_finds_http_on_bare_endpoints() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_http_proxy().await;

    let mut settings = settings(judge);
    settings.detect = true;
    let bare: Proxy = format!("127.0.0.1:{}", address.port()).parse().unwrap();
    assert!(bare.inferred);

    let result = check_proxy(&bare, &settings).await;
    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.proxy.protocol, Protocol::Http);
}

#[tokio::test]
async fn detect_finds_socks5_on_bare_endpoints() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_socks5(None).await;

    let mut settings = settings(judge);
    settings.detect = true;
    let bare: Proxy = format!("127.0.0.1:{}", address.port()).parse().unwrap();

    let result = check_proxy(&bare, &settings).await;
    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.proxy.protocol, Protocol::Socks5);
}

#[tokio::test]
async fn detect_finds_socks4_on_bare_endpoints() {
    let judge = spawn_judge(Vec::new()).await;
    let address = spawn_socks4().await;

    let mut settings = settings(judge);
    settings.detect = true;
    let bare: Proxy = format!("127.0.0.1:{}", address.port()).parse().unwrap();

    let result = check_proxy(&bare, &settings).await;
    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.proxy.protocol, Protocol::Socks4);
}

#[tokio::test]
async fn detect_reports_failure_on_dead_ports() {
    let judge = spawn_judge(Vec::new()).await;

    let mut settings = settings(judge);
    settings.detect = true;
    settings.timeout = Duration::from_millis(300);
    let bare: Proxy = "127.0.0.1:1".parse().unwrap();

    let result = check_proxy(&bare, &settings).await;
    assert!(!result.alive);
    assert!(result.error.unwrap().contains("connect"));
}

#[tokio::test]
async fn serve_forwards_requests_through_the_pool() {
    let judge = spawn_judge(Vec::new()).await;
    let upstream = spawn_http_proxy().await;

    let config = ServeConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        rotate: 1,
        random: false,
        rotate_on_error: true,
    };
    let pool = vec![Proxy::new(Protocol::Http, "127.0.0.1", upstream.port())];
    let (address, task) = serve::start(pool, config, Duration::from_secs(3))
        .await
        .unwrap();

    let target = Target::parse(&format!("http://{judge}/get")).unwrap();
    let entry = Proxy::new(Protocol::Http, "127.0.0.1", address.port());

    for _ in 0..2 {
        let response = transport::get(&entry, &target, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert!(response.text().contains("203.0.113.7"));
    }

    task.abort();
}

#[tokio::test]
async fn serve_rotates_past_a_dead_proxy() {
    let judge = spawn_judge(Vec::new()).await;
    let upstream = spawn_http_proxy().await;

    let config = ServeConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        rotate: 1,
        random: false,
        rotate_on_error: true,
    };
    let pool = vec![
        Proxy::new(Protocol::Http, "127.0.0.1", 1),
        Proxy::new(Protocol::Http, "127.0.0.1", upstream.port()),
    ];
    let (address, task) = serve::start(pool, config, Duration::from_secs(3))
        .await
        .unwrap();

    let target = Target::parse(&format!("http://{judge}/get")).unwrap();
    let entry = Proxy::new(Protocol::Http, "127.0.0.1", address.port());
    let response = transport::get(&entry, &target, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(response.status, 200);

    task.abort();
}

#[tokio::test]
async fn serve_rewrites_requests_for_socks_pools() {
    let judge = spawn_judge(Vec::new()).await;
    let upstream = spawn_socks5(None).await;

    let config = ServeConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        rotate: 1,
        random: false,
        rotate_on_error: false,
    };
    let pool = vec![Proxy::new(Protocol::Socks5, "127.0.0.1", upstream.port())];
    let (address, task) = serve::start(pool, config, Duration::from_secs(3))
        .await
        .unwrap();

    let target = Target::parse(&format!("http://{judge}/get")).unwrap();
    let entry = Proxy::new(Protocol::Http, "127.0.0.1", address.port());
    let response = transport::get(&entry, &target, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert!(response.text().contains("203.0.113.7"));

    task.abort();
}

// ---- --serve: per-request rotation -----------------------------------------

#[derive(Clone, Copy)]
enum Reply {
    /// `Content-Length` body holding the tag, advertised as keep-alive.
    Length,
    /// The tag as two chunks plus a trailer.
    Chunked,
    /// Echoes the request body back (`Content-Length` framed).
    EchoBody,
}

/// A pool member that identifies itself in every response and records what it
/// received. It never closes the connection by itself, like a keep-alive peer.
struct Tagged {
    address: SocketAddr,
    /// Plain requests and CONNECT tunnels seen.
    hits: Arc<AtomicUsize>,
    /// Request heads (request line and headers) of the plain requests.
    heads: Arc<Mutex<Vec<String>>>,
}

async fn spawn_tagged_proxy(tag: &'static str, reply: Reply) -> Tagged {
    let hits = Arc::new(AtomicUsize::new(0));
    let heads = Arc::new(Mutex::new(Vec::new()));
    let (seen_hits, seen_heads) = (Arc::clone(&hits), Arc::clone(&heads));

    let address = spawn(move |stream| {
        let (hits, heads) = (Arc::clone(&seen_hits), Arc::clone(&seen_heads));
        async move {
            let mut reader = BufReader::new(stream);
            let (request_line, headers) = read_head(&mut reader).await;
            hits.fetch_add(1, Ordering::SeqCst);

            if request_line.starts_with("CONNECT") {
                let _ = reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                return;
            }

            let mut head = request_line;
            for (name, value) in &headers {
                head.push_str(&format!("\n{name}: {value}"));
            }
            heads.lock().unwrap().push(head);

            let response = match reply {
                Reply::Length => format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\n\r\n{tag}",
                    tag.len()
                ),
                Reply::Chunked => {
                    let (left, right) = tag.split_at(tag.len() / 2);
                    format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{left}\r\n{:x}\r\n{right}\r\n0\r\nX-Trailer: 1\r\n\r\n",
                        left.len(),
                        right.len()
                    )
                }
                Reply::EchoBody => {
                    let length: usize = headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; length];
                    reader.read_exact(&mut body).await.unwrap();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{}",
                        String::from_utf8_lossy(&body)
                    )
                }
            };
            let _ = reader.get_mut().write_all(response.as_bytes()).await;
            // Keep-alive peer: hold the socket open long after the response.
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    })
    .await;

    Tagged {
        address,
        hits,
        heads,
    }
}

async fn serve_pool(
    members: &[&Tagged],
    rotate: usize,
    random: bool,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let config = ServeConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        rotate,
        random,
        rotate_on_error: false,
    };
    let pool = members
        .iter()
        .map(|member| Proxy::new(Protocol::Http, "127.0.0.1", member.address.port()))
        .collect();
    serve::start(pool, config, Duration::from_secs(3))
        .await
        .unwrap()
}

/// Sends `request` over a fresh connection and reads until the server closes
/// it. Fails the test if the close does not come promptly.
async fn exchange(serve: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(serve).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut response))
        .await
        .expect("serve must close the client connection after the response")
        .unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

fn keep_alive_get(path: &str) -> String {
    format!(
        "GET http://example.invalid{path} HTTP/1.1\r\nHost: example.invalid\r\nConnection: keep-alive\r\nKeep-Alive: 300\r\nProxy-Connection: keep-alive\r\n\r\n"
    )
}

#[tokio::test]
async fn serve_picks_a_pool_member_per_request_and_closes_the_connection() {
    let first = spawn_tagged_proxy("first-member", Reply::Length).await;
    let second = spawn_tagged_proxy("second-member", Reply::Length).await;
    let (address, task) = serve_pool(&[&first, &second], 1, false).await;

    let one = exchange(address, &keep_alive_get("/a")).await;
    let two = exchange(address, &keep_alive_get("/b")).await;
    let three = exchange(address, &keep_alive_get("/c")).await;

    assert!(one.ends_with("first-member"), "{one}");
    assert!(two.ends_with("second-member"), "{two}");
    assert!(three.ends_with("first-member"), "{three}");
    // The client is told the connection ends, whatever the upstream said.
    assert!(one.contains("Connection: close"));
    assert!(!one.contains("keep-alive"));
    assert!(!one.contains("Keep-Alive"));

    // The forwarded request carries Connection: close and no hop-by-hop leftovers.
    let heads = first.heads.lock().unwrap();
    assert_eq!(heads.len(), 2);
    let head = &heads[0];
    assert!(head.contains("Connection: close"), "{head}");
    assert!(!head.to_ascii_lowercase().contains("keep-alive"), "{head}");
    assert!(
        !head.to_ascii_lowercase().contains("proxy-connection"),
        "{head}"
    );

    task.abort();
}

#[tokio::test]
async fn serve_rotate_counts_requests_for_http() {
    let first = spawn_tagged_proxy("member-a", Reply::Length).await;
    let second = spawn_tagged_proxy("member-b", Reply::Length).await;
    let (address, task) = serve_pool(&[&first, &second], 2, false).await;

    let mut tags = Vec::new();
    for index in 0..4 {
        let response = exchange(address, &keep_alive_get(&format!("/{index}"))).await;
        tags.push(if response.ends_with("member-a") {
            'a'
        } else {
            'b'
        });
    }
    assert_eq!(tags, ['a', 'a', 'b', 'b']);

    task.abort();
}

#[tokio::test]
async fn serve_rotate_counts_tunnels_for_connect() {
    let first = spawn_tagged_proxy("member-a", Reply::Length).await;
    let second = spawn_tagged_proxy("member-b", Reply::Length).await;
    let (address, task) = serve_pool(&[&first, &second], 2, false).await;

    for _ in 0..4 {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"CONNECT example.invalid:443 HTTP/1.1\r\nHost: example.invalid:443\r\n\r\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).await.unwrap();
        assert!(status.contains("200"), "{status}");
    }

    assert_eq!(first.hits.load(Ordering::SeqCst), 2);
    assert_eq!(second.hits.load(Ordering::SeqCst), 2);

    task.abort();
}

#[tokio::test]
async fn serve_relays_chunked_responses() {
    let member = spawn_tagged_proxy("chunked-body", Reply::Chunked).await;
    let (address, task) = serve_pool(&[&member], 1, false).await;

    let response = exchange(address, &keep_alive_get("/")).await;
    assert!(
        response.contains("Transfer-Encoding: chunked"),
        "{response}"
    );
    assert!(response.contains("Connection: close"));
    assert!(
        response.ends_with("0\r\nX-Trailer: 1\r\n\r\n"),
        "{response}"
    );
    assert!(response.contains("chunke\r\n"));

    task.abort();
}

#[tokio::test]
async fn serve_forwards_request_bodies() {
    let member = spawn_tagged_proxy("unused", Reply::EchoBody).await;
    let (address, task) = serve_pool(&[&member], 1, false).await;

    let request = "POST http://example.invalid/post HTTP/1.1\r\nHost: example.invalid\r\nContent-Length: 11\r\n\r\nhello world";
    let response = exchange(address, request).await;
    assert!(response.ends_with("hello world"), "{response}");

    task.abort();
}

#[tokio::test]
async fn serve_random_rotation_uses_the_whole_pool() {
    let members = [
        spawn_tagged_proxy("m0", Reply::Length).await,
        spawn_tagged_proxy("m1", Reply::Length).await,
        spawn_tagged_proxy("m2", Reply::Length).await,
    ];
    let refs: Vec<&Tagged> = members.iter().collect();
    let (address, task) = serve_pool(&refs, 1, true).await;

    for index in 0..60 {
        exchange(address, &keep_alive_get(&format!("/{index}"))).await;
    }
    let counts: Vec<usize> = members
        .iter()
        .map(|member| member.hits.load(Ordering::SeqCst))
        .collect();
    assert_eq!(counts.iter().sum::<usize>(), 60);
    assert!(counts.iter().all(|count| *count > 0), "{counts:?}");

    task.abort();
}

/// Judge that returns 503 for the first `fail_count` requests and 200 after.
async fn spawn_flaky_judge(fail_count: usize) -> (SocketAddr, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    let address = spawn(move |stream| {
        let hits = Arc::clone(&seen);
        async move {
            let mut reader = BufReader::new(stream);
            let _ = read_head(&mut reader).await;
            let attempt = hits.fetch_add(1, Ordering::SeqCst);
            let mut stream = reader.into_inner();
            if attempt < fail_count {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            } else {
                let body = r#"{"origin":"203.0.113.7","headers":{}}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        }
    })
    .await;
    (address, hits)
}

#[tokio::test]
async fn serve_sends_502_when_plain_http_upstream_connect_fails() {
    // Accepting and immediately closing breaks the SOCKS5 handshake inside
    // connect_upstream() without depending on OS-specific refused-port delays.
    let broken_a = spawn(|_stream| async move {}).await;
    let broken_b = spawn(|_stream| async move {}).await;

    for rotate_on_error in [false, true] {
        let config = ServeConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            rotate: 1,
            random: false,
            rotate_on_error,
        };
        let pool = vec![
            Proxy::new(Protocol::Socks5, "127.0.0.1", broken_a.port()),
            Proxy::new(Protocol::Socks5, "127.0.0.1", broken_b.port()),
        ];
        let (address, task) = serve::start(pool, config, Duration::from_secs(2))
            .await
            .unwrap();

        let response = exchange(address, &keep_alive_get("/fail")).await;
        assert!(
            response.starts_with("HTTP/1.1 502 Bad Gateway\r\n"),
            "rotate_on_error={rotate_on_error}, got: {response:?}"
        );
        assert!(response.contains("Connection: close"), "{response:?}");
        assert!(response.contains("Content-Length: 0"), "{response:?}");

        task.abort();
    }
}

#[tokio::test]
async fn serve_sends_502_when_connect_tunnel_upstream_fails() {
    // Reject CONNECT tunnels upstream so connect_upstream() fails for Tunnel::Yes.
    let rejecting_proxy = spawn(|stream| async move {
        let mut reader = BufReader::new(stream);
        let _ = read_head(&mut reader).await;
        let mut client = reader.into_inner();
        let _ = client
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
            .await;
    })
    .await;

    for rotate_on_error in [false, true] {
        let config = ServeConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            rotate: 1,
            random: false,
            rotate_on_error,
        };
        let pool = vec![Proxy::new(
            Protocol::Http,
            "127.0.0.1",
            rejecting_proxy.port(),
        )];
        let (address, task) = serve::start(pool, config, Duration::from_secs(2))
            .await
            .unwrap();

        let response = exchange(
            address,
            "CONNECT example.invalid:443 HTTP/1.1\r\nHost: example.invalid:443\r\n\r\n",
        )
        .await;
        assert!(
            response.starts_with("HTTP/1.1 502 Bad Gateway\r\n"),
            "rotate_on_error={rotate_on_error}, got: {response:?}"
        );

        task.abort();
    }
}

#[tokio::test]
async fn serve_sends_502_when_upstream_connect_times_out() {
    // Silent SOCKS5 mock stalls the handshake until serve's timeout expires.
    let silent = spawn(|stream| async move {
        let _hold = stream;
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;

    let config = ServeConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        rotate: 1,
        random: false,
        rotate_on_error: false,
    };
    let pool = vec![Proxy::new(Protocol::Socks5, "127.0.0.1", silent.port())];
    let (address, task) = serve::start(pool, config, Duration::from_millis(120))
        .await
        .unwrap();

    let response = exchange(address, &keep_alive_get("/timeout")).await;
    assert!(
        response.starts_with("HTTP/1.1 502 Bad Gateway\r\n"),
        "got: {response:?}"
    );

    task.abort();
}

#[tokio::test]
async fn detect_rotates_judges_on_retry_across_protocols() {
    let broken = spawn_broken_judge().await;
    let good = spawn_judge(Vec::new()).await;

    let http_addr = spawn_http_proxy().await;
    let socks5_addr = spawn_socks5(None).await;
    let socks4_addr = spawn_socks4().await;

    let mut cfg = settings(good);
    cfg.judges = vec![
        Target::parse(&format!("http://{broken}/get")).unwrap(),
        Target::parse(&format!("http://{good}/get")).unwrap(),
    ];
    cfg.timeout = Duration::from_millis(400);
    cfg.detect = true;
    cfg.retries = 1;

    for (addr, expected) in [
        (http_addr, Protocol::Http),
        (socks5_addr, Protocol::Socks5),
        (socks4_addr, Protocol::Socks4),
    ] {
        let bare: Proxy = format!("127.0.0.1:{}", addr.port()).parse().unwrap();
        assert!(bare.inferred);
        let result = check_proxy(&bare, &cfg).await;
        assert!(
            result.alive,
            "expected {expected:?} to succeed via second judge, error: {:?}",
            result.error
        );
        assert_eq!(result.proxy.protocol, expected);
    }
}

#[tokio::test]
async fn detect_honours_retries_against_flaky_judge() {
    let (flaky, hits) = spawn_flaky_judge(1).await;
    let socks5_addr = spawn_socks5(None).await;
    let bare: Proxy = format!("127.0.0.1:{}", socks5_addr.port()).parse().unwrap();

    let mut cfg = settings(flaky);
    cfg.detect = true;
    cfg.retries = 1;

    let result = check_proxy(&bare, &cfg).await;
    assert!(result.alive, "error: {:?}", result.error);
    assert_eq!(result.proxy.protocol, Protocol::Socks5);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // With retries = 0 and a judge that fails the first attempt, detection fails.
    let (always_fail_first, single_hits) = spawn_flaky_judge(1).await;
    let mut no_retry_cfg = settings(always_fail_first);
    no_retry_cfg.detect = true;
    no_retry_cfg.retries = 0;

    let failed = check_proxy(&bare, &no_retry_cfg).await;
    assert!(!failed.alive);
    assert_eq!(single_hits.load(Ordering::SeqCst), 1);
}
