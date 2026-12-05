//! A member at an address the person gave, which did not answer when this device started
//! (its device was not up yet, or the way there was not open), is reached once it does,
//! without a network change: with no discovery of any kind (no mDNS, no DHT) the address
//! given is the only way to it, and the member, which never heard of this device, does not
//! dial it.

use std::{sync::Arc, time::Duration};

use fogata_crypto::DeviceIdentity;
use fogata_net::{GroupSetup, NodeConfig, NodeEvent, NodeEvents};
use fogata_state::GroupLog;
use tokio::time::timeout;

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn connected(events: &mut NodeEvents) -> bool {
    while let Some(event) = events.recv().await {
        if matches!(event, NodeEvent::MemberConnected { .. }) {
            return true;
        }
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn a_given_member_that_was_not_up_at_start_is_reached_later() {
    let ana = Arc::new(DeviceIdentity::generate().unwrap());
    let bea = Arc::new(DeviceIdentity::generate().unwrap());
    let mut log = GroupLog::create(&ana, "g", 1).unwrap();
    log.add(&ana, bea.public_key(), "Bea", 2).unwrap();
    let config = |identity, port, peers| NodeConfig {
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
    };
    let port_b = free_port();
    let at_bea = format!("/ip4/127.0.0.1/udp/{port_b}/quic-v1")
        .parse()
        .unwrap();
    // Nothing listens at Bea's address yet: Ana's dial at start fails, as its handshake gives up
    // after 7 s (`PUNCH_ATTEMPT`).
    let (_node_a, mut events_a) = fogata_net::start(config(ana, 0, vec![at_bea])).unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    let (_node_b, _events_b) = fogata_net::start(config(bea, port_b, Vec::new())).unwrap();

    let met = timeout(Duration::from_secs(60), connected(&mut events_a));
    assert!(
        met.await.unwrap_or(false),
        "the member at the address given was never reached"
    );
}
