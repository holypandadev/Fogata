//! A member at an address the person gave, which did not answer when this device started
//! (its device was not up yet, or the way there was not open), is reached once it does,
//! without a network change: with no discovery of any kind (no mDNS, no DHT) the address
//! given is the only way to it, and the member, which never heard of this device, does not
//! dial it. So it is when something answered there that never proved to be a member: another
//! device, or the member's own over a connection only this side took as made (the last of
//! its handshake lost).

use std::{sync::Arc, time::Duration};

use fogata_crypto::DeviceIdentity;
use fogata_net::{GroupSetup, NodeConfig, NodeEvent, NodeEvents};
use fogata_state::GroupLog;
use libp2p::Multiaddr;
use tokio::time::timeout;

#[path = "support/ports.rs"]
mod ports;
use ports::free_port;

async fn connected(events: &mut NodeEvents) -> bool {
    while let Some(event) = events.recv().await {
        if matches!(event, NodeEvent::MemberConnected { .. }) {
            return true;
        }
    }
    false
}

fn config(
    identity: Arc<DeviceIdentity>,
    log: &GroupLog,
    port: u16,
    peers: Vec<Multiaddr>,
) -> NodeConfig {
    NodeConfig {
        identity,
        groups: vec![GroupSetup::Member(log.clone())],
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
    }
}

fn at(port: u16) -> Multiaddr {
    format!("/ip4/127.0.0.1/udp/{port}/quic-v1")
        .parse()
        .unwrap()
}

/// Ana, Bea, and the log of Ana's group with both.
fn two() -> (Arc<DeviceIdentity>, Arc<DeviceIdentity>, GroupLog) {
    let ana = Arc::new(DeviceIdentity::generate().unwrap());
    let bea = Arc::new(DeviceIdentity::generate().unwrap());
    let mut log = GroupLog::create(&ana, "g", 1).unwrap();
    log.add(&ana, bea.public_key(), "Bea", 2).unwrap();
    (ana, bea, log)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_given_member_that_was_not_up_at_start_is_reached_later() {
    let (ana, bea, log) = two();
    let port_b = free_port();
    // Nothing listens at Bea's address yet: Ana's dial at start fails, as its handshake gives up
    // after 7 s (`PUNCH_ATTEMPT`).
    let (_node_a, mut events_a) =
        fogata_net::start(config(ana, &log, 0, vec![at(port_b)])).unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    let (_node_b, _events_b) = fogata_net::start(config(bea, &log, port_b, Vec::new())).unwrap();

    let met = timeout(Duration::from_secs(60), connected(&mut events_a));
    assert!(
        met.await.unwrap_or(false),
        "the member at the address given was never reached"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_given_address_where_no_member_answered_first_is_dialled_again() {
    let (ana, bea, log) = two();
    let port_b = free_port();
    // Someone else's device is at the address when Ana starts: it takes the connection and
    // proves nothing.
    let eve = Arc::new(DeviceIdentity::generate().unwrap());
    let hers = GroupLog::create(&eve, "other", 1).unwrap();
    let (node_e, _events_e) = fogata_net::start(config(eve, &hers, port_b, Vec::new())).unwrap();
    let (_node_a, mut events_a) =
        fogata_net::start(config(ana, &log, 0, vec![at(port_b)])).unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    node_e.shutdown().await.unwrap();
    let (_node_b, _events_b) = fogata_net::start(config(bea, &log, port_b, Vec::new())).unwrap();

    let met = timeout(Duration::from_secs(60), connected(&mut events_a));
    assert!(
        met.await.unwrap_or(false),
        "the member at the address given was never reached"
    );
}
