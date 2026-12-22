// Copyright 2017-2020 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use std::{
    collections::{
        HashMap, HashSet, VecDeque,
        hash_map::{DefaultHasher, Entry},
    },
    fmt,
    hash::{Hash, Hasher},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use futures::{
    channel::oneshot,
    future::{BoxFuture, Either},
    prelude::*,
    ready,
    stream::{SelectAll, StreamExt},
};
use if_watch::{IfEvent, IpNet};
use libp2p_core::{
    Endpoint, Transport,
    multiaddr::{Multiaddr, Protocol},
    transport::{DialOpts, ListenerId, PortUse, TransportError, TransportEvent},
};
use libp2p_identity::PeerId;
use socket2::{Domain, Socket, Type};

use crate::{
    ConnectError, Connecting, Connection, Error,
    config::{Config, QuinnConfig},
    hole_punching::hole_puncher,
    on_link::{self, DialRoom, Held, Turn},
    provider::Provider,
};

/// Implementation of the [`Transport`] trait for QUIC.
///
/// By default only QUIC Version 1 (RFC 9000) is supported. In the [`Multiaddr`] this maps to
/// [`libp2p_core::multiaddr::Protocol::QuicV1`].
/// The [`libp2p_core::multiaddr::Protocol::Quic`] codepoint is interpreted as QUIC version
/// draft-29 and only supported if [`Config::support_draft_29`] is set to `true`.
/// Note that in that case servers support both version an all QUIC listening addresses.
///
/// Version draft-29 should only be used to connect to nodes from other libp2p implementations
/// that do not support `QuicV1` yet. Support for it will be removed long-term.
/// See <https://github.com/multiformats/multiaddr/issues/145>.
#[derive(Debug)]
pub struct GenTransport<P: Provider> {
    /// Config for the inner [`quinn`] structs.
    quinn_config: QuinnConfig,
    /// Timeout for the [`Connecting`] future.
    handshake_timeout: Duration,
    /// Fogata: incoming connections being set up over every listener, and how many of
    /// them make a new one from an unproven address get a retry packet (see
    /// [`Config::retry_above`]); and how many retry packets were sent.
    pending_inbound: Arc<AtomicUsize>,
    retry_above: usize,
    retries: Arc<AtomicUsize>,
    /// Whether draft-29 is supported for dialing and listening.
    support_draft_29: bool,
    /// Streams of active [`Listener`]s.
    listeners: SelectAll<Listener<P>>,
    /// Dialer for each socket family if no matching listener exists.
    dialer: HashMap<SocketFamily, quinn::Endpoint>,
    /// Waker to poll the transport again when a new dialer or listener is added.
    waker: Option<Waker>,
    /// Holepunching attempts
    hole_punch_attempts: HashMap<SocketAddr, oneshot::Sender<Connecting>>,
    /// Fogata: the turns of dials to addresses of the device's own networks that have not
    /// answered yet (see `on_link`).
    dial_room: DialRoom,
    /// Fogata: see [`Config::sockets`].
    sockets: crate::Sockets,
}

#[expect(deprecated)]
impl<P: Provider> GenTransport<P> {
    /// Create a new [`GenTransport`] with the given [`Config`].
    pub fn new(config: Config) -> Self {
        let handshake_timeout = config.handshake_timeout;
        let retry_above = config.retry_above;
        let sockets = config.sockets.clone();
        let support_draft_29 = config.support_draft_29;
        let quinn_config = config.into();
        Self {
            listeners: SelectAll::new(),
            quinn_config,
            handshake_timeout,
            pending_inbound: Arc::new(AtomicUsize::new(0)),
            retry_above,
            retries: Arc::new(AtomicUsize::new(0)),
            dialer: HashMap::new(),
            waker: None,
            support_draft_29,
            hole_punch_attempts: Default::default(),
            dial_room: DialRoom::default(),
            sockets,
        }
    }

    /// Fogata: whether a dial to `ip` waits for its turn (see `on_link`), on the systems
    /// whose way of holding packets the turns are made for ([`TURNS`]): an address of one of
    /// the networks this device is on, or a link-local one (always on the link, whether or
    /// not an interface has an address of that range), but its loopback, that has not
    /// answered lately.
    fn needs_turn(&self, ip: &IpAddr) -> bool {
        TURNS && self.on_link(ip) && !self.dial_room.answers(ip)
    }

    /// Fogata: whether `ip` is on a link of this device: a link-local address, or one of
    /// the networks of its interfaces; never its loopback.
    fn on_link(&self, ip: &IpAddr) -> bool {
        on_link_in(self.listeners.iter().flat_map(|l| l.networks.iter()), ip)
    }

    /// Fogata: a turn to dial `peer` (when the dial names one) at `ip` with `cost` bytes of
    /// packets that may wait, when it needs one.
    fn turn(&self, ip: IpAddr, peer: Option<PeerId>, cost: usize) -> Option<Turn> {
        self.needs_turn(&ip)
            .then(|| self.dial_room.take(ip, peer, cost))
    }

    /// Create a new [`quinn::Endpoint`] with the given configs.
    fn new_endpoint(
        endpoint_config: quinn::EndpointConfig,
        server_config: Option<quinn::ServerConfig>,
        socket: UdpSocket,
    ) -> Result<quinn::Endpoint, Error> {
        use crate::provider::Runtime;
        match P::runtime() {
            #[cfg(feature = "tokio")]
            Runtime::Tokio => {
                let runtime = std::sync::Arc::new(quinn::TokioRuntime);
                let endpoint =
                    quinn::Endpoint::new(endpoint_config, server_config, socket, runtime)?;
                Ok(endpoint)
            }
            Runtime::Dummy => {
                let _ = endpoint_config;
                let _ = server_config;
                let _ = socket;
                let err = std::io::Error::other("no async runtime found");
                Err(Error::Io(err))
            }
        }
    }

    /// Extract the addr, quic version and peer id from the given [`Multiaddr`].
    fn remote_multiaddr_to_socketaddr(
        &self,
        addr: Multiaddr,
        check_unspecified_addr: bool,
    ) -> Result<
        (SocketAddr, ProtocolVersion, Option<PeerId>),
        TransportError<<Self as Transport>::Error>,
    > {
        let (socket_addr, version, peer_id) = multiaddr_to_socketaddr(&addr, self.support_draft_29)
            .ok_or_else(|| TransportError::MultiaddrNotSupported(addr.clone()))?;
        if check_unspecified_addr && (socket_addr.port() == 0 || socket_addr.ip().is_unspecified())
        {
            return Err(TransportError::MultiaddrNotSupported(addr));
        }
        Ok((socket_addr, version, peer_id))
    }

    /// Pick any listener to use for dialing.
    fn eligible_listener(&mut self, socket_addr: &SocketAddr) -> Option<&mut Listener<P>> {
        let mut listeners: Vec<_> = self
            .listeners
            .iter_mut()
            .filter(|l| {
                if l.is_closed {
                    return false;
                }
                SocketFamily::is_same(&l.socket_addr().ip(), &socket_addr.ip())
            })
            .filter(|l| {
                if socket_addr.ip().is_loopback() {
                    l.listening_addresses
                        .iter()
                        .any(|ip_addr| ip_addr.is_loopback())
                } else {
                    true
                }
            })
            .collect();
        match listeners.len() {
            0 => None,
            1 => listeners.pop(),
            _ => {
                // Pick any listener to use for dialing.
                // We hash the socket address to achieve determinism.
                let mut hasher = DefaultHasher::new();
                socket_addr.hash(&mut hasher);
                let index = hasher.finish() as usize % listeners.len();
                Some(listeners.swap_remove(index))
            }
        }
    }

    fn create_socket(&self, socket_addr: SocketAddr) -> io::Result<UdpSocket> {
        let socket = Socket::new(
            Domain::for_address(socket_addr),
            Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        if socket_addr.is_ipv6() {
            socket.set_only_v6(true)?;
        }

        socket.bind(&socket_addr.into())?;
        widen_send_buffer(socket2::SockRef::from(&socket));
        widen_receive_buffer(socket2::SockRef::from(&socket));

        Ok(socket.into())
    }

    /// Fogata: the socket of a dial that goes out from no listener.
    fn dialling_socket(socket_addr: SocketAddr) -> io::Result<UdpSocket> {
        let socket = UdpSocket::bind(socket_addr)?;
        widen_send_buffer(socket2::SockRef::from(&socket));
        widen_receive_buffer(socket2::SockRef::from(&socket));
        Ok(socket)
    }

    fn bound_socket(
        &mut self,
        socket_addr: SocketAddr,
        given: Option<UdpSocket>,
    ) -> Result<quinn::Endpoint, Error> {
        let socket_family = socket_addr.ip().into();
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
        let listen_socket_addr = match socket_family {
            SocketFamily::Ipv4 => SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
            SocketFamily::Ipv6 => SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0),
        };
        // Fogata: a socket given for this address first (see `sockets`).
        let socket = match given {
            Some(socket) => {
                widen_send_buffer(socket2::SockRef::from(&socket));
                widen_receive_buffer(socket2::SockRef::from(&socket));
                socket
            }
            None => Self::dialling_socket(listen_socket_addr)?,
        };
        let endpoint_config = self.quinn_config.endpoint_config.clone();
        let endpoint = Self::new_endpoint(endpoint_config, None, socket)?;
        Ok(endpoint)
    }
}

/// Fogata: the send buffer a socket asks for on Linux. A packet to an address on the local
/// network that no host answers for waits in the kernel for the neighbour to be found: up
/// to one default send buffer of packets for each such address, dropped after three
/// seconds, and counted against the socket's send buffer all the while. Dials to made-up
/// peers at such an address (a DHT node can name any number, at an address inside the
/// device's own network) filled a buffer of the default size, and the one socket then sent
/// nothing to any peer until they were dropped, calls' media included. The kernel gives
/// what `net.core.wmem_max` allows: with its default, twice the default buffer, so the
/// packets one such address holds leave half of it free. What dials to several such
/// addresses may leave waiting is bounded apart from this (see `on_link`).
#[cfg(any(target_os = "linux", target_os = "android"))]
const SEND_BUFFER: usize = 2 * 1024 * 1024;

/// Fogata: whether dials to the device's own networks take turns (see `on_link`): where
/// [`SEND_BUFFER`] is asked for, the systems whose figures the turns are made from and
/// measured on. Elsewhere every dial goes at once, as upstream.
const TURNS: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// Fogata: a dial whose turn comes with less than this left of its time is not started: a
/// handshake needs a round trip and more, and it would only leave packets waiting.
const MIN_LEFT: Duration = Duration::from_secs(1);

/// Fogata: whether `ip` is on a link of this device, whose interfaces' networks are
/// `networks`: a link-local address, or one of those networks; never its loopback.
fn on_link_in<'a>(mut networks: impl Iterator<Item = &'a IpNet>, ip: &IpAddr) -> bool {
    !ip.is_loopback() && (is_link_local(ip) || networks.any(|net| net.contains(ip)))
}

/// Fogata: how many retry packets may go to unproven addresses of the device's own networks
/// within [`on_link::LINGER`], on Linux and Android, where they may wait in the kernel as
/// long for a neighbour (see `on_link`). The kernel counts a retry packet (about 150 bytes)
/// as 1280 bytes at most: 64 KiB in all, which with the dials' [`on_link::IN_ALL`] and
/// [`on_link::VOUCHED_IN_ALL`] is 58% of what it gives the socket with `net.core.wmem_max` at
/// its default. Far more than the hosts of a home network start handshakes in seconds.
const LINK_RETRIES: usize = 64 * 1024 / 1280;

/// Fogata: past how many bytes in the socket's send queue (as the kernel counts them) a
/// handshake from an unproven address of the device's own networks gets a retry packet: what
/// the dials that take turns may leave waiting there ([`on_link::IN_ALL`] and
/// [`on_link::VOUCHED_IN_ALL`]). More than that is replies waiting for neighbours, or a
/// socket too busy to tell.
const CROWDED_ABOVE: usize = on_link::IN_ALL + on_link::VOUCHED_IN_ALL;

/// Fogata: whether a send queue of `queued` bytes is past [`CROWDED_ABOVE`]; a queue that
/// cannot be read counts as crowded.
fn crowded(queued: Option<usize>) -> bool {
    queued.is_none_or(|bytes| bytes > CROWDED_ABOVE)
}

/// Fogata: the bytes in `socket`'s send queue as the kernel counts them (packets waiting for
/// a neighbour included), on Linux and Android.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn queued(socket: &UdpSocket) -> Option<usize> {
    use std::os::fd::AsRawFd;
    let mut bytes: libc::c_int = 0;
    // SAFETY: SIOCOUTQ (TIOCOUTQ's number, as Linux's sockios.h defines it) writes one int
    // through the pointer, which points at `bytes`; the descriptor is the socket's own, open
    // while `socket` is borrowed.
    let result = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &mut bytes) };
    if result != 0 {
        // Then every unproven handshake on the link gets a retry: said once, for a system
        // that refuses the call (a policy that denies it on UDP sockets).
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                "the send queue of a QUIC socket cannot be read ({}): handshakes from the \
                 local network get a retry first",
                std::io::Error::last_os_error()
            );
        });
        return None;
    }
    Some(usize::try_from(bytes).unwrap_or(0))
}

/// Fogata: elsewhere no handshake gets this retry ([`TURNS`] is false there).
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn queued(_socket: &UdpSocket) -> Option<usize> {
    Some(0)
}

/// Fogata: what is done with a handshake from an address of whether it is `validated` (came
/// back with a retry's proof), `on_link` (of the device's own networks), one this device
/// `answers` lately, with `queued` bytes in the socket's send queue, and, asked last, whether
/// the kernel `knows` the address's neighbour (see `neighbours`; then the replies wait for
/// nothing) (see `poll_next`): `None`, answered as upstream does; `Some(true)`, a retry
/// packet; `Some(false)`, left unanswered, past [`LINK_RETRIES`].
/// A retry takes a place among those of addresses a host was at lately when `knew` says so
/// (see [`KNOWN_RETRIES`]).
#[allow(clippy::too_many_arguments)]
fn link_turn(
    validated: bool,
    on_link: bool,
    answers: bool,
    queued: Option<usize>,
    knows: impl FnOnce() -> bool,
    knew: impl FnOnce() -> on_link::Knew,
    retries: &mut LinkRetries,
    ip: IpAddr,
    now: Instant,
) -> Option<bool> {
    if !TURNS || validated || !on_link || answers || !crowded(queued) || knows() {
        return None;
    }
    Some(retries.take(ip, knew(), now))
}

/// Fogata: of [`LINK_RETRIES`], the places kept for addresses that had a connection, or
/// replied to a dial, within [`on_link::KNOWN_FOR`], those of proven peers, and those the
/// node vouches for (see `DialRoom::knew`). Where the kernel's table of neighbours
/// cannot be read (Android; see `neighbours`), a host of the network that forges first
/// packets from many addresses takes every other place, but takes these only by forging the
/// addresses of the device's own peers, and a few of each at most: a peer of the network that
/// was connected a moment ago (a phone that changed networks and came back, an app started
/// again) still gets a retry and comes back with its proof.
const KNOWN_RETRIES: usize = 16;

/// Fogata: of [`KNOWN_RETRIES`], those that addresses only vouched for may take: anyone on
/// the network has the node vouch for addresses, by answering mDNS as from them, so these
/// leave the rest to addresses where a host did answer (audit 21-Dec, NW208).
const VOUCHED_RETRIES: usize = KNOWN_RETRIES / 2;

/// Fogata: retry packets one address of the device's own networks may be sent within
/// [`on_link::LINGER`]: a host that is there comes back with the proof after one, so a few
/// cover a lost packet, and one address (forged or not) cannot take every place of
/// [`LINK_RETRIES`].
const LINK_RETRIES_PER_ADDRESS: usize = 3;

/// Fogata: the retry packets sent to unproven addresses of the device's own networks within
/// the last [`on_link::LINGER`], [`LINK_RETRIES`] at most, [`LINK_RETRIES_PER_ADDRESS`] to
/// one address.
#[derive(Debug, Default)]
struct LinkRetries {
    sent: VecDeque<(Instant, IpAddr)>,
    /// The same, to addresses a host was at lately: [`KNOWN_RETRIES`] at most, with those
    /// only vouched for, [`VOUCHED_RETRIES`] at most.
    known: VecDeque<(Instant, IpAddr)>,
    vouched: VecDeque<(Instant, IpAddr)>,
    /// Whether the bound was said in the log since it was last free.
    said: bool,
}

impl LinkRetries {
    /// Takes a place for a retry packet sent to `ip` `now`, if one is free: one of
    /// [`KNOWN_RETRIES`] when a host was there lately or the node vouches for it (`knew`),
    /// and when those are taken, or neither, one of the others.
    fn take(&mut self, ip: IpAddr, knew: on_link::Knew, now: Instant) -> bool {
        for sent in [&mut self.sent, &mut self.known, &mut self.vouched] {
            while sent
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= on_link::LINGER)
            {
                sent.pop_front();
            }
        }
        let to =
            |sent: &VecDeque<(Instant, IpAddr)>| sent.iter().filter(|(_, to)| *to == ip).count();
        if to(&self.sent) + to(&self.known) + to(&self.vouched) >= LINK_RETRIES_PER_ADDRESS {
            return false;
        }
        if self.known.len() + self.vouched.len() < KNOWN_RETRIES {
            match knew {
                on_link::Knew::Host => {
                    self.known.push_back((now, ip));
                    return true;
                }
                on_link::Knew::Vouched if self.vouched.len() < VOUCHED_RETRIES => {
                    self.vouched.push_back((now, ip));
                    return true;
                }
                _ => {}
            }
        }
        if self.sent.len() >= LINK_RETRIES - KNOWN_RETRIES {
            // Handshakes from the local network go unanswered while this lasts: said once
            // each time, so that it can be seen (many forged first packets, or a send queue
            // that stays full).
            if !std::mem::replace(&mut self.said, true) {
                tracing::warn!(
                    "every retry place for the local network is taken: unproven handshakes \
                     from it go unanswered for a while"
                );
            }
            return false;
        }
        self.said = false;
        self.sent.push_back((now, ip));
        true
    }
}

/// Fogata: IPv4 169.254.0.0/16 and IPv6 fe80::/10, on the link whatever the interfaces'
/// addresses say.
fn is_link_local(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_link_local(),
        IpAddr::V6(ip) => (ip.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Fogata: asks for [`SEND_BUFFER`] where packets that wait for a neighbour count against
/// the socket. A refusal leaves the default buffer.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn widen_send_buffer(socket: socket2::SockRef<'_>) {
    let _ = socket.set_send_buffer_size(SEND_BUFFER);
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn widen_send_buffer(_socket: socket2::SockRef<'_>) {}

/// Fogata: the receive buffer every socket asks for. One socket carries a call's media and
/// every other connection of the device, DHT nodes' included: at a node's start some 600 of
/// them answered within one second, a burst of small packets that filled the default buffer
/// while the endpoint was busy, and the kernel dropped what came in meanwhile, the call's
/// media with the rest (a quarter of a second of sound lost at the other end). The kernel
/// gives at most what it allows (on Linux `net.core.rmem_max`, with its default twice the
/// default buffer); a refusal leaves the default buffer.
const RECEIVE_BUFFER: usize = 4 * 1024 * 1024;

/// Fogata: asks for [`RECEIVE_BUFFER`].
fn widen_receive_buffer(socket: socket2::SockRef<'_>) {
    let _ = socket.set_recv_buffer_size(RECEIVE_BUFFER);
    #[cfg(windows)]
    if let Err(e) = pass_over_expired(&socket) {
        tracing::debug!("a UDP socket still tells of expired packets: {e}");
    }
}

/// Fogata: asks Windows not to fail a read of `socket` because a packet it sent before ran
/// out of hops on its way (`WSAENETRESET`): quinn passes over a refused one
/// (`WSAECONNRESET`), and ends the endpoint, listener and all, at any other error, which a
/// router on the way to any address dialled could cause.
#[cfg(windows)]
fn pass_over_expired(socket: &socket2::Socket) -> io::Result<()> {
    use std::{ffi::c_void, os::windows::io::AsRawSocket};
    /// `SIO_UDP_NETRESET`, as mstcpip.h defines it: `_WSAIOW(IOC_VENDOR, 15)`.
    const SIO_UDP_NETRESET: u32 = 0x8000_0000 | 0x1800_0000 | 15;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAIoctl(
            socket: usize,
            code: u32,
            input: *const c_void,
            input_bytes: u32,
            output: *mut c_void,
            output_bytes: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
            completion: *const c_void,
        ) -> i32;
    }
    let (tell, mut returned) = (0i32, 0u32);
    // SAFETY: the call reads one BOOL (four bytes) from `tell` and writes one u32 to
    // `returned`, both alive for the whole call, which is not overlapped (null) and so is
    // over when it returns; the socket is open while it is borrowed.
    let result = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as usize,
            SIO_UDP_NETRESET,
            (&raw const tell).cast(),
            4,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl<P: Provider> Transport for GenTransport<P> {
    type Output = (PeerId, Connection);
    type Error = Error;
    type ListenerUpgrade = Connecting;
    type Dial = BoxFuture<'static, Result<Self::Output, Self::Error>>;

    fn listen_on(
        &mut self,
        listener_id: ListenerId,
        addr: Multiaddr,
    ) -> Result<(), TransportError<Self::Error>> {
        let (socket_addr, version, _peer_id) = self.remote_multiaddr_to_socketaddr(addr, false)?;
        let endpoint_config = self.quinn_config.endpoint_config.clone();
        let server_config = self.quinn_config.server_config.clone();
        let socket = self.create_socket(socket_addr).map_err(Self::Error::from)?;

        let socket_c = Arc::new(socket.try_clone().map_err(Self::Error::from)?);
        self.sockets.listens(&socket_c);
        let endpoint = Self::new_endpoint(endpoint_config, Some(server_config), socket)?;
        let listener = Listener::new(
            listener_id,
            socket_c,
            endpoint,
            self.handshake_timeout,
            (
                self.pending_inbound.clone(),
                self.retry_above,
                self.retries.clone(),
            ),
            self.dial_room.clone(),
            version,
        )?;
        self.listeners.push(listener);

        if let Some(waker) = self.waker.take() {
            waker.wake();
        }

        // Remove dialer endpoint so that the endpoint is dropped once the last
        // connection that uses it is closed.
        // New outbound connections will use the bidirectional (listener) endpoint.
        self.dialer.remove(&socket_addr.ip().into());

        Ok(())
    }

    fn remove_listener(&mut self, id: ListenerId) -> bool {
        if let Some(listener) = self.listeners.iter_mut().find(|l| l.listener_id == id) {
            // Close the listener, which will eventually finish its stream.
            // `SelectAll` removes streams once they are finished.
            listener.close(Ok(()));
            true
        } else {
            false
        }
    }

    fn dial(
        &mut self,
        addr: Multiaddr,
        dial_opts: DialOpts,
    ) -> Result<Self::Dial, TransportError<Self::Error>> {
        let (socket_addr, version, peer_id) =
            self.remote_multiaddr_to_socketaddr(addr.clone(), true)?;

        match (dial_opts.role, dial_opts.port_use) {
            (Endpoint::Dialer, _) | (Endpoint::Listener, PortUse::Reuse) => {
                let endpoint = if let Some(listener) = dial_opts
                    .port_use
                    .eq(&PortUse::Reuse)
                    .then(|| self.eligible_listener(&socket_addr))
                    .flatten()
                {
                    listener.endpoint.clone()
                } else {
                    let socket_family = socket_addr.ip().into();

                    if dial_opts.port_use == PortUse::Reuse {
                        if let Some(occupied) = self.dialer.get(&socket_family) {
                            occupied.clone()
                        } else {
                            let endpoint = self.bound_socket(socket_addr, None)?;
                            self.dialer.insert(socket_family, endpoint.clone());
                            endpoint
                        }
                    } else {
                        let given = self.sockets.take(&socket_addr);
                        self.bound_socket(socket_addr, given)?
                    }
                };
                let handshake_timeout = self.handshake_timeout;
                let mut client_config = self.quinn_config.client_config.clone();
                if version == ProtocolVersion::Draft29 {
                    client_config.version(0xff00_001d);
                }
                // Fogata: a dial to the device's own network waits for room first, within
                // the time it has.
                let turn = self.turn(socket_addr.ip(), peer_id, on_link::DIAL_HOLDS);
                let room = self
                    .on_link(&socket_addr.ip())
                    .then(|| self.dial_room.clone());
                Ok(Box::pin(async move {
                    let started = Instant::now();
                    let waited = turn.is_some();
                    let held = wait_turn(turn, handshake_timeout).await?;
                    let left = handshake_timeout.saturating_sub(started.elapsed());
                    if waited && left < MIN_LEFT {
                        if let Some(held) = held {
                            held.unsent();
                        }
                        return Err(Error::NoTurn);
                    }
                    // This `"l"` seems necessary because an empty string is an invalid domain
                    // name. While we don't use domain names, the underlying rustls library
                    // is based upon the assumption that we do.
                    let connecting = match endpoint.connect_with(client_config, socket_addr, "l") {
                        Ok(connecting) => connecting,
                        Err(e) => {
                            if let Some(held) = held {
                                held.unsent();
                            }
                            return Err(ConnectError(e).into());
                        }
                    };
                    let _held = held;
                    Connecting::new(connecting, left, room).await
                }))
            }
            (Endpoint::Listener, _) => {
                let peer_id = peer_id.ok_or(TransportError::MultiaddrNotSupported(addr.clone()))?;

                let socket = self
                    .eligible_listener(&socket_addr)
                    .ok_or(TransportError::Other(
                        Error::NoActiveListenerForDialAsListener,
                    ))?
                    .try_clone_socket()
                    .map_err(Self::Error::from)?;

                tracing::debug!("Preparing for hole-punch from {addr}");

                let (sender, receiver) = oneshot::channel();

                match self.hole_punch_attempts.entry(socket_addr) {
                    Entry::Occupied(mut sender_entry) => {
                        // Stale senders, i.e. from failed hole punches are not removed.
                        // Thus, we can just overwrite a stale sender.
                        if !sender_entry.get().is_canceled() {
                            return Err(TransportError::Other(Error::HolePunchInProgress(
                                socket_addr,
                            )));
                        }
                        sender_entry.insert(sender);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(sender);
                    }
                };

                // Fogata: a punch to the device's own network waits for room first, within
                // the time it has, and holds it while it punches.
                let turn = self.turn(socket_addr.ip(), Some(peer_id), on_link::PUNCH_HOLDS);
                let timeout = self.handshake_timeout;
                let punching = async move {
                    let started = Instant::now();
                    let waited = turn.is_some();
                    let held = match wait_turn(turn, timeout).await {
                        Ok(held) => held,
                        Err(e) => return e,
                    };
                    let left = timeout.saturating_sub(started.elapsed());
                    if waited && left < MIN_LEFT {
                        if let Some(held) = held {
                            held.unsent();
                        }
                        return Error::NoTurn;
                    }
                    let _held = held;
                    hole_puncher::<P>(socket, socket_addr, left).await
                };

                Ok(Box::pin(async move {
                    futures::pin_mut!(punching);
                    match futures::future::select(receiver, punching).await {
                        Either::Left((message, _)) => {
                            let (inbound_peer_id, connection) = message
                                .expect(
                                    "hole punch connection sender is never dropped before receiver",
                                )
                                .await?;
                            if inbound_peer_id != peer_id {
                                tracing::warn!(
                                    peer=%peer_id,
                                    inbound_peer=%inbound_peer_id,
                                    socket_address=%socket_addr,
                                    "expected inbound connection from socket_address to resolve to peer but got inbound peer"
                                );
                            }
                            Ok((inbound_peer_id, connection))
                        }
                        Either::Right((hole_punch_err, _)) => Err(hole_punch_err),
                    }
                }))
            }
        }
    }

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        while let Poll::Ready(Some(ev)) = self.listeners.poll_next_unpin(cx) {
            match ev {
                TransportEvent::Incoming {
                    listener_id,
                    mut upgrade,
                    local_addr,
                    send_back_addr,
                } => {
                    let socket_addr =
                        multiaddr_to_socketaddr(&send_back_addr, self.support_draft_29)
                            .unwrap()
                            .0;

                    if let Some(sender) = self.hole_punch_attempts.remove(&socket_addr) {
                        match sender.send(upgrade) {
                            Ok(()) => continue,
                            Err(timed_out_holepunch) => {
                                upgrade = timed_out_holepunch;
                            }
                        }
                    }

                    return Poll::Ready(TransportEvent::Incoming {
                        listener_id,
                        upgrade,
                        local_addr,
                        send_back_addr,
                    });
                }
                _ => return Poll::Ready(ev),
            }
        }

        self.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Fogata: waits for `turn`, when there is one, for `timeout` at most: a dial that never
/// got its turn sent nothing, and says so ([`Error::NoTurn`]).
async fn wait_turn(turn: Option<Turn>, timeout: Duration) -> Result<Option<Held>, Error> {
    let Some(turn) = turn else {
        return Ok(None);
    };
    match futures::future::select(turn, futures_timer::Delay::new(timeout)).await {
        Either::Left((held, _)) => Ok(Some(held)),
        Either::Right(_) => Err(Error::NoTurn),
    }
}

impl From<Error> for TransportError<Error> {
    fn from(err: Error) -> Self {
        TransportError::Other(err)
    }
}

/// Listener for incoming connections.
struct Listener<P: Provider> {
    /// Id of the listener.
    listener_id: ListenerId,

    /// Version of the supported quic protocol.
    version: ProtocolVersion,

    /// Endpoint
    endpoint: quinn::Endpoint,

    /// An underlying copy of the socket to be able to hole punch with
    socket: Arc<UdpSocket>,

    /// A future to poll new incoming connections.
    accept: BoxFuture<'static, Option<quinn::Incoming>>,
    /// Timeout for connection establishment on inbound connections.
    handshake_timeout: Duration,
    /// Fogata: the transport's count of incoming connections being set up, the number of
    /// them past which an unproven address gets a retry packet, and the retries sent.
    pending_inbound: Arc<AtomicUsize>,
    retry_above: usize,
    retries: Arc<AtomicUsize>,

    /// Watcher for network interface changes.
    ///
    /// None if we are only listening on a single interface.
    if_watcher: Option<P::IfWatcher>,

    /// Whether the listener was closed and the stream should terminate.
    is_closed: bool,

    /// Pending event to reported.
    pending_event: Option<<Self as Stream>::Item>,

    /// The stream must be awaken after it has been closed to deliver the last event.
    close_listener_waker: Option<Waker>,

    listening_addresses: HashSet<IpAddr>,

    /// Fogata: the networks of the interfaces, from the interface watcher, and the turns of
    /// dials to them (see `on_link`).
    networks: HashSet<IpNet>,
    room: DialRoom,
    /// Fogata: when the retry packets to unproven addresses of those networks went, within
    /// the last [`on_link::LINGER`] (see [`LinkRetries`]).
    link_retries: LinkRetries,
}

impl<P: Provider> Listener<P> {
    fn new(
        listener_id: ListenerId,
        socket: Arc<UdpSocket>,
        endpoint: quinn::Endpoint,
        handshake_timeout: Duration,
        (pending_inbound, retry_above, retries): (Arc<AtomicUsize>, usize, Arc<AtomicUsize>),
        room: DialRoom,
        version: ProtocolVersion,
    ) -> Result<Self, Error> {
        let if_watcher;
        let pending_event;
        let mut listening_addresses = HashSet::new();
        let local_addr = socket.local_addr()?;
        if local_addr.ip().is_unspecified() {
            if_watcher = Some(P::new_if_watcher()?);
            pending_event = None;
        } else {
            if_watcher = None;
            listening_addresses.insert(local_addr.ip());
            let ma = socketaddr_to_multiaddr(&local_addr, version);
            pending_event = Some(TransportEvent::NewAddress {
                listener_id,
                listen_addr: ma,
            })
        }

        let endpoint_c = endpoint.clone();
        let accept = async move { endpoint_c.accept().await }.boxed();

        Ok(Listener {
            endpoint,
            socket,
            accept,
            listener_id,
            version,
            handshake_timeout,
            pending_inbound,
            retry_above,
            retries,
            if_watcher,
            is_closed: false,
            pending_event,
            close_listener_waker: None,
            listening_addresses,
            networks: HashSet::new(),
            room,
            link_retries: LinkRetries::default(),
        })
    }

    /// Report the listener as closed in a [`TransportEvent::ListenerClosed`] and
    /// terminate the stream.
    fn close(&mut self, reason: Result<(), Error>) {
        if self.is_closed {
            return;
        }
        self.endpoint.close(From::from(0u32), &[]);
        self.pending_event = Some(TransportEvent::ListenerClosed {
            listener_id: self.listener_id,
            reason,
        });
        self.is_closed = true;

        // Wake the stream to deliver the last event.
        if let Some(waker) = self.close_listener_waker.take() {
            waker.wake();
        }
    }

    /// Clone underlying socket (for hole punching).
    fn try_clone_socket(&self) -> std::io::Result<UdpSocket> {
        self.socket.try_clone()
    }

    fn socket_addr(&self) -> SocketAddr {
        self.socket
            .local_addr()
            .expect("Cannot fail because the socket is bound")
    }

    /// Poll for a next If Event.
    fn poll_if_addr(&mut self, cx: &mut Context<'_>) -> Poll<<Self as Stream>::Item> {
        let endpoint_addr = self.socket_addr();
        let Some(if_watcher) = self.if_watcher.as_mut() else {
            return Poll::Pending;
        };
        loop {
            match ready!(P::poll_if_event(if_watcher, cx)) {
                Ok(IfEvent::Up(inet)) => {
                    self.networks.insert(inet);
                    if let Some(listen_addr) =
                        ip_to_listenaddr(&endpoint_addr, inet.addr(), self.version)
                    {
                        tracing::debug!(
                            address=%listen_addr,
                            "New listen address"
                        );
                        self.listening_addresses.insert(inet.addr());
                        return Poll::Ready(TransportEvent::NewAddress {
                            listener_id: self.listener_id,
                            listen_addr,
                        });
                    }
                }
                Ok(IfEvent::Down(inet)) => {
                    self.networks.remove(&inet);
                    // Fogata: what answered, lingers or was vouched for may be of the network
                    // that went (see `on_link`).
                    self.room.forget_network();
                    if let Some(listen_addr) =
                        ip_to_listenaddr(&endpoint_addr, inet.addr(), self.version)
                    {
                        tracing::debug!(
                            address=%listen_addr,
                            "Expired listen address"
                        );
                        self.listening_addresses.remove(&inet.addr());
                        return Poll::Ready(TransportEvent::AddressExpired {
                            listener_id: self.listener_id,
                            listen_addr,
                        });
                    }
                }
                Err(err) => {
                    return Poll::Ready(TransportEvent::ListenerError {
                        listener_id: self.listener_id,
                        error: err.into(),
                    });
                }
            }
        }
    }
}

impl<P: Provider> Stream for Listener<P> {
    type Item = TransportEvent<<GenTransport<P> as Transport>::ListenerUpgrade, Error>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(event) = self.pending_event.take() {
                return Poll::Ready(Some(event));
            }
            if self.is_closed {
                return Poll::Ready(None);
            }
            if let Poll::Ready(event) = self.poll_if_addr(cx) {
                return Poll::Ready(Some(event));
            }

            match self.accept.poll_unpin(cx) {
                Poll::Ready(Some(incoming)) => {
                    let endpoint = self.endpoint.clone();
                    self.accept = async move { endpoint.accept().await }.boxed();

                    // Fogata: while the socket's send queue holds more than dials can leave
                    // in it ([`crowded`]), a sender at an address of the device's own
                    // networks that has not answered lately and has not proven it is sent a
                    // retry packet, a small one, and not the handshake's replies: on Linux
                    // they would wait in the kernel for a neighbour that may not be there
                    // (its first packet may be forged) and fill the send buffer, which dials
                    // to such addresses take turns not to (see `on_link`). A host that is
                    // there comes back with the proof, its neighbour found, one round trip
                    // later. A sender whose neighbour the kernel knows is answered at once
                    // (see `neighbours`): its replies wait for nothing. Past [`LINK_RETRIES`]
                    // such retries within [`on_link::LINGER`] ([`KNOWN_RETRIES`] of them kept
                    // for addresses a host was at lately), the sender is not answered and
                    // tries again. Below that, handshakes are
                    // answered as upstream does: a retry for every one slowed the network
                    // lab's `dht-liars` (FOGATA.md, change 8).
                    let ip = incoming.remote_address().ip();
                    let on_link = TURNS && on_link_in(self.networks.iter(), &ip);
                    let room = self.room.clone();
                    let turn = link_turn(
                        incoming.remote_address_validated(),
                        on_link,
                        on_link && self.room.answers(&ip),
                        if on_link {
                            queued(&self.socket)
                        } else {
                            Some(0)
                        },
                        || crate::neighbours::known(ip),
                        || room.knew(&ip),
                        &mut self.link_retries,
                        ip,
                        Instant::now(),
                    );
                    if let Some(retry) = turn {
                        if !retry {
                            incoming.ignore();
                            continue;
                        }
                        match incoming.retry() {
                            Ok(()) => self.retries.fetch_add(1, Ordering::SeqCst),
                            Err(e) => {
                                e.into_incoming().ignore();
                                0
                            }
                        };
                        continue;
                    }

                    // Fogata: past the limit, a sender that has not proven its address
                    // is sent a retry packet and comes back with the proof, or never does.
                    let incoming = if self.pending_inbound.load(Ordering::SeqCst)
                        >= self.retry_above
                        && !incoming.remote_address_validated()
                    {
                        match incoming.retry() {
                            Ok(()) => {
                                self.retries.fetch_add(1, Ordering::SeqCst);
                                continue;
                            }
                            Err(e) => e.into_incoming(),
                        }
                    } else {
                        incoming
                    };
                    let connecting = match incoming.accept() {
                        Ok(connecting) => connecting,
                        Err(error) => {
                            return Poll::Ready(Some(TransportEvent::ListenerError {
                                listener_id: self.listener_id,
                                error: Error::Connection(crate::ConnectionError(error)),
                            }));
                        }
                    };

                    let local_addr = socketaddr_to_multiaddr(&self.socket_addr(), self.version);
                    let remote_addr = connecting.remote_address();
                    let send_back_addr = socketaddr_to_multiaddr(&remote_addr, self.version);
                    // Fogata: only addresses on the device's links are noted (see `on_link`).
                    let room = on_link_in(self.networks.iter(), &remote_addr.ip())
                        .then(|| self.room.clone());

                    let event = TransportEvent::Incoming {
                        upgrade: Connecting::counted(
                            connecting,
                            self.handshake_timeout,
                            self.pending_inbound.clone(),
                            room,
                        ),
                        local_addr,
                        send_back_addr,
                        listener_id: self.listener_id,
                    };
                    return Poll::Ready(Some(event));
                }
                Poll::Ready(None) => {
                    self.close(Ok(()));
                    continue;
                }
                Poll::Pending => {}
            };

            self.close_listener_waker = Some(cx.waker().clone());

            return Poll::Pending;
        }
    }
}

impl<P: Provider> fmt::Debug for Listener<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("listener_id", &self.listener_id)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("is_closed", &self.is_closed)
            .field("pending_event", &self.pending_event)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtocolVersion {
    V1, // i.e. RFC9000
    Draft29,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SocketFamily {
    Ipv4,
    Ipv6,
}

impl SocketFamily {
    fn is_same(a: &IpAddr, b: &IpAddr) -> bool {
        matches!(
            (a, b),
            (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_))
        )
    }
}

impl From<IpAddr> for SocketFamily {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => SocketFamily::Ipv4,
            IpAddr::V6(_) => SocketFamily::Ipv6,
        }
    }
}

/// Turn an [`IpAddr`] reported by the interface watcher into a
/// listen-address for the endpoint.
///
/// For this, the `ip` is combined with the port that the endpoint
/// is actually bound.
///
/// Returns `None` if the `ip` is not the same socket family as the
/// address that the endpoint is bound to.
fn ip_to_listenaddr(
    endpoint_addr: &SocketAddr,
    ip: IpAddr,
    version: ProtocolVersion,
) -> Option<Multiaddr> {
    // True if either both addresses are Ipv4 or both Ipv6.
    if !SocketFamily::is_same(&endpoint_addr.ip(), &ip) {
        return None;
    }
    let socket_addr = SocketAddr::new(ip, endpoint_addr.port());
    Some(socketaddr_to_multiaddr(&socket_addr, version))
}

/// Tries to turn a QUIC multiaddress into a UDP [`SocketAddr`]. Returns None if the format
/// of the multiaddr is wrong.
fn multiaddr_to_socketaddr(
    addr: &Multiaddr,
    support_draft_29: bool,
) -> Option<(SocketAddr, ProtocolVersion, Option<PeerId>)> {
    let mut iter = addr.iter();
    let proto1 = iter.next()?;
    let proto2 = iter.next()?;
    let proto3 = iter.next()?;

    let mut peer_id = None;
    for proto in iter {
        match proto {
            Protocol::P2p(id) => {
                peer_id = Some(id);
            }
            _ => return None,
        }
    }
    let version = match proto3 {
        Protocol::QuicV1 => ProtocolVersion::V1,
        Protocol::Quic if support_draft_29 => ProtocolVersion::Draft29,
        _ => return None,
    };

    match (proto1, proto2) {
        (Protocol::Ip4(ip), Protocol::Udp(port)) => {
            Some((SocketAddr::new(ip.into(), port), version, peer_id))
        }
        (Protocol::Ip6(ip), Protocol::Udp(port)) => {
            Some((SocketAddr::new(ip.into(), port), version, peer_id))
        }
        _ => None,
    }
}

/// Turns an IP address and port into the corresponding QUIC multiaddr.
fn socketaddr_to_multiaddr(socket_addr: &SocketAddr, version: ProtocolVersion) -> Multiaddr {
    let quic_proto = match version {
        ProtocolVersion::V1 => Protocol::QuicV1,
        ProtocolVersion::Draft29 => Protocol::Quic,
    };
    Multiaddr::empty()
        .with(socket_addr.ip().into())
        .with(Protocol::Udp(socket_addr.port()))
        .with(quic_proto)
}

#[cfg(test)]
#[cfg(feature = "tokio")]
mod tests {
    use futures::future::poll_fn;

    use super::{on_link::Knew, *};

    #[test]
    fn multiaddr_to_udp_conversion() {
        assert!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/1234".parse::<Multiaddr>().unwrap(),
                true
            )
            .is_none()
        );

        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/12345/quic-v1"
                    .parse::<Multiaddr>()
                    .unwrap(),
                false
            ),
            Some((
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345,),
                ProtocolVersion::V1,
                None
            ))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/255.255.255.255/udp/8080/quic-v1"
                    .parse::<Multiaddr>()
                    .unwrap(),
                false
            ),
            Some((
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)), 8080,),
                ProtocolVersion::V1,
                None
            ))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/55148/quic-v1/p2p/12D3KooW9xk7Zp1gejwfwNpfm6L9zH5NL4Bx5rm94LRYJJHJuARZ"
                    .parse::<Multiaddr>()
                    .unwrap(), false
            ),
            Some((SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
                55148,
            ), ProtocolVersion::V1, Some("12D3KooW9xk7Zp1gejwfwNpfm6L9zH5NL4Bx5rm94LRYJJHJuARZ".parse().unwrap())))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip6/::1/udp/12345/quic-v1".parse::<Multiaddr>().unwrap(),
                false
            ),
            Some((
                SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1)), 12345,),
                ProtocolVersion::V1,
                None
            ))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip6/ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff/udp/8080/quic-v1"
                    .parse::<Multiaddr>()
                    .unwrap(),
                false
            ),
            Some((
                SocketAddr::new(
                    IpAddr::V6(Ipv6Addr::new(
                        65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535,
                    )),
                    8080,
                ),
                ProtocolVersion::V1,
                None
            ))
        );

        assert!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/1234/quic".parse::<Multiaddr>().unwrap(),
                false
            )
            .is_none()
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/1234/quic".parse::<Multiaddr>().unwrap(),
                true
            ),
            Some((
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 1234,),
                ProtocolVersion::Draft29,
                None
            ))
        );
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn test_close_listener() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let config = Config::new(&keypair);
        let mut transport = crate::tokio::Transport::new(config);
        assert!(
            poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx))
                .now_or_never()
                .is_none()
        );

        // Run test twice to check that there is no unexpected behaviour if `Transport.listener`
        // is temporarily empty.
        for _ in 0..2 {
            let id = ListenerId::next();
            transport
                .listen_on(id, "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap())
                .unwrap();

            match poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx)).await {
                TransportEvent::NewAddress {
                    listener_id,
                    listen_addr,
                } => {
                    assert_eq!(listener_id, id);
                    assert!(
                        matches!(listen_addr.iter().next(), Some(Protocol::Ip4(a)) if !a.is_unspecified())
                    );
                    assert!(
                        matches!(listen_addr.iter().nth(1), Some(Protocol::Udp(port)) if port != 0)
                    );
                    assert!(matches!(listen_addr.iter().nth(2), Some(Protocol::QuicV1)));
                }
                e => panic!("Unexpected event: {e:?}"),
            }
            assert!(transport.remove_listener(id), "Expect listener to exist.");
            match poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx)).await {
                TransportEvent::ListenerClosed {
                    listener_id,
                    reason: Ok(()),
                } => {
                    assert_eq!(listener_id, id);
                }
                e => panic!("Unexpected event: {e:?}"),
            }
            // Poll once again so that the listener has the chance to return `Poll::Ready(None)` and
            // be removed from the list of listeners.
            assert!(
                poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx))
                    .now_or_never()
                    .is_none()
            );
            assert!(transport.listeners.is_empty());
        }
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn test_dialer_drop() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let config = Config::new(&keypair);
        let mut transport = crate::tokio::Transport::new(config);

        let _dial = transport
            .dial(
                "/ip4/123.45.67.8/udp/1234/quic-v1".parse().unwrap(),
                DialOpts {
                    role: Endpoint::Dialer,
                    port_use: PortUse::Reuse,
                },
            )
            .unwrap();

        assert!(transport.dialer.contains_key(&SocketFamily::Ipv4));
        assert!(!transport.dialer.contains_key(&SocketFamily::Ipv6));

        // Start listening so that the dialer and driver are dropped.
        transport
            .listen_on(
                ListenerId::next(),
                "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap(),
            )
            .unwrap();
        assert!(!transport.dialer.contains_key(&SocketFamily::Ipv4));
    }

    /// Fogata: Windows takes the request not to fail reads for packets that ran out of hops.
    #[cfg(windows)]
    #[test]
    fn windows_passes_over_expired_packets() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        pass_over_expired(&socket2::SockRef::from(&socket)).unwrap();
    }

    /// Fogata: on Linux a socket's packets to an address on the local network that no host
    /// answers for wait in the kernel, up to one default send buffer of them for each such
    /// address, and count against the socket until they are dropped. The socket asks for
    /// room for at least twice that, so one such address cannot stop it from sending.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_send_buffer_has_room_past_the_packets_one_silent_address_holds() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let transport = crate::tokio::Transport::new(Config::new(&keypair));
        let plain = UdpSocket::bind("127.0.0.1:0").unwrap();
        let default = socket2::SockRef::from(&plain).send_buffer_size().unwrap();

        let listening = transport
            .create_socket("127.0.0.1:0".parse().unwrap())
            .unwrap();
        let dialling =
            GenTransport::<crate::tokio::Provider>::dialling_socket("127.0.0.1:0".parse().unwrap())
                .unwrap();

        for socket in [&listening, &dialling] {
            let room = socket2::SockRef::from(socket).send_buffer_size().unwrap();
            assert!(
                room >= 2 * default,
                "{room} bytes, the default is {default}"
            );
        }
    }

    /// Fogata: a burst of packets from the device's other connections must not fill the
    /// socket's receive buffer at once and drop a call's media with them: every socket asks
    /// for at least twice the default room.
    #[test]
    fn the_receive_buffer_has_room_past_the_default() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let transport = crate::tokio::Transport::new(Config::new(&keypair));
        let plain = UdpSocket::bind("127.0.0.1:0").unwrap();
        let default = socket2::SockRef::from(&plain).recv_buffer_size().unwrap();

        let listening = transport
            .create_socket("127.0.0.1:0".parse().unwrap())
            .unwrap();
        let dialling =
            GenTransport::<crate::tokio::Provider>::dialling_socket("127.0.0.1:0".parse().unwrap())
                .unwrap();

        for socket in [&listening, &dialling] {
            let room = socket2::SockRef::from(socket).recv_buffer_size().unwrap();
            assert!(
                room >= 2 * default,
                "{room} bytes, the default is {default}"
            );
        }
    }

    /// Fogata: a dial to an address of a network this device is on waits for its turn
    /// (see `on_link`) unless that address answered lately; one to its loopback or to
    /// another network does not.
    #[tokio::test]
    async fn dials_to_the_devices_own_networks_take_turns() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let mut transport = crate::tokio::Transport::new(Config::new(&keypair));
        transport
            .listen_on(
                ListenerId::next(),
                "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap(),
            )
            .unwrap();
        for listener in transport.listeners.iter_mut() {
            listener.networks.insert("198.18.0.0/24".parse().unwrap());
            listener.networks.insert("127.0.0.0/8".parse().unwrap());
        }
        let own: IpAddr = "198.18.0.7".parse().unwrap();
        assert!(transport.on_link(&own));
        assert_eq!(
            transport.needs_turn(&own),
            TURNS,
            "only where the turns are kept"
        );
        assert!(!transport.on_link(&"198.18.1.7".parse().unwrap()));
        assert!(!transport.on_link(&"127.0.0.1".parse().unwrap()));
        // Link-local addresses are on the link, though no interface has one.
        assert!(transport.on_link(&"169.254.3.4".parse().unwrap()));
        assert!(transport.on_link(&"fe80::1".parse().unwrap()));
        let answered = transport.dial_room.answered(own);
        assert!(!transport.needs_turn(&own));
        drop(answered);
        assert!(!transport.needs_turn(&own), "answered a moment ago");
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn test_listens_ipv4_ipv6_separately() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let config = Config::new(&keypair);
        let mut transport = crate::tokio::Transport::new(config);
        let port = {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap().port()
        };

        transport
            .listen_on(
                ListenerId::next(),
                format!("/ip4/0.0.0.0/udp/{port}/quic-v1").parse().unwrap(),
            )
            .unwrap();
        transport
            .listen_on(
                ListenerId::next(),
                format!("/ip6/::/udp/{port}/quic-v1").parse().unwrap(),
            )
            .unwrap();
    }

    /// Fogata: with the limit at zero, every first packet gets a retry; the dialer comes
    /// back with the proof of its address and is accepted, counted while it is being set
    /// up and no longer once it is.
    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn an_unproven_address_past_the_limit_is_retried_and_then_accepted() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let mut config = Config::new(&keypair);
        config.retry_above = 0;
        let mut listener = crate::tokio::Transport::new(config);
        listener
            .listen_on(
                ListenerId::next(),
                "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            )
            .unwrap();
        let listen_addr = match poll_fn(|cx| Pin::new(&mut listener).as_mut().poll(cx)).await {
            TransportEvent::NewAddress { listen_addr, .. } => listen_addr,
            e => panic!("Unexpected event: {e:?}"),
        };
        let dialer_key = libp2p_identity::Keypair::generate_ed25519();
        let mut dialer = crate::tokio::Transport::new(Config::new(&dialer_key));
        let dial = dialer
            .dial(
                listen_addr,
                DialOpts {
                    role: Endpoint::Dialer,
                    port_use: PortUse::New,
                },
            )
            .unwrap();
        let (pending, retries) = (listener.pending_inbound.clone(), listener.retries.clone());
        let accept = async {
            loop {
                match poll_fn(|cx| Pin::new(&mut listener).as_mut().poll(cx)).await {
                    TransportEvent::Incoming { upgrade, .. } => {
                        assert_eq!(pending.load(Ordering::SeqCst), 1);
                        return upgrade.await.unwrap();
                    }
                    _ => continue,
                }
            }
        };
        let (dialed, (peer, _connection)) = futures::join!(dial, accept);
        dialed.unwrap();
        assert_eq!(peer, dialer_key.public().to_peer_id());
        // At least one: every unproven Initial that arrives is sent a retry, and on macOS
        // CI the dialer was once sent two.
        assert!(retries.load(Ordering::SeqCst) >= 1);
        assert_eq!(pending.load(Ordering::SeqCst), 0);
    }

    /// Handshakes are answered as upstream does until the send queue holds more than the
    /// dials may leave there, or cannot be read.
    #[test]
    fn only_a_crowded_send_queue_retries_unproven_addresses_of_the_link() {
        assert!(!crowded(Some(0)));
        assert!(!crowded(Some(CROWDED_ABOVE)));
        assert!(crowded(Some(CROWDED_ABOVE + 1)));
        assert!(crowded(None));
    }

    /// The send queue of an idle socket is read, and empty.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_send_queue_is_read() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_eq!(queued(&socket), Some(0));
    }

    /// A handshake gets a retry only from an unproven sender of the device's own networks
    /// that is not answered lately, while the send queue is crowded or cannot be read; past
    /// the bound, none; every other is answered as upstream.
    #[test]
    fn only_crowded_unproven_handshakes_of_the_link_get_a_retry() {
        let now = Instant::now();
        let crowded_queue = Some(CROWDED_ABOVE + 1);
        let ip: IpAddr = [192, 168, 1, 20].into();
        let turn = |validated, on_link, answers, queued| {
            link_turn(
                validated,
                on_link,
                answers,
                queued,
                || false,
                || Knew::No,
                &mut LinkRetries::default(),
                ip,
                now,
            )
        };
        let expected = if TURNS { Some(true) } else { None };
        assert_eq!(turn(false, true, false, crowded_queue), expected);
        assert_eq!(
            turn(false, true, false, None),
            expected,
            "unread counts as crowded"
        );
        assert_eq!(turn(false, true, false, Some(CROWDED_ABOVE)), None);
        assert_eq!(turn(true, true, false, crowded_queue), None, "proven");
        assert_eq!(
            turn(false, false, false, crowded_queue),
            None,
            "not of the link"
        );
        assert_eq!(
            turn(false, true, true, crowded_queue),
            None,
            "answered lately"
        );
        let mut retries = LinkRetries::default();
        for i in 0..LINK_RETRIES - KNOWN_RETRIES {
            let at = host(i);
            let _ = link_turn(
                false,
                true,
                false,
                crowded_queue,
                || false,
                || Knew::No,
                &mut retries,
                at,
                now,
            );
        }
        let past = link_turn(
            false,
            true,
            false,
            crowded_queue,
            || false,
            || Knew::No,
            &mut retries,
            ip,
            now,
        );
        assert_eq!(
            past,
            if TURNS { Some(false) } else { None },
            "past the bound"
        );
        // A sender whose neighbour the kernel knows is answered, every place taken or not,
        // and the kernel is asked only when nothing else decided.
        let known = link_turn(
            false,
            true,
            false,
            crowded_queue,
            || true,
            || Knew::No,
            &mut retries,
            ip,
            now,
        );
        assert_eq!(known, None, "a known neighbour, past the bound");
        let unasked = link_turn(
            false,
            true,
            false,
            Some(0),
            || panic!("asked"),
            || Knew::No,
            &mut retries,
            ip,
            now,
        );
        assert_eq!(unasked, None);
    }

    /// Host `i` of a /16 of the local network.
    fn host(i: usize) -> IpAddr {
        let i = u16::try_from(i).unwrap();
        [10, 0, (i >> 8) as u8, i as u8].into()
    }

    /// Retry packets to unproven addresses of the device's own networks are bounded within
    /// `LINGER`, and their places come back after it.
    #[test]
    fn retries_to_unproven_addresses_of_the_link_are_bounded_and_come_back() {
        assert_eq!(LINK_RETRIES, 51);
        let mut retries = LinkRetries::default();
        let start = Instant::now();
        for i in 0..LINK_RETRIES - KNOWN_RETRIES {
            assert!(retries.take(host(i), Knew::No, start));
        }
        assert!(
            !retries.take(host(1000), Knew::No, start + Duration::from_secs(1)),
            "past the bound"
        );
        assert!(
            retries.take(host(1000), Knew::No, start + on_link::LINGER),
            "a place back after LINGER"
        );
        for i in 1..LINK_RETRIES - KNOWN_RETRIES {
            assert!(
                retries.take(host(1000 + i), Knew::No, start + on_link::LINGER),
                "every place back"
            );
        }
        assert!(
            !retries.take(host(2000), Knew::No, start + on_link::LINGER),
            "and no more than the bound"
        );
    }

    /// One address takes a few retry places only, whatever is left for the others.
    #[test]
    fn one_address_takes_a_few_retry_places_only() {
        let mut retries = LinkRetries::default();
        let start = Instant::now();
        for _ in 0..LINK_RETRIES_PER_ADDRESS {
            assert!(retries.take(host(1), Knew::No, start));
        }
        assert!(!retries.take(host(1), Knew::No, start), "past its share");
        assert!(
            retries.take(host(2), Knew::No, start),
            "another still gets one"
        );
        assert!(
            retries.take(host(1), Knew::No, start + on_link::LINGER),
            "its places back after LINGER"
        );
    }

    /// Addresses the node only vouches for (anyone can have it do so) take half the places
    /// kept for known ones, and leave the rest (audit 21-Dec, NW208).
    #[test]
    fn addresses_only_vouched_for_leave_places_to_those_that_answered() {
        let mut retries = LinkRetries::default();
        let start = Instant::now();
        for i in 0..LINK_RETRIES - KNOWN_RETRIES {
            assert!(retries.take(host(i), Knew::No, start));
        }
        for i in 0..VOUCHED_RETRIES {
            assert!(retries.take(host(1000 + i), Knew::Vouched, start));
        }
        assert!(!retries.take(host(1500), Knew::Vouched, start));
        for i in 0..KNOWN_RETRIES - VOUCHED_RETRIES {
            assert!(retries.take(host(2000 + i), Knew::Host, start));
        }
        assert!(!retries.take(host(2500), Knew::Host, start));
    }

    /// Addresses a host was at lately have retry places of their own, which a crowd of
    /// others (forged from many addresses) does not take; past them they take the others',
    /// and one of them still takes a few at most.
    #[test]
    fn addresses_known_lately_keep_retry_places_of_their_own() {
        let mut retries = LinkRetries::default();
        let start = Instant::now();
        for i in 0..LINK_RETRIES - KNOWN_RETRIES {
            assert!(retries.take(host(i), Knew::No, start));
        }
        assert!(
            !retries.take(host(500), Knew::No, start),
            "the others' are taken"
        );
        for i in 0..KNOWN_RETRIES {
            assert!(
                retries.take(host(1000 + i), Knew::Host, start),
                "a known one, {i}"
            );
        }
        assert!(!retries.take(host(2000), Knew::Host, start), "every place taken");
        let mut retries = LinkRetries::default();
        for _ in 0..LINK_RETRIES_PER_ADDRESS {
            assert!(retries.take(host(1), Knew::Host, start));
        }
        assert!(!retries.take(host(1), Knew::Host, start), "past its share");
        for i in 0..KNOWN_RETRIES - LINK_RETRIES_PER_ADDRESS {
            assert!(retries.take(host(10 + i), Knew::Host, start));
        }
        assert!(
            retries.take(host(100), Knew::Host, start),
            "its own taken, a known one takes another place"
        );
        assert_eq!(retries.sent.len(), 1);
    }
}
