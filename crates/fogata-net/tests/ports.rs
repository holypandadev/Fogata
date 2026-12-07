//! The tests' ports (tests/support/ports.rs): a port given to one test is given to no other
//! test, in this process or another, and is never one the system hands out for port 0,
//! which any other program may be given while a test's device is about to listen on it.

use std::{
    collections::HashSet,
    fs::OpenOptions,
    net::{TcpListener, UdpSocket},
};

#[path = "support/ports.rs"]
mod ports;
use ports::free_port;

#[test]
fn a_port_given_is_given_to_no_one_else() {
    let given: Vec<u16> = (0..200).map(|_| free_port()).collect();
    let distinct: HashSet<u16> = given.iter().copied().collect();
    assert_eq!(distinct.len(), given.len(), "a port was given twice");
    // Another test process looking for one finds each held.
    let dir = std::env::temp_dir().join("fogata-test-ports");
    for port in given {
        let file = OpenOptions::new()
            .write(true)
            .open(dir.join(port.to_string()))
            .unwrap();
        assert!(file.try_lock().is_err(), "port {port} is not held");
    }
}

#[test]
fn ports_given_are_never_ones_the_system_hands_out() {
    let given: HashSet<u16> = (0..50).map(|_| free_port()).collect();
    // What other programs are given when they ask for any port, held so that each is new.
    let mut held_udp = Vec::new();
    let mut held_tcp = Vec::new();
    for _ in 0..500 {
        held_udp.push(UdpSocket::bind("127.0.0.1:0").unwrap());
        held_tcp.push(TcpListener::bind("127.0.0.1:0").unwrap());
    }
    let handed: HashSet<u16> = held_udp
        .iter()
        .map(|s| s.local_addr().unwrap().port())
        .chain(held_tcp.iter().map(|s| s.local_addr().unwrap().port()))
        .collect();
    let lowest = handed.iter().min().copied().unwrap();
    let highest = given.iter().max().copied().unwrap();
    assert!(
        highest < lowest,
        "ports given up to {highest}, the system hands out from {lowest}"
    );
}
