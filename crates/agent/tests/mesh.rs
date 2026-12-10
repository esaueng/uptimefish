//! An agent set up to follow Tailscale or Twingate adds what the mesh
//! allows to its own network, on top of public addresses, and takes it
//! away again when it stops. Both meshes are fakes: a Unix socket answering
//! as tailscaled, and routing tables written to files.

#![cfg(all(target_os = "linux", target_endian = "little"))]

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_agent::config::{Config, RetryPolicy};
use uptimefish_agent::{Hooks, StartError, checker_config, run};
use uptimefish_checker::Network;
use uptimefish_mesh::twingate::Tables;

const TOKEN: &str = "uwa_0123456789abcdef0123456789abcdef";

/// tailscaled's status for a tagged node with one peer.
const TAGGED: &str = r#"{
    "BackendState": "Running",
    "Self": {"HostName": "agent", "DNSName": "agent.tail1234.ts.net.",
             "TailscaleIPs": ["100.64.0.5"], "Tags": ["tag:uptimefish"]},
    "CurrentTailnet": {"Name": "example.github"},
    "Peer": {
        "nodekey:b": {"HostName": "nas", "DNSName": "nas.tail1234.ts.net.",
                      "TailscaleIPs": ["100.80.1.2", "100.100.100.100"], "Online": true}
    }
}"#;

/// `/proc/net/route` with Twingate's `/12` on sdwan0, and the container's
/// own network on eth0.
const ROUTES_V4: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t010012AC\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t000012AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
sdwan0\t00006064\t00000000\t0001\t0\t0\t0\t0000F0FF\t0\t0\t0
";

/// `/proc/net/fib_trie`: the interface's own address, and loopback.
const FIB_TRIE: &str = "\
Local:
  +-- 0.0.0.0/0 3 0 5
     +-- 100.96.0.0/30 2 0 2
        |-- 100.96.0.2
           /32 host LOCAL
     +-- 127.0.0.0/8 2 0 2
        |-- 127.0.0.1
           /32 host LOCAL
";

/// Answers every connection on a Unix socket with `status`, as tailscaled
/// answers `GET /localapi/v0/status`.
fn fake_tailscaled(path: &Path, status: &'static str) {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = [0; 512];
                let _ = stream.read(&mut request).await;
                let answer = format!("HTTP/1.0 200 OK\r\n\r\n{status}");
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

/// Waits up to ten seconds for `network` to allow `addr` or not.
async fn until(network: &Network, addr: &str, allowed: bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while network.allows(ip(addr)) != allowed {
        assert!(Instant::now() < deadline, "{addr} never became {allowed}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn agent_config(dir: &Path, extra: &str) -> Config {
    let token_file = dir.join("token");
    std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
    // A server that never answers: the agent keeps retrying, and the
    // meshes are followed all the same.
    let toml = format!(
        "server_url = \"http://127.0.0.1:9\"\n\
         allow_insecure_http = true\n\
         token_file = \"{}\"\n{extra}",
        token_file.display()
    );
    let mut config =
        Config::from_sources(Some((Path::new("agent.toml"), &toml)), Vec::new()).unwrap();
    config.retry = RetryPolicy {
        shutdown_push: Duration::from_millis(200),
        ..RetryPolicy::default()
    };
    config
}

fn tables(dir: &Path) -> Tables {
    let tables = Tables {
        v4: dir.join("route"),
        v6: dir.join("ipv6_route"),
        local_v4: dir.join("fib_trie"),
        local_v6: dir.join("if_inet6"),
    };
    std::fs::write(&tables.v4, ROUTES_V4).unwrap();
    std::fs::write(&tables.local_v4, FIB_TRIE).unwrap();
    tables
}

/// A running agent and the network its checks use, which it shares with
/// its mesh watcher.
struct Running {
    network: Network,
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), StartError>>,
}

fn start(config: Config, tables: Tables) -> Running {
    let network = checker_config(&config).network;
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(run(
        config,
        Hooks {
            twingate_tables: Some(tables),
            ..Hooks::default()
        },
        shutdown.clone(),
    ));
    Running {
        network,
        shutdown,
        task,
    }
}

impl Running {
    async fn stop(self) -> Network {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("the agent stops")
            .unwrap()
            .unwrap();
        self.network
    }
}

/// Never reachable: guarded, loopback, the interface's own address, or
/// private ranges no mesh allows here.
const CLOSED: [&str; 6] = [
    "100.100.100.100",
    "100.96.0.2",
    "172.18.0.5",
    "10.0.0.1",
    "127.0.0.1",
    "169.254.169.254",
];

/// `Config::load` refuses both meshes; `run` refuses them too, for a
/// caller that sets the second after loading, before any watcher starts.
#[tokio::test]
async fn run_refuses_both_meshes() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("tailscaled.sock");
    let mut config = agent_config(
        dir.path(),
        &format!("tailscale_socket = \"{}\"\n", socket.display()),
    );
    config.twingate_interface = Some("sdwan0".into());
    let running = start(config, tables(dir.path()));
    let result = tokio::time::timeout(Duration::from_secs(10), running.task)
        .await
        .expect("run returns at once")
        .unwrap();
    assert!(matches!(result, Err(StartError::TwoMeshes)), "{result:?}");
    // Nothing was opened.
    assert!(!running.network.allows(ip("100.101.1.2")));
}

#[tokio::test]
async fn tailscale_opens_the_agents_network_until_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    let socket: PathBuf = dir.path().join("tailscaled.sock");
    fake_tailscaled(&socket, TAGGED);
    let config = agent_config(
        dir.path(),
        &format!("tailscale_socket = \"{}\"\n", socket.display()),
    );
    let agent = start(config, Tables::default());

    // The tagged node's peer, and nothing else of the tailnet: not another
    // address, not the peer's Tailscale resolver address.
    until(&agent.network, "100.80.1.2", true).await;
    for closed in CLOSED.iter().chain(&["100.80.1.3", "100.97.77.47"]) {
        assert!(!agent.network.allows(ip(closed)), "{closed}");
    }
    assert!(
        agent.network.allows(ip("1.1.1.1")),
        "public addresses stay open"
    );

    let network = agent.stop().await;
    assert!(
        !network.allows(ip("100.80.1.2")),
        "stopping closes Tailscale"
    );
    assert!(network.extra().is_empty());
}

#[tokio::test]
async fn twingate_opens_the_agents_network_until_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    let config = agent_config(dir.path(), "twingate_interface = \"sdwan0\"\n");
    let agent = start(config, tables(dir.path()));

    // A Resource's address inside the /12 Twingate routes, and nothing
    // outside it.
    until(&agent.network, "100.97.77.47", true).await;
    for closed in CLOSED.iter().chain(&["100.80.1.2"]) {
        assert!(!agent.network.allows(ip(closed)), "{closed}");
    }
    assert!(
        agent.network.allows(ip("1.1.1.1")),
        "public addresses stay open"
    );

    let network = agent.stop().await;
    assert!(
        !network.allows(ip("100.97.77.47")),
        "stopping closes Twingate"
    );
    assert!(network.extra().is_empty());
}

#[tokio::test]
async fn an_untagged_node_opens_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("tailscaled.sock");
    fake_tailscaled(
        &socket,
        r#"{"BackendState": "Running",
            "Self": {"HostName": "agent", "TailscaleIPs": ["100.64.0.5"]},
            "Peer": {"nodekey:b": {"HostName": "nas", "TailscaleIPs": ["100.80.1.2"]}}}"#,
    );
    let config = agent_config(
        dir.path(),
        &format!(
            "tailscale_socket = \"{}\"\nallow_cidrs = [\"192.168.1.0/24\"]\n",
            socket.display()
        ),
    );
    let agent = start(config, Tables::default());
    // Tailscale is read at once; give it time to look.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(agent.network.extra().is_empty());
    assert!(!agent.network.allows(ip("100.80.1.2")));
    assert!(
        agent.network.allows(ip("192.168.1.7")),
        "allow_cidrs still apply"
    );
    agent.stop().await;
}

#[tokio::test]
async fn a_twingate_client_without_routes_opens_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = agent_config(
        dir.path(),
        "twingate_interface = \"sdwan0\"\nallow_cidrs = [\"192.168.1.0/24\"]\n",
    );
    let tables = tables(dir.path());
    // The client is down: no routes through its interface.
    std::fs::write(&tables.v4, "Iface\tDestination\tGateway\n").unwrap();
    let agent = start(config, tables);
    // Twingate's routes are read every second.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(agent.network.extra().is_empty());
    assert!(!agent.network.allows(ip("100.97.77.47")));
    assert!(
        agent.network.allows(ip("192.168.1.7")),
        "allow_cidrs still apply"
    );
    agent.stop().await;
}
