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

//! Future that drives a QUIC connection until is has performed its TLS handshake.

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures::{
    future::{Either, FutureExt, Select, select},
    prelude::*,
};
use futures_timer::Delay;
use libp2p_identity::PeerId;
use quinn::rustls::pki_types::CertificateDer;
use quinn_proto::TransportError;

use crate::{
    Connection, ConnectionError, Error,
    on_link::{DialRoom, Held},
};

/// A QUIC connection currently being negotiated.
#[derive(Debug)]
pub struct Connecting {
    connecting: Select<quinn::Connecting, Delay>,
    /// Fogata: counts this one among the incoming connections being set up until it is
    /// established, fails or is dropped (see `Config::retry_above`).
    _counted: Option<Counted>,
    /// Fogata: for a remote address on one of the device's links, where it is noted as one
    /// that answers once the connection is set up, or, for a dial of this device's, once
    /// anything came back from it (see `on_link`).
    on_link: Option<OnLink>,
    /// Fogata: the room the replies to an incoming handshake from an address on one of the
    /// device's links take while it is set up (see `on_link`).
    reply: Option<Held>,
}

/// Fogata: see [`Connecting::on_link`].
#[derive(Debug)]
struct OnLink {
    room: DialRoom,
    remote: std::net::IpAddr,
    /// This device dialled it: a reply to its own packets cannot come from a forged source.
    dialled: bool,
}

impl Connecting {
    /// A dial of this device's; `room` when the remote address is on one of its links.
    pub(crate) fn new(
        connection: quinn::Connecting,
        timeout: Duration,
        room: Option<DialRoom>,
    ) -> Self {
        Connecting {
            on_link: room.map(|room| OnLink {
                room,
                remote: connection.remote_address().ip(),
                dialled: true,
            }),
            connecting: select(connection, Delay::new(timeout)),
            _counted: None,
            reply: None,
        }
    }

    /// An incoming connection, counted in `pending` while it is being set up; `room` when
    /// the remote address is on one of the device's links, and `reply`, the room its
    /// replies take, when that address had not answered lately.
    pub(crate) fn counted(
        connection: quinn::Connecting,
        timeout: Duration,
        pending: Arc<AtomicUsize>,
        room: Option<DialRoom>,
        reply: Option<Held>,
    ) -> Self {
        pending.fetch_add(1, Ordering::SeqCst);
        Connecting {
            on_link: room.map(|room| OnLink {
                room,
                remote: connection.remote_address().ip(),
                dialled: false,
            }),
            connecting: select(connection, Delay::new(timeout)),
            _counted: Some(Counted(pending)),
            reply,
        }
    }
}

/// One of the incoming connections being set up; dropping it takes it out of the count.
#[derive(Debug)]
struct Counted(Arc<AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Connecting {
    fn remote_peer_id(connection: &quinn::Connection) -> Result<PeerId, Error> {
        fn transport_err(reason: &str) -> Error {
            Error::Connection(ConnectionError(quinn::ConnectionError::TransportError(
                TransportError {
                    code: quinn::TransportErrorCode::PROTOCOL_VIOLATION,
                    frame: None,
                    reason: reason.to_string(),
                },
            )))
        }

        let identity = connection
            .peer_identity()
            .ok_or_else(|| transport_err("No crypto identity in quinn's Connection"))?;
        let certificates: Box<Vec<CertificateDer>> = identity
            .downcast()
            .map_err(|_| transport_err("Could not downcast identity"))?;
        let end_entity = certificates
            .first()
            .ok_or_else(|| transport_err("No certificate found"))?;
        let p2p_cert = libp2p_tls::certificate::parse(end_entity)
            .map_err(|_| transport_err("Could not parse certificate"))?;
        Ok(p2p_cert.peer_id())
    }
}

impl Future for Connecting {
    type Output = Result<(PeerId, Connection), Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let connection = match futures::ready!(self.connecting.poll_unpin(cx)) {
            Either::Right(_) => return Poll::Ready(Err(Error::HandshakeTimedOut)),
            Either::Left((Ok(connection), _)) => connection,
            Either::Left((Err(e), _)) => {
                // Fogata: to a dial of this device's, anything but silence came back (a
                // refusal, a version it does not speak, an error of its handshake): a host is
                // there. Not for an incoming one, whose first packet's source anyone can forge.
                if let Some(on_link) = self.on_link.as_ref().filter(|o| o.dialled)
                    && !matches!(
                        e,
                        quinn::ConnectionError::TimedOut | quinn::ConnectionError::LocallyClosed
                    )
                {
                    on_link.room.replied(on_link.remote);
                }
                return Poll::Ready(Err(ConnectionError(e).into()));
            }
        };
        // Fogata: a host answered, whether or not it proves the peer expected; a completed
        // handshake, incoming too, cannot come from a forged source.
        let answered = self.on_link.as_ref().map(|o| o.room.answered(o.remote));
        // Its address answers now: the replies' room comes back at once.
        drop(self.reply.take());
        let peer_id = Self::remote_peer_id(&connection)?;
        crate::datagram::register(peer_id, connection.clone());
        let muxer = Connection::new(connection, answered);
        Poll::Ready(Ok((peer_id, muxer)))
    }
}
