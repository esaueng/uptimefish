//! Active non-HTTP checks through the public checker API, entirely on loopback.

use std::num::NonZeroU32;
use std::time::Duration;

use hickory_resolver::proto::op::{Message, OpCode, ResponseCode};
use hickory_resolver::proto::rr::rdata::{A, AAAA, CNAME, MX, NS, TXT};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, UdpSocket};
use uptimeworker_checker::{Checker, Config, Network};
use uptimeworker_core::{
    Check, DnsCheck, DnsRecordType, Failure, HeartbeatCheck, Interval, LocationId, Monitor,
    MonitorId, Outcome, TcpCheck, Timestamp, TlsCheck,
};

fn monitor(check: Check) -> Monitor {
    Monitor {
        id: MonitorId(1),
        name: "Test".into(),
        check,
        interval: Interval::MIN,
        timeout: Duration::from_secs(3),
        failure_threshold: NonZeroU32::MIN,
        paused: false,
    }
}

#[test]
fn invalid_operator_dns_upstreams_fail_checker_construction() {
    for (upstream, reason) in [
        ("127.0.0.1:0", "port must be nonzero"),
        ("[fe80::1%1]:53", "cannot use an IPv6 zone index"),
    ] {
        let mut config = Config::new(LocationId(1), Network::Public);
        config.dns_upstream = Some(upstream.parse().unwrap());
        let error = Checker::new(config).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[tokio::test]
async fn tcp_reports_success_and_refused_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut monitor = monitor(Check::Tcp(TcpCheck {
        host: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
    }));
    let checker = Checker::new(Config::new(LocationId(1), Network::Any)).unwrap();
    let result = checker.check(&monitor, Timestamp::EPOCH).await;
    assert_eq!(result.outcome, Outcome::Up { status: None });
    assert_eq!(result.tls_days_remaining, None);
    let (_, from) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(from.ip().is_loopback());

    // Keep the port reserved without listening on it.
    let closed = TcpSocket::new_v4().unwrap();
    closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let Check::Tcp(tcp) = &mut monitor.check else {
        unreachable!()
    };
    tcp.port = closed.local_addr().unwrap().port();
    assert_eq!(
        checker
            .check(&monitor, Timestamp::EPOCH)
            .await
            .outcome
            .failure(),
        Some(Failure::Connect)
    );
}

#[tokio::test]
async fn public_tcp_and_tls_refuse_loopback_literals_and_names() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let checker = Checker::new(Config::new(LocationId(1), Network::Public)).unwrap();
    for host in ["127.0.0.1", "localhost", "::1", "::ffff:127.0.0.1"] {
        for check in [
            Check::Tcp(TcpCheck {
                host: host.into(),
                port,
            }),
            Check::Tls(TlsCheck {
                host: host.into(),
                port,
                sni: Some("service.test".into()),
                min_days_remaining: 0,
            }),
        ] {
            let result = checker.check(&monitor(check), Timestamp::EPOCH).await;
            assert_eq!(
                result.outcome.failure(),
                Some(Failure::BlockedAddress),
                "{host}"
            );
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn heartbeat_is_rejected_by_the_active_checker() {
    let mut monitor = monitor(Check::Heartbeat(HeartbeatCheck {
        grace: Duration::ZERO,
    }));
    monitor.timeout = Duration::ZERO;
    let checker = Checker::new(Config::new(LocationId(1), Network::Any)).unwrap();
    assert_eq!(
        checker
            .check(&monitor, Timestamp::EPOCH)
            .await
            .outcome
            .failure(),
        Some(Failure::PassiveCheck)
    );
}

#[tokio::test]
async fn dns_queries_the_configured_resolver_and_matches_answer_values() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut config = Config::new(LocationId(1), Network::Public);
    config.dns_upstream = Some(socket.local_addr().unwrap());
    let checker = Checker::new(config).unwrap();
    assert!(checker.has_dns_resolver());
    let server = tokio::spawn(async move {
        let mut buf = [0; 4096];
        loop {
            let (size, peer) = socket.recv_from(&mut buf).await.unwrap();
            let request = Message::from_vec(&buf[..size]).unwrap();
            let query = request.queries[0].clone();
            let name = query.name().clone();
            let mut response = Message::response(request.id, OpCode::Query);
            response.metadata.recursion_available = true;
            response.add_query(query.clone());
            let target = Name::from_ascii("target.example.").unwrap();
            let record = |data| Record::from_rdata(name.clone(), 120, data);
            match name.to_ascii().to_ascii_lowercase().as_str() {
                "missing.example." => response.metadata.response_code = ResponseCode::NXDomain,
                "dangling.example." => {
                    response.metadata.response_code = ResponseCode::NXDomain;
                    response.add_answer(record(RData::CNAME(CNAME(target))));
                }
                "error.example." => response.metadata.response_code = ResponseCode::ServFail,
                "additional.example." => {
                    response.add_additional(record(RData::A(A("192.0.2.2".parse().unwrap()))));
                }
                _ => match query.query_type() {
                    RecordType::A => {
                        for ip in ["192.0.2.1", "192.0.2.2"] {
                            response.add_answer(record(RData::A(A(ip.parse().unwrap()))));
                        }
                    }
                    RecordType::AAAA => {
                        response
                            .add_answer(record(RData::AAAA(AAAA("2001:db8::1".parse().unwrap()))));
                    }
                    RecordType::CNAME => {
                        response.add_answer(record(RData::CNAME(CNAME(target.clone()))));
                        response.add_answer(Record::from_rdata(
                            target,
                            120,
                            RData::CNAME(CNAME(Name::from_ascii("other.example.").unwrap())),
                        ));
                    }
                    RecordType::MX => {
                        response.add_answer(record(RData::MX(MX::new(10, target))));
                    }
                    RecordType::TXT => {
                        response.add_answer(record(RData::TXT(
                            TXT::try_new([b"one".as_slice(), b"two".as_slice()].into_iter())
                                .unwrap(),
                        )));
                    }
                    RecordType::NS => {
                        response.add_answer(record(RData::NS(NS(target))));
                    }
                    other => panic!("unexpected query: {other}"),
                },
            }
            socket
                .send_to(&response.to_vec().unwrap(), peer)
                .await
                .unwrap();
        }
    });

    use DnsRecordType as Kind;
    for (name, record_type, expected, failure) in [
        ("localhost", Kind::A, vec!["192.0.2.2"], None),
        ("monitor.example", Kind::A, vec![], None),
        (
            "monitor.example",
            Kind::A,
            vec!["192.0.2.2", "192.0.2.1"],
            None,
        ),
        (
            "monitor.example",
            Kind::A,
            vec!["192.0.2.1", "192.0.2.3"],
            Some(Failure::DnsMismatch),
        ),
        (
            "monitor.example",
            Kind::Aaaa,
            vec!["2001:0db8:0:0::1"],
            None,
        ),
        ("monitor.example", Kind::Cname, vec!["TARGET.example"], None),
        (
            "dangling.example",
            Kind::Cname,
            vec!["target.example"],
            None,
        ),
        (
            "dangling.example",
            Kind::A,
            vec![],
            Some(Failure::DnsMismatch),
        ),
        (
            "monitor.example",
            Kind::Cname,
            vec!["other.example"],
            Some(Failure::DnsMismatch),
        ),
        ("monitor.example", Kind::Mx, vec!["10 TARGET.example"], None),
        (
            "monitor.example",
            Kind::Mx,
            vec!["20 target.example"],
            Some(Failure::DnsMismatch),
        ),
        ("monitor.example", Kind::Txt, vec!["onetwo"], None),
        (
            "monitor.example",
            Kind::Txt,
            vec!["OneTwo"],
            Some(Failure::DnsMismatch),
        ),
        ("monitor.example", Kind::Ns, vec!["Target.EXAMPLE."], None),
        (
            "missing.example",
            Kind::A,
            vec![],
            Some(Failure::DnsMismatch),
        ),
        ("error.example", Kind::A, vec![], Some(Failure::Dns)),
        (
            "additional.example",
            Kind::A,
            vec![],
            Some(Failure::DnsMismatch),
        ),
    ] {
        let monitor = monitor(Check::Dns(DnsCheck {
            name: name.into(),
            record_type,
            expected_values: expected.into_iter().map(str::to_owned).collect(),
        }));
        assert_eq!(monitor.validate(), Ok(()));
        let result = checker.check(&monitor, Timestamp::EPOCH).await;
        assert_eq!(
            result.outcome,
            failure.map_or(Outcome::Up { status: None }, |failure| Outcome::Down {
                failure
            }),
            "{name} {record_type:?}"
        );
        assert_eq!(result.tls_days_remaining, None);
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn dns_retries_a_truncated_udp_response_over_tcp() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let udp = UdpSocket::bind(upstream).await.unwrap();
    let mut config = Config::new(LocationId(1), Network::Public);
    config.dns_upstream = Some(upstream);
    let checker = Checker::new(config).unwrap();
    let server = async {
        let mut buf = [0; 4096];
        let (size, peer) = udp.recv_from(&mut buf).await.unwrap();
        let request = Message::from_vec(&buf[..size]).unwrap();
        let mut response = Message::response(request.id, OpCode::Query);
        response.add_queries(request.queries);
        response.metadata.truncation = true;
        udp.send_to(&response.to_vec().unwrap(), peer)
            .await
            .unwrap();

        let (mut tcp, _) = listener.accept().await.unwrap();
        let size = tcp.read_u16().await.unwrap();
        let mut buf = vec![0; usize::from(size)];
        tcp.read_exact(&mut buf).await.unwrap();
        let request = Message::from_vec(&buf).unwrap();
        let query = request.queries[0].clone();
        let mut response = Message::response(request.id, OpCode::Query);
        response.metadata.recursion_available = true;
        response.add_answer(Record::from_rdata(
            query.name().clone(),
            120,
            RData::A(A("192.0.2.1".parse().unwrap())),
        ));
        response.add_query(query);
        let wire = response.to_vec().unwrap();
        tcp.write_u16(u16::try_from(wire.len()).unwrap())
            .await
            .unwrap();
        tcp.write_all(&wire).await.unwrap();
    };
    let monitor = monitor(Check::Dns(DnsCheck {
        name: "large.example".into(),
        record_type: DnsRecordType::A,
        expected_values: vec!["192.0.2.1".into()],
    }));
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(checker.check(&monitor, Timestamp::EPOCH), server)
    })
    .await
    .unwrap();
    assert_eq!(result.outcome, Outcome::Up { status: None });
}
