use forwiroh::{Node, store::Policy};
use serde_json::Value;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

mod common;
use common::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_named_grants_preserve_each_service() {
    use forwiroh::control::Command;
    use tokio::{sync::Barrier, task::JoinSet};

    let (_a, _b, home, phone) = nodes().await;
    home.set_pairing_policy(Policy {
        restricted: true,
        reverse_ports: vec![8080],
        ..Policy::default()
    })
    .unwrap();
    let home_id = pair(&home, &phone).await;
    let services: Vec<String> = (0..16).map(|i| format!("service-{i:02}")).collect();
    let barrier = Arc::new(Barrier::new(services.len()));
    let mut tasks = JoinSet::new();
    for service in services.iter().cloned() {
        let (home, barrier, peer) = (
            home.clone(),
            barrier.clone(),
            phone.endpoint.id().to_string(),
        );
        tasks.spawn(async move {
            barrier.wait().await;
            home.command(Command::PeerAllow {
                peer,
                service,
                destination: "127.0.0.1:22".into(),
            })
            .await
            .unwrap();
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
    let capabilities = phone.services(&home_id).await.unwrap();
    assert_eq!(capabilities["services"], serde_json::json!(services));
    assert_eq!(capabilities["restricted"], true);
    assert_eq!(capabilities["reverse_ports"], serde_json::json!([8080]));
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn pairing_policy_applies_before_either_peer_can_access_services() {
    let (_a, _b, home, phone) = nodes().await;
    home.command(forwiroh::control::Command::PairingPolicy {
        policy: Policy {
            restricted: true,
            services: [("pmai-acp".into(), "127.0.0.1:19283".into())].into(),
            ..Default::default()
        },
    })
    .await
    .unwrap();
    phone
        .set_pairing_policy(Policy {
            restricted: true,
            ..Default::default()
        })
        .unwrap();
    let home_id = pair(&home, &phone).await;
    let phone_id = phone.endpoint.id().to_string();
    assert_eq!(home.snapshot()["peers"][0]["policy"]["restricted"], true);
    assert_eq!(phone.snapshot()["peers"][0]["policy"]["restricted"], true);
    assert_eq!(
        phone.services(&home_id).await.unwrap()["services"],
        serde_json::json!(["pmai-acp"])
    );
    assert_eq!(
        home.services(&phone_id).await.unwrap()["services"],
        serde_json::json!([])
    );
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn pairing_policy_changes_invalidate_pending_and_queued_approvals() {
    let (_a, _b, home, phone) = nodes().await;
    let original = Policy::default();
    let restricted = Policy {
        restricted: true,
        ..Default::default()
    };

    for approve_before_change in [false, true] {
        home.set_pairing_policy(original.clone()).unwrap();
        let invite = home.invitation().unwrap();
        let uri = invite.uri().unwrap();
        let mut events = home.subscribe();
        let initiator = phone.clone();
        let task = tokio::spawn(async move { initiator.pair(&uri, "test").await });
        timeout(Duration::from_secs(5), async {
            loop {
                if events.recv().await.unwrap()["event"] == "pair_request" {
                    break;
                }
            }
        })
        .await
        .unwrap();

        home.set_pairing_policy(original.clone()).unwrap();
        assert_eq!(home.pending()[0]["id"], invite.id);
        if approve_before_change {
            // Both policy changes run before the queued approval can be saved.
            home.approve(&invite.id, true).unwrap();
        }
        home.set_pairing_policy(restricted.clone()).unwrap();
        if approve_before_change {
            home.set_pairing_policy(original.clone()).unwrap();
        }
        assert!(home.pending().as_array().unwrap().is_empty());
        assert!(home.approve(&invite.id, true).is_err());
        let error = timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "pairing policy changed. Create a new invitation"
        );
        assert!(home.snapshot()["peers"].as_array().unwrap().is_empty());
        assert!(phone.snapshot()["peers"].as_array().unwrap().is_empty());
        assert_eq!(
            phone
                .pair(&invite.uri().unwrap(), "test")
                .await
                .unwrap_err()
                .to_string(),
            "invitation unavailable"
        );
    }

    home.set_pairing_policy(restricted).unwrap();
    let home_id = pair(&home, &phone).await;
    assert_eq!(phone.services(&home_id).await.unwrap()["restricted"], true);
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn pairing_requires_approval_and_is_single_use() {
    let (_a, _b, home, phone) = nodes().await;
    let invite = home.invitation().unwrap();
    let uri = invite.uri().unwrap();
    let mut events = home.subscribe();
    let p = phone.clone();
    let u = uri.clone();
    let task = tokio::spawn(async move { p.pair(&u, "test").await });
    timeout(Duration::from_secs(10), async {
        loop {
            let e = events.recv().await.unwrap();
            if e["event"] == "pair_request" {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        home.pending()[0]["access"],
        "No services granted. Grant access after pairing."
    );
    assert!(home.snapshot()["peers"].as_array().unwrap().is_empty());
    home.approve(&invite.id, false).unwrap();
    assert!(task.await.unwrap().is_err());
    assert!(phone.pair(&uri, "test").await.is_err());
    assert!(home.snapshot()["peers"].as_array().unwrap().is_empty());
    pair(&home, &phone).await;
    assert_eq!(
        home.snapshot()["peers"][0]["policy"]["services"],
        serde_json::json!({})
    );
    assert_eq!(home.snapshot()["peers"][0]["policy"]["restricted"], true);
    assert_eq!(phone.snapshot()["peers"][0]["policy"]["restricted"], true);
    let capabilities = phone
        .services(&home.endpoint.id().to_string())
        .await
        .unwrap();
    assert_eq!(capabilities["socks"], false);
    assert_eq!(capabilities["vpn_available"], false);
    assert_eq!(capabilities["reverse_ports"], serde_json::json!([]));
    phone.shutdown().await;
    home.shutdown().await;
}
#[tokio::test]
async fn pairing_again_requires_approval_and_preserves_permissions() {
    let (_a, _b, home, phone) = nodes().await;
    let home_id = pair(&home, &phone).await;
    let phone_id = phone.endpoint.id().to_string();
    home.rename(&phone_id, "My iPhone").unwrap();
    home.set_policy(
        &phone_id,
        Policy {
            restricted: true,
            services: [("ssh".into(), "127.0.0.1:22".into())].into(),
            ..Default::default()
        },
    )
    .unwrap();
    // The server still knows the identity even if the client lost its peer record.
    phone.revoke(&home_id).unwrap();
    let invite = home.invitation().unwrap();
    let mut forged = invite.clone();
    forged.secret = forwiroh::pairing::random().unwrap();
    assert_eq!(
        phone
            .pair(&forged.uri().unwrap(), "iPhone")
            .await
            .unwrap_err()
            .to_string(),
        "invalid invitation proof"
    );
    assert!(home.pending().as_array().unwrap().is_empty());
    let uri = invite.uri().unwrap();
    let p = phone.clone();
    let u = uri.clone();
    let task = tokio::spawn(async move { p.pair(&u, "iPhone").await });
    timeout(Duration::from_secs(5), async {
        loop {
            if !home.pending().as_array().unwrap().is_empty() {
                break;
            }
            assert!(
                !task.is_finished(),
                "re-pairing closed before showing approval"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!task.is_finished(), "re-pairing must wait for approval");
    assert_eq!(home.pending()[0]["access"], "TCP ssh (127.0.0.1:22)");
    home.approve(&invite.id, true).unwrap();
    assert_eq!(task.await.unwrap().unwrap(), home_id);
    let peer = &home.snapshot()["peers"][0];
    assert_eq!(peer["name"], "My iPhone");
    assert_eq!(peer["policy"]["restricted"], true);
    assert_eq!(peer["policy"]["services"]["ssh"], "127.0.0.1:22");
    assert_eq!(peer["device"], "iPhone");
    assert_eq!(phone.services(&home_id).await.unwrap()["restricted"], true);
    let error = phone.pair(&uri, "iPhone").await.unwrap_err().to_string();
    assert_eq!(error, "invitation unavailable");
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn paired_endpoints_reconnect_after_both_restart_without_discovery() {
    use forwiroh::TransportMode::LocalOnly;
    let (a, b, home, phone) = nodes().await;
    let id = pair(&home, &phone).await;
    let original = home.endpoint.addr();
    phone.shutdown().await;
    home.shutdown().await;
    drop((phone, home));

    let home = Node::open(a.path(), "home", None, LocalOnly).await.unwrap();
    let phone = Node::open(b.path(), "phone", None, LocalOnly)
        .await
        .unwrap();
    assert_eq!(home.endpoint.addr(), original);
    timeout(Duration::from_secs(5), phone.services(&id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(phone.snapshot()["peers"][0]["path"], "direct");
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn authenticated_inbound_path_repairs_a_stale_port_without_pairing_again() {
    use forwiroh::{TransportMode::LocalOnly, store::Store};
    let (_a, b, home, phone) = nodes().await;
    let home_id = pair(&home, &phone).await;
    let phone_id = phone.endpoint.id().to_string();
    phone.shutdown().await;
    drop(phone);

    // Simulate an old pairing record after the server's UDP port changed.
    let stale = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut store = Store::open(b.path(), "phone", None).unwrap();
    store
        .update(|state| {
            let peer = state.peers.get_mut(&home_id).unwrap();
            peer.addr = iroh::EndpointAddr::new(home.endpoint.id())
                .with_ip_addr(stale.local_addr().unwrap());
        })
        .unwrap();
    drop(store);

    let phone = Node::open(b.path(), "phone", None, LocalOnly)
        .await
        .unwrap();
    let mut events = phone.subscribe();
    home.services(&phone_id).await.unwrap();
    timeout(Duration::from_secs(5), async {
        while events.recv().await.unwrap()["event"] != "path" {}
    })
    .await
    .unwrap();
    phone.shutdown().await;
    drop(phone);

    let phone = Node::open(b.path(), "phone", None, LocalOnly)
        .await
        .unwrap();
    timeout(Duration::from_secs(5), phone.services(&home_id))
        .await
        .unwrap()
        .unwrap();
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn pairing_again_persists_the_server_address_after_restart() {
    let (home_dir, phone_dir, home, phone) = nodes().await;
    let home_id = pair(&home, &phone).await;
    phone.rename(&home_id, "My workstation").unwrap();
    phone
        .set_policy(
            &home_id,
            Policy {
                restricted: true,
                services: [("echo".into(), "127.0.0.1:19283".into())].into(),
                ..Default::default()
            },
        )
        .unwrap();

    let previous = home.endpoint.addr();
    let next_home_dir = tempfile::tempdir().unwrap();
    for file in ["identity", "peers.json"] {
        std::fs::copy(home_dir.path().join(file), next_home_dir.path().join(file)).unwrap();
    }
    // Keep the original bind open until the replacement gets a different port.
    let next_home = Node::open(
        next_home_dir.path(),
        "home",
        None,
        forwiroh::TransportMode::LocalOnly,
    )
    .await
    .unwrap();
    home.shutdown().await;
    let home = next_home;
    let current = home.endpoint.addr();
    assert_eq!(previous.id, current.id);
    assert_ne!(previous.addrs, current.addrs);
    assert_eq!(pair(&home, &phone).await, home_id);
    phone.shutdown().await;
    drop(phone);

    let store = forwiroh::store::Store::open(phone_dir.path(), "phone", None).unwrap();
    let peer = &store.state.peers[&home_id];
    assert_eq!(peer.addr, current);
    assert_eq!(peer.name, "My workstation");
    assert!(peer.policy.restricted);
    assert_eq!(peer.policy.services["echo"], "127.0.0.1:19283");
    drop(store);

    let phone = Node::open(
        phone_dir.path(),
        "phone",
        None,
        forwiroh::TransportMode::LocalOnly,
    )
    .await
    .unwrap();
    phone.services(&home_id).await.unwrap();
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn paired_access_accepts_selected_tcp_destinations_and_reverse_ports_and_logs_them() {
    let (_a, _b, home, phone) = nodes().await;
    home.set_pairing_policy(Policy::default()).unwrap();
    let home_id = pair(&home, &phone).await;
    let (target, echo) = echo().await;
    let mut events = home.subscribe();
    assert_eq!(phone.services(&home_id).await.unwrap()["restricted"], false);
    for destination in [target.to_string(), format!("localhost:{}", target.port())] {
        let id = phone
            .forward(
                &home_id,
                "127.0.0.1:0".parse().unwrap(),
                destination.clone(),
            )
            .await
            .unwrap();
        roundtrip(local_listener(&phone, &id), 41).await;
        timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.unwrap();
                if event["event"] == "access_request" && event["kind"] == "tcp" {
                    assert_eq!(event["destination"], destination);
                    assert_eq!(event["peer"], phone.endpoint.id().to_string());
                    break;
                }
            }
        })
        .await
        .unwrap();
        phone.forward_stop(&id).unwrap();
    }
    let reserve = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = reserve.local_addr().unwrap().port();
    drop(reserve);
    let id = phone.reverse_start(&home_id, port, target).await.unwrap();
    roundtrip(SocketAddr::from(([127, 0, 0, 1], port)), 42).await;
    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event["event"] == "access_request" && event["kind"] == "reverse" {
                assert_eq!(event["port"], port);
                break;
            }
        }
    })
    .await
    .unwrap();
    phone.reverse_stop(&id).unwrap();
    home.set_policy(
        &phone.endpoint.id().to_string(),
        Policy {
            restricted: true,
            ..Default::default()
        },
    )
    .unwrap();
    let id = phone
        .forward(&home_id, "127.0.0.1:0".parse().unwrap(), target.to_string())
        .await
        .unwrap();
    let mut client = TcpStream::connect(local_listener(&phone, &id))
        .await
        .unwrap();
    client.write_all(b"blocked").await.unwrap();
    client.shutdown().await.unwrap();
    let mut response = Vec::new();
    let result = timeout(Duration::from_secs(5), client.read_to_end(&mut response))
        .await
        .unwrap();
    assert!(
        result.is_err() || response.is_empty(),
        "restricted peers cannot select arbitrary destinations"
    );
    phone.shutdown().await;
    home.shutdown().await;
    echo.abort();
}

#[tokio::test]
async fn forward_can_listen_on_all_interfaces_and_stops_listener() {
    let (_a, _b, home, phone) = nodes().await;
    let (target, echo) = echo().await;
    home.set_pairing_policy(Policy {
        restricted: true,
        services: [("echo".into(), target.to_string())].into(),
        ..Policy::default()
    })
    .unwrap();
    let home_id = pair(&home, &phone).await;
    let result = phone
        .command(forwiroh::control::Command::Forward {
            peer: home_id,
            listen: "0.0.0.0:0".parse().unwrap(),
            service: "echo".into(),
        })
        .await
        .unwrap();
    let id = result["id"].as_str().unwrap();
    let listen = local_listener(&phone, id);
    assert!(listen.ip().is_unspecified());
    roundtrip(SocketAddr::from(([127, 0, 0, 1], listen.port())), 43).await;
    phone.forward_stop(id).unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            if TcpListener::bind(listen).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    phone.shutdown().await;
    home.shutdown().await;
    echo.abort();
}

async fn forward_failure(node: &Arc<Node>, id: &str) -> Value {
    let mut client = TcpStream::connect(local_listener(node, id)).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(10), client.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    // A caller can retrieve the cause immediately after observing local EOF.
    node.command(forwiroh::control::Command::TunnelFailure { id: id.into() })
        .await
        .unwrap()
}

#[tokio::test]
async fn forward_reports_ready_and_remote_tcp_failure() {
    let (_a, _b, home, phone) = nodes().await;
    let (target, echo) = echo().await;
    let refused = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    refused
        .bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let destination = refused.local_addr().unwrap().as_socket().unwrap();
    home.set_pairing_policy(Policy {
        restricted: true,
        services: [
            ("echo".into(), target.to_string()),
            ("closed".into(), destination.to_string()),
        ]
        .into(),
        ..Policy::default()
    })
    .unwrap();
    let home_id = pair(&home, &phone).await;
    let mut events = phone.subscribe();
    let id = phone
        .forward(&home_id, "127.0.0.1:0".parse().unwrap(), "echo".into())
        .await
        .unwrap();
    roundtrip(local_listener(&phone, &id), 42).await;
    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event["event"] == "tunnel_ready" {
                assert_eq!(event["peer"], home_id);
                assert_eq!(event["tunnel"], id);
                break;
            }
        }
    })
    .await
    .unwrap();

    let id = phone
        .forward(&home_id, "127.0.0.1:0".parse().unwrap(), "closed".into())
        .await
        .unwrap();
    let failure = forward_failure(&phone, &id).await;
    assert_eq!(failure["tunnel"], id);
    assert_eq!(failure["stage"], "remote_tcp");
    assert_eq!(failure["retryable"], true);
    assert!(
        failure["error"]
            .as_str()
            .unwrap()
            .contains("remote TCP connection failed")
    );
    drop(refused);
    phone.shutdown().await;
    home.shutdown().await;
    echo.abort();
}

#[tokio::test]
async fn reapplying_policy_keeps_an_open_forward_alive() {
    let (_a, _b, home, phone) = nodes().await;
    let (target, echo) = echo().await;
    let policy = Policy {
        restricted: true,
        services: [("echo".into(), target.to_string())].into(),
        ..Policy::default()
    };
    home.set_pairing_policy(policy.clone()).unwrap();
    let home_id = pair(&home, &phone).await;
    let phone_id = phone.endpoint.id().to_string();
    let mut events = phone.subscribe();
    let tunnel = phone
        .forward(&home_id, "127.0.0.1:0".parse().unwrap(), "echo".into())
        .await
        .unwrap();
    let mut socket = TcpStream::connect(local_listener(&phone, &tunnel))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while events.recv().await.unwrap()["event"] != "tunnel_ready" {}
        socket.write_all(b"before ").await.unwrap();
        home.set_policy(&phone_id, policy).unwrap();
        home.command(forwiroh::control::Command::PeerAllow {
            peer: phone_id,
            service: "echo".into(),
            destination: target.to_string(),
        })
        .await
        .unwrap();
        socket.write_all(b"after").await.unwrap();
        socket.shutdown().await.unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        assert_eq!(response, b"before after");
    })
    .await
    .unwrap();
    phone.shutdown().await;
    home.shutdown().await;
    echo.abort();
}

#[tokio::test]
async fn forward_reports_missing_peer_trust_after_revocation() {
    let (_a, _b, home, phone) = nodes().await;
    let home_id = pair(&home, &phone).await;
    home.revoke(&phone.endpoint.id().to_string()).unwrap();
    let id = phone
        .forward(&home_id, "127.0.0.1:0".parse().unwrap(), "pmai-acp".into())
        .await
        .unwrap();
    let failure = forward_failure(&phone, &id).await;
    assert_eq!(failure["stage"], "peer_not_paired");
    assert_eq!(failure["error"], "peer not paired");
    assert_eq!(failure["retryable"], false);
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn concurrent_tcp_half_close_policy_and_revoke() {
    let (_a, _b, home, phone) = nodes().await;
    let home_id = pair(&home, &phone).await;
    let (addr, echo) = echo().await;
    let mut policy = Policy {
        restricted: true,
        ..Default::default()
    };
    policy.services.insert("echo".into(), addr.to_string());
    home.set_policy(&phone.endpoint.id().to_string(), policy)
        .unwrap();
    let services = phone.services(&home_id).await.unwrap();
    assert_eq!(services["services"], serde_json::json!(["echo"]));
    let tunnel = phone
        .forward(&home_id, "127.0.0.1:0".parse().unwrap(), "echo".into())
        .await
        .unwrap();
    let listen = local_listener(&phone, &tunnel);
    let mut jobs = tokio::task::JoinSet::new();
    for byte in 0..12 {
        jobs.spawn(roundtrip(listen, byte));
    }
    while let Some(r) = jobs.join_next().await {
        r.unwrap();
    }
    let mut live = TcpStream::connect(listen).await.unwrap();
    live.write_all(b"pending").await.unwrap();
    home.revoke(&phone.endpoint.id().to_string()).unwrap();
    let mut buf = Vec::new();
    let result = timeout(Duration::from_secs(5), live.read_to_end(&mut buf)).await;
    assert!(result.is_ok(), "revocation must terminate active streams");
    assert!(phone.services(&home_id).await.is_err());
    phone.forward_stop(&tunnel).unwrap();
    phone.shutdown().await;
    home.shutdown().await;
    echo.abort();
}
#[tokio::test]
async fn reverse_requires_explicit_port_and_stops_listener() {
    let (_a, _b, home, phone) = nodes().await;
    let home_id = pair(&home, &phone).await;
    let (target, echo) = echo().await;
    home.set_policy(
        &phone.endpoint.id().to_string(),
        Policy {
            restricted: true,
            ..Default::default()
        },
    )
    .unwrap();
    let reserve = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = reserve.local_addr().unwrap().port();
    drop(reserve);
    assert!(phone.reverse_start(&home_id, port, target).await.is_err());
    let policy = Policy {
        restricted: true,
        reverse_ports: vec![port],
        ..Default::default()
    };
    home.set_policy(&phone.endpoint.id().to_string(), policy)
        .unwrap();
    let id = phone.reverse_start(&home_id, port, target).await.unwrap();
    roundtrip(SocketAddr::from(([127, 0, 0, 1], port)), 55).await;
    phone.reverse_stop(&id).unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            if TcpListener::bind(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    phone.shutdown().await;
    home.shutdown().await;
    echo.abort();
}
#[tokio::test]
async fn multiple_peers_and_shutdown_do_not_cross_authorize() {
    let (_a, _b, home, phone) = nodes().await;
    pair(&home, &phone).await;
    let dir = tempfile::tempdir().unwrap();
    let laptop = Node::open(
        dir.path(),
        "laptop",
        None,
        forwiroh::TransportMode::LocalOnly,
    )
    .await
    .unwrap();
    pair(&home, &laptop).await;
    assert_eq!(home.snapshot()["peers"].as_array().unwrap().len(), 2);
    assert_eq!(
        laptop
            .services(&home.endpoint.id().to_string())
            .await
            .unwrap()["services"],
        Value::Array(vec![])
    );
    timeout(Duration::from_secs(5), phone.shutdown())
        .await
        .unwrap();
    timeout(Duration::from_secs(5), laptop.shutdown())
        .await
        .unwrap();
    timeout(Duration::from_secs(5), home.shutdown())
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelled_pairing_and_invitation_revocation_release_pending_requests() {
    let (_a, _b, home, phone) = nodes().await;
    let invite = home.invitation().unwrap();
    let uri = invite.uri().unwrap();
    let mut events = home.subscribe();
    let p = phone.clone();
    let task = tokio::spawn(async move { p.pair(&uri, "test").await });
    timeout(Duration::from_secs(5), async {
        loop {
            if events.recv().await.unwrap()["event"] == "pair_request" {
                break;
            }
        }
    })
    .await
    .unwrap();
    home.cancel_invitation(&invite.id);
    assert!(
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(home.pending().as_array().unwrap().is_empty());
    assert!(home.snapshot()["peers"].as_array().unwrap().is_empty());
    phone.shutdown().await;
    home.shutdown().await;
}
#[tokio::test]
async fn modified_invitation_secret_does_not_consume_valid_invitation() {
    let (_a, _b, home, phone) = nodes().await;
    let invite = home.invitation().unwrap();
    let mut forged = invite.clone();
    forged.secret = forwiroh::pairing::random().unwrap();
    assert!(phone.pair(&forged.uri().unwrap(), "test").await.is_err());
    let mut events = home.subscribe();
    let p = phone.clone();
    let uri = invite.uri().unwrap();
    let task = tokio::spawn(async move { p.pair(&uri, "test").await });
    timeout(Duration::from_secs(5), async {
        loop {
            if events.recv().await.unwrap()["event"] == "pair_request" {
                break;
            }
        }
    })
    .await
    .unwrap();
    home.approve(&invite.id, true).unwrap();
    assert!(task.await.unwrap().is_ok());
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn initiator_cancellation_closes_connection_and_clears_approval() {
    let (_a, _b, home, phone) = nodes().await;
    let uri = home.invitation().unwrap().uri().unwrap();
    let mut events = home.subscribe();
    let p = phone.clone();
    let task = tokio::spawn(async move { p.pair(&uri, "test").await });
    timeout(Duration::from_secs(5), async {
        loop {
            if events.recv().await.unwrap()["event"] == "pair_request" {
                break;
            }
        }
    })
    .await
    .unwrap();
    phone.pair_cancel();
    assert!(
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    timeout(Duration::from_secs(5), async {
        while !home.pending().as_array().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn simultaneous_peers_keep_permissions_and_revocation_isolated() {
    let (_a, _b, home, phone) = nodes().await;
    let third = tempfile::tempdir().unwrap();
    let laptop = Node::open(
        third.path(),
        "laptop",
        None,
        forwiroh::TransportMode::LocalOnly,
    )
    .await
    .unwrap();
    let home_id = pair(&home, &phone).await;
    pair(&home, &laptop).await;
    let (addr, echo) = echo().await;
    let mut policy = Policy {
        restricted: true,
        ..Default::default()
    };
    policy.services.insert("echo".into(), addr.to_string());
    home.set_policy(&phone.endpoint.id().to_string(), policy.clone())
        .unwrap();
    assert_eq!(
        laptop.services(&home_id).await.unwrap()["services"],
        serde_json::json!([])
    );
    home.set_policy(&laptop.endpoint.id().to_string(), policy)
        .unwrap();
    let (a, b) = tokio::join!(
        phone.forward(&home_id, "127.0.0.1:0".parse().unwrap(), "echo".into()),
        laptop.forward(&home_id, "127.0.0.1:0".parse().unwrap(), "echo".into())
    );
    let a = local_listener(&phone, &a.unwrap());
    let b = local_listener(&laptop, &b.unwrap());
    tokio::join!(roundtrip(a, 17), roundtrip(b, 29));
    home.revoke(&phone.endpoint.id().to_string()).unwrap();
    assert!(phone.services(&home_id).await.is_err());
    roundtrip(b, 31).await;
    assert_eq!(home.snapshot()["peers"].as_array().unwrap().len(), 1);
    laptop.shutdown().await;
    phone.shutdown().await;
    home.shutdown().await;
    echo.abort();
}

#[tokio::test]
async fn stalled_peer_does_not_block_other_peers_and_shutdown_cancels_dial() {
    let home_dir = tempfile::tempdir().unwrap();
    let phone_dir = tempfile::tempdir().unwrap();
    let laptop_dir = tempfile::tempdir().unwrap();
    let blackhole = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let missing_id = iroh::SecretKey::generate().public();
    {
        let mut store = forwiroh::store::Store::open(phone_dir.path(), "phone", None).unwrap();
        store
            .update(|state| {
                state.peers.insert(
                    missing_id.to_string(),
                    forwiroh::store::Peer {
                        name: "offline".into(),
                        device: "test".into(),
                        addr: iroh::EndpointAddr::new(missing_id)
                            .with_ip_addr(blackhole.local_addr().unwrap()),
                        policy: Policy::default(),
                    },
                );
            })
            .unwrap();
    }
    let phone = Node::open(
        phone_dir.path(),
        "phone",
        None,
        forwiroh::TransportMode::LocalOnly,
    )
    .await
    .unwrap();
    let home = Node::open(
        home_dir.path(),
        "home",
        None,
        forwiroh::TransportMode::LocalOnly,
    )
    .await
    .unwrap();
    let laptop = Node::open(
        laptop_dir.path(),
        "laptop",
        None,
        forwiroh::TransportMode::LocalOnly,
    )
    .await
    .unwrap();
    let home_id = pair(&home, &phone).await;
    let laptop_id = pair(&laptop, &phone).await;
    phone.services(&home_id).await.unwrap();
    let missing = missing_id.to_string();
    let mut first = Box::pin(phone.services(&missing));
    let mut second = Box::pin(phone.services(&missing));
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(futures_util::poll!(&mut second).is_pending());
    tokio::time::pause();
    let (first, second) = timeout(
        forwiroh::wire::SETUP_TIMEOUT + Duration::from_secs(1),
        async { tokio::join!(first, second) },
    )
    .await
    .expect("two callers must not wait for two serial dial timeouts");
    tokio::time::resume();
    assert!(first.is_err());
    assert!(second.is_err());
    while blackhole.try_recv_from(&mut [0; 64]).is_ok() {}

    let mut events = phone.subscribe();
    let pending = {
        let phone = phone.clone();
        tokio::spawn(async move { phone.services(&missing_id.to_string()).await })
    };
    // A received QUIC packet proves the handshake is waiting on the silent peer.
    timeout(Duration::from_secs(5), blackhole.recv_from(&mut [0; 64]))
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), async {
        phone.services(&home_id).await.unwrap();
        phone.services(&laptop_id).await.unwrap();
    })
    .await
    .unwrap();
    assert!(!pending.is_finished());
    timeout(Duration::from_secs(5), phone.shutdown())
        .await
        .unwrap();
    let error = timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "stopping");
    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event["event"] == "connection_error" && event["peer"] == missing_id.to_string() {
                assert_eq!(event["error"], "stopping");
                break;
            }
        }
    })
    .await
    .unwrap();
    home.shutdown().await;
    laptop.shutdown().await;
}

#[tokio::test]
async fn disconnect_reports_reason_and_a_new_request_can_reconnect() {
    let (_a, _b, home, phone) = nodes().await;
    let home_id = pair(&home, &phone).await;
    phone.services(&home_id).await.unwrap();
    let mut events = phone.subscribe();
    home.disconnect(&phone.endpoint.id().to_string());
    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event["event"] == "disconnected" && event["peer"] == home_id {
                assert!(!event["reason"].as_str().unwrap().is_empty());
                assert_eq!(event["connected"], false);
                break;
            }
        }
    })
    .await
    .unwrap();
    let status = phone.snapshot();
    for field in ["path", "key_exchange_group", "handshake_us", "rtt_us"] {
        assert_eq!(status["peers"][0].get(field), Some(&Value::Null));
    }
    phone.services(&home_id).await.unwrap();
    assert_eq!(phone.snapshot()["peers"][0]["connected"], true);
    phone.shutdown().await;
    home.shutdown().await;
}

#[tokio::test]
async fn classical_peer_fallback_depends_on_hybrid_requirement() {
    use forwiroh::{
        Options, TransportMode,
        pairing::Invitation,
        store::{Peer, Store},
        wire,
    };
    use iroh::{Endpoint, EndpointAddr, endpoint::presets};
    use noq::rustls::NamedGroup;
    use serde_json::json;

    timeout(Duration::from_secs(30), async {
        let mut provider = noq::rustls::crypto::aws_lc_rs::default_provider();
        provider
            .kx_groups
            .retain(|group| group.name() == NamedGroup::X25519);
        let classical = Endpoint::builder(presets::Minimal)
            .crypto_provider(Arc::new(provider))
            .alpns(vec![wire::ALPN.to_vec()])
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let addr = EndpointAddr::new(classical.id()).with_ip_addr(classical.bound_sockets()[0]);
        let peer = addr.id.to_string();
        let path = tempfile::tempdir().unwrap();
        Store::open(path.path(), "node", None)
            .unwrap()
            .update(|state| {
                state.peers.insert(
                    peer.clone(),
                    Peer {
                        name: "classical".into(),
                        device: "test".into(),
                        addr: addr.clone(),
                        policy: Policy::default(),
                    },
                );
            })
            .unwrap();

        let options = Options::default().transport(TransportMode::LocalOnly);
        let regular = Node::open_cli_with_options(path.path(), "node", options.clone())
            .await
            .unwrap();
        let (_connection, services) = tokio::join!(
            async {
                let conn = classical.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                assert_eq!(
                    wire::read::<Value>(&mut recv).await.unwrap(),
                    json!({"op":"services"})
                );
                wire::write(&mut send, &json!({"data":null})).await.unwrap();
                send.finish().unwrap();
                assert!(recv.read_to_end(0).await.unwrap().is_empty());
                conn
            },
            regular.services(&peer),
        );
        services.unwrap();
        assert_eq!(
            regular.snapshot()["peers"][0]["key_exchange_group"],
            "X25519"
        );
        regular.shutdown().await;
        drop(regular);

        let strict = Node::open_cli_with_options(path.path(), "node", options.require_hybrid(true))
            .await
            .unwrap();
        let invitation = Invitation::new(addr, "classical".into())
            .unwrap()
            .uri()
            .unwrap();
        let ((), pairing, services) = tokio::join!(
            async {
                for _ in 0..2 {
                    let conn = classical.accept().await.unwrap().await.unwrap();
                    assert!(conn.accept_bi().await.is_err());
                }
            },
            strict.pair(&invitation, "test"),
            strict.services(&peer),
        );
        assert!(pairing.unwrap_err().to_string().contains("X25519MLKEM768"));
        assert!(services.unwrap_err().to_string().contains("X25519MLKEM768"));
        let close = match classical.connect(strict.endpoint.addr(), wire::ALPN).await {
            Ok(conn) => conn.closed().await.to_string(),
            Err(error) => format!("{error:#}"),
        };
        assert!(close.contains("X25519MLKEM768 required"), "{close}");
        assert_eq!(strict.snapshot()["peers"][0]["connected"], false);
        strict.shutdown().await;
        classical.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stalled_cached_connection_is_bypassed_without_closing_existing_streams() {
    use forwiroh::{
        TransportMode,
        store::{Peer, Store},
        wire,
    };
    use iroh::{
        Endpoint,
        endpoint::{Connection, RecvStream, SendStream, presets},
    };
    use serde_json::json;

    async fn services_stream(connection: &Connection) -> (SendStream, RecvStream) {
        let (send, mut recv) = connection.accept_bi().await.unwrap();
        assert_eq!(
            wire::read::<Value>(&mut recv).await.unwrap(),
            json!({"op":"services"})
        );
        (send, recv)
    }

    async fn reply((mut send, mut recv): (SendStream, RecvStream), data: &str) {
        wire::write(&mut send, &json!({"data":data})).await.unwrap();
        send.finish().unwrap();
        assert!(recv.read_to_end(0).await.unwrap().is_empty());
    }

    let remote = Endpoint::builder(presets::Minimal)
        .alpns(vec![wire::ALPN.to_vec()])
        .clear_address_lookup()
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    let peer = remote.id().to_string();
    let dir = tempfile::tempdir().unwrap();
    Store::open(dir.path(), "client", None)
        .unwrap()
        .update(|state| {
            state.peers.insert(
                peer.clone(),
                Peer {
                    name: "remote".into(),
                    device: "test".into(),
                    addr: iroh::EndpointAddr::new(remote.id())
                        .with_ip_addr(remote.bound_sockets()[0]),
                    policy: Policy::default(),
                },
            );
        })
        .unwrap();
    let client = Node::open(dir.path(), "client", None, TransportMode::LocalOnly)
        .await
        .unwrap();
    let (echo_address, echo) = echo().await;

    timeout(Duration::from_secs(60), async {
        let (original, first) = tokio::join!(
            async {
                let connection = remote.accept().await.unwrap().await.unwrap();
                reply(services_stream(&connection).await, "original").await;
                connection
            },
            client.services(&peer)
        );
        assert_eq!(first.unwrap(), json!("original"));

        let (mut active_send, mut active_recv) = original.open_bi().await.unwrap();
        wire::write(
            &mut active_send,
            &json!({"op":"tcp","service":echo_address.to_string()}),
        )
        .await
        .unwrap();
        assert_eq!(
            wire::read::<Value>(&mut active_recv).await.unwrap()["error"],
            Value::Null
        );
        active_send.write_all(b"before ").await.unwrap();

        let (replacement, first, second) = tokio::join!(
            async {
                let _first_stalled = services_stream(&original).await;
                let _second_stalled = services_stream(&original).await;
                tokio::time::pause();
                // Only the cached direct service probe should expire this early.
                tokio::time::advance(Duration::from_secs(3)).await;
                tokio::time::resume();

                let replacement = remote.accept().await.unwrap().await.unwrap();
                reply(services_stream(&replacement).await, "replacement").await;
                reply(services_stream(&replacement).await, "replacement").await;
                active_send.write_all(b"after").await.unwrap();
                active_send.finish().unwrap();
                assert_eq!(active_recv.read_to_end(64).await.unwrap(), b"before after");

                let ((), next) = tokio::join!(
                    async {
                        reply(services_stream(&replacement).await, "replacement").await;
                    },
                    client.services(&peer)
                );
                assert_eq!(next.unwrap(), json!("replacement"));

                replacement
            },
            client.services(&peer),
            client.services(&peer)
        );
        assert_eq!(first.unwrap(), json!("replacement"));
        assert_eq!(second.unwrap(), json!("replacement"));

        // The newest connection can stall too. Once the older route
        // succeeds, the next request should use it directly.
        let ((), recovered) = tokio::join!(
            async {
                let _stalled = services_stream(&replacement).await;
                tokio::time::pause();
                // Only the cached direct service probe should expire this early.
                tokio::time::advance(Duration::from_secs(3)).await;
                tokio::time::resume();
                reply(services_stream(&original).await, "original").await;
            },
            client.services(&peer)
        );
        assert_eq!(recovered.unwrap(), json!("original"));
        let ((), next) = tokio::join!(
            async {
                let next = tokio::select! {
                    _ = services_stream(&replacement) => {
                        panic!("another request was sent to the stalled connection");
                    }
                    stream = services_stream(&original) => stream,
                };
                reply(next, "original").await;
            },
            client.services(&peer)
        );
        assert_eq!(next.unwrap(), json!("original"));
    })
    .await
    .unwrap();

    client.shutdown().await;
    remote.close().await;
    echo.abort();
}
