# libp2p-quic in Fogata

A copy of libp2p-quic 0.14.0 (MIT, see LICENSE) from crates.io, put in place of the published
crate by `[patch.crates-io]` in the workspace's Cargo.toml (and fuzz/Cargo.toml). Its
integration tests (`tests/smoke.rs`, `tests/stream_compliance.rs`) and dev-dependencies are
left out; the unit tests in `src/` stay and run in `tools/check.sh` (`cargo test -p
libp2p-quic --lib`). `tools/vendor_diff.py libp2p-quic` shows every difference from the
published crate. Only these changes (docs/architecture.md, the measurements of media over
QUIC in 4.2 and the bounds of incoming connections in 3.2, says why):

1. Unreliable datagrams (RFC 9221) for real-time media. rust-libp2p's muxer carries reliable
   streams only and the published crate turns datagrams off; media needs packets that may be
   lost instead of holding back the ones behind them.
   - `src/config.rs`: datagrams on, with a 1 MiB receive buffer and a 64 KiB send buffer (a
     small one drops stale media instead of sending it late); BBR as the congestion
     controller in place of Cubic, which took random loss on Wi-Fi and mobile links for
     congestion and queued video.
   - `src/datagram.rs` (new): every established connection is registered by its remote
     peer (`src/connection/connecting.rs` calls `register` once the handshake is done).
     `receive(capacity, accept)` gives the datagrams of every connection, tagged with the
     peer, in one bounded queue: only from the peers `accept` takes (any peer that
     completes a handshake, a DHT node or a stranger, can send datagrams), at most
     `PEER_SHARE` of one peer's waiting, and a queue dropped lets go of its `accept`.
     `link(peer)` is the connection to send on (the one that received a datagram last,
     unless that was more than 2 s ago, else the newest: after a network change the old
     one lingers until its idle timeout), `silent_for(peer)` how long the peer's
     connections have heard nothing, and `DatagramLink` sends, says the largest datagram
     that fits and how the path is doing (`PathState`). Tests:
     `a_connection_is_silent_from_the_last_time_its_count_moved`,
     `datagrams_the_application_does_not_take_are_dropped`,
     `a_flood_from_a_stranger_or_one_peer_leaves_room_for_the_others`,
     `a_queue_dropped_lets_go_of_its_accept`.
   - `src/lib.rs`: `pub mod datagram`.
   - `Cargo.toml`: `bytes`, which the datagrams are carried in.
2. A flood of first packets with made-up source addresses could hold any number of
   handshakes. `src/config.rs`: `Config::retry_above` (64): while that many incoming
   connections or more are being set up, a new one from an address QUIC has not seen proven
   is answered with a retry packet (RFC 9000, section 8.1.2), which costs no state and which
   only a sender at a real address answers. `src/transport.rs` counts the incoming
   connections being set up over every listener and sends the retries;
   `src/connection/connecting.rs` keeps an incoming connection in that count until it is
   established, fails or is dropped. Test:
   `an_unproven_address_past_the_limit_is_retried_and_then_accepted`.
3. `Cargo.toml`: a note only, on why quinn stays on aws-lc-rs (libp2p-tls uses it for the
   post-quantum X25519MLKEM768 exchange, which ring lacks).
4. On Linux a packet to an address on the local network that no host answers for waits in
   the kernel for the neighbour to be found (up to one default send buffer of packets for
   each such address, dropped after three seconds) and counts against the socket's send
   buffer meanwhile. Dials to some 90 made-up peers at one such address filled the default
   buffer, and the socket sent nothing to any peer for seconds. `src/transport.rs`: every
   socket asks for a 2 MiB send buffer on Linux (`SEND_BUFFER`; the kernel gives what
   `net.core.wmem_max` allows, with its default twice the default buffer, which packets
   to three or more such addresses could still fill: change 5 bounds those). Test:
   `the_send_buffer_has_room_past_the_packets_one_silent_address_holds`.
5. On Linux and Android, dials to addresses of the device's own networks take turns, so
   that whatever peers a DHT node makes up at addresses there where no host is, the packets
   that wait for those neighbours take a bounded part of the send buffer; elsewhere every
   dial goes at once, as upstream (`TURNS` in `src/transport.rs`: the figures are Linux's,
   and nothing was measured elsewhere). `src/on_link.rs` (new, a public module): `DialRoom`
   gives each such dial a share of what may wait (14 KiB for a dial, 32 KiB for a hole
   punch), held while the dial runs and for 3.5 s after unless a reply came from its
   address, as its last packets may wait that long; a dial that sent nothing gives it back
   at once. The room is in two parts. `vouch(ip, peer)`, which the node calls just before
   it dials a peer at an address mDNS answered from or the person gave, notes them in a
   process-wide registry (as `src/datagram.rs` keeps its own) for `VOUCHED_FOR` (60 s), 256
   at most, the oldest going first; dials to that peer there take their turns in
   `VOUCHED_IN_ALL` (64 KiB), and every other dial, another peer's at the same address
   included, in `IN_ALL` (112 KiB, eight dials), which never takes the first part's room.
   Dials in the vouched part still wait for each other. Each part holds 32 KiB for one
   address at most; both together are 42% of what the kernel gives with
   `net.core.wmem_max` at its default, and under the default buffer without change 4 (the
   notes at the top of the file work the figures out from how Linux holds those packets).
   In each part the others wait their turn, the one whose address holds least first, within
   the time the dial has (`handshake_timeout`, which the wait counts in); a waiter that
   leaves lets the ones behind it go, and one whose address starts answering goes at once.
   A dial whose turn came with less than 1 s left, or never came, is not made and fails as
   `Error::NoTurn` (new), which says nothing was sent. An address with a connection open,
   or that answered (a connection, or any reply to a dial) in the last 10 s, needs no turn,
   nor does the loopback or any address off those networks; IPv4 169.254.0.0/16 and IPv6
   fe80::/10 are always on the link. Only addresses on the device's links are noted, and a
   reply counts only to a dial of this device's. When an interface address goes, what was
   vouched for and what answered with no connection open now are forgotten; what lingers
   lingers out. A waiting dial looks for room again every 250 ms at the latest. `src/transport.rs`: each listener keeps its interfaces'
   networks from the interface watcher, and `dial` waits for the turn before the first
   packet of a dial or a punch (after the check for a punch already going);
   `src/connection/connecting.rs` and `src/connection.rs` note the remote address of every
   connection set up (incoming or outgoing) on one of its links as one that answers until
   it closes, and any other reply to a dial of this device's as an answer. Tests: `dials_to_addresses_that_have_not_answered_wait_for_room`,
   `a_dial_whose_address_answered_gives_its_room_back_at_once`,
   `a_dial_that_got_a_reply_does_not_linger`, `a_dial_that_sent_nothing_does_not_linger`,
   `a_waiting_dial_goes_when_its_address_answers`, `a_punch_is_not_passed_by_later_dials`,
   `a_dial_behind_a_punch_that_leaves_goes_at_once`, `an_address_that_holds_nothing_goes_first`,
   `a_dial_that_goes_away_leaves_no_room_taken`, `an_address_that_answered_needs_no_turn`,
   `a_waiting_dial_is_woken_when_lingering_room_comes_back`,
   `a_vouched_dial_goes_at_once_while_the_others_are_full`,
   `dials_not_vouched_for_never_take_vouched_room`, `each_part_keeps_one_address_to_its_share`,
   `vouches_expire_and_are_bounded`, `vouching_is_for_one_peer_at_one_address`,
   `a_change_of_networks_forgets_vouches_and_closed_answers`,
   `a_dial_waiting_before_room_lingers_goes_when_it_comes_back`,
   `dials_to_the_devices_own_networks_take_turns`; the network lab's `media-silent` and
   `lan-first-contact`.
6. A connection the swarm lets go of is closed. libp2p-swarm calls the muxer's `poll_close`
   only when a behaviour closes a connection; one it closes for being idle, after an error,
   or when the swarm itself goes, it drops. Upstream, dropping the muxer drops the last
   handle of the QUIC connection and quinn closes it, but the handles change 1 keeps
   (`src/datagram.rs`: the registry and the task that reads datagrams) kept such a
   connection open: the other end heard nothing, its keep-alives were answered, and it
   went only when the other end gave up (measured on the internet, a few seconds later for
   most, by DHT nodes that close their own idle connections; between two Fogata devices
   that both let go of it, never while both answer). `src/connection.rs`: a `Connection`
   dropped without `poll_close` closes the QUIC connection as `poll_close` does
   (application close code 0, sent to the other end at once), unless it is closed already,
   so that one that ended keeps the reason it ended with; the datagram reader sees it
   closed and the registry lets go of it then. `src/datagram.rs`: `holds`, for the test.
   Test: `a_connection_dropped_without_poll_close_is_closed_once`; fogata-net's
   `tests/idle_close.rs`.
7. One socket carries a call's media and every other connection of the device, DHT nodes'
   included. In the call lab, at a node's start some 600 of them answered within one second
   (about 6,000 small packets a second where some 300 came before), the default receive
   buffer filled while the endpoint was busy, and the kernel dropped what came in meanwhile
   (`RcvbufErrors` rose by hundreds to thousands, only then), the call's media with the
   rest: a quarter of a second of sound lost at the other end. `src/transport.rs`: every
   socket asks for a 4 MiB receive buffer (`RECEIVE_BUFFER`; the kernel gives at most what
   it allows, on Linux `net.core.rmem_max`, with its default twice the default buffer).
   Test: `the_receive_buffer_has_room_past_the_default`.
8. On Linux and Android, the replies to an incoming handshake from an address of the
   device's own networks that has not answered lately (change 5) wait in the kernel for its
   neighbour like a dial's packets, outside the turns, and the first packet's source may be
   forged: anyone on the local network could fill the send buffer with handshakes from
   addresses where no host is. `src/transport.rs`: while the socket's send queue (read with
   `SIOCOUTQ`) holds more than the dials that take turns may leave there (`CROWDED_ABOVE`,
   `IN_ALL` + `VOUCHED_IN_ALL`), such a sender that has not proven its address is sent a
   retry packet (about 150 bytes) and nothing else; a host that is there comes back with the
   proof one round trip later, its neighbour found, and gets the handshake's replies. At
   most `LINK_RETRIES` (51, 64 KiB as the kernel counts them) such retry packets go within
   `on_link::LINGER`, `LINK_RETRIES_PER_ADDRESS` (3) of them to one address; past them the
   sender gets nothing and tries again, and the first time the bound is hit since it was
   last free is said in the log. A sender whose neighbour the kernel already knows (read
   with a netlink `RTM_GETNEIGH` request, `src/neighbours.rs`, only when all the rest says
   retry) is answered as upstream does: its replies leave at once and wait for nothing. A
   real peer of the network asked for this device's link-layer address before its first
   packet, so the kernel knows it; a forged address has no neighbour unless the forger
   answers for it, and then the replies go to the forger. So a host of the network that
   forges first packets from many addresses no longer keeps new local peers from
   connecting over QUIC, except where the table cannot be read (Android keeps it from
   apps). There, and everywhere, `KNOWN_RETRIES` (16) of the places are kept for addresses
   that had a connection, or replied to a dial, within `on_link::KNOWN_FOR` (10 minutes):
   forged addresses take the other places, and take these only by forging the addresses
   of the device's own peers, a few of each at most (addresses the node only vouches for,
   as anyone who answers mDNS can have it do, take half of them at most,
   `VOUCHED_RETRIES`); a table that was refused is asked for again five minutes later; a new peer of the network that never
   connected can still be kept out over QUIC while it lasts on Android (TCP and
   connections already open are untouched). Below that queue, handshakes are answered as upstream does. Earlier attempts each slowed the network lab's
   `dht-liars` past its limit (whose public hosts share one network with the devices, so
   every handshake there is on the link): a share of room for the replies, which a real
   peer's handshakes filled (3 tries), and a retry for every such handshake, 3 of 60 runs
   past 30 s against 0 of 60 for main run beside it. Tests:
   `only_a_crowded_send_queue_retries_unproven_addresses_of_the_link`,
   `only_crowded_unproven_handshakes_of_the_link_get_a_retry` (the decision, `link_turn`),
   `the_send_queue_is_read`,
   `retries_to_unproven_addresses_of_the_link_are_bounded_and_come_back`,
   `one_address_takes_a_few_retry_places_only`,
   `addresses_known_lately_keep_retry_places_of_their_own`,
   `addresses_only_vouched_for_leave_places_to_those_that_answered`, and in `src/neighbours.rs`
   `a_refused_table_is_asked_for_again_later`, `the_table_is_read`, `only_a_known_neighbour_sends_at_once`, `the_kernel_answers`
   (Linux). A send queue that
   cannot be read (a system policy that refuses `SIOCOUTQ` on UDP sockets) counts as
   crowded, and is said once in the log.

9. `src/sockets.rs`, new: `Sockets`, a handle the application keeps (`Config::sockets`). It
   gives the IPv4 sockets the transport listens on, to send small packets from the port
   peers see, and takes sockets of the application's own: a dial with a new port to an
   address a socket was given for goes out from that socket. Fogata's punch against a NAT
   that changes the port per destination (`fogata-net`, `node/wide.rs`) finds the way in on
   one of many sockets, and only that one can be dialled from. In `src/transport.rs` a
   listener keeps its socket shared for this, and `bound_socket` takes the one given.

10. `src/transport.rs`, `pass_over_expired`: on Windows each socket asks the system not to
   fail a read because a packet sent before ran out of hops (`SIO_UDP_NETRESET`), which quinn
   takes for the end of the endpoint. Test: `windows_passes_over_expired_packets` (Windows).

To move to a new upstream version: download it, apply these changes again, keep this list
true, and run `tools/vendor_diff.py libp2p-quic` to see that nothing else differs.
