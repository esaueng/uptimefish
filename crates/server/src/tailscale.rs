//! Watches a tailscaled over its local socket and keeps the checks' network
//! in step with it.
//!
//! While the node is connected as a tagged device, checks may reach the
//! Tailscale addresses of the peers it can see, and nothing else of the
//! tailnet. Connected as a person, stopped, waiting for a login or out of
//! reach, it adds nothing, so a failure closes the network rather than
//! opening it.
//!
//! Only `GET /localapi/v0/status` is ever sent, so Uptime Fish needs read
//! access alone and never changes Tailscale's settings: the sidecar or the
//! operator starts the login with `--advertise-tags`. The request is
//! HTTP/1.0, so the answer is a plain body that ends when tailscaled closes
//! the connection, and no HTTP client is needed.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_api::Clock;
use uptimefish_api::mesh::{Tailscale, TailscalePeer, TailscaleState, TailscaleView};
use uptimefish_checker::{Cidr, Network, is_guarded};
use url::Url;

/// The source Tailscale's ranges are set for in the checks' network.
pub const SOURCE: &str = "tailscale";

const STATUS_REQUEST: &[u8] =
    b"GET /localapi/v0/status HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n";
/// Largest status read; a tailnet with thousands of devices stays far below.
const MAX_STATUS_BYTES: u64 = 32 << 20;
/// Most peers whose addresses are allowed.
pub const MAX_PEERS: usize = 10_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How often to look while someone may be signing in.
const EAGER: Duration = Duration::from_secs(5);
/// How often to look otherwise. A peer added to the tailnet is reachable
/// within this long.
const RELAXED: Duration = Duration::from_secs(30);
/// How long to stay eager after startup or a request to look.
const EAGER_FOR: Duration = Duration::from_secs(120);
/// Least time between two looks, however often they are asked for.
const MIN_GAP: Duration = Duration::from_secs(1);

/// Tailscale's own address ranges. Peers' addresses outside them, or
/// guarded ones such as its resolver, are never allowed.
static TAILSCALE_RANGES: LazyLock<[Cidr; 2]> = LazyLock::new(|| {
    [
        "100.64.0.0/10".parse().expect("valid range"),
        "fd7a:115c:a1e0::/48".parse().expect("valid range"),
    ]
});

/// Why the status could not be read.
#[derive(Debug, thiserror::Error)]
pub enum StatusError {
    #[error("could not connect to {path}: {source}")]
    Connect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("reading the status failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("tailscaled did not answer within {0:?}")]
    Timeout(Duration),
    #[error("tailscaled answered {0}")]
    Status(String),
    #[error("the status was larger than {MAX_STATUS_BYTES} bytes")]
    TooLarge,
    #[error("the status was cut short")]
    Truncated,
    #[error("the status was not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// The parts of tailscaled's status this needs. Unknown fields are ignored.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Status {
    backend_state: String,
    #[serde(rename = "AuthURL", default)]
    auth_url: String,
    #[serde(rename = "Self")]
    self_node: Option<Node>,
    current_tailnet: Option<Tailnet>,
    peer: Option<HashMap<String, Node>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Node {
    #[serde(default)]
    host_name: String,
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<IpAddr>>,
    tags: Option<Vec<String>>,
    #[serde(default)]
    online: bool,
    #[serde(rename = "OS", default)]
    os: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Tailnet {
    name: String,
}

/// Opens tailscaled's socket.
#[cfg(unix)]
async fn connect(socket: &Path) -> std::io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(socket).await
}

/// tailscaled's socket is a Unix socket, so elsewhere (a Windows
/// development build) the status is never readable and the watcher keeps
/// the tailnet closed.
#[cfg(not(unix))]
async fn connect(_socket: &Path) -> std::io::Result<tokio::io::DuplexStream> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "tailscaled's socket needs a Unix system",
    ))
}

/// Reads tailscaled's status from its socket.
pub async fn fetch(socket: &Path) -> Result<Status, StatusError> {
    let read = async {
        let mut stream = connect(socket)
            .await
            .map_err(|source| StatusError::Connect {
                path: socket.to_owned(),
                source,
            })?;
        stream.write_all(STATUS_REQUEST).await?;
        let mut answer = Vec::new();
        (&mut stream)
            .take(MAX_STATUS_BYTES + 1)
            .read_to_end(&mut answer)
            .await?;
        Ok::<_, StatusError>(answer)
    };
    let answer = tokio::time::timeout(REQUEST_TIMEOUT, read)
        .await
        .map_err(|_| StatusError::Timeout(REQUEST_TIMEOUT))??;
    parse_answer(&answer)
}

/// Parses an HTTP/1.0 answer holding the status.
fn parse_answer(answer: &[u8]) -> Result<Status, StatusError> {
    if answer.len() as u64 > MAX_STATUS_BYTES {
        return Err(StatusError::TooLarge);
    }
    let split = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(StatusError::Truncated)?;
    let head = std::str::from_utf8(&answer[..split]).map_err(|_| StatusError::Truncated)?;
    let body = &answer[split + 4..];
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let code = status_line
        .strip_prefix("HTTP/1.")
        .and_then(|rest| rest.get(2..))
        .map(str::trim)
        .unwrap_or_default();
    if !code.starts_with("200") {
        // Only the code: tailscaled's error text is not ours to show.
        let code = code.split(' ').next().unwrap_or_default();
        return Err(StatusError::Status(code.chars().take(3).collect()));
    }
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
            && value.trim().parse::<usize>().ok() != Some(body.len())
        {
            return Err(StatusError::Truncated);
        }
    }
    Ok(serde_json::from_slice(body)?)
}

/// What a status means for owners, and the ranges checks may reach.
pub fn read(status: Status) -> (TailscaleState, Vec<Cidr>) {
    let tailnet = status.current_tailnet.map(|tailnet| tailnet.name);
    let state = match status.backend_state.as_str() {
        "NeedsLogin" => TailscaleState::NeedsLogin {
            login_url: login_url(&status.auth_url),
        },
        "NeedsMachineAuth" => TailscaleState::NeedsApproval,
        "Stopped" => TailscaleState::Stopped,
        "Running" => {
            let me = status.self_node.unwrap_or_else(Node::unknown);
            let tags = me.tags.unwrap_or_default();
            if tags.is_empty() {
                TailscaleState::Untagged {
                    tailnet,
                    host_name: me.host_name,
                }
            } else {
                let mut peers: Vec<TailscalePeer> = status
                    .peer
                    .unwrap_or_default()
                    .into_values()
                    .map(|peer| TailscalePeer {
                        addresses: reachable(peer.tailscale_ips.unwrap_or_default()),
                        host_name: peer.host_name,
                        dns_name: peer.dns_name,
                        online: peer.online,
                        os: peer.os,
                    })
                    .filter(|peer| !peer.addresses.is_empty())
                    .collect();
                peers.sort_by(|a, b| (&a.dns_name, &a.host_name).cmp(&(&b.dns_name, &b.host_name)));
                if peers.len() > MAX_PEERS {
                    tracing::warn!(
                        peers = peers.len(),
                        allowed = MAX_PEERS,
                        "tailscale: more peers than Uptime Fish allows; checks may reach only the first ones by name"
                    );
                    peers.truncate(MAX_PEERS);
                }
                TailscaleState::Connected {
                    tailnet,
                    host_name: me.host_name,
                    dns_name: me.dns_name,
                    addresses: me.tailscale_ips.unwrap_or_default(),
                    tags,
                    peers,
                }
            }
        }
        _ => TailscaleState::Starting,
    };
    let ranges = match &state {
        TailscaleState::Connected { peers, .. } => peers
            .iter()
            .flat_map(|peer| peer.addresses.iter().copied().map(Cidr::host))
            .collect(),
        _ => Vec::new(),
    };
    (state, ranges)
}

impl Node {
    fn unknown() -> Self {
        Self {
            host_name: String::new(),
            dns_name: String::new(),
            tailscale_ips: None,
            tags: None,
            online: false,
            os: String::new(),
        }
    }
}

/// The addresses among `ips` that checks may reach: inside Tailscale's
/// ranges and not guarded.
fn reachable(ips: Vec<IpAddr>) -> Vec<IpAddr> {
    ips.into_iter()
        .filter(|&ip| TAILSCALE_RANGES.iter().any(|range| range.contains(ip)) && !is_guarded(ip))
        .collect()
}

/// The login link, if it is an https URL. Anything else is never shown, so
/// a page can link to it safely.
fn login_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    (url.scheme() == "https" && url.host().is_some()).then(|| url.to_string())
}

/// The kind of state, for logging changes without their details.
fn kind(state: &TailscaleState) -> &'static str {
    match state {
        TailscaleState::Checking => "checking",
        TailscaleState::Unreachable => "unreachable",
        TailscaleState::Starting => "starting",
        TailscaleState::Stopped => "stopped",
        TailscaleState::NeedsLogin { .. } => "needs_login",
        TailscaleState::NeedsApproval => "needs_approval",
        TailscaleState::Untagged { .. } => "untagged",
        TailscaleState::Connected { .. } => "connected",
    }
}

/// Looks at tailscaled until `shutdown`, publishing what it finds to
/// `tailscale` and the reachable peers to `network`'s run-time ranges.
pub async fn watch(
    socket: PathBuf,
    network: Network,
    tailscale: Arc<Tailscale>,
    clock: Arc<dyn Clock>,
    shutdown: CancellationToken,
) {
    let mut eager_until = Instant::now() + EAGER_FOR;
    let mut last_kind = "";
    let mut last_error = String::new();
    loop {
        let looked = Instant::now();
        let fetched = tokio::select! {
            fetched = fetch(&socket) => fetched,
            () = shutdown.cancelled() => break,
        };
        let (state, ranges) = match fetched {
            Ok(status) => {
                last_error.clear();
                read(status)
            }
            Err(error) => {
                let error = error.to_string();
                if error != last_error {
                    tracing::warn!(%error, "tailscale: cannot read tailscaled's status");
                    last_error = error;
                }
                (TailscaleState::Unreachable, Vec::new())
            }
        };
        let count = ranges.len();
        network.set_extra_for(SOURCE, ranges);
        let now_kind = kind(&state);
        if now_kind != last_kind {
            tracing::info!(
                state = now_kind,
                addresses = count,
                "tailscale: state changed"
            );
            last_kind = now_kind;
        }
        tailscale.set(TailscaleView {
            state,
            checked_at: Some(clock.now()),
        });

        let wait = if Instant::now() < eager_until {
            EAGER
        } else {
            RELAXED
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = tailscale.look_requested() => {
                eager_until = Instant::now() + EAGER_FOR;
            }
            () = shutdown.cancelled() => break,
        }
        // However often a look is asked for, keep a gap between looks.
        tokio::select! {
            () = tokio::time::sleep_until(looked + MIN_GAP) => {}
            () = shutdown.cancelled() => break,
        }
    }
    // Stop reaching the tailnet once nothing watches it.
    network.set_extra_for(SOURCE, Vec::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(json: &str) -> Status {
        serde_json::from_str(json).unwrap()
    }

    const CONNECTED: &str = r#"{
        "Version": "1.104.7",
        "BackendState": "Running",
        "AuthURL": "",
        "TailscaleIPs": ["100.64.0.5", "fd7a:115c:a1e0::5"],
        "Self": {"HostName": "uptimefish", "DNSName": "uptimefish.tail1234.ts.net.",
                 "TailscaleIPs": ["100.64.0.5", "fd7a:115c:a1e0::5"],
                 "Tags": ["tag:uptimefish"], "OS": "linux", "Online": true},
        "CurrentTailnet": {"Name": "example.github", "MagicDNSSuffix": "tail1234.ts.net"},
        "Peer": {
            "nodekey:b": {"HostName": "nas", "DNSName": "nas.tail1234.ts.net.",
                          "TailscaleIPs": ["100.101.1.2", "fd7a:115c:a1e0::102"],
                          "OS": "linux", "Online": true, "Tags": ["tag:monitored"]},
            "nodekey:a": {"HostName": "odd", "DNSName": "odd.tail1234.ts.net.",
                          "TailscaleIPs": ["100.100.100.100", "169.254.169.254", "10.0.0.1",
                                           "fd7a:115c:a1e0::53", "100.90.0.1"],
                          "OS": "windows", "Online": false},
            "nodekey:c": {"HostName": "gone", "DNSName": "gone.tail1234.ts.net.",
                          "TailscaleIPs": null}
        },
        "Health": []
    }"#;

    #[test]
    fn a_tagged_node_allows_its_peers_tailscale_addresses_only() {
        let (state, ranges) = read(status(CONNECTED));
        let ranges: Vec<String> = ranges.iter().map(ToString::to_string).collect();
        assert_eq!(
            ranges,
            ["100.101.1.2/32", "fd7a:115c:a1e0::102/128", "100.90.0.1/32"]
        );
        let TailscaleState::Connected {
            tailnet,
            host_name,
            tags,
            peers,
            ..
        } = state
        else {
            panic!("{state:?}");
        };
        assert_eq!(tailnet.as_deref(), Some("example.github"));
        assert_eq!(host_name, "uptimefish");
        assert_eq!(tags, ["tag:uptimefish"]);
        // Sorted by name; a peer with nothing reachable is left out.
        let names: Vec<_> = peers.iter().map(|peer| peer.host_name.as_str()).collect();
        assert_eq!(names, ["nas", "odd"]);
        assert_eq!(
            peers[1].addresses,
            ["100.90.0.1".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn an_untagged_node_allows_nothing() {
        let json = CONNECTED.replace(r#""Tags": ["tag:uptimefish"], "#, "");
        let (state, ranges) = read(status(&json));
        assert!(ranges.is_empty());
        assert_eq!(
            state,
            TailscaleState::Untagged {
                tailnet: Some("example.github".into()),
                host_name: "uptimefish".into(),
            }
        );
    }

    #[test]
    fn other_states_allow_nothing() {
        for (backend, expected) in [
            ("NeedsMachineAuth", TailscaleState::NeedsApproval),
            ("Stopped", TailscaleState::Stopped),
            ("Starting", TailscaleState::Starting),
            ("NoState", TailscaleState::Starting),
            ("SomethingNew", TailscaleState::Starting),
        ] {
            let json = CONNECTED.replace(
                r#""BackendState": "Running""#,
                &format!(r#""BackendState": "{backend}""#),
            );
            let (state, ranges) = read(status(&json));
            assert_eq!(state, expected, "{backend}");
            assert!(ranges.is_empty(), "{backend}");
        }
    }

    #[test]
    fn only_an_https_login_link_is_shown() {
        let needs_login = |url: &str| {
            let json = format!(
                r#"{{"BackendState": "NeedsLogin", "AuthURL": "{url}", "Self": null, "Peer": null}}"#
            );
            read(status(&json)).0
        };
        assert_eq!(
            needs_login("https://login.tailscale.com/a/abc123"),
            TailscaleState::NeedsLogin {
                login_url: Some("https://login.tailscale.com/a/abc123".into())
            }
        );
        for url in [
            "",
            "javascript:alert(1)",
            "http://login.example/a/1",
            "not a url",
        ] {
            assert_eq!(
                needs_login(url),
                TailscaleState::NeedsLogin { login_url: None },
                "{url}"
            );
        }
    }

    #[test]
    fn answers_are_checked_before_parsing() {
        let body = r#"{"BackendState": "Stopped"}"#;
        let ok = format!(
            "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        assert!(matches!(
            read(parse_answer(ok.as_bytes()).unwrap()).0,
            TailscaleState::Stopped
        ));
        // Without a length, the body runs to the end.
        let open = format!("HTTP/1.0 200 OK\r\n\r\n{body}");
        assert!(parse_answer(open.as_bytes()).is_ok());
        let short = format!("HTTP/1.0 200 OK\r\nContent-Length: 999\r\n\r\n{body}");
        assert!(matches!(
            parse_answer(short.as_bytes()),
            Err(StatusError::Truncated)
        ));
        let denied = b"HTTP/1.0 403 Forbidden\r\n\r\ninvalid localapi request\n";
        assert!(matches!(parse_answer(denied), Err(StatusError::Status(code)) if code == "403"));
        assert!(matches!(
            parse_answer(b"HTTP/1.0 200 OK\r\n"),
            Err(StatusError::Truncated)
        ));
        assert!(matches!(
            parse_answer(b"HTTP/1.0 200 OK\r\n\r\n{"),
            Err(StatusError::Json(_))
        ));
    }

    /// Serves one canned answer per connection on a Unix socket.
    #[cfg(unix)]
    async fn fake_tailscaled(dir: &Path, answer: String) -> PathBuf {
        let path = dir.join("ts.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let answer = answer.clone();
                tokio::spawn(async move {
                    let mut request = vec![0; STATUS_REQUEST.len()];
                    stream.read_exact(&mut request).await.unwrap();
                    assert_eq!(request, STATUS_REQUEST);
                    stream.write_all(answer.as_bytes()).await.unwrap();
                });
            }
        });
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_watcher_opens_and_closes_the_network_with_tailscale() {
        let dir = tempfile::tempdir().unwrap();
        let socket =
            fake_tailscaled(dir.path(), format!("HTTP/1.0 200 OK\r\n\r\n{CONNECTED}")).await;
        let network = Network::listed(Vec::new());
        let tailscale = Tailscale::new();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(watch(
            socket,
            network.clone(),
            tailscale.clone(),
            Arc::new(uptimefish_api::SystemClock),
            shutdown.clone(),
        ));
        let nas: IpAddr = "100.101.1.2".parse().unwrap();
        for _ in 0..200 {
            if network.allows(nas) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(network.allows(nas));
        assert!(!network.allows("100.101.1.3".parse().unwrap()));
        assert!(matches!(
            tailscale.view().state,
            TailscaleState::Connected { .. }
        ));
        assert!(tailscale.view().checked_at.is_some());
        shutdown.cancel();
        task.await.unwrap();
        assert!(!network.allows(nas), "stopping closes the network");
    }

    /// Reads a real tailscaled whose socket `UPTIMEFISH_TEST_TAILSCALE_SOCKET`
    /// names. Run with `--ignored` to check the status format against a new
    /// Tailscale release.
    #[tokio::test]
    #[ignore = "needs a running tailscaled"]
    async fn reads_a_real_tailscaled() {
        let socket = std::env::var_os("UPTIMEFISH_TEST_TAILSCALE_SOCKET")
            .expect("set UPTIMEFISH_TEST_TAILSCALE_SOCKET");
        let (state, ranges) = read(fetch(Path::new(&socket)).await.unwrap());
        println!("state: {}, addresses: {}", kind(&state), ranges.len());
        if let TailscaleState::NeedsLogin { login_url } = &state {
            println!("login link present: {}", login_url.is_some());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_closes_the_network_without_waiting_for_a_stalled_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stalled.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        // Accepts and never answers.
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                held.push(listener.accept().await.unwrap());
            }
        });
        let network = Network::listed(Vec::new());
        network.set_extra_for(SOURCE, vec!["100.101.1.2/32".parse().unwrap()]);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(watch(
            path,
            network.clone(),
            Tailscale::new(),
            Arc::new(uptimefish_api::SystemClock),
            shutdown.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            network.allows("100.101.1.2".parse().unwrap()),
            "still reading"
        );
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("stops well before the read times out")
            .unwrap();
        assert!(!network.allows("100.101.1.2".parse().unwrap()));
        server.abort();
    }

    #[tokio::test]
    async fn an_unreachable_tailscaled_allows_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let network = Network::listed(Vec::new());
        network.set_extra_for(SOURCE, vec!["100.101.1.2/32".parse().unwrap()]);
        let tailscale = Tailscale::new();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(watch(
            dir.path().join("missing.sock"),
            network.clone(),
            tailscale.clone(),
            Arc::new(uptimefish_api::SystemClock),
            shutdown.clone(),
        ));
        for _ in 0..200 {
            if tailscale.view().state == TailscaleState::Unreachable {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(tailscale.view().state, TailscaleState::Unreachable);
        assert!(!network.allows("100.101.1.2".parse().unwrap()));
        shutdown.cancel();
        task.await.unwrap();
    }
}
