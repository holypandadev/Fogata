//! Sealing data to one device so that a later quantum computer cannot open it either.
//!
//! [`HybridSealed`] is the post-quantum sibling of [`crate::Sealed`]. Two key agreements feed
//! one key: the same ephemeral X25519 agreement with the device's own key that `Sealed` uses,
//! and an X-Wing encapsulation (draft-connolly-cfrg-xwing-kem: ML-KEM-768 with X25519) to the
//! device's post-quantum key. HKDF-SHA256 combines both shared secrets, both ciphertexts, both
//! recipient keys and the context into one XChaCha20-Poly1305 key, so the box stays closed while
//! either ML-KEM-768 or X25519 holds.
//!
//! The device's post-quantum key is derived from its 32-byte identity secret (HKDF, label
//! `fogata/v1/xwing-seed`): nothing new is stored, and a device moved or restored with its
//! identity keeps the same key. X-Wing's decapsulation key is that 32-byte seed.

use std::sync::Arc;

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use sha2::Sha256;
use x_wing::{Decapsulator, KeyExport, TryDecapsulate};
use zeroize::{Zeroize, Zeroizing};

use crate::{CryptoError, DeviceIdentity, DevicePublicKey, NONCE_LEN, random_bytes};

/// Size of a device's post-quantum public key (an X-Wing encapsulation key).
pub const PQ_PUBLIC_KEY_LEN: usize = x_wing::ENCAPSULATION_KEY_SIZE;
/// Size of the X-Wing ciphertext inside a [`HybridSealed`].
pub const PQ_CIPHERTEXT_LEN: usize = x_wing::CIPHERTEXT_SIZE;

const SEED_LABEL: &[u8] = b"fogata/v1/xwing-seed";
const LABEL: &[u8] = b"fogata/v1/seal-hybrid";

/// A device's post-quantum public key: an X-Wing encapsulation key, checked when read.
/// Shared, not copied, when cloned (a group's state holds one of each member).
#[derive(Clone, PartialEq, Eq)]
pub struct PqPublicKey(Arc<[u8; PQ_PUBLIC_KEY_LEN]>);

impl PqPublicKey {
    /// Reads a key, refusing one that is not a valid X-Wing encapsulation key.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        let array: [u8; PQ_PUBLIC_KEY_LEN] =
            bytes.try_into().map_err(|_| CryptoError::InvalidKey)?;
        x_wing::EncapsulationKey::try_from(&array[..]).map_err(|_| CryptoError::InvalidKey)?;
        Ok(Self(Arc::new(array)))
    }

    pub fn as_bytes(&self) -> &[u8; PQ_PUBLIC_KEY_LEN] {
        &self.0
    }

    fn key(&self) -> x_wing::EncapsulationKey {
        x_wing::EncapsulationKey::try_from(&self.0[..]).expect("checked when read")
    }
}

impl std::fmt::Debug for PqPublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PqPublicKey({:02x?}..)", &self.0[..4])
    }
}

impl DeviceIdentity {
    /// The X-Wing seed (decapsulation key) of this device, derived from its identity secret.
    fn pq_seed(&self) -> Zeroizing<[u8; 32]> {
        let secret = self.secret_bytes();
        let mut seed = Zeroizing::new([0u8; 32]);
        Hkdf::<Sha256>::new(Some(SEED_LABEL), secret.as_ref())
            .expand(&[], seed.as_mut())
            .expect("HKDF output length is far below the limit");
        seed
    }

    fn pq_decapsulation_key(&self) -> x_wing::DecapsulationKeyRejectNonContrib {
        x_wing::DecapsulationKeyRejectNonContrib::from(*self.pq_seed())
    }

    /// This device's post-quantum public key, published so that others can seal to it.
    pub fn pq_public(&self) -> PqPublicKey {
        let bytes = self.pq_decapsulation_key().encapsulation_key().to_bytes();
        let mut array = [0u8; PQ_PUBLIC_KEY_LEN];
        array.copy_from_slice(&bytes);
        PqPublicKey(Arc::new(array))
    }
}

/// The post-quantum public key of the X-Wing seed `seed` (for keys other than a device's,
/// such as a recovery key).
pub(crate) fn public_of_seed(seed: &[u8; 32]) -> PqPublicKey {
    let bytes = x_wing::DecapsulationKeyRejectNonContrib::from(*seed)
        .encapsulation_key()
        .to_bytes();
    let mut array = [0u8; PQ_PUBLIC_KEY_LEN];
    array.copy_from_slice(&bytes);
    PqPublicKey(Arc::new(array))
}

/// An X-Wing ciphertext.
pub(crate) type PqCiphertext = Box<[u8; PQ_CIPHERTEXT_LEN]>;

/// Encapsulates a fresh shared secret to `key`: the X-Wing ciphertext and the secret.
pub(crate) fn encapsulate(
    key: &PqPublicKey,
) -> Result<(PqCiphertext, Zeroizing<[u8; 32]>), CryptoError> {
    let mut randomness = Zeroizing::new([0u8; x_wing::ENCAPSULATION_RANDOMNESS_SIZE]);
    random_bytes(randomness.as_mut())?;
    let (ct, mut ss) = key.key().encapsulate_deterministic(&(*randomness).into());
    let mut ciphertext = Box::new([0u8; PQ_CIPHERTEXT_LEN]);
    ciphertext.copy_from_slice(&ct);
    let mut shared = Zeroizing::new([0u8; 32]);
    shared.copy_from_slice(&ss);
    ss[..].zeroize();
    Ok((ciphertext, shared))
}

/// The shared secret `ciphertext` holds for the X-Wing seed `seed`, unless its X25519 half
/// is not contributory.
pub(crate) fn decapsulate(
    seed: &[u8; 32],
    ciphertext: &[u8; PQ_CIPHERTEXT_LEN],
) -> Option<Zeroizing<[u8; 32]>> {
    let mut ss = x_wing::DecapsulationKeyRejectNonContrib::from(*seed)
        .try_decapsulate(&x_wing::Ciphertext::from(*ciphertext))
        .ok()?;
    let mut shared = Zeroizing::new([0u8; 32]);
    shared.copy_from_slice(&ss);
    ss[..].zeroize();
    Some(shared)
}

/// Data sealed to one device with both X25519 and ML-KEM-768.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HybridSealed {
    /// Ephemeral X25519 key agreed with the device's own (identity) X25519 key.
    pub ephemeral: [u8; 32],
    /// X-Wing ciphertext to the device's post-quantum key.
    pub pq_ciphertext: Box<[u8; PQ_CIPHERTEXT_LEN]>,
    pub nonce: [u8; NONCE_LEN],
    pub ciphertext: Vec<u8>,
}

struct Shared<'a> {
    classic: &'a [u8; 32],
    pq: &'a [u8],
    ephemeral: &'a [u8; 32],
    pq_ciphertext: &'a [u8; PQ_CIPHERTEXT_LEN],
    recipient: &'a DevicePublicKey,
    pq_key: &'a [u8; PQ_PUBLIC_KEY_LEN],
}

fn key(shared: &Shared<'_>, context: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(shared.classic);
    ikm[32..].copy_from_slice(shared.pq);
    let mut info =
        Vec::with_capacity(32 + PQ_CIPHERTEXT_LEN + 32 + PQ_PUBLIC_KEY_LEN + context.len());
    info.extend_from_slice(shared.ephemeral);
    info.extend_from_slice(shared.pq_ciphertext.as_ref());
    info.extend_from_slice(shared.recipient.as_bytes());
    info.extend_from_slice(shared.pq_key.as_ref());
    info.extend_from_slice(context);
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(LABEL), ikm.as_ref())
        .expand(&info, out.as_mut())
        .expect("HKDF output length is far below the limit");
    out
}

impl HybridSealed {
    /// Seals `plaintext` so that only `recipient` (holding the identity behind both keys) can
    /// open it.
    pub fn seal(
        recipient: &DevicePublicKey,
        pq_key: &PqPublicKey,
        context: &[u8],
        plaintext: &[u8],
    ) -> Result<Self, CryptoError> {
        let mut ephemeral_secret = Zeroizing::new([0u8; 32]);
        random_bytes(ephemeral_secret.as_mut())?;
        let mut randomness = Zeroizing::new([0u8; x_wing::ENCAPSULATION_RANDOMNESS_SIZE]);
        random_bytes(randomness.as_mut())?;
        let mut nonce = [0u8; NONCE_LEN];
        random_bytes(&mut nonce)?;
        Self::seal_with(
            recipient,
            pq_key,
            context,
            plaintext,
            &ephemeral_secret,
            &randomness,
            nonce,
        )
    }

    /// Sealing with all randomness given: the known-answer tests use it.
    fn seal_with(
        recipient: &DevicePublicKey,
        pq_key: &PqPublicKey,
        context: &[u8],
        plaintext: &[u8],
        ephemeral_secret: &[u8; 32],
        randomness: &[u8; x_wing::ENCAPSULATION_RANDOMNESS_SIZE],
        nonce: [u8; NONCE_LEN],
    ) -> Result<Self, CryptoError> {
        let ephemeral_secret = x25519_dalek::StaticSecret::from(*ephemeral_secret);
        let ephemeral = x25519_dalek::PublicKey::from(&ephemeral_secret).to_bytes();
        let classic = ephemeral_secret.diffie_hellman(&recipient.x25519_public()?);
        if !classic.was_contributory() {
            return Err(CryptoError::InvalidKey);
        }
        let (pq_ct, mut pq_shared) = pq_key
            .key()
            .encapsulate_deterministic(&(*randomness).into());
        let mut pq_ciphertext = Box::new([0u8; PQ_CIPHERTEXT_LEN]);
        pq_ciphertext.copy_from_slice(&pq_ct);
        let key = key(
            &Shared {
                classic: classic.as_bytes(),
                pq: &pq_shared,
                ephemeral: &ephemeral,
                pq_ciphertext: &pq_ciphertext,
                recipient,
                pq_key: pq_key.as_bytes(),
            },
            context,
        );
        pq_shared[..].zeroize();
        let ciphertext = XChaCha20Poly1305::new(&(*key).into())
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: context,
                },
            )
            .map_err(|_| CryptoError::Malformed)?;
        Ok(Self {
            ephemeral,
            pq_ciphertext,
            nonce,
            ciphertext,
        })
    }

    /// Opens a box sealed to `identity` with the same `context`. What it holds is a secret
    /// (an epoch's), wiped when dropped.
    pub fn open(
        &self,
        identity: &DeviceIdentity,
        context: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        let classic = identity
            .x25519_secret()
            .diffie_hellman(&x25519_dalek::PublicKey::from(self.ephemeral));
        if !classic.was_contributory() {
            return Err(CryptoError::Decrypt);
        }
        let decapsulation = identity.pq_decapsulation_key();
        let pq_ct = x_wing::Ciphertext::from(*self.pq_ciphertext);
        let mut pq_shared = decapsulation
            .try_decapsulate(&pq_ct)
            .map_err(|_| CryptoError::Decrypt)?;
        let pq_key = identity.pq_public();
        let key = key(
            &Shared {
                classic: classic.as_bytes(),
                pq: &pq_shared,
                ephemeral: &self.ephemeral,
                pq_ciphertext: &self.pq_ciphertext,
                recipient: &identity.public_key(),
                pq_key: pq_key.as_bytes(),
            },
            context,
        );
        pq_shared[..].zeroize();
        XChaCha20Poly1305::new(&(*key).into())
            .decrypt(
                &XNonce::from(self.nonce),
                Payload {
                    msg: &self.ciphertext,
                    aad: context,
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| CryptoError::Decrypt)
    }

    /// Bytes this box takes on the wire around `plaintext_len` bytes of plaintext.
    pub const fn wire_len(plaintext_len: usize) -> usize {
        // ephemeral, X-Wing ciphertext, nonce, then the length-prefixed ciphertext and its tag
        32 + PQ_CIPHERTEXT_LEN + NONCE_LEN + 4 + plaintext_len + 16
    }
}

#[cfg(test)]
mod tests {
    use x_wing::Decapsulate;

    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The X-Wing vectors of draft-connolly-cfrg-xwing-kem, as shipped with the crate (seed,
    /// encapsulation randomness, shared secret, public key, ciphertext).
    #[test]
    fn x_wing_matches_the_draft_vectors() {
        let text = include_str!("testdata/xwing-vectors.txt");
        let mut seen = 0;
        for vector in text
            .split("\n\n")
            .filter(|v| !v.trim().is_empty() && !v.starts_with('#'))
        {
            let field = |name: &str| {
                let line = vector
                    .lines()
                    .find(|l| l.starts_with(&format!("{name} = ")))
                    .unwrap();
                hex(line.split(" = ").nth(1).unwrap().trim())
            };
            let seed: [u8; 32] = field("seed").try_into().unwrap();
            let eseed: [u8; 64] = field("eseed").try_into().unwrap();
            let decapsulation = x_wing::DecapsulationKey::from(seed);
            let public = decapsulation.encapsulation_key();
            assert_eq!(public.to_bytes().as_slice(), field("pk").as_slice());
            let (ct, ss) = public.encapsulate_deterministic(&eseed.into());
            assert_eq!(ct.as_slice(), field("ct").as_slice());
            assert_eq!(ss.as_slice(), field("ss").as_slice());
            assert_eq!(
                decapsulation.decapsulate(&ct).as_slice(),
                field("ss").as_slice()
            );
            seen += 1;
        }
        assert_eq!(seen, 3);
    }

    /// A fixed device and fixed randomness give a fixed box: a change to the combiner, the
    /// labels or the seed derivation shows here.
    #[test]
    fn the_hybrid_seal_matches_its_own_vector() {
        let device = DeviceIdentity::from_secret_bytes(&[7; 32]);
        let pq = device.pq_public();
        let sealed = HybridSealed::seal_with(
            &device.public_key(),
            &pq,
            b"context",
            b"secret",
            &[1; 32],
            &[2; 64],
            [3; NONCE_LEN],
        )
        .unwrap();
        let digest = |b: &[u8]| {
            use sha2::Digest;
            let d = Sha256::digest(b);
            d.iter().map(|x| format!("{x:02x}")).collect::<String>()
        };
        assert_eq!(*sealed.open(&device, b"context").unwrap(), b"secret");
        assert_eq!(
            digest(pq.as_bytes()),
            "a7a6cbb21cf808412906aab0daa2b320de233d48eda655f4d78691023f460a66",
            "post-quantum public key of the fixed device"
        );
        assert_eq!(
            digest(&sealed.ciphertext),
            "469d4f45cd0b981ecd42fef6251ca78743746da4c8099c95eb5b116e017cf3e1",
            "ciphertext of the fixed box"
        );
    }

    #[test]
    fn only_the_recipient_opens_it() {
        let alice = DeviceIdentity::generate().unwrap();
        let bob = DeviceIdentity::generate().unwrap();
        let sealed =
            HybridSealed::seal(&alice.public_key(), &alice.pq_public(), b"ctx", b"secret").unwrap();
        assert_eq!(*sealed.open(&alice, b"ctx").unwrap(), b"secret");
        assert_eq!(sealed.open(&bob, b"ctx"), Err(CryptoError::Decrypt));
        assert_eq!(sealed.open(&alice, b"other"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn every_part_is_bound() {
        let alice = DeviceIdentity::generate().unwrap();
        let sealed =
            HybridSealed::seal(&alice.public_key(), &alice.pq_public(), b"c", b"secret").unwrap();
        let mut a = sealed.clone();
        a.ephemeral[0] ^= 1;
        assert_eq!(a.open(&alice, b"c"), Err(CryptoError::Decrypt));
        let mut b = sealed.clone();
        b.pq_ciphertext[5] ^= 1;
        assert_eq!(b.open(&alice, b"c"), Err(CryptoError::Decrypt));
        let mut c = sealed.clone();
        c.pq_ciphertext[PQ_CIPHERTEXT_LEN - 1] ^= 1; // the X25519 half of X-Wing
        assert_eq!(c.open(&alice, b"c"), Err(CryptoError::Decrypt));
        let mut d = sealed;
        d.ciphertext[0] ^= 1;
        assert_eq!(d.open(&alice, b"c"), Err(CryptoError::Decrypt));
    }

    /// A box sealed to the right identity key but someone else's post-quantum key does not open:
    /// both keys must belong to the recipient.
    #[test]
    fn a_wrong_post_quantum_key_fails() {
        let alice = DeviceIdentity::generate().unwrap();
        let mallory = DeviceIdentity::generate().unwrap();
        let sealed =
            HybridSealed::seal(&alice.public_key(), &mallory.pq_public(), b"c", b"s").unwrap();
        assert_eq!(sealed.open(&alice, b"c"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn the_key_is_stable_and_checked() {
        let device = DeviceIdentity::generate().unwrap();
        let again = DeviceIdentity::from_secret_bytes(&device.secret_bytes());
        assert_eq!(device.pq_public(), again.pq_public());
        assert_ne!(
            device.pq_public(),
            DeviceIdentity::generate().unwrap().pq_public()
        );
        let bytes = device.pq_public().as_bytes().to_vec();
        assert_eq!(PqPublicKey::from_bytes(&bytes).unwrap(), device.pq_public());
        assert_eq!(
            PqPublicKey::from_bytes(&bytes[1..]),
            Err(CryptoError::InvalidKey)
        );
        // ML-KEM refuses an encapsulation key whose coefficients are not reduced.
        let mut bad = bytes.clone();
        bad[0] = 0xff;
        bad[1] = 0xff;
        assert_eq!(PqPublicKey::from_bytes(&bad), Err(CryptoError::InvalidKey));
        // and the decapsulation key opens what is encapsulated to the published key
        let (ct, ss) = device
            .pq_public()
            .key()
            .encapsulate_deterministic(&[5; 64].into());
        assert_eq!(
            device.pq_decapsulation_key().try_decapsulate(&ct).unwrap(),
            ss
        );
    }

    #[test]
    fn the_wire_length_is_what_the_codec_writes() {
        let alice = DeviceIdentity::generate().unwrap();
        let sealed =
            HybridSealed::seal(&alice.public_key(), &alice.pq_public(), b"c", &[9; 32]).unwrap();
        let mut w = crate::codec::Writer::default();
        w.hybrid_sealed(&sealed);
        assert_eq!(w.len(), HybridSealed::wire_len(32));
        let bytes = w.into_bytes();
        let mut r = crate::codec::Reader::new(&bytes);
        assert_eq!(r.hybrid_sealed().unwrap(), sealed);
        r.finish().unwrap();
    }
}
