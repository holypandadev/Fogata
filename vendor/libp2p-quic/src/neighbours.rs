//! Fogata addition: whether the kernel knows the link-layer address of a host of the local
//! network, on Linux and Android.
//!
//! Replies to an address of the device's own networks wait in the kernel while the neighbour
//! is looked for, and count against the socket's send buffer (see `on_link`). That is why,
//! while the send queue is crowded, an unproven handshake from such an address gets a small
//! retry packet, and why those retries are bounded (`LINK_RETRIES` in `transport.rs`). A host
//! of the network that forges first packets from many addresses where no host is takes every
//! one of those places, and real peers of the network went unanswered with them. A real peer
//! asked for the device's own link-layer address before it sent its first packet (ARP, or
//! neighbour discovery for IPv6), and the kernel noted the peer's in turn; a reply to an
//! address whose neighbour the kernel knows leaves at once, whether a host is still there or
//! not, and waits for nothing. Such a handshake is answered as upstream does. A forged address
//! has no such entry unless the forger answers for it, and then the replies go to the forger
//! and wait for nothing either.
//!
//! The table is read with a netlink request (`RTM_GETNEIGH`). Where it is refused (Android
//! keeps it from apps), every address counts as unknown, as before.

// The reading and its checks are used on Linux and Android, and by the tests everywhere.
#![cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]

use std::{
    collections::HashSet,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long a reading of the table stands: a host of the network that forges first packets
/// from many addresses would otherwise have the whole table read for each, on the task that
/// runs the connections (audit 21-Dec, NW103). A real peer asked for this device's address
/// before its first packet, so its entry is older than that packet by a round trip; one
/// read within the last moment before the entry came takes a retry place, as before.
const READ_FOR: Duration = Duration::from_millis(100);

/// The neighbours that packets leave to at once, as last read, IPv4's and IPv6's.
type Reading = [Option<(Instant, HashSet<IpAddr>)>; 2];

/// Whether `ip` is among the neighbours `reading` holds of its family, read again by `read`
/// when that reading is older than [`READ_FOR`] at `now`; `None` when `read` is refused.
fn cached(
    reading: &Mutex<Reading>,
    ip: IpAddr,
    now: Instant,
    read: impl FnOnce() -> Option<Vec<(IpAddr, u16)>>,
) -> Option<bool> {
    let mut reading = reading.lock().unwrap_or_else(|e| e.into_inner());
    let slot = &mut reading[usize::from(ip.is_ipv6())];
    if let Some((at, known)) = slot
        && now.saturating_duration_since(*at) < READ_FOR
    {
        return Some(known.contains(&ip));
    }
    let known: HashSet<IpAddr> = read()?
        .into_iter()
        .filter(|(_, state)| sends_at_once(*state))
        .map(|(at, _)| at)
        .collect();
    let found = known.contains(&ip);
    *slot = Some((now, known));
    Some(found)
}

/// How long a table that was refused is left alone.
const REFUSED_FOR: Duration = Duration::from_secs(5 * 60);

/// Whether the table is asked for at `now`, last refused at `refused`.
fn may_ask(refused: Option<Instant>, now: Instant) -> bool {
    refused.is_none_or(|at| now.saturating_duration_since(at) >= REFUSED_FOR)
}

/// Whether the kernel holds a link-layer address for `ip` that a packet leaves with at once:
/// reachable, stale, waiting to be checked or being checked, set by hand, or needing none.
/// False where the table cannot be read.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn known(ip: IpAddr) -> bool {
    // A table refused is not asked for again for a while: a system that keeps it from the
    // app would log every refusal, and one refused once for want of a descriptor, say, is
    // read again later (audit 21-Dec, NW208).
    static REFUSED: Mutex<Option<Instant>> = Mutex::new(None);
    let refused = || REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    if !may_ask(*refused(), Instant::now()) {
        return false;
    }
    static READING: Mutex<Reading> = Mutex::new([None, None]);
    match cached(&READING, ip, Instant::now(), || table(ip)) {
        Some(found) => found,
        None => {
            if refused().replace(Instant::now()).is_none() {
                tracing::info!(
                    "the kernel's table of neighbours cannot be read: handshakes from the \
                     local network take retry places while the send queue is crowded"
                );
            }
            false
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn known(_ip: IpAddr) -> bool {
    false
}

// Neighbour states, as Linux's `neighbour.h` defines them.
const NUD_REACHABLE: u16 = 0x02;
const NUD_STALE: u16 = 0x04;
const NUD_DELAY: u16 = 0x08;
const NUD_PROBE: u16 = 0x10;
const NUD_NOARP: u16 = 0x40;
const NUD_PERMANENT: u16 = 0x80;

/// Whether a packet to a neighbour in `state` leaves at once (Linux's `neigh_event_send`
/// holds it only while the neighbour is incomplete, failed or new).
fn sends_at_once(state: u16) -> bool {
    state & (NUD_REACHABLE | NUD_STALE | NUD_DELAY | NUD_PROBE | NUD_NOARP | NUD_PERMANENT) != 0
}

const NLMSG_HDRLEN: usize = 16;
const NDMSG_LEN: usize = 12;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWNEIGH: u16 = 28;
const RTM_GETNEIGH: u16 = 30;
const NDA_DST: u16 = 1;

/// The neighbours of `ip`'s family, with their states; `None` where the table is refused.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn table(ip: IpAddr) -> Option<Vec<(IpAddr, u16)>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let family = match ip {
        IpAddr::V4(_) => libc::AF_INET,
        IpAddr::V6(_) => libc::AF_INET6,
    };
    // SAFETY: a plain socket call; the descriptor it returns is owned below.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // The kernel answers at once; a wait past this is a refusal.
    let wait = libc::timeval {
        tv_sec: 0,
        tv_usec: 200_000,
    };
    // SAFETY: the option's value points at `wait`, of the size given.
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const wait).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    let request = request(family as u8);
    // SAFETY: sends `request`'s bytes to the kernel (a zeroed address is the kernel's).
    let sent = unsafe {
        let mut to: libc::sockaddr_nl = std::mem::zeroed();
        to.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        libc::sendto(
            fd.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
            (&raw const to).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if sent != request.len() as isize {
        return None;
    }
    let mut entries = Vec::new();
    let mut buffer = vec![0u8; 32 * 1024];
    // A table of the local network is small; this bounds a strange one.
    for _ in 0..64 {
        // SAFETY: receives into `buffer`, of the length given.
        let got =
            unsafe { libc::recv(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0) };
        if got <= 0 {
            return None;
        }
        match parse(&buffer[..got as usize], &mut entries) {
            Parsed::More => {}
            Parsed::Done => return Some(entries),
            Parsed::Refused => return None,
        }
    }
    None
}

/// A dump request of the neighbours of `family`.
fn request(family: u8) -> Vec<u8> {
    let len = (NLMSG_HDRLEN + NDMSG_LEN) as u32;
    let mut message = Vec::with_capacity(len as usize);
    message.extend_from_slice(&len.to_ne_bytes());
    message.extend_from_slice(&RTM_GETNEIGH.to_ne_bytes());
    // NLM_F_REQUEST | NLM_F_DUMP
    message.extend_from_slice(&(0x01u16 | 0x300).to_ne_bytes());
    message.extend_from_slice(&1u32.to_ne_bytes());
    message.extend_from_slice(&0u32.to_ne_bytes());
    message.push(family);
    message.extend_from_slice(&[0; NDMSG_LEN - 1]);
    message
}

/// What one read of the answer said.
#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    More,
    Done,
    Refused,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Adds the neighbours in one read of the answer to `entries`.
fn parse(mut bytes: &[u8], entries: &mut Vec<(IpAddr, u16)>) -> Parsed {
    while bytes.len() >= NLMSG_HDRLEN {
        let Some(len) = u32_at(bytes, 0).map(|len| len as usize) else {
            return Parsed::Refused;
        };
        if len < NLMSG_HDRLEN || len > bytes.len() {
            return Parsed::Refused;
        }
        match u16_at(bytes, 4) {
            Some(NLMSG_DONE) => return Parsed::Done,
            Some(NLMSG_ERROR) => return Parsed::Refused,
            Some(RTM_NEWNEIGH) => {
                if let Some(entry) = neighbour(&bytes[NLMSG_HDRLEN..len]) {
                    entries.push(entry);
                }
            }
            _ => {}
        }
        bytes = &bytes[align(len).min(bytes.len())..];
    }
    Parsed::More
}

fn align(len: usize) -> usize {
    (len + 3) & !3
}

/// The address and state of one neighbour message's body.
fn neighbour(body: &[u8]) -> Option<(IpAddr, u16)> {
    let family = *body.first()?;
    let state = u16_at(body, 8)?;
    let mut attributes = body.get(NDMSG_LEN..)?;
    while attributes.len() >= 4 {
        let len = u16_at(attributes, 0)? as usize;
        if len < 4 || len > attributes.len() {
            return None;
        }
        if u16_at(attributes, 2)? == NDA_DST {
            let value = &attributes[4..len];
            let ip = match (i32::from(family), value.len()) {
                (f, 4) if f == AF_INET => IpAddr::from(<[u8; 4]>::try_from(value).ok()?),
                (f, 16) if f == AF_INET6 => IpAddr::from(<[u8; 16]>::try_from(value).ok()?),
                _ => return None,
            };
            return Some((ip, state));
        }
        attributes = &attributes[align(len).min(attributes.len())..];
    }
    None
}

// Address families, as Linux numbers them (the parser runs in tests on every system).
const AF_INET: i32 = 2;
const AF_INET6: i32 = 10;

#[cfg(test)]
mod tests {
    use super::*;

    /// One neighbour message of the answer, as the kernel writes it.
    fn message(family: u8, state: u16, dst: &[u8]) -> Vec<u8> {
        let mut body = vec![family, 0, 0, 0];
        body.extend_from_slice(&2i32.to_ne_bytes());
        body.extend_from_slice(&state.to_ne_bytes());
        body.extend_from_slice(&[0, 1]);
        // A link-layer address first, then the destination.
        body.extend_from_slice(&10u16.to_ne_bytes());
        body.extend_from_slice(&2u16.to_ne_bytes());
        body.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0, 0]);
        body.extend_from_slice(&(4 + dst.len() as u16).to_ne_bytes());
        body.extend_from_slice(&NDA_DST.to_ne_bytes());
        body.extend_from_slice(dst);
        let mut out = ((NLMSG_HDRLEN + body.len()) as u32).to_ne_bytes().to_vec();
        out.extend_from_slice(&RTM_NEWNEIGH.to_ne_bytes());
        out.extend_from_slice(&[0x02, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&body);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    fn done() -> Vec<u8> {
        let mut out = 20u32.to_ne_bytes().to_vec();
        out.extend_from_slice(&NLMSG_DONE.to_ne_bytes());
        out.extend_from_slice(&[0; 14]);
        out
    }

    /// The answer's neighbours are read with their states, through the end of the dump.
    #[test]
    fn the_table_is_read() {
        let mut answer = message(2, NUD_STALE, &[192, 168, 1, 20]);
        answer.extend(message(2, 0x20, &[192, 168, 1, 99]));
        let mut v6 = [0u8; 16];
        v6[0] = 0xfe;
        v6[1] = 0x80;
        v6[15] = 7;
        answer.extend(message(10, NUD_REACHABLE, &v6));
        let mut entries = Vec::new();
        assert_eq!(parse(&answer, &mut entries), Parsed::More);
        assert_eq!(parse(&done(), &mut entries), Parsed::Done);
        assert_eq!(
            entries,
            vec![
                ("192.168.1.20".parse().unwrap(), NUD_STALE),
                ("192.168.1.99".parse().unwrap(), 0x20),
                ("fe80::7".parse().unwrap(), NUD_REACHABLE),
            ]
        );
        let mut error = 20u32.to_ne_bytes().to_vec();
        error.extend_from_slice(&NLMSG_ERROR.to_ne_bytes());
        error.extend_from_slice(&[0; 14]);
        assert_eq!(parse(&error, &mut Vec::new()), Parsed::Refused);
        assert_eq!(parse(&answer[..30], &mut Vec::new()), Parsed::Refused);
    }

    /// Only a neighbour whose link-layer address the kernel holds lets a packet leave at once:
    /// not one being looked for (incomplete), one that never answered (failed) or a new one.
    #[test]
    fn only_a_known_neighbour_sends_at_once() {
        for state in [
            NUD_REACHABLE,
            NUD_STALE,
            NUD_DELAY,
            NUD_PROBE,
            NUD_NOARP,
            NUD_PERMANENT,
        ] {
            assert!(sends_at_once(state), "{state:#x}");
        }
        for state in [0x00, 0x01, 0x20] {
            assert!(!sends_at_once(state), "{state:#x}");
        }
    }

    /// Within a moment the table is read once for each family, however many ask (audit
    /// 21-Dec, NW103).
    #[test]
    fn the_table_is_read_once_a_moment() {
        let reading = Mutex::new([None, None]);
        let (a, b): (IpAddr, IpAddr) = (
            "192.168.1.7".parse().unwrap(),
            "192.168.1.8".parse().unwrap(),
        );
        let six: IpAddr = "fe80::7".parse().unwrap();
        let now = Instant::now();
        let mut reads = 0;
        let mut read = |entries: Vec<(IpAddr, u16)>| {
            reads += 1;
            Some(entries)
        };
        assert_eq!(
            cached(&reading, a, now, || read(vec![
                (a, NUD_REACHABLE),
                (b, 0x01)
            ])),
            Some(true)
        );
        // Within the moment, the same reading answers, for every address of the family.
        for (ip, known) in [(a, true), (b, false)] {
            assert_eq!(
                cached(&reading, ip, now + READ_FOR / 2, || panic!("read again")),
                Some(known)
            );
        }
        // The other family is read on its own.
        assert_eq!(
            cached(&reading, six, now, || read(vec![(six, NUD_STALE)])),
            Some(true)
        );
        // Past the moment, read again.
        assert_eq!(
            cached(&reading, b, now + READ_FOR, || read(vec![(
                b,
                NUD_REACHABLE
            )])),
            Some(true)
        );
        assert_eq!(reads, 3);
        // A refusal is told, and leaves the reading as it was.
        assert_eq!(cached(&reading, a, now + READ_FOR * 3, || None), None);
    }

    /// The table can be read where the tests run on Linux, for both families, and a made-up
    /// address of the documentation's network is unknown.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_answers() {
        assert!(table("192.0.2.1".parse().unwrap()).is_some());
        assert!(table("2001:db8::1".parse().unwrap()).is_some());
        assert!(!known("192.0.2.1".parse().unwrap()));
    }

    /// A table refused once is asked for again after a while, not at once.
    #[test]
    fn a_refused_table_is_asked_for_again_later() {
        let now = Instant::now();
        assert!(may_ask(None, now));
        assert!(!may_ask(Some(now), now + REFUSED_FOR / 2));
        assert!(may_ask(Some(now), now + REFUSED_FOR));
    }
}
