//! A member of a group in no call with this device gets no media taken from it: its media
//! stream is refused before anything on it is read, put together or queued. Nodes in one
//! process, over the loopback interface.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use fogata_crypto::{DeviceIdentity, DevicePublicKey};
use fogata_media::bridge::{self, BridgeConfig, InCall, MEDIA_PROTOCOL};
use fogata_net::{GroupSetup, Multiaddr, NodeConfig, NodeEvent, NodeEvents, NodeHandle};
use fogata_state::GroupLog;
use futures::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

#[path = "../../fogata-net/tests/support/ports.rs"]
mod ports;
use ports::free_port;

fn node(
    identity: Arc<DeviceIdentity>,
    log: GroupLog,
    port: u16,
    peers: Vec<Multiaddr>,
) -> (NodeHandle, NodeEvents) {
    fogata_net::start(NodeConfig {
        identity,
        groups: vec![GroupSetup::Member(log)],
        friends: None,
        listen_port: port,
        bootstrap: Vec::new(),
        use_dht: false,
        use_mdns: false,
        bridge: true,
        peers,
        remembered: Vec::new(),
        hidden: false,
        spill_dir: None,
    })
    .unwrap()
}

fn loopback(port: u16) -> Multiaddr {
    format!("/ip4/127.0.0.1/udp/{port}/quic-v1")
        .parse()
        .unwrap()
}

/// Waits until `device` is connected as a member on the node of `events`, dialling again now
/// and then.
async fn wait_to_connect(
    dialer: &NodeHandle,
    address: Multiaddr,
    events: &mut NodeEvents,
    device: DevicePublicKey,
) {
    for _ in 0..6 {
        let connected = timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if matches!(event, NodeEvent::MemberConnected { device: d, .. } if d == device) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        if connected {
            return;
        }
        dialer.dial(vec![address.clone()], None).await.unwrap();
    }
    panic!("timed out waiting for the member to connect");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_in_no_call_here_gets_its_media_stream_refused() {
    let ana = Arc::new(DeviceIdentity::generate().unwrap());
    let bea = Arc::new(DeviceIdentity::generate().unwrap());
    let mut log = GroupLog::create(&ana, "ours", 1).unwrap();
    log.add(&ana, bea.public_key(), "bea", 2).unwrap();
    let port_a = free_port();
    let (node_a, mut events_a) = node(ana.clone(), log.clone(), port_a, vec![]);
    let (node_b, _events_b) = node(bea.clone(), log, 0, vec![loopback(port_a)]);
    wait_to_connect(&node_b, loopback(port_a), &mut events_a, bea.public_key()).await;
    let bridge = bridge::start(
        node_a.clone(),
        BridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            username: "lab".into(),
            password: "pass".into(),
            impairment: None,
            streams_only: false,
            unanswered: None,
            calls: None,
        },
    )
    .await
    .unwrap();

    // Bea, a member with no call with Ana (Ana's engine has no allocation for her), opens a
    // media stream and sends a packet's first part on it.
    let ana_peer = node_a.local_peer();
    let mut stream = None;
    for _ in 0..50 {
        if let Ok(s) = node_b.streams().open_stream(ana_peer, MEDIA_PROTOCOL).await {
            stream = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut stream = stream.expect("a stream to Ana");
    let _ = stream.write_all(&[0, 4, 1, 2, 3, 4]).await;
    let _ = stream.flush().await;
    // Refused: the stream ends at once, rather than staying open to be read.
    let mut byte = [0u8; 1];
    let ended = timeout(Duration::from_secs(5), stream.read(&mut byte)).await;
    assert!(
        matches!(ended, Ok(Ok(0) | Err(_))),
        "the stream stayed open: {ended:?}"
    );
    bridge.close().await;
    node_a.shutdown().await.unwrap();
    node_b.shutdown().await.unwrap();
}

/// An allocation of the local WebRTC engine on the bridge at `bridge` for `member`, as the
/// engine's connection for it makes one; its client closed, the allocation stays.
async fn allocate(bridge: std::net::SocketAddr, member: &DevicePublicKey) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = turn::client::Client::new(turn::client::ClientConfig {
        stun_serv_addr: bridge.to_string(),
        turn_serv_addr: bridge.to_string(),
        username: bridge::member_user("lab", member.as_bytes()),
        password: "pass".into(),
        realm: "fogata".into(),
        software: String::new(),
        rto_in_ms: 0,
        conn: Arc::new(socket),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    let relay = client.allocate().await.unwrap();
    drop(relay);
    client.close().await.unwrap();
}

/// Whether a media stream from `from` to `to` is refused: it ends at once after a packet,
/// rather than staying open to be read.
async fn refused(from: &NodeHandle, to: &NodeHandle) -> bool {
    let mut stream = None;
    for _ in 0..50 {
        if let Ok(s) = from
            .streams()
            .open_stream(to.local_peer(), MEDIA_PROTOCOL)
            .await
        {
            stream = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut stream = stream.expect("a stream");
    let _ = stream.write_all(&[0, 4, 1, 2, 3, 4]).await;
    let _ = stream.flush().await;
    let mut byte = [0u8; 1];
    matches!(
        timeout(Duration::from_secs(3), stream.read(&mut byte)).await,
        Ok(Ok(0) | Err(_))
    )
}

/// A member the local engine has an allocation for still gets no media taken from it
/// when the application does not count it in a call here (taken out of the call's group,
/// say, while it shares another group with this device).
#[tokio::test(flavor = "multi_thread")]
async fn a_member_out_of_the_calls_here_gets_its_media_stream_refused() {
    let ana = Arc::new(DeviceIdentity::generate().unwrap());
    let bea = Arc::new(DeviceIdentity::generate().unwrap());
    let mut log = GroupLog::create(&ana, "ours", 1).unwrap();
    log.add(&ana, bea.public_key(), "bea", 2).unwrap();
    let port_a = free_port();
    let (node_a, mut events_a) = node(ana.clone(), log.clone(), port_a, vec![]);
    let (node_b, _events_b) = node(bea.clone(), log, 0, vec![loopback(port_a)]);
    wait_to_connect(&node_b, loopback(port_a), &mut events_a, bea.public_key()).await;
    let in_call = Arc::new(AtomicBool::new(false));
    let bridge = bridge::start(
        node_a.clone(),
        BridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            username: "lab".into(),
            password: "pass".into(),
            impairment: None,
            streams_only: false,
            unanswered: None,
            calls: Some(InCall::new({
                let in_call = in_call.clone();
                move |_| in_call.load(Ordering::Relaxed)
            })),
        },
    )
    .await
    .unwrap();
    allocate(bridge.local_addr(), &bea.public_key()).await;

    assert!(refused(&node_b, &node_a).await, "taken while in no call");
    in_call.store(true, Ordering::Relaxed);
    assert!(!refused(&node_b, &node_a).await, "refused while in a call");
    bridge.close().await;
    node_a.shutdown().await.unwrap();
    node_b.shutdown().await.unwrap();
}
