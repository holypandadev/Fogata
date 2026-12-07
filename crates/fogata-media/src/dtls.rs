//! The key exchange a call connection's DTLS handshake agreed on, read from its ServerHello
//! as the packet passes through the bridge.
//!
//! The local WebRTC engine offers X25519MLKEM768 (hybrid post-quantum, group 0x11ec) first
//! and X25519 second (field trial `WebRTC-EnableDtlsPqc`, see the flutter_webrtc plugin's
//! FOGATA.md); an older Fogata offers X25519 alone. The engine's statistics do not say which
//! group a connection took, but DTLS 1.3 sends the ServerHello, with the group of its
//! key_share, in the clear: the bridge reads it there and writes it to the log, once a
//! connection, so a call test (and a problem report) can tell. Nothing here changes or holds
//! a packet; anything that is not a whole, readable ServerHello is passed over.

/// X25519MLKEM768 (draft-ietf-tls-ecdhe-mlkem).
pub const X25519_MLKEM768: u16 = 0x11ec;

const HANDSHAKE: u8 = 22;
const SERVER_HELLO: u8 = 2;
const RECORD_HEADER: usize = 13;
const HANDSHAKE_HEADER: usize = 12;
const KEY_SHARE: u16 = 0x0033;
const SUPPORTED_VERSIONS: u16 = 0x002b;
const DTLS_1_3: u16 = 0xfefc;
/// The random of a HelloRetryRequest (RFC 8446, 4.1.3), which is not the final ServerHello.
const RETRY_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

/// What a ServerHello says of the key exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyExchange {
    /// DTLS 1.3, with the group of the server's key share.
    Group(u16),
    /// DTLS 1.2: the group comes later (ServerKeyExchange) and is not read here; DTLS 1.2
    /// has no post-quantum groups.
    Dtls12,
}

/// Whether `datagram` may hold a DTLS handshake record: a cheap look before [`server_hello`].
pub fn may_be_handshake(datagram: &[u8]) -> bool {
    datagram.first() == Some(&HANDSHAKE)
}

/// The key exchange of the ServerHello in `datagram`, when one of its records in the clear
/// carries the start of a ServerHello (not a HelloRetryRequest) far enough to read it.
pub fn server_hello(datagram: &[u8]) -> Option<KeyExchange> {
    let mut rest = datagram;
    // Records in the clear (DTLSPlaintext) have the full header; the first one that does not
    // (an encrypted record's short header, or anything else) ends what can be read.
    while let Some((header, tail)) = rest.split_at_checked(RECORD_HEADER) {
        if !(20..=25).contains(&header[0]) || header[1] != 0xfe {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([header[11], header[12]]));
        let (fragment, tail) = tail.split_at_checked(len).unwrap_or((tail, &[]));
        if header[0] == HANDSHAKE
            && let Some(found) = hello_fragment(fragment)
        {
            return Some(found);
        }
        rest = tail;
    }
    None
}

/// The key exchange of a handshake fragment that is the start of a ServerHello.
fn hello_fragment(fragment: &[u8]) -> Option<KeyExchange> {
    let (header, body) = fragment.split_at_checked(HANDSHAKE_HEADER)?;
    let offset = u32::from_be_bytes([0, header[6], header[7], header[8]]);
    if header[0] != SERVER_HELLO || offset != 0 {
        return None;
    }
    let total = usize::try_from(u32::from_be_bytes([0, header[1], header[2], header[3]])).ok()?;
    let length =
        usize::try_from(u32::from_be_bytes([0, header[9], header[10], header[11]])).ok()?;
    let body = body.get(..length.min(total).min(body.len()))?;
    let mut r = Reader(body);
    r.take(2)?; // legacy_version
    if r.take(32)? == RETRY_RANDOM {
        return None;
    }
    let session = usize::from(r.u8()?);
    r.take(session)?;
    r.take(3)?; // cipher_suite, legacy_compression_method
    let Some(extensions) = r.u16() else {
        // A ServerHello without extensions: DTLS 1.2 (a cut fragment says nothing).
        return (body.len() == total).then_some(KeyExchange::Dtls12);
    };
    let mut ext = Reader(r.0.get(..usize::from(extensions)).unwrap_or(r.0));
    let mut group = None;
    let mut dtls13 = false;
    while let (Some(kind), Some(len)) = (ext.u16(), ext.u16()) {
        let Some(data) = ext.take(usize::from(len)) else {
            // Cut off by the fragment's end: the group may still have been read.
            let data = ext.0;
            if kind == KEY_SHARE && data.len() >= 2 {
                group = Some(u16::from_be_bytes([data[0], data[1]]));
            }
            break;
        };
        match kind {
            KEY_SHARE if data.len() >= 2 => group = Some(u16::from_be_bytes([data[0], data[1]])),
            SUPPORTED_VERSIONS if data == DTLS_1_3.to_be_bytes() => dtls13 = true,
            _ => {}
        }
    }
    match group {
        Some(group) if dtls13 || body.len() < total => Some(KeyExchange::Group(group)),
        Some(_) => None,
        // Every extension read and none gave a group or DTLS 1.3: DTLS 1.2.
        None if !dtls13 && body.len() == total && ext.0.is_empty() => Some(KeyExchange::Dtls12),
        None => None,
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DTLS 1.3 ServerHello record with a key share of `group` (`share_len` bytes), and
    /// `random` as its random.
    fn hello(group: u16, share_len: usize, random: [u8; 32], dtls13: bool) -> Vec<u8> {
        let mut ext = Vec::new();
        if dtls13 {
            ext.extend_from_slice(&SUPPORTED_VERSIONS.to_be_bytes());
            ext.extend_from_slice(&2u16.to_be_bytes());
            ext.extend_from_slice(&DTLS_1_3.to_be_bytes());
            ext.extend_from_slice(&KEY_SHARE.to_be_bytes());
            ext.extend_from_slice(&u16::try_from(4 + share_len).unwrap().to_be_bytes());
            ext.extend_from_slice(&group.to_be_bytes());
            ext.extend_from_slice(&u16::try_from(share_len).unwrap().to_be_bytes());
            ext.extend(std::iter::repeat_n(0xab, share_len));
        } else {
            // extended_master_secret, as a DTLS 1.2 ServerHello of WebRTC carries.
            ext.extend_from_slice(&[0x00, 0x17, 0x00, 0x00]);
        }
        let mut body = vec![0xfe, 0xfd];
        body.extend_from_slice(&random);
        body.push(0); // empty legacy_session_id_echo
        body.extend_from_slice(&[0x13, 0x01, 0x00]);
        body.extend_from_slice(&u16::try_from(ext.len()).unwrap().to_be_bytes());
        body.extend_from_slice(&ext);
        let len = u32::try_from(body.len()).unwrap().to_be_bytes();
        let mut msg = vec![
            SERVER_HELLO,
            len[1],
            len[2],
            len[3],
            0,
            0,
            0,
            0,
            0,
            len[1],
            len[2],
            len[3],
        ];
        msg.extend_from_slice(&body);
        record(HANDSHAKE, &msg)
    }

    fn record(kind: u8, fragment: &[u8]) -> Vec<u8> {
        let mut out = vec![kind, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0];
        out.extend_from_slice(&u16::try_from(fragment.len()).unwrap().to_be_bytes());
        out.extend_from_slice(fragment);
        out
    }

    /// The first `n` bytes of the ServerHello in `record`, as a first fragment.
    fn first_fragment(record: &[u8], n: usize) -> Vec<u8> {
        let mut msg = record[RECORD_HEADER..].to_vec();
        msg.truncate(HANDSHAKE_HEADER + n);
        let len = u32::try_from(n).unwrap().to_be_bytes();
        msg[9..12].copy_from_slice(&len[1..]);
        self::record(HANDSHAKE, &msg)
    }

    #[test]
    fn the_group_of_a_post_quantum_and_a_classical_server_hello() {
        let pq = hello(X25519_MLKEM768, 1120, [7; 32], true);
        assert_eq!(server_hello(&pq), Some(KeyExchange::Group(X25519_MLKEM768)));
        let classical = hello(0x001d, 32, [7; 32], true);
        assert_eq!(server_hello(&classical), Some(KeyExchange::Group(0x001d)));
        assert_eq!(
            server_hello(&hello(0, 0, [7; 32], false)),
            Some(KeyExchange::Dtls12)
        );
    }

    #[test]
    fn a_server_hello_after_other_records_or_cut_into_fragments() {
        let pq = hello(X25519_MLKEM768, 1120, [7; 32], true);
        let mut datagram = record(20, &[1]);
        datagram.extend_from_slice(&pq);
        assert_eq!(
            server_hello(&datagram),
            Some(KeyExchange::Group(X25519_MLKEM768))
        );
        // As BoringSSL cuts it at a 900 or 1200 byte packet: the group is in the first part.
        for n in [60, 300, 870] {
            let part = first_fragment(&pq, n);
            assert_eq!(
                server_hello(&part),
                Some(KeyExchange::Group(X25519_MLKEM768)),
                "{n}"
            );
        }
        // Cut before the key share: nothing.
        assert_eq!(server_hello(&first_fragment(&pq, 44)), None);
        // A later part (offset not 0) is not read.
        let mut later = first_fragment(&pq, 300);
        later[RECORD_HEADER + 8] = 1;
        assert_eq!(server_hello(&later), None);
    }

    /// The datagrams of `dtls_captured.txt`, from a real handshake.
    fn captured() -> Vec<Vec<u8>> {
        include_str!("dtls_captured.txt")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| {
                (0..l.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&l[i..i + 2], 16).unwrap())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_group_of_real_server_hellos_of_webrtc_m158() {
        let [pq, classical, client] = <[Vec<u8>; 3]>::try_from(captured()).unwrap();
        assert_eq!(server_hello(&pq), Some(KeyExchange::Group(X25519_MLKEM768)));
        // A ServerHello followed by encrypted records in the same datagram.
        assert_eq!(server_hello(&classical), Some(KeyExchange::Group(0x001d)));
        assert_eq!(server_hello(&client), None);
    }

    #[test]
    fn what_is_not_a_server_hello_gives_nothing() {
        assert_eq!(
            server_hello(&hello(X25519_MLKEM768, 1120, RETRY_RANDOM, true)),
            None
        );
        assert_eq!(server_hello(&[]), None);
        assert_eq!(server_hello(&[22; 12]), None);
        // An encrypted record's short header ends the reading.
        assert_eq!(
            server_hello(&[0x2c, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
            None
        );
        // RTP and STUN.
        assert_eq!(server_hello(&[0x80; 200]), None);
        assert_eq!(
            server_hello(&[0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42]),
            None
        );
        // A ClientHello.
        let mut client = hello(X25519_MLKEM768, 1216, [7; 32], true);
        client[RECORD_HEADER] = 1;
        assert_eq!(server_hello(&client), None);
    }

    #[test]
    fn every_cut_and_every_changed_byte_is_read_without_a_panic() {
        let pq = hello(X25519_MLKEM768, 1120, [7; 32], true);
        for n in 0..pq.len() {
            let _ = server_hello(&pq[..n]);
        }
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let mut changed = pq.clone();
            let at = usize::try_from(seed % 120).unwrap();
            changed[at] = (seed >> 32) as u8;
            let _ = server_hello(&changed);
        }
    }
}
