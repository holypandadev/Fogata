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
    // Each port given holds one file open (its lock) until the process ends.
    let given: Vec<u16> = (0..100).map(|_| free_port()).collect();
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
    // What other programs are given when they ask for any port: each let go at once, so that
    // the test holds no more files open than a normal limit allows (256 on macOS by default).
    let handed: HashSet<u16> = (0..1000)
        .flat_map(|_| {
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            [
                udp.local_addr().unwrap().port(),
                tcp.local_addr().unwrap().port(),
            ]
        })
        .collect();
    let lowest = handed.iter().min().copied().unwrap();
    let highest = given.iter().max().copied().unwrap();
    assert!(
        highest < lowest,
        "ports given up to {highest}, the system hands out from {lowest}"
    );
}
