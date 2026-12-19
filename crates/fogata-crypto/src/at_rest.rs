//! What a device keeps on its own disk, sealed with a data key that the operating system's
//! keychain holds, so a copy of the data folder (a backup, a synced folder, a stolen disk)
//! reads as nothing without it.
//!
//! Every sealed file starts with [`MAGIC`] and a byte for its form:
//! - [`Form::Whole`]: one box, for a file that is read and written whole (the identity, the
//!   friends file); [`Form::Named`] is the same box after the name, in the clear, of the
//!   key in the keychain that seals it, so a folder that lost the file naming its key
//!   (`sealed.json`) finds it again in a keychain that cannot list what it holds;
//! - [`Form::Chain`]: a list of boxes, each after its length, for a file that grows at its
//!   end (a chat's journal), each record sealed on its own and bound to the one before it;
//! - [`Form::Segmented`]: a large file in chunks of [`CHUNK`] bytes (an attachment), so it
//!   is sealed and read as it goes and any part can be read without the rest;
//!   [`Form::Stream`] and [`Form::Resumable`] are earlier forms of such files, still read.
//!
//! A box is XChaCha20-Poly1305 under the data key with a random 24-byte nonce. Its
//! associated data is the form and a context naming what the file is, so a box cannot be
//! taken for another kind of file. A record of a chain also binds the tag of the record
//! before it ([`CHAIN_START`] for the first), so records cannot be dropped from its start or
//! middle, repeated or put in another order without the rest failing to open; dropping
//! records from the end, or putting back an older copy of the whole file, is not noticed.
//! [`Form::Records`] is the earlier form of such files, each record on its own: it is still
//! read, and written again as a chain.
//!
//! A chunk's nonce is a random prefix and the chunk's number. Every writer of a stream, the
//! first one and each that takes up a stream cut short, draws a prefix of its own at random;
//! the header of a [`Form::Segmented`] stream lists them, each with the number of the first
//! chunk it sealed (its segment), so a stream taken up keeps the chunks already written as
//! they are (see [`SealWriter::resume`] for why no nonce ever seals twice). The last chunk
//! says it is the last, so a stream cut short at a chunk's end does not read as whole. A
//! [`Form::Stream`] has one prefix for all its chunks; a [`Form::Resumable`] one whose last
//! bytes are the generation of the writer that sealed the chunk (beta 14 and earlier took
//! streams up in place as the next generation, later copies moved the stream whole to a new
//! prefix of generation 0).
//!
//! [`MAGIC`] starts with byte 32, which copies of Fogata from before sealing read in the
//! friends file as a version written by a later Fogata: they refuse the folder with that
//! message instead of taking it as damaged.

use std::io::{self, Read, Seek, SeekFrom, Write};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{AeadInOut, KeyInit},
};
use zeroize::Zeroizing;

use crate::{CryptoError, random_bytes};

/// The start of every sealed file.
pub const MAGIC: [u8; 7] = *b" fogata";
/// [`MAGIC`] and the form byte.
pub const HEADER_LEN: usize = MAGIC.len() + 1;
/// Bytes of plaintext in each chunk of a stream but the last.
pub const CHUNK: usize = 64 * 1024;
const NONCE_LEN: usize = 24;
/// The bytes of a box's tag, which ends it.
pub const TAG_LEN: usize = 16;
/// What the first record of a chain is bound to, in place of a record before it.
pub const CHAIN_START: [u8; TAG_LEN] = [0; TAG_LEN];
/// What a box adds to its plaintext: the nonce and the tag.
pub const BOX_OVERHEAD: usize = NONCE_LEN + TAG_LEN;
/// The bytes of a nonce prefix: a [`Form::Segmented`]'s are all random; in a
/// [`Form::Resumable`] the last [`GENERATION_LEN`] are the generation.
const PREFIX_LEN: usize = 16;
const GENERATION_LEN: usize = 4;
/// The header of a [`Form::Stream`] or a [`Form::Resumable`]: [`HEADER_LEN`] and the nonce
/// prefix.
const LEGACY_HEADER_LEN: usize = HEADER_LEN + PREFIX_LEN;
/// Segments a [`Form::Segmented`] stream's header has room for: a stream taken up when they
/// are all used moves whole to a new file, with one.
const SEGMENTS: usize = 32;
/// A segment in the header: the number of its first chunk (8 bytes, big-endian) and its
/// prefix.
const SEGMENT_LEN: usize = 8 + PREFIX_LEN;
/// Where a [`Form::Segmented`]'s header holds its number of segments: a byte, then seven
/// that are 0, then the segments.
const COUNT_AT: usize = HEADER_LEN;
const TABLE_AT: usize = HEADER_LEN + 8;
/// The header of a stream as written now ([`Form::Segmented`]): [`HEADER_LEN`], the number of
/// segments and room for [`SEGMENTS`] of them, used or not.
pub const STREAM_HEADER_LEN: usize = TABLE_AT + SEGMENTS * SEGMENT_LEN;
/// Generations of writers one random prefix of a [`Form::Resumable`] served when streams
/// were taken up in place (beta 14 and earlier). It bounds what a reader tries to open a
/// chunk with.
const GENERATIONS: u32 = 32;
const SEALED_CHUNK: usize = CHUNK + TAG_LEN;
const LABEL: &[u8] = b"fogata/v1/at-rest/";

/// How a sealed file is laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Whole = 1,
    /// Records sealed each on its own, as files of records were written before chains.
    Records = 2,
    Stream = 3,
    Chain = 4,
    /// [`Form::Whole`] after the name of its key: a byte for its length, then the name.
    Named = 5,
    /// A stream whose nonce prefix ends with a generation: 0 as the last copies before
    /// segments wrote it, up to [`GENERATIONS`] - 1 in streams that earlier ones took up in
    /// place.
    Resumable = 6,
    /// A stream whose header lists the prefix of each writer that sealed some of it, with
    /// the first chunk it sealed.
    Segmented = 7,
}

impl Form {
    fn header(self) -> [u8; HEADER_LEN] {
        let mut header = [0u8; HEADER_LEN];
        header[..MAGIC.len()].copy_from_slice(&MAGIC);
        header[MAGIC.len()] = self as u8;
        header
    }
}

/// The form of a sealed file from its first bytes, or `None` for a file that is not sealed.
pub fn sealed_form(bytes: &[u8]) -> Option<Form> {
    if bytes.len() < HEADER_LEN || bytes[..MAGIC.len()] != MAGIC {
        return None;
    }
    match bytes[MAGIC.len()] {
        1 => Some(Form::Whole),
        2 => Some(Form::Records),
        3 => Some(Form::Stream),
        4 => Some(Form::Chain),
        5 => Some(Form::Named),
        6 => Some(Form::Resumable),
        7 => Some(Form::Segmented),
        _ => None,
    }
}

/// The name of the key that sealed a whole file, if the file says it ([`Form::Named`]).
/// Nothing vouches for it: the key it names must still open the file.
pub fn key_name(file: &[u8]) -> Option<&str> {
    named_box(file).map(|(name, _)| name)
}

/// The key's name and the box of a [`Form::Named`] file.
fn named_box(file: &[u8]) -> Option<(&str, &[u8])> {
    if sealed_form(file) != Some(Form::Named) {
        return None;
    }
    let (&len, rest) = file[HEADER_LEN..].split_first()?;
    let (name, sealed) = rest.split_at_checked(usize::from(len))?;
    Some((std::str::from_utf8(name).ok()?, sealed))
}

/// The header that starts a file of sealed records, as [`Form::Records`] was written.
pub fn records_header() -> [u8; HEADER_LEN] {
    Form::Records.header()
}

/// The header that starts a chain of sealed records.
pub fn chain_header() -> [u8; HEADER_LEN] {
    Form::Chain.header()
}

/// What a box of a chain binds the record after it to: its tag, its last bytes.
pub fn chain_link(sealed: &[u8]) -> Option<[u8; TAG_LEN]> {
    sealed.last_chunk().copied()
}

/// The key that seals what this device keeps on its disk. It is wiped from memory when
/// dropped. A key given its name in the keychain ([`Self::named`]) writes it at the start
/// of the whole files it seals.
#[derive(Clone)]
pub struct DataKey {
    key: Zeroizing<[u8; 32]>,
    name: Option<String>,
}

impl std::fmt::Debug for DataKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataKey(..)")
    }
}

impl DataKey {
    /// A new random key.
    pub fn generate() -> Result<Self, CryptoError> {
        let mut key = Zeroizing::new([0u8; 32]);
        random_bytes(key.as_mut())?;
        Ok(Self { key, name: None })
    }

    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        Self {
            key: Zeroizing::new(*bytes),
            name: None,
        }
    }

    /// The key, known in the keychain as `name` (at most 255 bytes).
    pub fn named(mut self, name: &str) -> Result<Self, CryptoError> {
        if name.is_empty() || name.len() > usize::from(u8::MAX) {
            return Err(CryptoError::Malformed);
        }
        self.name = Some(name.to_string());
        Ok(self)
    }

    /// Its name in the keychain, if it was given one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.key
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&(*self.key).into())
    }

    /// Seals `plain` as one box for `context`: the nonce, the ciphertext and the tag.
    pub fn seal(&self, form: Form, context: &str, plain: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.seal_bound(form, context, &[], plain)
    }

    /// Seals `plain` as the record of a chain for `context` that comes after the record
    /// whose [`chain_link`] is `before`.
    pub fn seal_link(
        &self,
        context: &str,
        before: &[u8; TAG_LEN],
        plain: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        self.seal_bound(Form::Chain, context, before, plain)
    }

    /// Opens a record of a chain sealed by [`Self::seal_link`] after `before`.
    pub fn open_link(
        &self,
        context: &str,
        before: &[u8; TAG_LEN],
        sealed: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        self.open_bound(Form::Chain, context, before, sealed)
    }

    fn seal_bound(
        &self,
        form: Form,
        context: &str,
        extra: &[u8],
        plain: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let mut nonce = [0u8; NONCE_LEN];
        random_bytes(&mut nonce)?;
        let mut out = Vec::with_capacity(BOX_OVERHEAD + plain.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(plain);
        let tag = self
            .cipher()
            .encrypt_inout_detached(
                &XNonce::from(nonce),
                &aad(form, context, extra),
                (&mut out[NONCE_LEN..]).into(),
            )
            .map_err(|_| CryptoError::Malformed)?;
        out.extend_from_slice(tag.as_slice());
        Ok(out)
    }

    /// Opens a box made by [`Self::seal`] with the same form and context.
    pub fn open(
        &self,
        form: Form,
        context: &str,
        sealed: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        self.open_bound(form, context, &[], sealed)
    }

    fn open_bound(
        &self,
        form: Form,
        context: &str,
        extra: &[u8],
        sealed: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        if sealed.len() < BOX_OVERHEAD {
            return Err(CryptoError::Decrypt);
        }
        let (nonce, rest) = sealed.split_at(NONCE_LEN);
        let (body, tag) = rest.split_at(rest.len() - TAG_LEN);
        let mut plain = Zeroizing::new(body.to_vec());
        self.cipher()
            .decrypt_inout_detached(
                &XNonce::try_from(nonce).expect("24 bytes"),
                &aad(form, context, extra),
                plain.as_mut_slice().into(),
                tag.try_into().expect("16 bytes"),
            )
            .map_err(|_| CryptoError::Decrypt)?;
        Ok(plain)
    }

    /// A whole sealed file holding `plain`, after the key's name when it has one.
    pub fn seal_whole(&self, context: &str, plain: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut out = match &self.name {
            Some(name) => {
                let mut out = Form::Named.header().to_vec();
                out.push(u8::try_from(name.len()).map_err(|_| CryptoError::Malformed)?);
                out.extend_from_slice(name.as_bytes());
                out
            }
            None => Form::Whole.header().to_vec(),
        };
        out.extend_from_slice(&self.seal(Form::Whole, context, plain)?);
        Ok(out)
    }

    /// What a whole sealed file holds, whether it names its key or not.
    pub fn open_whole(
        &self,
        context: &str,
        file: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        let sealed = match sealed_form(file) {
            Some(Form::Whole) => &file[HEADER_LEN..],
            Some(Form::Named) => named_box(file).ok_or(CryptoError::Malformed)?.1,
            _ => return Err(CryptoError::Malformed),
        };
        self.open(Form::Whole, context, sealed)
    }

    fn seal_chunk(
        &self,
        context: &str,
        prefix: &[u8; PREFIX_LEN],
        index: u64,
        last: bool,
        chunk: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        let nonce = chunk_nonce(prefix, index);
        #[cfg(test)]
        tests::SEALED.with(|n| n.borrow_mut().push(nonce.into()));
        let tag = self
            .cipher()
            .encrypt_inout_detached(
                &nonce,
                &aad(Form::Stream, context, &[u8::from(last)]),
                chunk.as_mut_slice().into(),
            )
            .map_err(|_| CryptoError::Malformed)?;
        chunk.extend_from_slice(tag.as_slice());
        Ok(())
    }

    /// Opens chunk `index` in place, leaving its plaintext in `chunk`. One that does not
    /// open is left as it was (the tag is checked before anything is decrypted), to be tried
    /// under another prefix.
    fn open_chunk(
        &self,
        context: &str,
        prefix: &[u8; PREFIX_LEN],
        index: u64,
        last: bool,
        chunk: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        let body = chunk
            .len()
            .checked_sub(TAG_LEN)
            .ok_or(CryptoError::Decrypt)?;
        let tag: [u8; TAG_LEN] = chunk[body..].try_into().expect("16 bytes");
        self.cipher()
            .decrypt_inout_detached(
                &chunk_nonce(prefix, index),
                &aad(Form::Stream, context, &[u8::from(last)]),
                chunk[..body].as_mut().into(),
                &tag.into(),
            )
            .map_err(|_| CryptoError::Decrypt)?;
        chunk.truncate(body);
        Ok(())
    }
}

fn aad(form: Form, context: &str, extra: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(LABEL.len() + context.len() + 2 + extra.len());
    aad.extend_from_slice(LABEL);
    aad.extend_from_slice(context.as_bytes());
    aad.push(0);
    aad.push(form as u8);
    aad.extend_from_slice(extra);
    aad
}

fn chunk_nonce(prefix: &[u8; PREFIX_LEN], index: u64) -> XNonce {
    let mut nonce = [0u8; NONCE_LEN];
    nonce[..PREFIX_LEN].copy_from_slice(prefix);
    nonce[PREFIX_LEN..].copy_from_slice(&index.to_be_bytes());
    XNonce::from(nonce)
}

/// The generation a [`Form::Resumable`]'s `prefix` ends with.
fn generation(prefix: &[u8; PREFIX_LEN]) -> u32 {
    u32::from_be_bytes(
        prefix[PREFIX_LEN - GENERATION_LEN..]
            .try_into()
            .expect("4 bytes"),
    )
}

/// `prefix` ending with generation `g` instead.
fn with_generation(prefix: &[u8; PREFIX_LEN], g: u32) -> [u8; PREFIX_LEN] {
    let mut out = *prefix;
    out[PREFIX_LEN - GENERATION_LEN..].copy_from_slice(&g.to_be_bytes());
    out
}

/// A new prefix for a writer, all random.
fn random_prefix() -> io::Result<[u8; PREFIX_LEN]> {
    let mut prefix = [0u8; PREFIX_LEN];
    random_bytes(&mut prefix).map_err(io::Error::other)?;
    Ok(prefix)
}

/// The prefixes a chunk of a stream with header `form` and `prefix` may be sealed under,
/// the one of generation `near` first, then those after it and then those before when the
/// chunk comes `after` the one opened with `near`, the other way round otherwise: a writer
/// of a later generation only ever seals chunks after the kept ones.
fn prefixes(
    form: Form,
    prefix: &[u8; PREFIX_LEN],
    near: u32,
    after: bool,
) -> impl Iterator<Item = [u8; PREFIX_LEN]> {
    let last = match form {
        Form::Resumable => generation(prefix),
        _ => 0,
    };
    let near = near.min(last);
    let (up, down) = (near + 1..=last, (0..near).rev());
    let rest: Box<dyn Iterator<Item = u32>> = if after {
        Box::new(up.chain(down))
    } else {
        Box::new(down.chain(up))
    };
    let prefix = *prefix;
    std::iter::once(near).chain(rest).map(move |g| match form {
        Form::Resumable => with_generation(&prefix, g),
        _ => prefix,
    })
}

/// What one writer sealed of a [`Form::Segmented`] stream: the chunks from number `start`
/// up to the next segment's start, under `prefix`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    start: u64,
    prefix: [u8; PREFIX_LEN],
}

impl Segment {
    fn to_bytes(self) -> [u8; SEGMENT_LEN] {
        let mut out = [0u8; SEGMENT_LEN];
        out[..8].copy_from_slice(&self.start.to_be_bytes());
        out[8..].copy_from_slice(&self.prefix);
        out
    }

    fn from_bytes(bytes: &[u8; SEGMENT_LEN]) -> Self {
        Self {
            start: u64::from_be_bytes(bytes[..8].try_into().expect("8 bytes")),
            prefix: bytes[8..].try_into().expect("16 bytes"),
        }
    }
}

/// The header of a [`Form::Segmented`] stream of `segments` (at most [`SEGMENTS`]).
fn segmented_header(segments: &[Segment]) -> Vec<u8> {
    let mut header = vec![0u8; STREAM_HEADER_LEN];
    header[..HEADER_LEN].copy_from_slice(&Form::Segmented.header());
    header[COUNT_AT] = u8::try_from(segments.len()).expect("at most SEGMENTS");
    for (i, segment) in segments.iter().enumerate() {
        header[segment_at(i)..segment_at(i + 1)].copy_from_slice(&segment.to_bytes());
    }
    header
}

/// Where segment `i` is in a [`Form::Segmented`]'s header.
fn segment_at(i: usize) -> usize {
    TABLE_AT + i * SEGMENT_LEN
}

/// How the chunks of a stream are sealed, as its header says.
#[derive(Clone, Debug)]
enum Layout {
    /// [`Form::Stream`] or [`Form::Resumable`]: one prefix, of some generation.
    Legacy {
        form: Form,
        prefix: [u8; PREFIX_LEN],
    },
    /// [`Form::Segmented`]: each chunk under the prefix of the last segment that starts at or
    /// before it.
    Segments(Vec<Segment>),
}

impl Layout {
    /// The layout of the stream at the start of `file`, or `None` when no stream that any
    /// writer could have written starts there. With `strict`, as a reader takes a stream,
    /// segments must be as writers leave them (the first from chunk 0, each after the one
    /// before) or the stream is refused; without it, as a stream is taken up, those before
    /// the first that is not are taken, as the computer stopping in the middle of a change to
    /// the header could leave it.
    fn read(file: &mut (impl Read + Seek), strict: bool) -> io::Result<Option<Self>> {
        let mut header = vec![0u8; STREAM_HEADER_LEN];
        file.seek(SeekFrom::Start(0))?;
        let read = read_full(file, &mut header)?;
        header.truncate(read);
        Ok(Self::parse(&header, strict))
    }

    fn parse(header: &[u8], strict: bool) -> Option<Self> {
        match sealed_form(header)? {
            form @ (Form::Stream | Form::Resumable) => {
                let prefix: [u8; PREFIX_LEN] =
                    header.get(HEADER_LEN..LEGACY_HEADER_LEN)?.try_into().ok()?;
                if form == Form::Resumable && generation(&prefix) >= GENERATIONS {
                    return None;
                }
                Some(Self::Legacy { form, prefix })
            }
            Form::Segmented => {
                if header.len() < STREAM_HEADER_LEN
                    || header[COUNT_AT + 1..TABLE_AT].iter().any(|&b| b != 0)
                {
                    return None;
                }
                let count = usize::from(header[COUNT_AT]);
                if strict && !(1..=SEGMENTS).contains(&count) {
                    return None;
                }
                let mut segments: Vec<Segment> = Vec::with_capacity(count.min(SEGMENTS));
                for i in 0..count.min(SEGMENTS) {
                    let bytes = header[segment_at(i)..segment_at(i + 1)]
                        .try_into()
                        .expect("a segment");
                    let segment = Segment::from_bytes(bytes);
                    let in_order = match segments.last() {
                        None => segment.start == 0,
                        Some(before) => segment.start > before.start,
                    };
                    if !in_order {
                        if strict {
                            return None;
                        }
                        break;
                    }
                    segments.push(segment);
                }
                (!segments.is_empty()).then_some(Self::Segments(segments))
            }
            _ => None,
        }
    }

    /// Where the first chunk starts.
    fn data_start(&self) -> u64 {
        match self {
            Self::Legacy { .. } => LEGACY_HEADER_LEN as u64,
            Self::Segments(_) => STREAM_HEADER_LEN as u64,
        }
    }

    /// Opens chunk `index` in place (see [`DataKey::open_chunk`]). `near` is the number and
    /// generation of the chunk opened last, for a [`Form::Resumable`]: the next one most
    /// likely has the same generation, and it is tried first.
    fn open_chunk(
        &self,
        key: &DataKey,
        context: &str,
        index: u64,
        last: bool,
        near: &mut (u64, u32),
        chunk: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        match self {
            Self::Segments(segments) => {
                let segment = segments
                    .iter()
                    .rev()
                    .find(|s| s.start <= index)
                    .ok_or(CryptoError::Decrypt)?;
                key.open_chunk(context, &segment.prefix, index, last, chunk)
            }
            Self::Legacy { form, prefix } => {
                // Each generation that may have sealed it, at most [`GENERATIONS`] tries;
                // reading in order, nearly always the first.
                let (before, generation_near) = *near;
                let opened = prefixes(*form, prefix, generation_near, index >= before)
                    .find(|p| key.open_chunk(context, p, index, last, chunk).is_ok())
                    .ok_or(CryptoError::Decrypt)?;
                if *form == Form::Resumable {
                    *near = (index, generation(&opened));
                }
                Ok(())
            }
        }
    }
}

/// The file a stream that is taken up again ([`SealWriter::resume`]) is in: what it was
/// written makes the disk at once when asked, and the stream can move whole to a new file
/// that takes its place at once.
pub trait Durable: Read + Write + Seek + Sized {
    /// Makes what was written so far reach the disk.
    fn settle(&mut self) -> io::Result<()>;
    /// Cuts the file to `len` bytes.
    fn cut(&mut self, len: u64) -> io::Result<()>;
    /// A new empty file beside this one, whatever an earlier one cut short left there.
    fn beside(&mut self) -> io::Result<Self>;
    /// Puts `new`, which reached the disk, in the place of this file in one step that
    /// reaches the disk too, and gives it back: before it this file is there whole, after it
    /// `new` is.
    fn replace(self, new: Self) -> io::Result<Self>;
}

impl Durable for io::Cursor<Vec<u8>> {
    fn settle(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn cut(&mut self, len: u64) -> io::Result<()> {
        self.get_mut().truncate(len as usize);
        Ok(())
    }

    fn beside(&mut self) -> io::Result<Self> {
        Ok(io::Cursor::new(Vec::new()))
    }

    fn replace(self, new: Self) -> io::Result<Self> {
        Ok(new)
    }
}

/// A file of a stream on the disk, with the path it is at, so a stream that has to move to
/// a new file ([`Durable::replace`]) can.
#[derive(Debug)]
pub struct StreamFile {
    file: std::fs::File,
    path: std::path::PathBuf,
}

impl StreamFile {
    /// `file`, opened to read and write at `path`.
    pub fn new(file: std::fs::File, path: std::path::PathBuf) -> Self {
        Self { file, path }
    }

    /// Where a stream moving to a new file is written first: ending as a download cut short
    /// does, so whatever leaves such files alone (an account's move) leaves it alone too.
    fn moving_path(&self) -> std::path::PathBuf {
        let mut path = self.path.clone().into_os_string();
        path.push(".moving.part");
        path.into()
    }
}

impl Read for StreamFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for StreamFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for StreamFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

impl Durable for StreamFile {
    fn settle(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn cut(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn beside(&mut self) -> io::Result<Self> {
        let path = self.moving_path();
        // What a move cut short left (or a link put there) goes; nothing is followed.
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        Ok(Self {
            file: options.open(&path)?,
            path,
        })
    }

    fn replace(self, mut new: Self) -> io::Result<Self> {
        new.settle()?;
        // Windows does not put a file in the place of one still open.
        drop(self.file);
        std::fs::rename(&new.path, &self.path)?;
        #[cfg(unix)]
        if let Some(dir) = self.path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(Self {
            file: new.file,
            path: self.path,
        })
    }
}

/// The size of a stream that holds `plain` bytes, as written now.
pub fn stream_len(plain: u64) -> u64 {
    sealed_len(STREAM_HEADER_LEN as u64, plain)
}

/// Whether `sealed` bytes are the size of a stream that holds `plain` bytes, as written now
/// or by an earlier copy ([`Form::Stream`], [`Form::Resumable`]).
pub fn is_stream_len(sealed: u64, plain: u64) -> bool {
    sealed == stream_len(plain) || sealed == sealed_len(LEGACY_HEADER_LEN as u64, plain)
}

fn sealed_len(header: u64, plain: u64) -> u64 {
    let chunks = plain.div_ceil(CHUNK as u64).max(1);
    header + plain + chunks * TAG_LEN as u64
}

/// The plaintext size of a stream of `sealed` bytes whose chunks start at `data`, and its
/// number of chunks; `None` when no stream has that size.
fn stream_plain_len(sealed: u64, data: u64) -> Option<(u64, u64)> {
    let body = sealed.checked_sub(data)?;
    let chunks = body.div_ceil(SEALED_CHUNK as u64);
    let last = body.checked_sub(chunks.checked_sub(1)? * SEALED_CHUNK as u64)?;
    if last < TAG_LEN as u64 {
        return None;
    }
    Some((body - chunks * TAG_LEN as u64, chunks))
}

/// Seals what is written to it as a stream into `inner`. [`Self::finish`] seals the last
/// chunk; a writer dropped without it leaves a stream that does not read whole, whose
/// complete chunks [`SealWriter::resume`] can take up again.
pub struct SealWriter<W: Write> {
    inner: W,
    key: DataKey,
    context: String,
    /// What the nonces of the chunks this writer seals start with: its own random prefix,
    /// its segment's in the header.
    prefix: [u8; PREFIX_LEN],
    index: u64,
    /// The chunk being filled. A full one waits for the next byte, to know whether it is
    /// the last.
    pending: Zeroizing<Vec<u8>>,
    /// A chunk was sealed and not written: the writer takes nothing more.
    failed: bool,
}

impl<W: Write> std::fmt::Debug for SealWriter<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealWriter")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl<W: Write> SealWriter<W> {
    /// Starts a stream at the start of `inner`, under a new random prefix: one segment, from
    /// chunk 0.
    pub fn new(key: &DataKey, context: &str, mut inner: W) -> io::Result<Self> {
        let prefix = random_prefix()?;
        inner.write_all(&segmented_header(&[Segment { start: 0, prefix }]))?;
        Ok(Self::at(key, context, inner, prefix, 0))
    }

    fn at(key: &DataKey, context: &str, inner: W, prefix: [u8; PREFIX_LEN], index: u64) -> Self {
        Self {
            inner,
            key: key.clone(),
            context: context.to_string(),
            prefix,
            index,
            pending: Zeroizing::new(Vec::with_capacity(SEALED_CHUNK)),
            failed: false,
        }
    }

    fn write_pending(&mut self, last: bool) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("a sealed stream failed to be written"));
        }
        // Whatever happens next, this chunk's nonce is spent: it is never sealed again.
        self.failed = true;
        self.key
            .seal_chunk(
                &self.context,
                &self.prefix,
                self.index,
                last,
                &mut self.pending,
            )
            .map_err(io::Error::other)?;
        self.inner.write_all(&self.pending)?;
        self.pending.clear();
        self.index += 1;
        self.failed = false;
        Ok(())
    }

    /// Seals the last chunk and returns the writer it went to.
    pub fn finish(mut self) -> io::Result<W> {
        self.write_pending(true)?;
        self.inner.flush()?;
        Ok(self.inner)
    }

    /// The plaintext bytes written so far.
    pub fn written(&self) -> u64 {
        self.index * CHUNK as u64 + self.pending.len() as u64
    }
}

impl<W: Durable> SealWriter<W> {
    /// Takes up a stream that a writer left unfinished in `file`: its chunks that read as
    /// complete, in order from the first, are kept, handed to `kept` in order, and writing
    /// goes on after them under a new random prefix. A file that holds no stream's start
    /// begins a new one.
    ///
    /// A [`Form::Segmented`] stream is taken up in place: what follows the kept chunks is
    /// cut off, segments that start past them go, and a new segment from the next chunk
    /// on is added to the header, which reaches the disk before anything is sealed under
    /// it. The kept chunks stay as they are: nothing is sealed or written again, and no room
    /// is needed for a copy. A stream whose header has no room for another segment, or one
    /// written by an earlier copy ([`Form::Stream`], [`Form::Resumable`], which have no
    /// segments), moves instead: its kept chunks are sealed again under the new prefix in a
    /// new file ([`Durable::beside`]) with one segment, which takes the old one's place in one
    /// step ([`Durable::replace`]) once it reached the disk; until then the old file stays as
    /// it was, so a stop in the middle loses nothing that was kept. A stream taken up again
    /// and again thus moves at most once in [`SEGMENTS`] take-ups.
    ///
    /// No nonce seals twice under the key, because the nonce of a chunk is the random prefix
    /// of the writer that sealed it (128 bits) and the chunk's number:
    /// - each writer seals each number once (a chunk sealed and not written stops it);
    /// - every writer, the first one and each that takes a stream up, draws its prefix at
    ///   random, so two share one with a chance of about 2^-65 after 2^32 of them under one
    ///   key. Nothing a writer seals depends on what the file says about the writers before
    ///   it, so an older copy of the file put back (a backup, a synced folder) and taken up
    ///   does not seal again what a later writer sealed. Writers of streams written before
    ///   segments (beta 14 and earlier) took a stream up in place as the next generation of
    ///   the same prefix, which such an older copy would have repeated; their chunks are
    ///   still read, every generation tried ([`GENERATIONS`]), and moved like any other.
    ///
    /// Taking a stream up still reads what is kept, for `kept`.
    pub fn resume(
        key: &DataKey,
        context: &str,
        mut file: W,
        mut kept: impl FnMut(&[u8]),
    ) -> io::Result<Self> {
        let Some(layout) = Layout::read(&mut file, false)? else {
            file.cut(0)?;
            file.seek(SeekFrom::Start(0))?;
            return Self::new(key, context, file);
        };
        match layout {
            Layout::Segments(segments) if segments.len() < SEGMENTS => {
                Self::resume_in_place(key, context, file, segments, kept)
            }
            layout => {
                let next = random_prefix()?;
                let mut new = file.beside()?;
                new.write_all(&segmented_header(&[Segment {
                    start: 0,
                    prefix: next,
                }]))?;
                let index = kept_chunks(key, context, &mut file, &layout, |index, chunk| {
                    kept(chunk);
                    key.seal_chunk(context, &next, index, false, chunk)
                        .map_err(io::Error::other)?;
                    new.write_all(chunk)
                })?;
                let end = STREAM_HEADER_LEN as u64 + index * SEALED_CHUNK as u64;
                // Written whole and on the disk before it takes the old one's place.
                let mut file = file.replace(new)?;
                file.seek(SeekFrom::Start(end))?;
                Ok(Self::at(key, context, file, next, index))
            }
        }
    }

    /// [`Self::resume`] for a [`Form::Segmented`] stream with room for another segment.
    fn resume_in_place(
        key: &DataKey,
        context: &str,
        mut file: W,
        segments: Vec<Segment>,
        mut kept: impl FnMut(&[u8]),
    ) -> io::Result<Self> {
        let layout = Layout::Segments(segments);
        let index = kept_chunks(key, context, &mut file, &layout, |_, chunk| {
            kept(chunk);
            Ok(())
        })?;
        let Layout::Segments(mut segments) = layout else {
            unreachable!("segments")
        };
        segments.retain(|s| s.start < index);
        let end = STREAM_HEADER_LEN as u64 + index * SEALED_CHUNK as u64;
        // What follows the kept chunks goes: part of a chunk, or chunks that do not open in
        // their place.
        file.cut(end)?;
        // The header first forgets the segments that start past the kept chunks, then holds
        // the new one, and only then counts it: at every step it names only segments as they
        // were written, so a stop anywhere keeps what was kept.
        let prefix = random_prefix()?;
        let count = segments.len();
        write_at(&mut file, COUNT_AT as u64, &[count as u8])?;
        file.settle()?;
        let segment = Segment {
            start: index,
            prefix,
        };
        write_at(&mut file, segment_at(count) as u64, &segment.to_bytes())?;
        file.settle()?;
        write_at(&mut file, COUNT_AT as u64, &[count as u8 + 1])?;
        file.settle()?;
        file.seek(SeekFrom::Start(end))?;
        Ok(Self::at(key, context, file, prefix, index))
    }
}

/// Writes `bytes` at `at` in `file`.
fn write_at(file: &mut (impl Write + Seek), at: u64, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(at))?;
    file.write_all(bytes)
}

/// Opens the chunks of the stream laid out as `layout` in `file`, from the first, as long as
/// they are complete and open in their place, each handed to `each` with its number; how
/// many there were.
fn kept_chunks<F: Read + Seek>(
    key: &DataKey,
    context: &str,
    file: &mut F,
    layout: &Layout,
    mut each: impl FnMut(u64, &mut Vec<u8>) -> io::Result<()>,
) -> io::Result<u64> {
    let data = layout.data_start();
    let mut index = 0u64;
    let mut near = (0, 0);
    let mut chunk = Zeroizing::new(vec![0u8; SEALED_CHUNK]);
    loop {
        chunk.resize(SEALED_CHUNK, 0);
        file.seek(SeekFrom::Start(data + index * SEALED_CHUNK as u64))?;
        if read_full(file, &mut chunk)? < SEALED_CHUNK
            || layout
                .open_chunk(key, context, index, false, &mut near, &mut chunk)
                .is_err()
        {
            return Ok(index);
        }
        each(index, &mut chunk)?;
        index += 1;
    }
}

impl<W: Write> Write for SealWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.failed {
            return Err(io::Error::other("a sealed stream failed to be written"));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending.len() == CHUNK {
            self.write_pending(false)?;
        }
        let n = buf.len().min(CHUNK - self.pending.len());
        self.pending.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    /// Flushes what is sealed already; the chunk being filled stays until it is full.
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Reads the plaintext of a stream, from any place in it.
pub struct SealReader<R: Read + Seek> {
    inner: R,
    key: DataKey,
    context: String,
    layout: Layout,
    /// The number and generation of the chunk opened last, for a [`Form::Resumable`].
    near: (u64, u32),
    len: u64,
    chunks: u64,
    /// Where the next read starts, in the plaintext.
    pos: u64,
    /// The chunk read last, opened, and its number.
    chunk: Zeroizing<Vec<u8>>,
    chunk_index: Option<u64>,
}

impl<R: Read + Seek> std::fmt::Debug for SealReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealReader")
            .field("len", &self.len)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek> SealReader<R> {
    /// Opens the stream in `inner` of `sealed_len` bytes. Its first chunk is opened at once,
    /// so a file that is not a stream sealed with this key and context is refused here.
    pub fn new(key: &DataKey, context: &str, mut inner: R, sealed_len: u64) -> io::Result<Self> {
        let refused = || io::Error::new(io::ErrorKind::InvalidData, "not sealed with this key");
        let layout = Layout::read(&mut inner, true)?.ok_or_else(refused)?;
        let (len, chunks) =
            stream_plain_len(sealed_len, layout.data_start()).ok_or_else(refused)?;
        // A writer's segment holds at least the chunk it starts with once the stream is
        // finished.
        if let Layout::Segments(segments) = &layout
            && segments.last().is_some_and(|s| s.start >= chunks)
        {
            return Err(refused());
        }
        let mut reader = Self {
            inner,
            key: key.clone(),
            context: context.to_string(),
            layout,
            near: (0, 0),
            len,
            chunks,
            pos: 0,
            chunk: Zeroizing::new(Vec::with_capacity(SEALED_CHUNK)),
            chunk_index: None,
        };
        reader.load(0).map_err(|_| refused())?;
        Ok(reader)
    }

    /// The plaintext size.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn load(&mut self, index: u64) -> io::Result<()> {
        if self.chunk_index == Some(index) {
            return Ok(());
        }
        self.chunk_index = None;
        let last = index + 1 == self.chunks;
        let start = self.layout.data_start() + index * SEALED_CHUNK as u64;
        let size = if last {
            self.len - index * CHUNK as u64 + TAG_LEN as u64
        } else {
            SEALED_CHUNK as u64
        };
        self.chunk.resize(size as usize, 0);
        self.inner.seek(SeekFrom::Start(start))?;
        self.inner.read_exact(&mut self.chunk)?;
        self.layout
            .open_chunk(
                &self.key,
                &self.context,
                index,
                last,
                &mut self.near,
                &mut self.chunk,
            )
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a sealed file is damaged"))?;
        self.chunk_index = Some(index);
        Ok(())
    }
}

impl<R: Read + Seek> Read for SealReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let index = self.pos / CHUNK as u64;
        self.load(index)?;
        let at = (self.pos - index * CHUNK as u64) as usize;
        let n = buf.len().min(self.chunk.len() - at);
        buf[..n].copy_from_slice(&self.chunk[at..at + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for SealReader<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        };
        self.pos = pos.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.pos)
    }
}

/// Reads until `buf` is full or the end; returns how much was read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(m) => n += m,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn stream(key: &DataKey, plain: &[u8]) -> Vec<u8> {
        let mut w = SealWriter::new(key, "file", Vec::new()).unwrap();
        // In odd pieces, as a download arrives.
        for piece in plain.chunks(7919) {
            w.write_all(piece).unwrap();
        }
        w.finish().unwrap()
    }

    fn read_all(key: &DataKey, sealed: &[u8]) -> io::Result<Vec<u8>> {
        let mut r = SealReader::new(key, "file", Cursor::new(sealed), sealed.len() as u64)?;
        let mut out = Vec::new();
        r.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn a_whole_file_opens_with_its_key_and_context_only() {
        let key = DataKey::generate().unwrap();
        let sealed = key.seal_whole("identity", b"secret").unwrap();
        assert_eq!(sealed_form(&sealed), Some(Form::Whole));
        assert_eq!(&*key.open_whole("identity", &sealed).unwrap(), b"secret");
        let other = DataKey::generate().unwrap();
        assert_eq!(
            other.open_whole("identity", &sealed),
            Err(CryptoError::Decrypt)
        );
        assert_eq!(
            key.open_whole("friends", &sealed),
            Err(CryptoError::Decrypt)
        );
        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(
            key.open_whole("identity", &changed),
            Err(CryptoError::Decrypt)
        );
        // Two seals of the same bytes differ.
        assert_ne!(sealed, key.seal_whole("identity", b"secret").unwrap());
        // A plain file is none of the forms.
        assert_eq!(sealed_form(b"\x05friends"), None);
        assert_eq!(sealed_form(b"0a1b2c"), None);
    }

    #[test]
    fn a_named_key_writes_its_name_before_the_box() {
        let key = DataKey::generate().unwrap();
        let named = key.clone().named("data-0123").unwrap();
        let sealed = named.seal_whole("identity", b"secret").unwrap();
        assert_eq!(sealed_form(&sealed), Some(Form::Named));
        assert_eq!(key_name(&sealed), Some("data-0123"));
        // Either key opens it, and the box after the name is the one an unnamed key writes.
        assert_eq!(&*key.open_whole("identity", &sealed).unwrap(), b"secret");
        assert_eq!(&*named.open_whole("identity", &sealed).unwrap(), b"secret");
        let unnamed = [&Form::Whole.header()[..], &sealed[HEADER_LEN + 1 + 9..]].concat();
        assert_eq!(&*key.open_whole("identity", &unnamed).unwrap(), b"secret");
        assert_eq!(key_name(&unnamed), None);
        assert_eq!(
            DataKey::generate().unwrap().open_whole("identity", &sealed),
            Err(CryptoError::Decrypt)
        );
        // A name longer than the file, or no name at all, is refused.
        assert_eq!(key_name(&sealed[..HEADER_LEN + 4]), None);
        assert_eq!(
            key.open_whole("identity", &sealed[..HEADER_LEN + 4]),
            Err(CryptoError::Malformed)
        );
        assert!(key.clone().named("").is_err());
        assert!(key.clone().named(&"x".repeat(256)).is_err());
    }

    #[test]
    fn records_of_a_chain_open_only_in_their_place() {
        let key = DataKey::generate().unwrap();
        let mut before = CHAIN_START;
        let mut boxes = Vec::new();
        for plain in [&b"one"[..], b"two", b"three"] {
            let sealed = key.seal_link("journal", &before, plain).unwrap();
            before = chain_link(&sealed).unwrap();
            boxes.push(sealed);
        }
        let open_all = |boxes: &[&Vec<u8>]| {
            let mut before = CHAIN_START;
            let mut out = Vec::new();
            for sealed in boxes {
                out.push(key.open_link("journal", &before, sealed)?.to_vec());
                before = chain_link(sealed).unwrap();
            }
            Ok::<_, CryptoError>(out)
        };
        let [a, b, c] = [&boxes[0], &boxes[1], &boxes[2]];
        assert_eq!(
            open_all(&[a, b, c]).unwrap(),
            [b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
        );
        // Dropped at the start or in the middle, repeated or swapped: what follows does not
        // open. Cut at the end, the rest reads.
        for changed in [vec![b, c], vec![a, c], vec![a, a, b], vec![a, c, b]] {
            assert_eq!(open_all(&changed), Err(CryptoError::Decrypt));
        }
        assert_eq!(open_all(&[a, b]).unwrap().len(), 2);
        // Not for another file, nor as a record on its own.
        assert_eq!(
            key.open_link("pins", &CHAIN_START, a),
            Err(CryptoError::Decrypt)
        );
        assert_eq!(
            key.open(Form::Records, "journal", a),
            Err(CryptoError::Decrypt)
        );
        let lone = key.seal(Form::Records, "journal", b"one").unwrap();
        assert_eq!(
            key.open_link("journal", &CHAIN_START, &lone),
            Err(CryptoError::Decrypt)
        );
        assert_eq!(sealed_form(&chain_header()), Some(Form::Chain));
    }

    #[test]
    fn the_header_reads_as_a_later_friends_file_to_older_copies() {
        // Copies from before sealing take a first byte from their version + 1 up to 32 as
        // a later version; their versions were 4 and 5.
        assert_eq!(MAGIC[0], 32);
    }

    #[test]
    fn streams_read_back_whole_and_from_any_place() {
        let key = DataKey::generate().unwrap();
        for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK, 3 * CHUNK + 5] {
            let plain: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let sealed = stream(&key, &plain);
            assert_eq!(sealed.len() as u64, stream_len(size as u64), "size {size}");
            assert_eq!(read_all(&key, &sealed).unwrap(), plain, "size {size}");
            let mut r =
                SealReader::new(&key, "file", Cursor::new(&sealed), sealed.len() as u64).unwrap();
            assert_eq!(r.len(), size as u64);
            for at in [0, size / 3, size.saturating_sub(2), size] {
                r.seek(SeekFrom::Start(at as u64)).unwrap();
                let mut rest = Vec::new();
                r.read_to_end(&mut rest).unwrap();
                assert_eq!(rest, plain[at..], "size {size} from {at}");
            }
        }
    }

    #[test]
    fn a_stream_cut_short_or_changed_does_not_read() {
        let key = DataKey::generate().unwrap();
        let plain = vec![7u8; 2 * CHUNK + 100];
        let sealed = stream(&key, &plain);
        // Cut at a chunk's end: the chunk now last was not sealed as the last.
        let cut = &sealed[..STREAM_HEADER_LEN + 2 * SEALED_CHUNK];
        assert!(read_all(&key, cut).is_err());
        // A byte changed in the middle.
        let mut changed = sealed.clone();
        changed[STREAM_HEADER_LEN + SEALED_CHUNK + 10] ^= 1;
        assert!(read_all(&key, &changed).is_err());
        // Another key, another context, or a plain file: refused at once.
        let other = DataKey::generate().unwrap();
        assert!(
            SealReader::new(&other, "file", Cursor::new(&sealed), sealed.len() as u64).is_err()
        );
        assert!(SealReader::new(&key, "x", Cursor::new(&sealed), sealed.len() as u64).is_err());
        for form in [Form::Stream, Form::Resumable, Form::Segmented] {
            let mut look_alike = form.header().to_vec();
            look_alike.extend_from_slice(&[0; 100]);
            assert!(
                SealReader::new(
                    &key,
                    "file",
                    Cursor::new(&look_alike),
                    look_alike.len() as u64
                )
                .is_err()
            );
        }
    }

    thread_local! {
        /// Every nonce a chunk was sealed under on this thread.
        pub(super) static SEALED: std::cell::RefCell<Vec<[u8; NONCE_LEN]>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The generation the header of a [`Form::Resumable`] names.
    fn generation_of(file: &[u8]) -> u32 {
        generation(file[HEADER_LEN..LEGACY_HEADER_LEN].try_into().unwrap())
    }

    /// The segments of a [`Form::Segmented`] stream.
    fn segments_of(file: &[u8]) -> Vec<Segment> {
        match Layout::parse(file, true) {
            Some(Layout::Segments(segments)) => segments,
            other => panic!("no segments: {other:?}"),
        }
    }

    /// The prefix of the last writer of a [`Form::Segmented`] stream.
    fn last_prefix(file: &[u8]) -> [u8; PREFIX_LEN] {
        segments_of(file).last().unwrap().prefix
    }

    #[test]
    fn an_unfinished_stream_goes_on_from_its_complete_chunks() {
        let key = DataKey::generate().unwrap();
        let plain: Vec<u8> = (0..3 * CHUNK + 999).map(|i| (i % 253) as u8).collect();
        // A download that stopped after two chunks and a half: the half never reached the
        // file, and a crash left a few bytes of the third.
        let mut w = SealWriter::new(&key, "file", Cursor::new(Vec::new())).unwrap();
        w.write_all(&plain[..2 * CHUNK + CHUNK / 2]).unwrap();
        let mut file = w.inner.into_inner();
        assert_eq!(sealed_form(&file), Some(Form::Segmented));
        let first = segments_of(&file);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].start, 0);
        let chunks = file[STREAM_HEADER_LEN..].to_vec();
        file.extend_from_slice(&[1, 2, 3]);
        let mut kept = Vec::new();
        let mut w = SealWriter::resume(&key, "file", Cursor::new(file.clone()), |c| {
            kept.extend_from_slice(c)
        })
        .unwrap();
        // The two complete chunks are kept as they are; the half one was still being filled.
        // The crash may have left part of the third chunk sealed under the first writer's
        // prefix, with other bytes than come now: the next writer seals from there under a
        // prefix of its own.
        assert_eq!(kept, plain[..2 * CHUNK]);
        assert_eq!(w.written(), 2 * CHUNK as u64);
        let taken = w.inner.get_ref();
        assert_eq!(taken.len(), STREAM_HEADER_LEN + chunks.len());
        assert_eq!(taken[STREAM_HEADER_LEN..], chunks[..]);
        let segments = segments_of(taken);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0], first[0]);
        assert_eq!(segments[1].start, 2);
        assert_ne!(segments[1].prefix, first[0].prefix);
        w.write_all(&plain[2 * CHUNK..]).unwrap();
        let sealed = w.finish().unwrap().into_inner();
        assert_eq!(sealed.len() as u64, stream_len(plain.len() as u64));
        assert_eq!(read_all(&key, &sealed).unwrap(), plain);
        // A finished stream taken up again keeps all but its last chunk, whose number seals
        // other bytes now: under another new prefix too.
        let mut kept = Vec::new();
        let mut w = SealWriter::resume(&key, "file", Cursor::new(sealed.clone()), |c| {
            kept.extend_from_slice(c)
        })
        .unwrap();
        assert_eq!(kept.len(), 3 * CHUNK);
        assert_eq!(w.written(), 3 * CHUNK as u64);
        let taken = w.inner.get_ref();
        assert_eq!(taken.len(), STREAM_HEADER_LEN + 3 * SEALED_CHUNK);
        let three = segments_of(taken);
        assert_eq!(three[..2], segments[..]);
        assert_eq!(three[2].start, 3);
        assert!(segments.iter().all(|s| s.prefix != three[2].prefix));
        w.write_all(b"more").unwrap();
        let sealed = w.finish().unwrap().into_inner();
        assert_eq!(
            read_all(&key, &sealed).unwrap(),
            [&plain[..3 * CHUNK], b"more"].concat()
        );
        // Something that is no stream starts a new one.
        let w = SealWriter::resume(&key, "file", Cursor::new(b"plain bytes".to_vec()), |_| {
            panic!("nothing to keep")
        })
        .unwrap();
        let sealed = w.finish().unwrap().into_inner();
        assert_eq!(read_all(&key, &sealed).unwrap(), b"");
    }

    /// A file on a disk that, when it crashes, may lose, or keep in part, each write made
    /// since it was last made durable, in any combination. A file put in the place of
    /// another ([`Durable::replace`]) is there for good once that returns. Set `steps`, and
    /// the disk stops (each change after that many fails) as when the computer stops there.
    #[derive(Default)]
    struct File {
        now: Vec<u8>,
        durable: Vec<u8>,
        since: Vec<(u64, Option<Vec<u8>>)>,
    }

    #[derive(Default)]
    struct Fs {
        files: Vec<File>,
        /// The file at the stream's path.
        at_path: usize,
        steps: Option<u32>,
        /// Bytes written to any file.
        written: u64,
    }

    #[derive(Clone)]
    struct Disk {
        fs: std::rc::Rc<std::cell::RefCell<Fs>>,
        id: usize,
        pos: u64,
    }

    impl Default for Disk {
        fn default() -> Self {
            let fs = Fs {
                files: vec![File::default()],
                ..Default::default()
            };
            Disk {
                fs: std::rc::Rc::new(std::cell::RefCell::new(fs)),
                id: 0,
                pos: 0,
            }
        }
    }

    impl Disk {
        fn step(&self) -> io::Result<()> {
            let mut fs = self.fs.borrow_mut();
            match fs.steps.as_mut() {
                Some(0) => Err(io::Error::other("the computer stopped")),
                Some(n) => {
                    *n -= 1;
                    Ok(())
                }
                None => Ok(()),
            }
        }

        fn stop_after(&self, steps: Option<u32>) {
            self.fs.borrow_mut().steps = steps;
        }

        fn now(&self) -> Vec<u8> {
            self.fs.borrow().files[self.id].now.clone()
        }

        fn durable(&self) -> Vec<u8> {
            self.fs.borrow().files[self.id].durable.clone()
        }

        /// The file at the stream's path.
        fn at_path(&self) -> Disk {
            let id = self.fs.borrow().at_path;
            Disk {
                fs: self.fs.clone(),
                id,
                pos: 0,
            }
        }

        fn files(&self) -> usize {
            self.fs.borrow().files.len()
        }

        fn written(&self) -> u64 {
            self.fs.borrow().written
        }

        /// A disk holding `file`, on it for good.
        fn holding(file: &[u8]) -> Disk {
            let disk = Disk::default();
            disk.fs.borrow_mut().files[0] = File {
                now: file.to_vec(),
                durable: file.to_vec(),
                since: Vec::new(),
            };
            disk
        }

        /// The computer stopped and starts again: the file at the stream's path, as the
        /// disk kept it.
        fn crash(&self, rng: &mut Rng) -> Disk {
            let mut fs = self.fs.borrow_mut();
            for file in &mut fs.files {
                let mut after = std::mem::take(&mut file.durable);
                for (at, write) in std::mem::take(&mut file.since) {
                    match (write, rng.below(3)) {
                        (_, 0) => {}
                        (None, _) => after.resize(at as usize, 0),
                        (Some(bytes), kept) => {
                            let n = if kept == 1 {
                                bytes.len()
                            } else {
                                rng.below(bytes.len() as u64 + 1) as usize
                            };
                            let end = at as usize + n;
                            if after.len() < end {
                                after.resize(end, 0);
                            }
                            after[at as usize..end].copy_from_slice(&bytes[..n]);
                        }
                    }
                }
                file.now = after.clone();
                file.durable = after;
            }
            fs.steps = None;
            Disk {
                fs: self.fs.clone(),
                id: fs.at_path,
                pos: 0,
            }
        }
    }

    impl Read for Disk {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let fs = self.fs.borrow();
            let now = &fs.files[self.id].now;
            let at = (self.pos as usize).min(now.len());
            let n = buf.len().min(now.len() - at);
            buf[..n].copy_from_slice(&now[at..at + n]);
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Write for Disk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.step()?;
            let mut fs = self.fs.borrow_mut();
            let file = &mut fs.files[self.id];
            let at = self.pos as usize;
            if file.now.len() < at + buf.len() {
                file.now.resize(at + buf.len(), 0);
            }
            file.now[at..at + buf.len()].copy_from_slice(buf);
            file.since.push((self.pos, Some(buf.to_vec())));
            fs.written += buf.len() as u64;
            self.pos += buf.len() as u64;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for Disk {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            let len = self.fs.borrow().files[self.id].now.len() as u64;
            self.pos = match to {
                SeekFrom::Start(n) => n,
                SeekFrom::End(n) => len + n as u64,
                SeekFrom::Current(n) => self.pos + n as u64,
            };
            Ok(self.pos)
        }
    }

    impl Durable for Disk {
        fn settle(&mut self) -> io::Result<()> {
            self.step()?;
            let mut fs = self.fs.borrow_mut();
            let file = &mut fs.files[self.id];
            file.durable = file.now.clone();
            file.since.clear();
            Ok(())
        }

        fn cut(&mut self, len: u64) -> io::Result<()> {
            self.step()?;
            let mut fs = self.fs.borrow_mut();
            let file = &mut fs.files[self.id];
            file.now.resize(len as usize, 0);
            file.since.push((len, None));
            Ok(())
        }

        fn beside(&mut self) -> io::Result<Self> {
            self.step()?;
            let mut fs = self.fs.borrow_mut();
            fs.files.push(File::default());
            Ok(Disk {
                fs: self.fs.clone(),
                id: fs.files.len() - 1,
                pos: 0,
            })
        }

        fn replace(self, mut new: Self) -> io::Result<Self> {
            new.settle()?;
            self.step()?;
            self.fs.borrow_mut().at_path = new.id;
            Ok(new)
        }
    }

    /// Numbers that look random enough for a test, the same each run.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n.max(1)
        }
    }

    #[test]
    fn no_nonce_seals_twice_however_a_stream_is_cut_and_taken_up() {
        let key = DataKey::generate().unwrap();
        let byte = |i: usize| (i * 31 % 251) as u8;
        let plain: Vec<u8> = (0..3 * CHUNK + 100).map(byte).collect();
        SEALED.with(|n| n.borrow_mut().clear());
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut w = SealWriter::new(&key, "file", Disk::default()).unwrap();
        let mut takes = 0;
        for _ in 0..100 {
            // Some more bytes, then a crash, or a crash once the stream is finished.
            let from = w.written() as usize;
            let to = (from + rng.below(2 * CHUNK as u64) as usize + 1).min(plain.len());
            w.write_all(&plain[from..to]).unwrap();
            let mut disk = if to == plain.len() || rng.below(4) == 0 {
                w.finish().unwrap()
            } else {
                w.inner
            };
            // A third of the time everything reached the disk before it stopped.
            if rng.below(3) == 0 {
                disk.settle().unwrap();
            }
            let disk = disk.crash(&mut rng);
            let before = disk.now();
            let mut kept = Vec::new();
            w = SealWriter::resume(&key, "file", disk, |c| kept.extend_from_slice(c)).unwrap();
            // What is kept is what was written, from the start.
            assert_eq!(kept, plain[..kept.len()]);
            assert_eq!(w.written(), kept.len() as u64);
            let after = &w.inner.now();
            if let Some(Layout::Segments(earlier)) = Layout::parse(&before, false) {
                // Every writer under a prefix of its own, which the header holds on the disk
                // before it seals anything.
                takes += 1;
                assert!(earlier.iter().all(|s| s.prefix != last_prefix(after)));
                assert_eq!(
                    w.inner.durable()[..STREAM_HEADER_LEN],
                    after[..STREAM_HEADER_LEN]
                );
            }
        }
        assert!(takes > 80, "{takes} taken up");
        let disk = w.finish().unwrap();
        let len = plain.len().min(disk.now().len());
        let read = read_all(&key, &disk.now()).unwrap();
        assert_eq!(read, plain[..read.len()]);
        assert!(read.len() <= len);
        let nonces = SEALED.with(|n| n.borrow().clone());
        let unique: std::collections::HashSet<_> = nonces.iter().collect();
        assert!(nonces.len() > 100, "{} chunks sealed", nonces.len());
        assert_eq!(unique.len(), nonces.len(), "a nonce sealed twice");
    }

    /// Takes up `disk`, stopping the computer after `steps` changes to the disk (then
    /// starting again and taking it up whole), and checks that what was kept before is kept
    /// still and that the stream finished reads `plain`.
    fn taken_up_after_a_stop(
        key: &DataKey,
        disk: Disk,
        steps: u32,
        rng: &mut Rng,
        plain: &[u8],
        kept_before: usize,
    ) -> bool {
        disk.stop_after(Some(steps));
        let probe = disk.clone();
        let stopped = SealWriter::resume(key, "file", disk, |_| {}).is_err();
        let disk = if stopped {
            probe.crash(rng)
        } else {
            probe.stop_after(None);
            probe.at_path()
        };
        let mut kept = Vec::new();
        let mut w = SealWriter::resume(key, "file", disk, |c| kept.extend_from_slice(c)).unwrap();
        assert_eq!(kept.len(), kept_before, "stopped after {steps} steps");
        assert_eq!(kept, plain[..kept.len()]);
        w.write_all(&plain[kept.len()..]).unwrap();
        let disk = w.finish().unwrap();
        assert_eq!(read_all(key, &disk.now()).unwrap(), plain);
        stopped
    }

    #[test]
    fn a_stream_moved_to_a_new_file_keeps_its_chunks_wherever_the_computer_stops() {
        SEALED.with(|n| n.borrow_mut().clear());
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        // Two moves: a stream written before generations, and one whose prefix served
        // every generation it can.
        let old_key = DataKey::from_bytes(&[7; 32]);
        let old_plain: Vec<u8> = (0..CHUNK + 10).map(|i| (i * 31 % 251) as u8).collect();
        let key = DataKey::generate().unwrap();
        let plain: Vec<u8> = (0..2 * CHUNK + 77).map(|i| (i % 241) as u8).collect();
        let mut last = of_generations(&key, &plain, &[0, 0, 0]);
        last.truncate(LEGACY_HEADER_LEN + 2 * SEALED_CHUNK);
        last[LEGACY_HEADER_LEN - GENERATION_LEN..LEGACY_HEADER_LEN]
            .copy_from_slice(&(GENERATIONS - 1).to_be_bytes());
        // Sealed under generation 0, it reads under the last one too: the reader tries each.
        let cases: [(&DataKey, &[u8], &[u8], usize); 2] = [
            (&old_key, BEFORE_GENERATIONS, &old_plain, CHUNK),
            (&key, &last, &plain, 2 * CHUNK),
        ];
        for (key, file, plain, kept_before) in cases {
            let mut steps = 0;
            loop {
                for _ in 0..3 {
                    let disk = Disk::default();
                    disk.fs.borrow_mut().files[0] = File {
                        now: file.to_vec(),
                        durable: file.to_vec(),
                        since: Vec::new(),
                    };
                    if !taken_up_after_a_stop(key, disk, steps, &mut rng, plain, kept_before) {
                        break;
                    }
                }
                let disk = Disk::default();
                disk.fs.borrow_mut().files[0].now = file.to_vec();
                disk.stop_after(Some(steps));
                if SealWriter::resume(key, "file", disk.clone(), |_| {}).is_ok() {
                    // Moved: a new file took the old one's place.
                    assert_eq!(disk.files(), 2);
                    break;
                }
                steps += 1;
            }
            // Each step of the move: the new file, its header, each chunk, reaching the
            // disk, taking the old one's place.
            assert!(steps >= 5, "{steps} steps");
        }
        let nonces = SEALED.with(|n| n.borrow().clone());
        let unique: std::collections::HashSet<_> = nonces.iter().collect();
        assert_eq!(unique.len(), nonces.len(), "a nonce sealed twice");
    }

    #[test]
    fn a_stream_taken_up_writes_only_its_header_and_what_comes_next() {
        let key = DataKey::generate().unwrap();
        let plain: Vec<u8> = (0..4 * CHUNK + 5).map(|i| (i * 7 % 251) as u8).collect();
        // Three chunks and a half written, a few bytes of a fourth chunk on the disk.
        let mut w = SealWriter::new(&key, "file", Vec::new()).unwrap();
        w.write_all(&plain[..3 * CHUNK + CHUNK / 2]).unwrap();
        let mut file = w.inner;
        file.extend_from_slice(&[9; 100]);
        let disk = Disk::holding(&file);
        let mut kept = Vec::new();
        let mut w =
            SealWriter::resume(&key, "file", disk.clone(), |c| kept.extend_from_slice(c)).unwrap();
        assert_eq!(kept, plain[..3 * CHUNK]);
        // No file beside it, no copy: the count twice and the new segment, nothing else.
        assert_eq!(disk.files(), 1);
        assert_eq!(disk.written(), 1 + SEGMENT_LEN as u64 + 1);
        let now = disk.now();
        let end = STREAM_HEADER_LEN + 3 * SEALED_CHUNK;
        assert_eq!(now.len(), end, "what followed the kept chunks is cut off");
        assert_eq!(now[STREAM_HEADER_LEN..end], file[STREAM_HEADER_LEN..end]);
        assert_eq!(now[..COUNT_AT], file[..COUNT_AT]);
        assert_eq!(
            now[COUNT_AT + 1..segment_at(1)],
            file[COUNT_AT + 1..segment_at(1)]
        );
        assert_eq!(
            now[segment_at(2)..STREAM_HEADER_LEN],
            file[segment_at(2)..STREAM_HEADER_LEN]
        );
        assert_eq!((file[COUNT_AT], now[COUNT_AT]), (1, 2));
        assert_eq!(segments_of(&now)[1].start, 3);
        assert_eq!(
            disk.durable(),
            now,
            "the header is on the disk before anything is sealed"
        );
        w.write_all(&plain[3 * CHUNK..]).unwrap();
        let disk = w.finish().unwrap();
        assert_eq!(read_all(&key, &disk.now()).unwrap(), plain);
    }

    #[test]
    fn a_stream_taken_up_again_and_again_reads_back_whole() {
        SEALED.with(|n| n.borrow_mut().clear());
        let key = DataKey::generate().unwrap();
        let mut rng = Rng(0x0123_4567_89ab_cdef);
        let plain: Vec<u8> = (0..40 * CHUNK).map(|i| (i * 13 % 247) as u8).collect();
        let mut w = SealWriter::new(&key, "file", Disk::default()).unwrap();
        let (mut takes, mut moves) = (0, 0);
        while w.written() as usize + 2 * CHUNK < plain.len() {
            // A chunk and a little more each time, so each writer seals one: a segment each.
            let from = w.written() as usize;
            let to = from + CHUNK + 1 + rng.below(1024) as usize;
            w.write_all(&plain[from..to]).unwrap();
            let disk = w.inner;
            let full = segments_of(&disk.now()).len() == SEGMENTS;
            let files = disk.files();
            let mut kept = Vec::new();
            w = SealWriter::resume(&key, "file", disk, |c| kept.extend_from_slice(c)).unwrap();
            assert_eq!(kept, plain[..kept.len()]);
            assert_eq!(kept.len(), to / CHUNK * CHUNK);
            takes += 1;
            // A new file only when the header had no room left, and then one segment.
            if full {
                moves += 1;
                assert_eq!(w.inner.files(), files + 1);
                assert_eq!(segments_of(&w.inner.now()).len(), 1);
            } else {
                assert_eq!(w.inner.files(), files);
            }
        }
        // Once the header held a segment for each of [`SEGMENTS`] writers.
        assert!(takes > SEGMENTS, "{takes} taken up");
        assert_eq!(moves, 1);
        let from = w.written() as usize;
        w.write_all(&plain[from..]).unwrap();
        let disk = w.finish().unwrap();
        assert_eq!(disk.now().len() as u64, stream_len(plain.len() as u64));
        assert_eq!(read_all(&key, &disk.now()).unwrap(), plain);
        let nonces = SEALED.with(|n| n.borrow().clone());
        let unique: std::collections::HashSet<_> = nonces.iter().collect();
        assert_eq!(unique.len(), nonces.len(), "a nonce sealed twice");
    }

    #[test]
    fn a_stream_taken_up_in_place_keeps_its_chunks_wherever_the_computer_stops() {
        SEALED.with(|n| n.borrow_mut().clear());
        let mut rng = Rng(0x5851_f42d_4c95_7f2d);
        let key = DataKey::generate().unwrap();
        let plain: Vec<u8> = (0..3 * CHUNK + 50).map(|i| (i % 229) as u8).collect();
        // Two writers already: one segment from chunk 0, one from chunk 1.
        let mut w = SealWriter::new(&key, "file", Cursor::new(Vec::new())).unwrap();
        w.write_all(&plain[..CHUNK + 1]).unwrap();
        let mut w = SealWriter::resume(&key, "file", w.inner, |_| {}).unwrap();
        w.write_all(&plain[CHUNK..2 * CHUNK + 1]).unwrap();
        let mut file = w.inner.into_inner();
        file.extend_from_slice(&[5; 30]);
        assert_eq!(segments_of(&file).len(), 2);
        let mut steps = 0;
        loop {
            for _ in 0..3 {
                let disk = Disk::holding(&file);
                let stopped =
                    taken_up_after_a_stop(&key, disk.clone(), steps, &mut rng, &plain, 2 * CHUNK);
                assert_eq!(disk.files(), 1, "moved, stopped after {steps} steps");
                if !stopped {
                    break;
                }
            }
            let disk = Disk::holding(&file);
            disk.stop_after(Some(steps));
            if SealWriter::resume(&key, "file", disk.clone(), |_| {}).is_ok() {
                break;
            }
            steps += 1;
        }
        // Cutting what follows, the count, the segment and the count again, each reaching
        // the disk.
        assert_eq!(steps, 7);
        let nonces = SEALED.with(|n| n.borrow().clone());
        let unique: std::collections::HashSet<_> = nonces.iter().collect();
        assert_eq!(unique.len(), nonces.len(), "a nonce sealed twice");
    }

    #[test]
    fn a_damaged_or_cut_segment_table_is_refused() {
        let key = DataKey::generate().unwrap();
        let plain: Vec<u8> = (0..3 * CHUNK + 10).map(|i| (i % 211) as u8).collect();
        // Three writers: from chunk 0, 1 and 2.
        let mut w = SealWriter::new(&key, "file", Cursor::new(Vec::new())).unwrap();
        w.write_all(&plain[..CHUNK + 1]).unwrap();
        let mut w = SealWriter::resume(&key, "file", w.inner, |_| {}).unwrap();
        w.write_all(&plain[CHUNK..2 * CHUNK + 1]).unwrap();
        let mut w = SealWriter::resume(&key, "file", w.inner, |_| {}).unwrap();
        w.write_all(&plain[2 * CHUNK..]).unwrap();
        let sealed = w.finish().unwrap().into_inner();
        let starts: Vec<u64> = segments_of(&sealed).iter().map(|s| s.start).collect();
        assert_eq!(starts, [0, 1, 2]);
        assert_eq!(read_all(&key, &sealed).unwrap(), plain);
        let changed = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut file = sealed.clone();
            change(&mut file);
            file
        };
        let start_of = |file: &mut Vec<u8>, i: usize, start: u64| {
            file[segment_at(i)..segment_at(i) + 8].copy_from_slice(&start.to_be_bytes());
        };
        let bad = [
            // Cut short in the header, or after it.
            sealed[..100].to_vec(),
            sealed[..STREAM_HEADER_LEN - 1].to_vec(),
            sealed[..STREAM_HEADER_LEN].to_vec(),
            // A count of none, of one or two (the last writers' chunks do not open under the
            // prefixes before), past the segments written, past the room.
            changed(&|f| f[COUNT_AT] = 0),
            changed(&|f| f[COUNT_AT] = 1),
            changed(&|f| f[COUNT_AT] = 2),
            changed(&|f| f[COUNT_AT] = 4),
            changed(&|f| f[COUNT_AT] = SEGMENTS as u8 + 1),
            changed(&|f| f[COUNT_AT] = 255),
            // A byte after the count that is not 0.
            changed(&|f| f[COUNT_AT + 3] = 1),
            // Segments that do not start at 0, out of order, moved by a chunk, or starting
            // past the last chunk.
            changed(&|f| start_of(f, 0, 1)),
            changed(&|f| start_of(f, 1, 0)),
            changed(&|f| start_of(f, 2, 1)),
            changed(&|f| start_of(f, 1, 2)),
            changed(&|f| start_of(f, 2, 3)),
            changed(&|f| start_of(f, 2, 1 << 40)),
            // A prefix changed, or two swapped.
            changed(&|f| f[segment_at(0) + 8] ^= 1),
            changed(&|f| f[segment_at(1) + 20] ^= 0x80),
            changed(&|f| f[segment_at(2) + 23] ^= 1),
            changed(&|f| {
                let one = f[segment_at(1) + 8..segment_at(2)].to_vec();
                let two = f[segment_at(2) + 8..segment_at(3)].to_vec();
                f[segment_at(1) + 8..segment_at(2)].copy_from_slice(&two);
                f[segment_at(2) + 8..segment_at(3)].copy_from_slice(&one);
            }),
        ];
        for (i, file) in bad.iter().enumerate() {
            assert!(read_all(&key, file).is_err(), "change {i} read");
        }
        // Taken up, a stream whose second writer's prefix changed keeps only what the first
        // one sealed.
        let mut kept = Vec::new();
        let w = SealWriter::resume(&key, "file", Cursor::new(bad[17].clone()), |c| {
            kept.extend_from_slice(c)
        })
        .unwrap();
        assert_eq!(kept, plain[..CHUNK]);
        assert_eq!(w.written(), CHUNK as u64);
    }

    /// A stream as written before nonces held a generation ([`Form::Stream`]), of
    /// [`CHUNK`] + 10 bytes, `(i * 31) % 251` each, under the key of 32 bytes 7, for "file".
    const BEFORE_GENERATIONS: &[u8] = include_bytes!("testdata/stream-before-generations.bin");

    #[test]
    fn a_stream_written_before_generations_reads_and_goes_on() {
        let key = DataKey::from_bytes(&[7; 32]);
        let plain: Vec<u8> = (0..CHUNK + 10).map(|i| (i * 31 % 251) as u8).collect();
        assert_eq!(sealed_form(BEFORE_GENERATIONS), Some(Form::Stream));
        assert_eq!(read_all(&key, BEFORE_GENERATIONS).unwrap(), plain);
        // Its size is a whole stream's, though no longer the size of one written now.
        let size = BEFORE_GENERATIONS.len() as u64;
        assert!(is_stream_len(size, plain.len() as u64));
        assert!(!is_stream_len(size, plain.len() as u64 + 1));
        assert_ne!(size, stream_len(plain.len() as u64));
        let mut r = SealReader::new(
            &key,
            "file",
            Cursor::new(BEFORE_GENERATIONS),
            BEFORE_GENERATIONS.len() as u64,
        )
        .unwrap();
        r.seek(SeekFrom::Start(CHUNK as u64 + 3)).unwrap();
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, plain[CHUNK + 3..]);
        // Taken up, it is sealed again under a prefix of its own and goes on as a stream
        // of generations.
        let mut kept = Vec::new();
        let mut w = SealWriter::resume(
            &key,
            "file",
            Cursor::new(BEFORE_GENERATIONS.to_vec()),
            |c| kept.extend_from_slice(c),
        )
        .unwrap();
        assert_eq!(kept, plain[..CHUNK]);
        let taken = w.inner.get_ref();
        assert_eq!(sealed_form(taken), Some(Form::Segmented));
        assert_eq!(segments_of(taken).len(), 1);
        assert_ne!(
            taken[STREAM_HEADER_LEN..STREAM_HEADER_LEN + SEALED_CHUNK],
            BEFORE_GENERATIONS[LEGACY_HEADER_LEN..LEGACY_HEADER_LEN + SEALED_CHUNK]
        );
        w.write_all(&plain[CHUNK..]).unwrap();
        let sealed = w.finish().unwrap().into_inner();
        assert_eq!(read_all(&key, &sealed).unwrap(), plain);
    }

    #[test]
    fn a_stream_file_on_the_disk_moves_to_a_new_one_in_its_place() {
        let dir = std::env::temp_dir().join(format!("fogata-at-rest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.jpg.0a0b0c0d.part");
        std::fs::write(&path, BEFORE_GENERATIONS).unwrap();
        // What a move cut short left beside it goes.
        std::fs::write(dir.join("x.jpg.0a0b0c0d.part.moving.part"), b"left").unwrap();
        let key = DataKey::from_bytes(&[7; 32]);
        let plain: Vec<u8> = (0..CHUNK + 10).map(|i| (i * 31 % 251) as u8).collect();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut kept = Vec::new();
        let mut w = SealWriter::resume(&key, "file", StreamFile::new(file, path.clone()), |c| {
            kept.extend_from_slice(c)
        })
        .unwrap();
        assert_eq!(kept, plain[..CHUNK]);
        w.write_all(&plain[CHUNK..]).unwrap();
        w.finish().unwrap().settle().unwrap();
        let sealed = std::fs::read(&path).unwrap();
        assert_eq!(sealed_form(&sealed), Some(Form::Segmented));
        assert_eq!(read_all(&key, &sealed).unwrap(), plain);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, ["x.jpg.0a0b0c0d.part"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A stream of `plain` as copies up to beta 14 left it when taken up in place again and
    /// again: chunk `i` sealed under generation `generations[i]` of one prefix, and the
    /// header naming the last of them.
    fn of_generations(key: &DataKey, plain: &[u8], generations: &[u32]) -> Vec<u8> {
        let last = *generations.iter().max().unwrap();
        let prefix = with_generation(&random_prefix().unwrap(), last);
        let mut file = Form::Resumable.header().to_vec();
        file.extend_from_slice(&prefix);
        let pieces: Vec<_> = plain.chunks(CHUNK).collect();
        assert_eq!(pieces.len(), generations.len());
        for (i, (piece, &g)) in pieces.iter().zip(generations).enumerate() {
            let mut chunk = piece.to_vec();
            let p = with_generation(&prefix, g);
            key.seal_chunk("file", &p, i as u64, i + 1 == pieces.len(), &mut chunk)
                .unwrap();
            file.extend_from_slice(&chunk);
        }
        file
    }

    #[test]
    fn chunks_of_many_generations_read_from_any_place_at_a_small_cost() {
        // Four chunks sealed by generations 0, 11, 22 and the last one a prefix serves, 31:
        // a stream taken up again and again while nothing came, by a copy up to beta 14.
        let key = DataKey::generate().unwrap();
        let plain: Vec<u8> = (0..4 * CHUNK).map(|i| (i % 249) as u8).collect();
        let sealed = of_generations(&key, &plain, &[0, 11, 22, GENERATIONS - 1]);
        assert_eq!(generation_of(&sealed), GENERATIONS - 1);
        assert_eq!(read_all(&key, &sealed).unwrap(), plain);
        // From any chunk to any other: the most a chunk is tried with is every generation.
        let mut r =
            SealReader::new(&key, "file", Cursor::new(&sealed), sealed.len() as u64).unwrap();
        let started = std::time::Instant::now();
        for chunk in [3, 0, 2, 1, 3, 1, 0] {
            r.seek(SeekFrom::Start((chunk * CHUNK) as u64)).unwrap();
            let mut piece = [0u8; 5];
            r.read_exact(&mut piece).unwrap();
            assert_eq!(piece, plain[chunk * CHUNK..chunk * CHUNK + 5]);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        // A header with a generation no writer reaches does not read.
        let mut beyond = sealed.clone();
        beyond[LEGACY_HEADER_LEN - GENERATION_LEN..LEGACY_HEADER_LEN]
            .copy_from_slice(&GENERATIONS.to_be_bytes());
        assert!(read_all(&key, &beyond).is_err());
    }
    #[test]
    fn a_part_of_beta_14_taken_up_now_moves_whole_under_a_new_prefix() {
        // Three complete chunks of generations 0, 3 and 5, and part of a fourth.
        let key = DataKey::generate().unwrap();
        let plain: Vec<u8> = (0..4 * CHUNK).map(|i| (i % 239) as u8).collect();
        let mut file = of_generations(&key, &plain, &[0, 3, 5, 5]);
        file.truncate(LEGACY_HEADER_LEN + 3 * SEALED_CHUNK + 100);
        let mut kept = Vec::new();
        let mut w = SealWriter::resume(&key, "file", Cursor::new(file.clone()), |c| {
            kept.extend_from_slice(c)
        })
        .unwrap();
        assert_eq!(kept, plain[..3 * CHUNK]);
        let taken = w.inner.get_ref();
        let segments = segments_of(taken);
        assert_eq!(segments.len(), 1);
        assert_ne!(
            segments[0].prefix[..PREFIX_LEN - GENERATION_LEN],
            file[HEADER_LEN..LEGACY_HEADER_LEN - GENERATION_LEN]
        );
        w.write_all(&plain[3 * CHUNK..]).unwrap();
        let sealed = w.finish().unwrap().into_inner();
        assert_eq!(read_all(&key, &sealed).unwrap(), plain);
    }

    #[test]
    fn an_older_copy_put_back_and_taken_up_seals_no_nonce_again() {
        // A download stops after one chunk; its `.part` is copied (a backup, a synced
        // folder). Taken up, it gets a second chunk of some bytes and stops again. The older
        // copy is put back and taken up, and the sender now serves other bytes for that
        // second chunk: they must not be sealed under the nonce the first bytes were.
        SEALED.with(|n| n.borrow_mut().clear());
        let key = DataKey::generate().unwrap();
        let first: Vec<u8> = (0..CHUNK).map(|i| (i % 233) as u8).collect();
        let mut w = SealWriter::new(&key, "file", Cursor::new(Vec::new())).unwrap();
        w.write_all(&first).unwrap();
        w.write_all(b"x").unwrap();
        let mut copy = w.inner.into_inner();
        copy.truncate(STREAM_HEADER_LEN + SEALED_CHUNK);
        let resumed = |file: Vec<u8>, then: &[u8]| {
            let mut w = SealWriter::resume(&key, "file", Cursor::new(file), |_| {}).unwrap();
            w.write_all(then).unwrap();
            w.write_all(b"y").unwrap();
            w.inner.into_inner()
        };
        let once = resumed(copy.clone(), &[1u8; CHUNK]);
        let again = resumed(copy, &[2u8; CHUNK]);
        assert_ne!(last_prefix(&once), last_prefix(&again));
        // The first chunk, then the second by each: the first is kept as it is.
        let nonces = SEALED.with(|n| n.borrow().clone());
        let unique: std::collections::HashSet<_> = nonces.iter().collect();
        assert_eq!(nonces.len(), 3);
        assert_eq!(unique.len(), nonces.len(), "a nonce sealed twice");
    }
}
