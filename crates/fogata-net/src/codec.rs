//! The CBOR codec of the member and friend protocols, with a bound on what a message may
//! become once decoded.
//!
//! A message is read whole (up to its size limit) before anyone knows who sent it, and
//! decoding happens before any check of the sender. Every CBOR data item, even an empty byte
//! string of one byte, becomes a value of 24 bytes or more, so 4 MiB of tiny items would take
//! a hundred megabytes and a tenth of a second of CPU to decode, from a peer that never
//! proved anything. Messages with more data items than one per 32 bytes of the largest
//! message (more than a whole group log, entry hash by entry hash, would need) are refused
//! before they are decoded.
//!
//! What is read is held before anything is checked too: a peer that opens many streams and
//! sends most of a message on each, then stalls, would make this device hold 4 MiB a stream
//! for as long as a request may take, from as many connections as it can open. So the bytes
//! being read are counted, all streams together, and a stream that would pass
//! [`MAX_READING_BYTES`] fails: requests, which anyone can send, and answers, which come only
//! to requests this device chose to send, each have a budget of their own, so a stranger's
//! requests never keep this device from reading the logs it asked for. Requests from peers
//! that are neither members nor friends here ([`Known`]) are read from a smaller budget of
//! their own, [`MAX_STRANGER_BYTES`], and one connection of theirs holds at most
//! [`MAX_STRANGER_LINK_BYTES`]: strangers that stall many streams keep other strangers out
//! for a while, never the requests of members and friends. Answers from such peers are read
//! the same way, from a budget of their own: this device asks whoever connects from the
//! local network to prove it is a member, and a stranger there that answered each such
//! question with most of a message and stalled kept every answer out, members' logs
//! included (audit 21-Dec, NW101).

use std::{
    collections::HashMap,
    io,
    net::IpAddr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

use fogata_crypto::DevicePublicKey;
use futures::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use libp2p::{
    PeerId, StreamProtocol,
    request_response::{self, cbor},
};
use serde::{Serialize, de::DeserializeOwned};

/// The CBOR codec of `libp2p`, refusing messages of too many data items.
pub(crate) struct Guarded<Req, Resp> {
    inner: cbor::codec::Codec<Req, Resp>,
    max_bytes: u64,
    known: Known,
    /// The peer of the connection this codec reads for, with what that connection's
    /// requests, and apart its answers, hold while the peer is a stranger; none in a codec
    /// not given to one. Apart: an answer read at once takes nothing from a request as
    /// large as a message may be.
    link: Option<(PeerId, Arc<Reading>, Arc<Reading>)>,
}

impl<Req, Resp> Guarded<Req, Resp> {
    /// Messages of up to `max_bytes` each way, read from peers `known` tells.
    pub(crate) fn new(max_bytes: u64, known: Known) -> Self {
        Self {
            inner: cbor::codec::Codec::default()
                .set_request_size_maximum(max_bytes)
                .set_response_size_maximum(max_bytes),
            max_bytes,
            known,
            link: None,
        }
    }
}

/// The peers proven members or friends here, kept by the node for the codecs, which read
/// requests from others from a budget of their own (see the module); and the network each
/// peer talks from, each network of strangers holding a part of their budget at most
/// ([`MAX_STRANGER_SOURCE_BYTES`]).
#[derive(Clone, Default)]
pub(crate) struct Known(Arc<Mutex<KnownPeers>>);

#[derive(Default)]
pub(crate) struct KnownPeers {
    /// The device each is.
    proven: HashMap<PeerId, DevicePublicKey>,
    /// The network each peer with a direct connection talks from (an IPv4 address, an IPv6
    /// /64).
    sources: HashMap<PeerId, IpAddr>,
    /// What strangers from each network hold, while one of theirs is read.
    readings: HashMap<IpAddr, Weak<Reading>>,
    /// What each proven device's requests, and its answers, hold while one is read.
    proven_readings: HashMap<(DevicePublicKey, bool), Weak<Reading>>,
}

impl Known {
    pub(crate) fn add(&self, peer: PeerId, device: DevicePublicKey) {
        crate::locked(&self.0).proven.insert(peer, device);
    }

    pub(crate) fn remove(&self, peer: &PeerId) {
        crate::locked(&self.0).proven.remove(peer);
    }

    fn has(&self, peer: &PeerId) -> bool {
        crate::locked(&self.0).proven.contains_key(peer)
    }

    /// Notes that `peer` talks from `ip` (a direct connection of its own), or from no
    /// network known (`None`: it has none left, or only through a relay).
    pub(crate) fn set_source(&self, peer: PeerId, ip: Option<IpAddr>) {
        let mut known = crate::locked(&self.0);
        match ip {
            Some(ip) => {
                known.sources.insert(peer, crate::strangers::network_of(ip));
            }
            None => {
                known.sources.remove(&peer);
            }
        }
    }

    /// What a proven peer's message holds besides the budget of members and friends: its own
    /// device's part, for its requests and its answers (`answer`) each, whatever connections
    /// they come on, and whatever peers it is at once: each start of the app is another
    /// (audit 21-Dec, NW206: one member with 16 streams stalled held all of it, and
    /// every other's messages were refused).
    fn proven_part(&self, peer: &PeerId, answer: bool) -> Vec<Arc<Reading>> {
        let mut known = crate::locked(&self.0);
        known.proven_readings.retain(|_, r| r.strong_count() > 0);
        // No longer proven, in the moment since that was asked: the budget of all bounds it.
        let Some(device) = known.proven.get(peer).copied() else {
            return Vec::new();
        };
        let key = (device, answer);
        let reading = known
            .proven_readings
            .get(&key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(Reading::new(MAX_PROVEN_BYTES)));
        known.proven_readings.insert(key, Arc::downgrade(&reading));
        vec![reading]
    }

    /// What a stranger's message on `link` holds besides the strangers' budget: its
    /// connection's part, and its network's while it talks from one known (audit 21-Dec,
    /// NW102: one host with a few connections held all of it, and the others' messages
    /// waited).
    fn stranger_parts(&self, peer: &PeerId, link: &Arc<Reading>) -> Vec<Arc<Reading>> {
        let mut known = crate::locked(&self.0);
        let mut parts = vec![link.clone()];
        known.readings.retain(|_, r| r.strong_count() > 0);
        if let Some(source) = known.sources.get(peer).copied() {
            let reading = known
                .readings
                .get(&source)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| Arc::new(Reading::new(MAX_STRANGER_SOURCE_BYTES)));
            known.readings.insert(source, Arc::downgrade(&reading));
            parts.push(reading);
        }
        parts
    }
}

/// Most bytes of messages being read at once, all streams together, for requests and for
/// answers each (see the module): sixteen whole logs at once, far more than honest devices
/// send one device together, and a bound on what streams that stall make it hold.
pub(crate) const MAX_READING_BYTES: usize = 64 << 20;

/// Most bytes of one member's or friend's requests being read at once, and of its answers:
/// a quarter of all, four whole logs at once.
pub(crate) const MAX_PROVEN_BYTES: usize = MAX_READING_BYTES / 4;

/// Most bytes of requests being read at once from peers that are neither members nor
/// friends here, all streams together, and from one connection of theirs: what strangers
/// send is small (a challenge, a hello, a friend request), and a whole message still fits.
pub(crate) const MAX_STRANGER_BYTES: usize = 16 << 20;
pub(crate) const MAX_STRANGER_LINK_BYTES: usize = 4 << 20;
/// Most bytes of strangers' messages being read at once from one network (an IPv4 address,
/// an IPv6 /64), whatever peers and connections they come on: half the strangers' budget,
/// so that one host no longer keeps the others' messages out, while a whole message and
/// another still fit (a joining device's profile, then its next request).
pub(crate) const MAX_STRANGER_SOURCE_BYTES: usize = MAX_STRANGER_BYTES / 2;

/// The room a message is first given: a message takes room as it comes, never all its limit
/// up front, so a stream that sends little holds little. Room doubles as it fills.
const READ_STEP: usize = 64 << 10;

/// Bytes being read at once, all streams together (see the module).
pub(crate) struct Reading {
    held: AtomicUsize,
    max: usize,
}

impl Reading {
    pub(crate) const fn new(max: usize) -> Self {
        Self {
            held: AtomicUsize::new(0),
            max,
        }
    }

    /// Takes `bytes` more, unless that passes the most.
    fn take(&self, bytes: usize) -> bool {
        let mut held = self.held.load(Ordering::Acquire);
        loop {
            let Some(after) = held.checked_add(bytes).filter(|after| *after <= self.max) else {
                return false;
            };
            match self
                .held
                .compare_exchange_weak(held, after, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(now) => held = now,
            }
        }
    }

    /// Takes `bytes` while nothing at all is held.
    fn take_first(&self, bytes: usize) -> bool {
        bytes <= self.max
            && self
                .held
                .compare_exchange(0, bytes, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    fn give_back(&self, bytes: usize) {
        self.held.fetch_sub(bytes, Ordering::AcqRel);
    }

    /// The bytes held now, for tests.
    #[cfg(test)]
    fn held(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }
}

/// The bytes of requests being read, from members and friends.
static REQUESTS: Reading = Reading::new(MAX_READING_BYTES);
/// The bytes of requests being read, from strangers.
static STRANGERS: Reading = Reading::new(MAX_STRANGER_BYTES);
/// The bytes of answers being read, to requests this device sent, from members and friends.
static ANSWERS: Reading = Reading::new(MAX_READING_BYTES);
/// The bytes of answers being read, to requests this device sent, from strangers.
static STRANGER_ANSWERS: Reading = Reading::new(MAX_STRANGER_BYTES);

/// What one message being read holds of a [`Reading`]: given back when dropped, once the
/// message is decoded or refused.
struct Held<'a> {
    reading: &'a Reading,
    /// What the message's connection, and the network it comes from, hold too, when they
    /// count apart.
    also: Vec<Arc<Reading>>,
    bytes: usize,
    /// Of `bytes`, those held outside `reading`, which was full (see [`Self::grow`]).
    apart: usize,
}

impl Held<'_> {
    /// Holds `more` bytes more, unless that passes what may be read at once. The first
    /// [`READ_STEP`] of a message is held even with its budget full, while its sender (a
    /// proven peer; a stranger's network, or its connection with no network known) holds
    /// nothing else: what
    /// strangers have to say first (a challenge, a hello, a proof) fits in it, so a few
    /// hosts that fill the budget no longer keep everyone else from being verified (audit
    /// 21-Dec, NW201). The connections open to strangers bound what is held so.
    fn grow(&mut self, more: usize) -> io::Result<()> {
        let mut also = self.also.as_slice();
        let mut apart = 0;
        if !self.reading.take(more) {
            let first = self.bytes == 0 && more <= READ_STEP;
            match also.split_last() {
                Some((source, rest)) if first && source.take_first(more) => {
                    apart = more;
                    also = rest;
                }
                _ => return Err(too_many()),
            }
        }
        for (i, other) in also.iter().enumerate() {
            if !other.take(more) {
                if apart == 0 {
                    self.reading.give_back(more);
                } else if let Some(source) = self.also.last() {
                    source.give_back(more);
                }
                for taken in &also[..i] {
                    taken.give_back(more);
                }
                return Err(too_many());
            }
        }
        self.bytes += more;
        self.apart += apart;
        Ok(())
    }
}

fn too_many() -> io::Error {
    io::Error::new(
        io::ErrorKind::OutOfMemory,
        "too many messages being read at once",
    )
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.reading.give_back(self.bytes - self.apart);
        for other in &self.also {
            other.give_back(self.bytes);
        }
    }
}

/// Reads a whole message of up to `max_bytes`, refusing one of more data items than one per
/// 32 bytes of that, for the inner codec to decode; and one that would make the messages
/// being read at once hold more than `reading` allows, or than any of `also` does. What it holds is
/// given back once what is returned with it is dropped.
async fn read_checked<'a, T>(
    io: &mut T,
    max_bytes: u64,
    reading: &'a Reading,
    also: Vec<Arc<Reading>>,
) -> io::Result<(futures::io::Cursor<Vec<u8>>, Held<'a>)>
where
    T: AsyncRead + Unpin + Send,
{
    let max = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let mut held = Held {
        reading,
        also,
        bytes: 0,
        apart: 0,
    };
    // Read so far: `bytes[..filled]`; the rest is room made, zeroed once when made. A
    // stream that sends a byte at a time costs a byte at a time, not a new part each read.
    let mut bytes: Vec<u8> = Vec::new();
    let mut filled = 0;
    while filled < max {
        if filled == bytes.len() {
            // Room for more is held before it is made: twice as much, up to the limit.
            let room = (bytes.len() * 2).max(READ_STEP).min(max);
            held.grow(room - bytes.len())?;
            bytes.reserve_exact(room - bytes.len());
            bytes.resize(room, 0);
        }
        let n = match io.read(&mut bytes[filled..]).await {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        filled += n;
    }
    bytes.truncate(filled);
    let max_items = usize::try_from(max_bytes / 32).unwrap_or(usize::MAX);
    if too_many_items(&bytes, max_items) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message of too many data items",
        ));
    }
    Ok((futures::io::Cursor::new(bytes), held))
}

impl<Req, Resp> Clone for Guarded<Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            max_bytes: self.max_bytes,
            known: self.known.clone(),
            link: self.link.clone(),
        }
    }
}

impl<Req, Resp> request_response::Codec for Guarded<Req, Resp>
where
    Req: Send + Serialize + DeserializeOwned,
    Resp: Send + Serialize + DeserializeOwned,
{
    type Protocol = StreamProtocol;
    type Request = Req;
    type Response = Resp;

    /// One for each connection, counting what a stranger's requests on it hold.
    fn for_connection(&self, peer: &PeerId) -> Self {
        Self {
            link: Some((
                *peer,
                Arc::new(Reading::new(MAX_STRANGER_LINK_BYTES)),
                Arc::new(Reading::new(MAX_STRANGER_LINK_BYTES)),
            )),
            ..self.clone()
        }
    }

    async fn read_request<T>(&mut self, protocol: &StreamProtocol, io: &mut T) -> io::Result<Req>
    where
        T: AsyncRead + Unpin + Send,
    {
        let (reading, also) = match &self.link {
            Some((peer, link, _)) if !self.known.has(peer) => {
                (&STRANGERS, self.known.stranger_parts(peer, link))
            }
            Some((peer, ..)) => (&REQUESTS, self.known.proven_part(peer, false)),
            None => (&REQUESTS, Vec::new()),
        };
        let (mut checked, _held) = read_checked(io, self.max_bytes, reading, also).await?;
        self.inner.read_request(protocol, &mut checked).await
    }

    async fn read_response<T>(&mut self, protocol: &StreamProtocol, io: &mut T) -> io::Result<Resp>
    where
        T: AsyncRead + Unpin + Send,
    {
        let (reading, also) = match &self.link {
            Some((peer, _, link)) if !self.known.has(peer) => {
                (&STRANGER_ANSWERS, self.known.stranger_parts(peer, link))
            }
            Some((peer, ..)) => (&ANSWERS, self.known.proven_part(peer, true)),
            None => (&ANSWERS, Vec::new()),
        };
        let (mut checked, _held) = read_checked(io, self.max_bytes, reading, also).await?;
        self.inner.read_response(protocol, &mut checked).await
    }

    async fn write_request<T>(
        &mut self,
        protocol: &StreamProtocol,
        io: &mut T,
        request: Req,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        self.inner.write_request(protocol, io, request).await
    }

    async fn write_response<T>(
        &mut self,
        protocol: &StreamProtocol,
        io: &mut T,
        response: Resp,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        self.inner.write_response(protocol, io, response).await
    }
}

/// Whether `bytes`, read as CBOR, hold more than `max` data items. Counts the head of every
/// item (a break code is none) and skips the contents of byte and text strings; it takes
/// one step per byte at most and never fails. Malformed CBOR is left for the decoder to
/// refuse.
pub(crate) fn too_many_items(bytes: &[u8], max: usize) -> bool {
    let mut at = 0usize;
    let mut items = 0usize;
    while let Some(&initial) = bytes.get(at) {
        at += 1;
        if initial == 0xff {
            continue;
        }
        items += 1;
        if items > max {
            return true;
        }
        let major = initial >> 5;
        let width = match initial & 0x1f {
            0..=23 => 0,
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            // An indefinite length: its parts or items follow as items of their own.
            31 => continue,
            _ => return false,
        };
        let Some(argument) = bytes.get(at..at + width) else {
            return false;
        };
        let value = if width == 0 {
            u64::from(initial & 0x1f)
        } else {
            argument.iter().fold(0u64, |v, b| (v << 8) | u64::from(*b))
        };
        at += width;
        if matches!(major, 2 | 3) {
            match usize::try_from(value).ok().and_then(|n| at.checked_add(n)) {
                Some(next) => at = next,
                None => return false,
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> DevicePublicKey {
        fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key()
    }

    /// Damaged copies of `good`, as a hostile peer could send: bits flipped, bytes and
    /// lengths changed, cut short, grown, and plain noise. The same ones every run.
    fn damaged(good: &[u8], seed: u64) -> Vec<Vec<u8>> {
        let mut x = seed | 1;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as usize
        };
        (0..2000)
            .map(|_| {
                let mut bytes = good.to_vec();
                let at = next() % (bytes.len() + 1);
                match next() % 6 {
                    0 if at < bytes.len() => bytes[at] ^= 1 << (next() % 8),
                    1 if at < bytes.len() => bytes[at] = next() as u8,
                    2 => bytes.truncate(at),
                    3 => {
                        let extra: Vec<u8> = (0..next() % 64).map(|_| next() as u8).collect();
                        bytes.splice(at..at, extra);
                    }
                    4 if at + 4 <= bytes.len() => {
                        let big = [u32::MAX, 0x8000_0000, 0x0100_0000][next() % 3];
                        bytes[at..at + 4].copy_from_slice(&big.to_be_bytes());
                    }
                    _ => bytes = (0..next() % 300).map(|_| next() as u8).collect(),
                }
                bytes
            })
            .collect()
    }

    /// A stream that sends `left` bytes, then nothing more, and does not end.
    struct Stalls {
        left: usize,
    }

    impl AsyncRead for Stalls {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<io::Result<usize>> {
            if self.left == 0 {
                return std::task::Poll::Pending;
            }
            let n = buf.len().min(self.left);
            buf[..n].fill(0x40);
            self.left -= n;
            std::task::Poll::Ready(Ok(n))
        }
    }

    #[test]
    fn a_message_read_in_parts_is_whole_and_gives_its_room_back() {
        let reading = Reading::new(MAX_READING_BYTES);
        // One byte string of several parts.
        let len = 3 * READ_STEP + 17;
        let mut message = vec![0x5a];
        message.extend(u32::try_from(len).unwrap().to_be_bytes());
        message.resize(5 + len, 7);
        let (checked, held) = futures::executor::block_on(read_checked(
            &mut futures::io::Cursor::new(message.clone()),
            4 << 20,
            &reading,
            Vec::new(),
        ))
        .unwrap();
        assert_eq!(checked.into_inner(), message);
        assert!(reading.held() >= message.len());
        drop(held);
        assert_eq!(reading.held(), 0);
        // One longer than the limit is cut there, as before, for the decoder to refuse.
        let (checked, _) = futures::executor::block_on(read_checked(
            &mut futures::io::Cursor::new(message),
            1000,
            &reading,
            Vec::new(),
        ))
        .unwrap();
        assert_eq!(checked.into_inner().len(), 1000);
    }

    #[test]
    fn streams_that_stall_hold_no_more_than_may_be_read_at_once() {
        use futures::FutureExt as _;
        let reading = Reading::new(4 * READ_STEP);
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        // Each sends one part and stalls: it holds room for the next too.
        let mut streams: Vec<_> = (0..2).map(|_| Stalls { left: READ_STEP }).collect();
        let mut stalled: Vec<_> = streams
            .iter_mut()
            .map(|io| read_checked(io, 4 << 20, &reading, Vec::new()).boxed())
            .collect();
        for read in &mut stalled {
            assert!(read.poll_unpin(&mut cx).is_pending());
        }
        assert_eq!(reading.held(), 4 * READ_STEP);
        // Another fails at once rather than hold more.
        let mut more = Stalls { left: 10 };
        let refused = read_checked(&mut more, 4 << 20, &reading, Vec::new())
            .boxed()
            .poll_unpin(&mut cx);
        match refused {
            std::task::Poll::Ready(Err(e)) => assert_eq!(e.kind(), io::ErrorKind::OutOfMemory),
            _ => panic!("read while all the room is held"),
        }
        assert_eq!(reading.held(), 4 * READ_STEP);
        // Once the stalled ones are dropped (their request timed out), all is given back and
        // a message is read again.
        drop(stalled);
        assert_eq!(reading.held(), 0);
        let read = futures::executor::block_on(read_checked(
            &mut futures::io::Cursor::new(vec![0x40; 100]),
            4 << 20,
            &reading,
            Vec::new(),
        ));
        assert!(read.is_ok());
    }

    /// A stream that sends one byte a read, noting the room each read is given.
    struct ByteByByte {
        left: usize,
        rooms: Vec<usize>,
    }

    impl AsyncRead for ByteByByte {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<io::Result<usize>> {
            self.rooms.push(buf.len());
            if self.left == 0 || buf.is_empty() {
                return std::task::Poll::Ready(Ok(0));
            }
            buf[0] = 0x40;
            self.left -= 1;
            std::task::Poll::Ready(Ok(1))
        }
    }

    /// Room is made, and zeroed, only as the message grows past it, by doubling: a peer that
    /// sends a byte at a time costs a byte at a time. Before, each read made a part anew.
    #[test]
    fn a_message_sent_a_byte_at_a_time_makes_room_a_few_times_only() {
        let reading = Reading::new(MAX_READING_BYTES);
        let len = 3 * READ_STEP + 5;
        let mut io = ByteByByte {
            left: len,
            rooms: Vec::new(),
        };
        let (checked, held) =
            futures::executor::block_on(read_checked(&mut io, 8 << 20, &reading, Vec::new()))
                .unwrap();
        assert_eq!(checked.into_inner().len(), len);
        // Room was made where a read was given no less than the one before.
        let made = 1 + io.rooms.windows(2).filter(|w| w[1] >= w[0]).count();
        assert!(made <= 4, "room made {made} times");
        assert_eq!(reading.held(), 4 * READ_STEP);
        drop(held);
        assert_eq!(reading.held(), 0);
    }

    /// A stranger's streams that stall hold no more than one connection of theirs may, from
    /// the strangers' budget: requests of a member on another connection are still read.
    #[test]
    fn a_strangers_stalled_requests_leave_members_room() {
        use futures::FutureExt as _;
        use request_response::Codec as _;
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let known = Known::default();
        let codec = Guarded::<fogata_proto::MemberRequest, fogata_proto::MemberResponse>::new(
            4 << 20,
            known.clone(),
        );
        let protocol = StreamProtocol::new("/fogata/member/1");
        let (stranger, member) = (PeerId::random(), PeerId::random());
        known.add(member, device());
        let mut theirs = codec.for_connection(&stranger);
        let mut streams: Vec<_> = (0..2)
            // Each holds twice what it sent: room for more.
            .map(|_| Stalls {
                left: MAX_STRANGER_LINK_BYTES / 4,
            })
            .collect();
        let mut codecs: Vec<_> = (0..3).map(|_| theirs.clone()).collect();
        let mut stalled = Vec::new();
        for (io, codec) in streams.iter_mut().zip(&mut codecs) {
            let mut read = request_response::Codec::read_request(codec, &protocol, io).boxed();
            assert!(read.poll_unpin(&mut cx).is_pending());
            stalled.push(read);
        }
        assert_eq!(STRANGERS.held(), MAX_STRANGER_LINK_BYTES);
        // Another on that connection fails at once.
        let mut more = Stalls { left: 10 };
        let refused = request_response::Codec::read_request(&mut theirs, &protocol, &mut more)
            .boxed()
            .poll_unpin(&mut cx);
        assert!(matches!(
            refused,
            std::task::Poll::Ready(Err(ref e)) if e.kind() == io::ErrorKind::OutOfMemory
        ));
        // The member's is read from the budget of members and friends.
        let mut ours = codec.for_connection(&member);
        let mut io = Stalls { left: 10 };
        let before = REQUESTS.held();
        let mut read = request_response::Codec::read_request(&mut ours, &protocol, &mut io).boxed();
        assert!(read.poll_unpin(&mut cx).is_pending());
        assert!(REQUESTS.held() > before);
        assert_eq!(STRANGERS.held(), MAX_STRANGER_LINK_BYTES);
        drop(read);
        drop(stalled);
        assert_eq!(STRANGERS.held(), 0);
    }

    /// A stranger's stalled answers hold a part of the strangers' budget, never what the
    /// answers of members and friends are read from (audit 21-Dec, NW101).
    #[test]
    fn a_strangers_stalled_answers_leave_members_room() {
        use futures::FutureExt as _;
        use request_response::Codec as _;
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let known = Known::default();
        let codec = Guarded::<fogata_proto::MemberRequest, fogata_proto::MemberResponse>::new(
            4 << 20,
            known.clone(),
        );
        let protocol = StreamProtocol::new("/fogata/member/1");
        let (stranger, member) = (PeerId::random(), PeerId::random());
        known.add(member, device());
        let theirs = codec.for_connection(&stranger);
        let mut streams: Vec<_> = (0..2)
            .map(|_| Stalls {
                left: MAX_STRANGER_LINK_BYTES / 4,
            })
            .collect();
        let mut codecs: Vec<_> = (0..2).map(|_| theirs.clone()).collect();
        let mut stalled = Vec::new();
        for (io, codec) in streams.iter_mut().zip(&mut codecs) {
            let mut read = request_response::Codec::read_response(codec, &protocol, io).boxed();
            assert!(read.poll_unpin(&mut cx).is_pending());
            stalled.push(read);
        }
        assert_eq!(STRANGER_ANSWERS.held(), MAX_STRANGER_LINK_BYTES);
        let mut more = Stalls { left: 10 };
        let mut another = theirs.clone();
        let refused = request_response::Codec::read_response(&mut another, &protocol, &mut more)
            .boxed()
            .poll_unpin(&mut cx);
        assert!(matches!(
            refused,
            std::task::Poll::Ready(Err(ref e)) if e.kind() == io::ErrorKind::OutOfMemory
        ));
        let mut ours = codec.for_connection(&member);
        let mut io = Stalls { left: 10 };
        let before = ANSWERS.held();
        let mut read =
            request_response::Codec::read_response(&mut ours, &protocol, &mut io).boxed();
        assert!(read.poll_unpin(&mut cx).is_pending());
        assert!(ANSWERS.held() > before);
        assert_eq!(STRANGER_ANSWERS.held(), MAX_STRANGER_LINK_BYTES);
        drop(read);
        drop(stalled);
        assert_eq!(STRANGER_ANSWERS.held(), 0);
    }

    /// With the strangers' budget full, held by a few networks, a small message from another
    /// network is still read, one at a time for each, and a large one is not (audit 21-Dec,
    /// NW201).
    #[test]
    fn a_small_message_is_read_with_the_strangers_budget_full() {
        use futures::FutureExt as _;
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let known = Known::default();
        let reading = Reading::new(MAX_STRANGER_BYTES);
        assert!(reading.take(MAX_STRANGER_BYTES));
        let peer = PeerId::random();
        let link = || Arc::new(Reading::new(MAX_STRANGER_LINK_BYTES));
        for source in [Some("198.51.100.4".parse().unwrap()), None] {
            known.set_source(peer, source);
            let parts = known.stranger_parts(&peer, &link());
            let mut io = Stalls { left: 10 };
            let mut read = read_checked(&mut io, 4 << 20, &reading, parts.clone()).boxed();
            assert!(read.poll_unpin(&mut cx).is_pending());
            // A second one beside it waits for the budget as before.
            let mut io = Stalls { left: 10 };
            let second = read_checked(&mut io, 4 << 20, &reading, parts.clone())
                .boxed()
                .poll_unpin(&mut cx);
            assert!(matches!(second, std::task::Poll::Ready(Err(_))));
            drop(read);
            // Larger than the first step: refused past it.
            let mut io = Stalls {
                left: READ_STEP + 1,
            };
            let large = read_checked(&mut io, 4 << 20, &reading, parts.clone())
                .boxed()
                .poll_unpin(&mut cx);
            assert!(matches!(large, std::task::Poll::Ready(Err(_))));
            assert!(parts.iter().all(|p| p.held() == 0));
            assert_eq!(reading.held(), MAX_STRANGER_BYTES);
        }
    }

    /// One member's or friend's messages hold a part of the budget of them all at most,
    /// whatever connections they come on and as whatever peers, its requests and its answers
    /// apart; another's are still read (audit 21-Dec, NW206).
    #[test]
    fn one_proven_peer_holds_a_part_of_the_budget() {
        use futures::FutureExt as _;
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let known = Known::default();
        let reading = Reading::new(MAX_READING_BYTES);
        // Four peers of one device, as an app started four times is, and one of another.
        let ones: Vec<PeerId> = (0..4).map(|_| PeerId::random()).collect();
        let (one, other) = (ones[0], PeerId::random());
        let same = device();
        ones.iter().for_each(|p| known.add(*p, same));
        known.add(other, device());
        let mut streams: Vec<_> = (0..16)
            .map(|_| Stalls {
                left: (2 << 20) + 1,
            })
            .collect();
        let mut reads: Vec<_> = streams
            .iter_mut()
            .enumerate()
            .map(|(i, io)| {
                let part = known.proven_part(&ones[i % 4], false);
                read_checked(io, 4 << 20, &reading, part).boxed()
            })
            .collect();
        let refused = reads
            .iter_mut()
            .filter_map(|read| read.poll_unpin(&mut cx).is_ready().then_some(()))
            .count();
        assert_eq!(refused, 12, "of sixteen, four whole messages are held");
        assert_eq!(reading.held(), MAX_PROVEN_BYTES);
        for (peer, answer) in [(other, false), (one, true)] {
            let mut io = Stalls {
                left: (2 << 20) + 1,
            };
            let part = known.proven_part(&peer, answer);
            let mut read = read_checked(&mut io, 4 << 20, &reading, part).boxed();
            assert!(read.poll_unpin(&mut cx).is_pending());
        }
        drop(reads);
        assert_eq!(reading.held(), 0);
    }

    /// Strangers from one network hold a part of the strangers' budget at most, whatever
    /// peers and connections they come on; one from another network is still read (audit
    /// 21-Dec, NW102).
    #[test]
    fn one_network_of_strangers_holds_a_part_of_their_budget() {
        use futures::FutureExt as _;
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let known = Known::default();
        let reading = Reading::new(MAX_STRANGER_BYTES);
        let host: IpAddr = "203.0.113.9".parse().unwrap();
        let (a, b, c, other) = (
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
        );
        for peer in [a, b, c] {
            known.set_source(peer, Some(host));
        }
        known.set_source(other, Some("198.51.100.4".parse().unwrap()));
        let link = || Arc::new(Reading::new(MAX_STRANGER_LINK_BYTES));
        // Two peers of the host, each on a connection of its own, fill the host's part.
        let mut streams: Vec<_> = (0..2)
            .map(|_| Stalls {
                left: MAX_STRANGER_SOURCE_BYTES / 4,
            })
            .collect();
        let mut stalled = Vec::new();
        for (io, peer) in streams.iter_mut().zip([a, b]) {
            let mut read =
                read_checked(io, 4 << 20, &reading, known.stranger_parts(&peer, &link())).boxed();
            assert!(read.poll_unpin(&mut cx).is_pending());
            stalled.push(read);
        }
        assert_eq!(reading.held(), MAX_STRANGER_SOURCE_BYTES);
        // A third of its peers, on a third connection, is refused.
        let mut more = Stalls { left: 10 };
        let refused = read_checked(
            &mut more,
            4 << 20,
            &reading,
            known.stranger_parts(&c, &link()),
        )
        .boxed()
        .poll_unpin(&mut cx);
        assert!(matches!(
            refused,
            std::task::Poll::Ready(Err(ref e)) if e.kind() == io::ErrorKind::OutOfMemory
        ));
        // Nothing it took is kept.
        assert_eq!(reading.held(), MAX_STRANGER_SOURCE_BYTES);
        // A stranger elsewhere is still read.
        let mut io = Stalls { left: 10 };
        let mut read = read_checked(
            &mut io,
            4 << 20,
            &reading,
            known.stranger_parts(&other, &link()),
        )
        .boxed();
        assert!(read.poll_unpin(&mut cx).is_pending());
        drop(read);
        drop(stalled);
        assert_eq!(reading.held(), 0);
        // Once nothing of the host's is read, its part goes.
        known.set_source(a, None);
        let parts = known.stranger_parts(&a, &link());
        assert_eq!(parts.len(), 1);
        assert!(crate::locked(&known.0).readings.is_empty());
    }

    #[test]
    fn items_are_counted_by_their_heads() {
        // [h'', h'0102', "ab", 7, -1, 1.5]
        let cbor = [
            0x86, 0x40, 0x42, 1, 2, 0x62, b'a', b'b', 0x07, 0x20, 0xf9, 0x3e, 0x00,
        ];
        assert!(!too_many_items(&cbor, 7));
        assert!(too_many_items(&cbor, 6));
        // An indefinite array of two empty byte strings, with its break code.
        let indefinite = [0x9f, 0x40, 0x40, 0xff];
        assert!(!too_many_items(&indefinite, 3));
        assert!(too_many_items(&indefinite, 2));
        // A string's contents are skipped, whatever they look like.
        let mut long = vec![0x59, 0x01, 0x00];
        long.extend([0x40; 256]);
        assert!(!too_many_items(&long, 1));
    }

    #[test]
    fn damaged_cbor_is_left_to_the_decoder() {
        // Cut short, a length beyond the end, reserved values: no panic, no refusal here.
        for bytes in [
            &[0x5a, 0xff, 0xff][..],
            &[0x5b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x40][..],
            &[0x1c, 0x40, 0x40][..],
            &[][..],
        ] {
            assert!(!too_many_items(bytes, 1));
        }
    }

    #[test]
    fn deeply_nested_or_damaged_messages_are_refused_without_a_panic() {
        use fogata_proto::{MemberRequest, MemberResponse};
        use libp2p::request_response::Codec as _;
        let read = |bytes: Vec<u8>| {
            futures::executor::block_on(async {
                let mut codec = Guarded::<MemberRequest, MemberResponse>::new(
                    4 * 1024 * 1024,
                    Known::default(),
                );
                let protocol = StreamProtocol::new(fogata_proto::MEMBER_PROTOCOL);
                codec
                    .read_request(&protocol, &mut futures::io::Cursor::new(bytes))
                    .await
            })
        };
        // A field the message does not have, skipped whatever it holds: here arrays inside
        // arrays, as deep as the bytes allow.
        let mut nested = vec![0xa1, 0x66];
        nested.extend(b"Roster");
        nested.extend([0xa2, 0x68]);
        nested.extend(b"group_id");
        nested.extend([0x40, 0x61, b'x']);
        nested.extend(vec![0x81u8; 100_000]);
        nested.push(0x00);
        assert!(read(nested).is_err());
        let good = futures::executor::block_on(async {
            let mut codec =
                Guarded::<MemberRequest, MemberResponse>::new(4 * 1024 * 1024, Known::default());
            let protocol = StreamProtocol::new(fogata_proto::MEMBER_PROTOCOL);
            let mut wire = Vec::new();
            let request = MemberRequest::Push {
                group_id: vec![1; 16],
                entries: vec![vec![2; 40].into(); 3],
            };
            codec
                .write_request(&protocol, &mut wire, request)
                .await
                .unwrap();
            wire
        });
        for bytes in damaged(&good, 1) {
            let _ = read(bytes);
        }
    }

    #[test]
    fn a_declined_leave_reads_with_older_devices_and_from_them() {
        use fogata_proto::{FRIEND_PROTOCOL, FriendRequest, FriendResponse};
        use libp2p::request_response::Codec as _;
        use serde::Deserialize;
        // The group request as older devices know it.
        #[derive(Debug, Deserialize, serde::Serialize)]
        enum Older {
            Group { entries: Vec<serde_bytes::ByteBuf> },
        }
        fn pass<A, B>(request: A) -> B
        where
            A: Serialize + DeserializeOwned + Send + 'static,
            B: Serialize + DeserializeOwned + Send + 'static,
        {
            futures::executor::block_on(async {
                let protocol = StreamProtocol::new(FRIEND_PROTOCOL);
                let mut wire = Vec::new();
                Guarded::<A, FriendResponse>::new(1024 * 1024, Known::default())
                    .write_request(&protocol, &mut wire, request)
                    .await
                    .unwrap();
                Guarded::<B, FriendResponse>::new(1024 * 1024, Known::default())
                    .read_request(&protocol, &mut futures::io::Cursor::new(wire))
                    .await
                    .unwrap()
            })
        }
        let entries = vec![serde_bytes::ByteBuf::from(vec![2; 40]); 2];
        let Older::Group { entries: read } = pass::<_, Older>(FriendRequest::Group {
            entries: entries.clone(),
            declined: Some(serde_bytes::ByteBuf::from(vec![9; 32])),
            part: None,
        });
        assert_eq!(read, entries);
        let FriendRequest::Group {
            entries: read,
            declined,
            part,
        } = pass::<_, FriendRequest>(Older::Group {
            entries: entries.clone(),
        })
        else {
            panic!("not a group");
        };
        assert_eq!((read, declined, part), (entries.clone(), None, None));
        let FriendRequest::Group { part, .. } = pass::<_, FriendRequest>(FriendRequest::Group {
            entries,
            declined: None,
            part: Some((2, 5)),
        }) else {
            panic!("not a group");
        };
        assert_eq!(part, Some((2, 5)));
    }

    #[test]
    fn away_reads_with_older_devices_and_from_them() {
        use fogata_proto::{MEMBER_PROTOCOL, MemberRequest, MemberResponse};
        use libp2p::request_response::Codec as _;
        use serde::Deserialize;
        // The presence request as older devices know it.
        #[derive(Debug, Deserialize, serde::Serialize)]
        enum Older {
            Presence { hidden: bool },
        }
        fn pass<A, B>(request: A) -> B
        where
            A: Serialize + DeserializeOwned + Send + 'static,
            B: Serialize + DeserializeOwned + Send + 'static,
        {
            futures::executor::block_on(async {
                let protocol = StreamProtocol::new(MEMBER_PROTOCOL);
                let mut wire = Vec::new();
                Guarded::<A, MemberResponse>::new(1024 * 1024, Known::default())
                    .write_request(&protocol, &mut wire, request)
                    .await
                    .unwrap();
                Guarded::<B, MemberResponse>::new(1024 * 1024, Known::default())
                    .read_request(&protocol, &mut futures::io::Cursor::new(wire))
                    .await
                    .unwrap()
            })
        }
        for (hidden, away) in [(false, false), (false, true), (true, false)] {
            let MemberRequest::Presence { hidden: h, away: a } =
                pass::<_, MemberRequest>(MemberRequest::Presence { hidden, away })
            else {
                panic!("not a presence");
            };
            assert_eq!((h, a), (hidden, away));
            let Older::Presence { hidden: h } =
                pass::<_, Older>(MemberRequest::Presence { hidden, away });
            assert_eq!(h, hidden);
        }
        let MemberRequest::Presence { hidden, away } =
            pass::<_, MemberRequest>(Older::Presence { hidden: true })
        else {
            panic!("not a presence");
        };
        assert_eq!((hidden, away), (true, false));
    }
}
