//! Fogata: the transport's sockets, lent to the node and given by it, for the hole punches
//! that take many ports (see change 9 in FOGATA.md).

use std::{
    collections::HashMap,
    fmt, io,
    net::{SocketAddr, UdpSocket},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

/// Shared by the transport (through [`crate::Config::sockets`]) and whoever set it up.
#[derive(Clone, Default)]
pub struct Sockets(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    /// The sockets of the listeners; each ends with its listener.
    listening: Vec<Weak<UdpSocket>>,
    /// Sockets for the next dial to an address that asks for a new port.
    given: HashMap<SocketAddr, UdpSocket>,
}

impl fmt::Debug for Sockets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sockets").finish_non_exhaustive()
    }
}

impl Sockets {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Another handle of a listener's IPv4 socket, not blocking, if one listens.
    pub fn listening_v4(&self) -> Option<io::Result<UdpSocket>> {
        self.held()
            .listening
            .iter()
            .filter_map(Weak::upgrade)
            .find(|s| s.local_addr().is_ok_and(|a| a.is_ipv4()))
            .map(|s| s.try_clone())
    }

    /// The next dial to `to` that asks for a new port goes out from `socket`, instead of the
    /// one given before, if that was not used.
    pub fn give(&self, to: SocketAddr, socket: UdpSocket) {
        self.held().given.insert(to, socket);
    }

    /// Takes back what was given for `to`, if no dial used it.
    pub fn take(&self, to: &SocketAddr) -> Option<UdpSocket> {
        self.held().given.remove(to)
    }

    pub(crate) fn listens(&self, socket: &Arc<UdpSocket>) {
        let mut held = self.held();
        held.listening.retain(|s| s.strong_count() > 0);
        held.listening.push(Arc::downgrade(socket));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listener_s_socket_is_lent_while_it_listens_and_a_given_one_is_used_once() {
        let sockets = Sockets::default();
        assert!(sockets.listening_v4().is_none());
        let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let listener = Arc::new(bind());
        sockets.listens(&listener);
        let lent = sockets.listening_v4().unwrap().unwrap();
        assert_eq!(lent.local_addr().unwrap(), listener.local_addr().unwrap());
        drop(listener);
        assert!(sockets.listening_v4().is_none());
        let to: SocketAddr = "192.0.2.1:4001".parse().unwrap();
        let given = bind();
        let port = given.local_addr().unwrap().port();
        sockets.give(to, given);
        assert_eq!(sockets.take(&to).unwrap().local_addr().unwrap().port(), port);
        assert!(sockets.take(&to).is_none());
    }
}
