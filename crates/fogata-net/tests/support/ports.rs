//! Ports for the devices a test starts, that no other test or program takes meanwhile.
//!
//! A test picks a device's port before the device starts (another device is given its
//! address, or the device starts again on it later), so the port is free when picked and
//! taken a moment after. Picked as the system picks a free port (bind port 0, read it, let
//! it go), another program could take it in between, above all another test doing the
//! same at once: the device then listens on another port (fogata-net's start does not fail
//! for a port held), and whoever was given the old one never reaches it (item 46: a test
//! timed out on CI after a minute of dialling the wrong port).
//!
//! So the ports come from [`RANGE`], which the systems never hand out for port 0 (their
//! ephemeral ports are 32768 and up on Linux, 49152 and up on macOS and Windows) and which
//! lies below the devices' own ports (fogata-net's `lan::PORTS`, 20000 to 40000, where a
//! device whose port is held picks another). Each one is free on UDP and TCP, IPv4 and
//! IPv6, as a device listens on all four, and held for the rest of the test process by a
//! lock on a file named after it, so that no other test process (nor another test of this
//! one) is given it too. The lock goes when the process ends, however it ends. That is one
//! file open per port given, and nothing else held: a test process asks for a few dozen at
//! most, well within the usual limit of open files (256 on macOS, 1024 on Linux).
//!
//! Included in each test crate with `#[path]`: `mod ports; use ports::free_port;`.

use std::{
    collections::hash_map::RandomState,
    fs::{File, OpenOptions},
    hash::{BuildHasher, Hasher},
    net::{Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket},
    path::PathBuf,
    sync::Mutex,
};

/// Where the ports come from.
const RANGE: std::ops::Range<u16> = 10000..20000;

/// The locks of the ports this process was given, held until it ends.
static HELD: Mutex<Vec<File>> = Mutex::new(Vec::new());

/// A port no other test process holds, free on UDP and TCP, for this test process alone.
pub fn free_port() -> u16 {
    let dir = lock_dir();
    let span = u64::from(RANGE.end - RANGE.start);
    let start = RandomState::new().build_hasher().finish();
    for step in 0..span {
        let port = RANGE.start + ((start.wrapping_add(step)) % span) as u16;
        let Some(lock) = lock(&dir, port) else {
            continue;
        };
        if bindable(port) {
            HELD.lock().unwrap_or_else(|e| e.into_inner()).push(lock);
            return port;
        }
    }
    panic!("no free port left in {RANGE:?}");
}

/// The folder of the ports' lock files, shared by every test process of this user.
fn lock_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("fogata-test-ports");
    std::fs::create_dir_all(&dir).expect("the folder of the test ports' locks");
    dir
}

/// The lock of `port`, if no one else holds it.
fn lock(dir: &std::path::Path, port: u16) -> Option<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(port.to_string()))
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Whether a device could listen on `port` now: UDP and TCP on IPv4, and on IPv6 where the
/// computer has it.
fn bindable(port: u16) -> bool {
    let v4 = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
        && TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok();
    let v6_here = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_ok();
    v4 && (!v6_here
        || (UdpSocket::bind((Ipv6Addr::UNSPECIFIED, port)).is_ok()
            && TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).is_ok()))
}
