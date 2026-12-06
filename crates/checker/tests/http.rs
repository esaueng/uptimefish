//! End-to-end checks against a local mock server that speaks raw HTTP/1.1, so
//! it can also send malformed responses.

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uptimeworker_checker::{Checker, Config, Network};
use uptimeworker_core::{
    Check, Failure, HttpCheck, HttpMethod, Interval, JsonExpect, JsonMatch, KeywordMatch,
    LocationId, Monitor, MonitorId, Outcome, StatusRange, Timestamp,
};

async fn serve() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(handle(socket, addr.port()));
        }
    });
    addr
}

async fn handle(mut socket: TcpStream, port: u16) {
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
        if head.len() > 65_536 {
            return;
        }
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let reply = match path.as_str() {
        "/ok" => response("200 OK", &[], b"All systems operational"),
        "/status/503" => response("503 Service Unavailable", &[], b""),
        "/json" => response("200 OK", &[], br#"{"status":"ok","count":3}"#),
        "/not-json" => response("200 OK", &[], b"<html>"),
        "/loop" => response("302 Found", &[("Location", "/loop")], b""),
        "/ftp" => response("302 Found", &[("Location", "ftp://example.com/")], b""),
        "/no-location" => response("302 Found", &[], b""),
        "/to-localhost" => {
            let target = format!("http://localhost:{port}/headers");
            response("302 Found", &[("Location", &target)], b"")
        }
        "/headers" => response("200 OK", &[], head.as_bytes()),
        "/big" => response("200 OK", &[], &vec![b'a'; 2 << 20]),
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(10)).await;
            response("200 OK", &[], b"")
        }
        "/gzip-upper" => response(
            "200 OK",
            &[("Content-Encoding", "GZIP")],
            &[
                31, 139, 8, 0, 0, 0, 0, 0, 2, 3, 75, 203, 47, 74, 202, 76, 73, 73, 205, 83, 40, 73,
                173, 40, 1, 0, 69, 137, 76, 4, 14, 0, 0, 0,
            ],
        ),
        "/gzip" => response(
            "200 OK",
            &[("Content-Encoding", "gzip")],
            &[
                31, 139, 8, 0, 0, 0, 0, 0, 2, 3, 75, 203, 47, 74, 202, 76, 73, 73, 205, 83, 40, 73,
                173, 40, 1, 0, 69, 137, 76, 4, 14, 0, 0, 0,
            ],
        ),
        "/stacked" => response(
            "200 OK",
            &[("Content-Encoding", "gzip"), ("Content-Encoding", "gzip")],
            b"\x1f\x8b",
        ),
        "/bounce" => {
            let target = format!("http://localhost:{port}/back");
            response("302 Found", &[("Location", &target)], b"")
        }
        "/back" => {
            let target = format!("http://127.0.0.1:{port}/headers");
            response("302 Found", &[("Location", &target)], b"")
        }
        "/unknown-coding" => response(
            "200 OK",
            &[("Content-Encoding", "x-custom")],
            b"forbidden text",
        ),
        "/garbage" => b"NOT HTTP AT ALL\r\n\r\n".to_vec(),
        "/close" => Vec::new(),
        p if p.starts_with("/redirect/") => {
            let n: u32 = p["/redirect/".len()..].parse().unwrap();
            if n == 0 {
                response("200 OK", &[], b"landed")
            } else {
                let target = format!("/redirect/{}", n - 1);
                response("301 Moved Permanently", &[("Location", &target)], b"")
            }
        }
        _ => response("404 Not Found", &[], b""),
    };
    let _ = socket.write_all(&reply).await;
    let _ = socket.shutdown().await;
}

fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    let mut out = out.into_bytes();
    out.extend_from_slice(body);
    out
}

fn monitor(check: Check) -> Monitor {
    Monitor {
        id: MonitorId(7),
        name: "test".into(),
        check,
        interval: Interval::from_secs(60).unwrap(),
        timeout: Duration::from_secs(5),
        failure_threshold: NonZeroU32::MIN,
        paused: false,
    }
}

fn get(url: &str) -> HttpCheck {
    HttpCheck::get(url.parse().unwrap())
}

fn checker(network: Network) -> Checker {
    Checker::new(Config::new(LocationId(3), network)).unwrap()
}

async fn outcome(network: Network, check: Check) -> Outcome {
    checker(network)
        .check(&monitor(check), Timestamp::from_unix_millis(1_000))
        .await
        .outcome
}

async fn failure(check: Check) -> Option<Failure> {
    outcome(Network::Any, check).await.failure()
}

fn keyword(http: HttpCheck, text: &str, present: bool) -> Check {
    Check::Keyword {
        http,
        keyword: KeywordMatch {
            text: text.into(),
            case_sensitive: false,
            present,
        },
    }
}

fn json(http: HttpCheck, pointer: &str, expect: JsonExpect) -> Check {
    Check::Json {
        http,
        json: JsonMatch {
            pointer: pointer.into(),
            expect,
        },
    }
}

#[tokio::test]
async fn http_status() {
    let base = format!("http://{}", serve().await);
    let result = checker(Network::Any)
        .check(
            &monitor(Check::Http(get(&format!("{base}/ok")))),
            Timestamp::from_unix_millis(42),
        )
        .await;
    assert_eq!(result.outcome, Outcome::Up { status: Some(200) });
    assert_eq!(result.monitor, MonitorId(7));
    assert_eq!(result.location, LocationId(3));
    assert_eq!(result.started_at, Timestamp::from_unix_millis(42));

    assert_eq!(
        failure(Check::Http(get(&format!("{base}/status/503")))).await,
        Some(Failure::Status { code: 503 })
    );
    let mut accept_503 = get(&format!("{base}/status/503"));
    accept_503.accepted_status.push(StatusRange::single(503));
    assert_eq!(
        outcome(Network::Any, Check::Http(accept_503)).await,
        Outcome::Up { status: Some(503) }
    );

    let mut head = get(&format!("{base}/ok"));
    head.method = HttpMethod::Head;
    assert_eq!(failure(Check::Http(head)).await, None);
}

#[tokio::test]
async fn redirects() {
    let base = format!("http://{}", serve().await);
    assert_eq!(
        outcome(
            Network::Any,
            Check::Http(get(&format!("{base}/redirect/3")))
        )
        .await,
        Outcome::Up { status: Some(200) }
    );
    assert_eq!(
        failure(Check::Http(get(&format!("{base}/redirect/10")))).await,
        None
    );
    assert_eq!(
        failure(Check::Http(get(&format!("{base}/redirect/11")))).await,
        Some(Failure::Redirect)
    );
    assert_eq!(
        failure(Check::Http(get(&format!("{base}/loop")))).await,
        Some(Failure::Redirect)
    );
    assert_eq!(
        failure(Check::Http(get(&format!("{base}/ftp")))).await,
        Some(Failure::Redirect)
    );
    assert_eq!(
        failure(Check::Http(get(&format!("{base}/no-location")))).await,
        Some(Failure::Status { code: 302 })
    );
    let mut no_follow = get(&format!("{base}/redirect/1"));
    no_follow.follow_redirects = false;
    assert_eq!(
        failure(Check::Http(no_follow)).await,
        Some(Failure::Status { code: 301 })
    );
}

#[tokio::test]
async fn headers_and_credentials() {
    let base = format!("http://{}", serve().await);
    let with_headers = |path: &str| {
        let mut http = get(&format!("{base}{path}"));
        http.headers = vec![
            ("Authorization".into(), "Bearer s3cret".into()),
            ("X-Probe".into(), "kept".into()),
        ];
        http
    };
    // Same origin: custom headers and the user agent arrive.
    for text in ["s3cret", "x-probe: kept", "user-agent: uptimeworker/"] {
        assert_eq!(
            failure(keyword(with_headers("/headers"), text, true)).await,
            None,
            "{text}"
        );
    }
    // A redirect to another origin sends no custom headers at all, since
    // any of them may carry a key. The user agent still goes.
    for text in ["s3cret", "x-probe"] {
        assert_eq!(
            failure(keyword(with_headers("/to-localhost"), text, false)).await,
            None,
            "{text}"
        );
    }
    assert_eq!(
        failure(keyword(
            with_headers("/to-localhost"),
            "user-agent: uptimeworker/",
            true
        ))
        .await,
        None
    );
    // Nor once the chain comes back to the origin: A -> B -> A.
    for text in ["s3cret", "x-probe"] {
        assert_eq!(
            failure(keyword(with_headers("/bounce"), text, false)).await,
            None,
            "{text}"
        );
    }
}

#[tokio::test]
async fn keyword_and_json() {
    let base = format!("http://{}", serve().await);
    let ok = get(&format!("{base}/ok"));
    assert_eq!(
        failure(keyword(ok.clone(), "OPERATIONAL", true)).await,
        None
    );
    assert_eq!(failure(keyword(ok.clone(), "error", false)).await, None);
    assert_eq!(
        failure(keyword(ok, "error", true)).await,
        Some(Failure::Keyword)
    );

    let doc = get(&format!("{base}/json"));
    assert_eq!(
        failure(json(
            doc.clone(),
            "/status",
            JsonExpect::Equals("ok".into())
        ))
        .await,
        None
    );
    assert_eq!(
        failure(json(doc.clone(), "/count", JsonExpect::Equals(4.into()))).await,
        Some(Failure::JsonMismatch)
    );
    assert_eq!(
        failure(json(doc, "/missing", JsonExpect::Exists)).await,
        Some(Failure::JsonMissing)
    );
    assert_eq!(
        failure(json(
            get(&format!("{base}/not-json")),
            "",
            JsonExpect::Exists
        ))
        .await,
        Some(Failure::InvalidJson)
    );
    assert_eq!(
        failure(keyword(get(&format!("{base}/big")), "a", true)).await,
        Some(Failure::BodyTooLarge)
    );

    // The checker asks for no content coding and decodes none. A body that
    // is encoded anyway fails, rather than passing an absence rule by being
    // matched as encoded bytes.
    for path in ["/gzip", "/gzip-upper", "/stacked", "/unknown-coding"] {
        assert_eq!(
            failure(keyword(get(&format!("{base}{path}")), "forbidden", false)).await,
            Some(Failure::Protocol),
            "{path}"
        );
    }
    assert_eq!(
        failure(keyword(
            get(&format!("{base}/headers")),
            "accept-encoding",
            false
        ))
        .await,
        None
    );
}

#[tokio::test]
async fn transport_failures() {
    let base = format!("http://{}", serve().await);
    assert_eq!(
        failure(Check::Http(get(&format!("{base}/garbage")))).await,
        Some(Failure::Protocol)
    );
    assert_eq!(
        failure(Check::Http(get(&format!("{base}/close")))).await,
        Some(Failure::Connect)
    );

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    assert_eq!(
        failure(Check::Http(get(&format!("http://127.0.0.1:{port}/")))).await,
        Some(Failure::Connect)
    );

    assert_eq!(
        failure(Check::Http(get("http://name-that-does-not-exist.invalid/"))).await,
        Some(Failure::Dns)
    );

    // TLS to a server that answers in plain text.
    let plain = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = plain.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = plain.accept().await.unwrap();
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
        }
    });
    assert_eq!(
        failure(Check::Http(get(&format!("https://{addr}/")))).await,
        Some(Failure::Tls)
    );
}

#[tokio::test]
async fn timeout_covers_the_whole_check() {
    let base = format!("http://{}", serve().await);
    let mut m = monitor(Check::Http(get(&format!("{base}/slow"))));
    m.timeout = Duration::from_millis(300);
    let result = checker(Network::Any)
        .check(&m, Timestamp::from_unix_millis(0))
        .await;
    assert_eq!(result.outcome.failure(), Some(Failure::Timeout));
    assert!(
        result.elapsed < Duration::from_secs(2),
        "{:?}",
        result.elapsed
    );
}

#[tokio::test]
async fn public_network_refuses_private_targets() {
    let addr = serve().await;
    let port = addr.port();
    for url in [
        format!("http://127.0.0.1:{port}/ok"),
        format!("http://localhost:{port}/ok"),
        format!("http://[::1]:{port}/ok"),
        format!("http://[::ffff:127.0.0.1]:{port}/ok"),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "http://2130706433/".to_owned(),
    ] {
        assert_eq!(
            outcome(Network::Public, Check::Http(get(&url)))
                .await
                .failure(),
            Some(Failure::BlockedAddress),
            "{url}"
        );
    }
    assert_eq!(
        outcome(
            Network::Any,
            Check::Http(get(&format!("http://localhost:{port}/ok")))
        )
        .await,
        Outcome::Up { status: Some(200) }
    );
}
