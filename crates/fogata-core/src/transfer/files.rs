//! What of a data folder moves, how each file is read as plain on the old computer and
//! written on the new one, sealed with the new folder's own key.
//!
//! A file travels in the form a folder without a key keeps it: a sealed one is opened with
//! the old folder's key first. The new computer works out from the file's path alone what it
//! is and how to seal it, never from what the old one says, and takes only paths of the
//! kinds below.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use fogata_crypto::at_rest::{DataKey, Form, SealWriter, sealed_form};
use fogata_net::files::kept_context;
use zeroize::Zeroizing;

use crate::{
    direct::store::{
        CHAT_CHAINS, CHAT_OPEN, CHAT_PROFILE, CHAT_SUMMARY, CHAT_TAILS, PlainRecords,
        SealingRecords, salvaged_records,
    },
    store::{DAMAGED, SEALING_FILE, SET_ASIDE_FILE, is_temp_name, put_aside_once, write_private},
    vault::SEALED_FILE,
};

/// Files the move writes or reads in the data folder itself, never moved.
pub(crate) const MOVED_FILE: &str = "moved.json";
pub(crate) const MOVED_IN_FILE: &str = "moved-in.json";
/// How far a move into this folder got: beside `incoming/`, never in it, so nothing the old
/// computer sends can stand for it.
pub(crate) const STAGE_FILE: &str = "incoming.json";
pub(crate) const INCOMING_DIR: &str = "incoming";
pub(crate) const REPLACED_DIR: &str = "replaced";

/// Most bytes of a file read whole into memory (the identity, the friends file, a copy of a
/// damaged one): far above what one holds. A chat's journal and pins, which grow with the
/// chat, go a record at a time instead.
pub(crate) const MAX_WHOLE: u64 = 64 * 1024 * 1024;
/// Longest path the new computer takes, and the most folders deep.
const MAX_PATH: usize = 300;
const MAX_DEPTH: usize = 4;

/// What a file of the data folder is, for moving it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Kept as it is in every folder: group logs, settings, pictures of the application.
    Plain,
    /// One box for this context in a sealed folder.
    Whole(String),
    /// A chat's journal or pins (`file`), a chain of boxes in a sealed folder.
    Chain { file: &'static str, chat: String },
    /// An attachment kept here, a stream for this context in a sealed folder.
    Stream(String),
    /// A damaged file of the account kept aside, never read again: one box for [`DAMAGED`]
    /// on the new computer, whatever it was sealed for here (see [`Damaged`]).
    Damaged(Damaged),
}

/// Which file a copy of a damaged one was, which says how it may be sealed here. A plain
/// copy that sealing sealed later is one box for [`DAMAGED`]; one that was sealed already
/// when it was put aside keeps what it was sealed for: a friends file or its copy one box
/// for `friends`, a chat's journal or pins (copied as they were) a chain of the chat's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Damaged {
    Friends,
    Chain { file: &'static str, chat: String },
}

impl Kind {
    /// Whether the file is read whole into memory to be opened or sealed.
    pub(crate) fn whole(&self) -> bool {
        matches!(self, Kind::Whole(_) | Kind::Damaged(_))
    }
}

/// What the file at `rel` (relative to the data folder, `/` between names) is, or `None`
/// for one that does not move: what belongs to this computer (its key's name, its locks,
/// copies made while sealing and how far sealing got, videos fetched to play, rooms' shares
/// kept on disk while it runs, its own room lines kept until delivered, downloads cut
/// short, how chats end as written with this folder's key, what was judged of group logs,
/// its own log, the new versions of Fogata it keeps for this system), the move's own files,
/// and names that start with a dot (nothing the application
/// writes does).
pub(crate) fn kind_of(rel: &str) -> Option<Kind> {
    let parts: Vec<&str> = rel.split('/').collect();
    let name = *parts.last()?;
    if parts.iter().any(|p| p.is_empty() || p.starts_with('.'))
        || is_temp_name(name)
        || name.ends_with(".part")
    {
        return None;
    }
    match parts.as_slice() {
        // What was judged of a log is sealed with this folder's key; judged again there.
        ["logs", file] | ["direct", _, file] if file.ends_with(crate::store::JUDGED_SUFFIX) => None,
        [
            SEALED_FILE
            | SEALING_FILE
            | SET_ASIDE_FILE
            | "running.lock"
            | MOVED_FILE
            | MOVED_IN_FILE
            | STAGE_FILE
            | crate::recovery::RESTORED_FILE
            // The new computer marks its folder as its own build lays it out.
            | crate::store::LAYOUT_FILE,
        ] => None,
        [
            crate::store::BACKUP_DIR
            | crate::store::REFUSED_DIR
            | INCOMING_DIR
            | REPLACED_DIR
            | "videos"
            | crate::shares::COPIES_DIR
            | crate::rooms::SPILL_DIR
            | "window"
            | "diagnostics"
            | crate::updates::store::DIR,
            ..,
        ] => None,
        ["identity.key"] => Some(Kind::Whole("identity".into())),
        [crate::recovery::KEY_FILE] => Some(Kind::Whole(crate::recovery::KEY_CONTEXT.into())),
        // Sealed with this folder's key, and the lines in it are this computer's to send.
        [name] if name.starts_with(crate::rooms::KEPT_LINES_FILE) => None,
        // A key file set aside as damaged opens nowhere: copies are turned on again instead.
        [name] if name.starts_with(&format!("{}.damaged", crate::recovery::KEY_FILE)) => None,
        ["friends.bin" | "friends.bin.bak"] => Some(Kind::Whole("friends".into())),
        [name] if name.starts_with("friends.bin.damaged") => Some(Kind::Damaged(Damaged::Friends)),
        ["direct", dir, ..] if *dir == CHAT_OPEN => None,
        ["direct", chat, file] if is_chat(chat) => {
            if let Some(chain) = CHAT_CHAINS.iter().find(|c| *c == file) {
                Some(Kind::Chain {
                    file: chain,
                    chat: chat.to_string(),
                })
            } else if *file == CHAT_PROFILE {
                Some(Kind::Whole(CHAT_PROFILE.into()))
            } else if *file == CHAT_TAILS || *file == CHAT_SUMMARY {
                // Made again from the files as written here.
                None
            } else if let Some(chain) = CHAT_CHAINS
                .iter()
                .find(|c| file.starts_with(&format!("{c}.damaged")))
            {
                Some(Kind::Damaged(Damaged::Chain {
                    file: chain,
                    chat: chat.to_string(),
                }))
            } else {
                Some(Kind::Plain)
            }
        }
        ["direct", chat, "files", file] if is_chat(chat) => Some(match attachment_id(file) {
            Some(id) => Kind::Stream(kept_context(&id)),
            None => Kind::Plain,
        }),
        _ => Some(Kind::Plain),
    }
}

/// A folder none of whose files move.
fn skipped_dir(rel: &str) -> bool {
    matches!(
        rel,
        crate::store::BACKUP_DIR
            | crate::store::REFUSED_DIR
            | INCOMING_DIR
            | REPLACED_DIR
            | "videos"
            | crate::shares::COPIES_DIR
            | crate::rooms::SPILL_DIR
            | "window"
            | "diagnostics"
            | crate::updates::store::DIR
    ) || rel == format!("direct/{CHAT_OPEN}")
}

/// A chat's folder: its friend's device key in hex.
fn is_chat(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The id of an attachment from its file's name: its id in hex, maybe with an ending.
fn attachment_id(name: &str) -> Option<[u8; 32]> {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    hex::decode(stem).ok()?.try_into().ok()
}

/// A path the new computer takes: names only (no root, no `..`), not too long nor deep, and
/// of a kind that moves.
///
/// Names are taken as every system the new computer may run would take them. They are plain
/// ASCII letters, digits, `.`, `_` and `-` (the application names its files so; only an
/// attachment's ending, after its id, may be anything else), so that a disk that does not
/// tell cases apart (Windows', macOS's by default) folds them as ASCII does, and no name can
/// be a short form Windows gives another (`INCOMI~1.JSO`). On such a disk `SEALED.JSON` is
/// `sealed.json`, so a name that is one of the names the move knows (or keeps for itself) in
/// another case is refused, and so are names Windows cannot keep or would read as another (a
/// `:`, a trailing dot or space, a device name such as `CON` or `COM1`).
pub(crate) fn check_path(rel: &str) -> Result<Kind> {
    let path = Path::new(rel);
    let refused = || anyhow::anyhow!("refused a file named {rel:?}");
    let parts: Vec<&str> = rel.split('/').collect();
    let attachment = matches!(
        parts.as_slice(),
        ["direct", chat, "files", name] if is_chat(chat) && attachment_id(name).is_some()
    );
    let last = parts.len().saturating_sub(1);
    let names_ok = parts
        .iter()
        .enumerate()
        .all(|(i, name)| portable_name(name) && ((attachment && i == last) || plain_name(name)));
    if rel.len() > MAX_PATH
        || path.components().count() > MAX_DEPTH
        || !path.components().all(|c| matches!(c, Component::Normal(_)))
        || !names_ok
    {
        return Err(refused());
    }
    let kind = kind_of(rel).ok_or_else(refused)?;
    // The same name in lower case is what a disk without cases holds: it must be the very
    // same file, or one the move takes as it is.
    let lower = rel.to_ascii_lowercase();
    if lower != rel && kind_of(&lower) != Some(Kind::Plain) {
        return Err(refused());
    }
    Ok(kind)
}

/// A name of the characters the application names its files with.
fn plain_name(name: &str) -> bool {
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A name every desktop system keeps as it is: no character Windows forbids or that ends a
/// path, no trailing dot or space (which Windows drops), not a device name.
fn portable_name(name: &str) -> bool {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_lowercase();
    let device = DEVICES.contains(&stem.as_str())
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit())
        || [
            "com\u{b9}",
            "com\u{b2}",
            "com\u{b3}",
            "lpt\u{b9}",
            "lpt\u{b2}",
            "lpt\u{b3}",
        ]
        .contains(&stem.as_str());
    !name.is_empty()
        && !name.ends_with('.')
        && !name.ends_with(' ')
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
        && !device
}

/// A file to move: where it is in the folder, its kind and its size on the disk.
#[derive(Clone, Debug)]
pub(crate) struct Item {
    pub(crate) rel: String,
    pub(crate) kind: Kind,
    pub(crate) len: u64,
}

/// Every file of the folder `dir` that moves, the identity and the friends first and the
/// attachments last, so a move cut short has gone over the small files.
pub(crate) fn list(dir: &Path) -> Result<Vec<Item>> {
    let mut out = Vec::new();
    walk(dir, String::new(), 0, &mut out)?;
    out.sort_by_key(|item| {
        let rank = match (&item.kind, item.rel.as_str()) {
            (_, "identity.key") => 0,
            (_, "friends.bin") => 1,
            (Kind::Stream(_), _) => 4,
            (Kind::Plain, rel) if rel.starts_with("direct/") && rel.contains("/files/") => 4,
            (Kind::Chain { .. }, _) => 3,
            _ => 2,
        };
        (rank, item.rel.clone())
    });
    Ok(out)
}

fn walk(dir: &Path, prefix: String, depth: usize, out: &mut Vec<Item>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        // Links are left alone: nothing the application writes is one.
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            if depth + 1 < MAX_DEPTH && !skipped_dir(&rel) {
                walk(&entry.path(), rel, depth + 1, out)?;
            }
        } else if meta.is_file()
            && let Some(kind) = kind_of(&rel)
        {
            // What the new computer would refuse (a name another system cannot keep) does
            // not stop the move: it stays here.
            if check_path(&rel).is_err() {
                tracing::warn!("{rel:?} does not move: its name cannot be kept everywhere");
                continue;
            }
            out.push(Item {
                rel,
                kind,
                len: meta.len(),
            });
        }
    }
    Ok(())
}

/// What a file holds, plain, read from the old folder (sealed with `key` when it has one).
pub(crate) enum Source {
    Whole(Zeroizing<Vec<u8>>),
    Reader(Box<dyn Read + Send>),
}

pub(crate) fn open(dir: &Path, item: &Item, key: Option<&DataKey>) -> Result<Source> {
    let path = dir.join(&item.rel);
    let cannot = || format!("cannot read {}", item.rel);
    if item.kind.whole() {
        if item.len > MAX_WHOLE {
            bail!("{} is too large to move", item.rel);
        }
        let bytes = Zeroizing::new(fs::read(&path).with_context(cannot)?);
        let plain = match &item.kind {
            Kind::Whole(context) => crate::store::from_disk(key, context, &bytes)
                .with_context(|| format!("{} does not open", item.rel))?,
            Kind::Damaged(of) => open_damaged(key, of, &bytes)
                .with_context(|| format!("{} does not open", item.rel))?,
            _ => unreachable!("whole kinds only"),
        };
        return Ok(Source::Whole(plain));
    }
    if let Kind::Chain { file, chat } = &item.kind {
        let from = std::io::BufReader::new(fs::File::open(&path).with_context(cannot)?);
        let records = PlainRecords::new(Box::new(from), key, file, chat)
            .with_context(|| format!("{} does not open", item.rel))?;
        return Ok(Source::Reader(Box::new(records)));
    }
    // An attachment is read as the store reads it: through its seal when it opens as one,
    // else as it is (one kept before the folder was sealed may start like a sealed file).
    if let Kind::Stream(_) = &item.kind {
        let name = item.rel.rsplit('/').next().unwrap_or_default();
        let id =
            attachment_id(name).with_context(|| format!("{} is not an attachment", item.rel))?;
        let (kept, _) = fogata_net::files::open_kept(&path, &id, key).with_context(cannot)?;
        return Ok(Source::Reader(Box::new(kept)));
    }
    // Any other file goes as it is: what it holds may come from others (a group's picture,
    // say) and start like a sealed file, which must not keep the account from moving.
    let file = fs::File::open(&path).with_context(cannot)?;
    Ok(Source::Reader(Box::new(file)))
}

/// What a copy of a damaged file (`of`) holds, plain, from `bytes` as it is kept here: as it
/// is when plain, else opened as what its form says it can only be sealed for (one box: for
/// [`DAMAGED`], or for `friends`; a chain: the chat's records that still open, before the
/// damage and after it, see [`salvaged_records`]). An error when it opens as none of those.
///
/// A sealed copy cannot move as it is: the new computer seals what arrives with its own key
/// and never gets this folder's, so it could not open it. What opens here moves instead.
fn open_damaged(key: Option<&DataKey>, of: &Damaged, bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let Some(form) = sealed_form(bytes) else {
        return Ok(Zeroizing::new(bytes.to_vec()));
    };
    let Some(key) = key else {
        bail!("sealed, and this folder has no key");
    };
    match (form, of) {
        (Form::Whole | Form::Named, Damaged::Friends) => key
            .open_whole(DAMAGED, bytes)
            .or_else(|_| key.open_whole("friends", bytes))
            .map_err(|_| anyhow::anyhow!("its box does not open")),
        (Form::Whole | Form::Named, Damaged::Chain { .. }) => key
            .open_whole(DAMAGED, bytes)
            .map_err(|_| anyhow::anyhow!("its box does not open")),
        (Form::Records | Form::Chain, Damaged::Chain { file, chat }) => {
            Ok(Zeroizing::new(salvaged_records(key, file, chat, bytes)?))
        }
        _ => bail!("not sealed as such a file is"),
    }
}

/// `items` without the copies of damaged files that do not open with `key` (damaged in their
/// box too): they stay on this computer, said in the log as other files left out are, rather
/// than stop the whole move or copy. Any other file that does not open still stops it.
pub(crate) fn leave_out_unreadable(
    dir: &Path,
    items: Vec<Item>,
    key: Option<&DataKey>,
) -> Vec<Item> {
    items
        .into_iter()
        .filter(|item| {
            if !matches!(item.kind, Kind::Damaged(_)) {
                return true;
            }
            match open(dir, item, key) {
                Ok(_) => true,
                Err(e) => {
                    tracing::warn!(
                        "{:?} does not move: a copy of a damaged file that does not open ({e:#})",
                        item.rel
                    );
                    false
                }
            }
        })
        .collect()
}

/// The files of the folder `dir` that a move sends ([`list`], without
/// [`leave_out_unreadable`]'s), once each chat's journal or pins damaged since it was last
/// read has its copy put aside ([`put_aside_unseen_damage`]).
pub(crate) fn to_move(dir: &Path, key: Option<&DataKey>) -> Result<Vec<Item>> {
    put_aside_unseen_damage(dir, key)?;
    Ok(leave_out_unreadable(dir, list(dir)?, key))
}

/// Puts a copy aside, as reading the chat would, of each chat's journal or pins in the
/// folder `dir` that stops at damage: one damaged after the chat was last read has none,
/// and the journal goes only up to the damage, so what follows it would be left on the old
/// computer, which forgets it once the account moved. A copy put aside before that holds
/// the same is not made again. One that cannot be made stops the move.
fn put_aside_unseen_damage(dir: &Path, key: Option<&DataKey>) -> Result<()> {
    let Ok(chats) = fs::read_dir(dir.join("direct")) else {
        return Ok(());
    };
    for chat in chats.flatten() {
        let chat_name = chat.file_name().to_string_lossy().into_owned();
        if !is_chat(&chat_name) {
            continue;
        }
        for file in CHAT_CHAINS {
            let path = chat.path().join(file);
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            let cannot = || format!("cannot read {}", path.display());
            let from = std::io::BufReader::new(fs::File::open(&path).with_context(cannot)?);
            // One that does not open at all stops the move as it is sent.
            let Ok(mut records) = PlainRecords::new(Box::new(from), key, file, &chat_name) else {
                continue;
            };
            std::io::copy(&mut records, &mut std::io::sink()).with_context(cannot)?;
            if records.damaged() {
                let bytes = Zeroizing::new(fs::read(&path).with_context(cannot)?);
                let aside = put_aside_once(&path, &bytes).with_context(|| {
                    format!(
                        "{} is damaged and no copy of it can be put aside",
                        path.display()
                    )
                })?;
                tracing::warn!(
                    "{} is damaged: a copy moves too, as {}",
                    path.display(),
                    aside.display()
                );
            }
        }
    }
    Ok(())
}

/// A file being written on the new computer, under the folder being filled.
pub(crate) enum Sink {
    Whole {
        path: PathBuf,
        rel: String,
        kind: Kind,
        bytes: Zeroizing<Vec<u8>>,
    },
    Plain {
        tmp: PathBuf,
        path: PathBuf,
        file: fs::File,
    },
    Sealed {
        tmp: PathBuf,
        path: PathBuf,
        writer: SealWriter<fs::File>,
    },
    /// A chat's journal or pins, sealed a record at a time as they come.
    Chain {
        tmp: PathBuf,
        path: PathBuf,
        writer: SealingRecords<std::io::BufWriter<fs::File>>,
    },
}

/// Starts writing the file `rel` of kind `kind` into `stage`.
pub(crate) fn create(stage: &Path, rel: &str, kind: Kind, key: Option<&DataKey>) -> Result<Sink> {
    let path = stage.join(rel);
    if let Some(parent) = path.parent() {
        make_dirs(stage, parent)?;
    }
    if kind.whole() || rel == "app.json" || rel == "meta.json" {
        return Ok(Sink::Whole {
            path,
            rel: rel.to_string(),
            kind,
            bytes: Zeroizing::new(Vec::new()),
        });
    }
    let tmp = path.with_extension("moving.tmp");
    #[cfg(test)]
    crate::store::faults::check().with_context(|| format!("cannot write {rel}"))?;
    let file = new_private(&tmp).with_context(|| format!("cannot write {rel}"))?;
    Ok(match (kind, key) {
        (Kind::Stream(context), Some(key)) => Sink::Sealed {
            writer: SealWriter::new(key, &context, file)?,
            tmp,
            path,
        },
        (Kind::Chain { file: name, chat }, key) => Sink::Chain {
            writer: SealingRecords::new(std::io::BufWriter::new(file), key, name, &chat),
            tmp,
            path,
        },
        _ => Sink::Plain { tmp, path, file },
    })
}

impl Sink {
    pub(crate) fn write(&mut self, data: &[u8]) -> Result<()> {
        match self {
            Sink::Whole { bytes, rel, .. } => {
                if (bytes.len() + data.len()) as u64 > MAX_WHOLE {
                    bail!("{rel} is too large");
                }
                // Grown into a new buffer by hand, so the old one is wiped as it goes (a
                // vector would move it and leave the copy).
                if bytes.len() + data.len() > bytes.capacity() {
                    let mut grown = Zeroizing::new(Vec::with_capacity(
                        (bytes.len() + data.len()).max(2 * bytes.capacity()),
                    ));
                    grown.extend_from_slice(bytes);
                    *bytes = grown;
                }
                bytes.extend_from_slice(data);
            }
            Sink::Plain { file, .. } => file.write_all(data)?,
            Sink::Sealed { writer, .. } => writer.write_all(data)?,
            Sink::Chain { writer, .. } => writer.write(data)?,
        }
        Ok(())
    }

    /// Writes the file whole, sealed with `key` as its kind is sealed; `adjust` may change a
    /// small plain file first (the settings, say).
    pub(crate) fn finish(
        self,
        key: Option<&DataKey>,
        adjust: impl FnOnce(&str, &[u8]) -> Option<Vec<u8>>,
    ) -> Result<()> {
        match self {
            Sink::Whole {
                path,
                rel,
                kind,
                bytes,
            } => {
                let out = match &kind {
                    Kind::Whole(context) => {
                        Zeroizing::new(crate::store::to_disk(key, context, &bytes)?)
                    }
                    // As sealing seals a plain copy of a damaged file: whatever it was
                    // sealed for on the old computer, nothing reads it but a person.
                    Kind::Damaged(_) => {
                        Zeroizing::new(crate::store::to_disk(key, DAMAGED, &bytes)?)
                    }
                    _ => Zeroizing::new(adjust(&rel, &bytes).unwrap_or_else(|| bytes.to_vec())),
                };
                write_private(&path, &out)
            }
            Sink::Plain { tmp, path, file } => {
                file.sync_all()?;
                drop(file);
                crate::store::rename_retrying(&tmp, &path)?;
                Ok(())
            }
            Sink::Sealed { tmp, path, writer } => {
                let file = writer.finish()?;
                file.sync_all()?;
                drop(file);
                crate::store::rename_retrying(&tmp, &path)?;
                Ok(())
            }
            Sink::Chain { tmp, path, writer } => {
                let file = writer.finish()?.into_inner().map_err(|e| e.into_error())?;
                file.sync_all()?;
                drop(file);
                crate::store::rename_retrying(&tmp, &path)?;
                Ok(())
            }
        }
    }
}

/// Makes the folders down to `dir` inside `stage`, readable by their owner only.
fn make_dirs(stage: &Path, dir: &Path) -> Result<()> {
    let rel = dir.strip_prefix(stage).context("outside the folder")?;
    let mut made = stage.to_path_buf();
    for part in rel.components() {
        made.push(part);
        match fs::symlink_metadata(&made) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(_) => bail!("{} is in the way", made.display()),
            Err(_) => {
                fs::create_dir(&made)
                    .with_context(|| format!("cannot create {}", made.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&made, fs::Permissions::from_mode(0o700));
                }
            }
        }
    }
    Ok(())
}

/// A new file readable by its owner only (on Unix); never one that is there already.
fn new_private(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::store::plain_records;

    const CHAT: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    /// An attachment kept plain whose bytes start like a sealed file (a friend chooses what
    /// it sends) moves as the store reads it, in a plain folder and in a sealed one.
    #[test]
    fn a_plain_attachment_that_starts_like_a_sealed_one_moves() {
        let id = [0xab; 32];
        let name = format!("{}.bin", hex::encode(id));
        let mut looks_sealed = fogata_crypto::at_rest::MAGIC.to_vec();
        looks_sealed.push(3);
        looks_sealed.extend_from_slice(&[7u8; 200]);
        for key in [None, Some(DataKey::generate().unwrap())] {
            let dir = std::env::temp_dir().join(format!(
                "fogata-looks-sealed-{}-{}",
                key.is_some(),
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            let files = dir.join("direct").join(CHAT).join("files");
            fs::create_dir_all(&files).unwrap();
            fs::write(files.join(&name), &looks_sealed).unwrap();
            let items = list(&dir).unwrap();
            let item = items.iter().find(|i| i.rel.ends_with(&name)).unwrap();
            let Source::Reader(mut reader) = open(&dir, item, key.as_ref()).unwrap() else {
                panic!("an attachment is read as it goes");
            };
            let mut plain = Vec::new();
            reader.read_to_end(&mut plain).unwrap();
            assert_eq!(plain, looks_sealed);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Copies of a damaged journal are opened as what their form says they were sealed for:
    /// one put aside as it was in a sealed folder (a chain of the chat's, damaged at its
    /// end), one sealing sealed later (one box for `damaged`), one plain. Each arrives as a
    /// damaged copy holding what could be read, sealed with the new folder's key; one that
    /// opens as none of those is left out of the move, not stopping it.
    #[test]
    fn copies_of_a_damaged_journal_move_as_they_were_sealed() {
        use crate::direct::{
            model::{Body, Chat, Item as ChatItem},
            store::{DirectStore, Record},
        };
        let dir = std::env::temp_dir().join(format!("fogata-damaged-chain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key = DataKey::generate().unwrap();
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let chat = hex::encode(friend.as_bytes());
        let records: Vec<Record> = (1..=3u8)
            .map(|id| Record::Item {
                item: ChatItem {
                    id: [id; 16],
                    mine: true,
                    sent_ms: u64::from(id),
                    got_ms: u64::from(id),
                    seq: u64::from(id),
                    at_ms: u64::from(id),
                    body: Body::Message {
                        text: format!("message {id}"),
                        files: Vec::new(),
                    },
                    ttl_ms: 0,
                    delivered: true,
                },
            })
            .collect();
        let mut whole = Chat::default();
        for r in &records {
            r.apply(&mut whole, &mut None);
        }
        DirectStore::open_sealed(&dir, Some(key.clone()))
            .append(&friend, &records, &whole)
            .unwrap();
        let chat_dir = dir.join("direct").join(&chat);
        let journal = fs::read(chat_dir.join("journal")).unwrap();
        let plain = plain_records(Some(&key), "journal", &chat, &journal).unwrap();
        // Put aside as it was, with damage after its records.
        let mut damaged = journal.clone();
        damaged.extend_from_slice(&[0xff; 9]);
        fs::write(chat_dir.join("journal.damaged"), &damaged).unwrap();
        fs::write(
            chat_dir.join("journal.damaged.2"),
            key.seal_whole(DAMAGED, &plain).unwrap(),
        )
        .unwrap();
        fs::write(chat_dir.join("pins.damaged"), b"plain pins").unwrap();
        let mut broken = fogata_crypto::at_rest::MAGIC.to_vec();
        broken.extend_from_slice(&[1; 40]);
        fs::write(chat_dir.join("journal.damaged.3"), &broken).unwrap();

        let items = leave_out_unreadable(&dir, list(&dir).unwrap(), Some(&key));
        let rel = |name: &str| format!("direct/{chat}/{name}");
        assert!(!items.iter().any(|i| i.rel == rel("journal.damaged.3")));
        let new_key = DataKey::generate().unwrap();
        let stage = dir.join("stage");
        fs::create_dir_all(&stage).unwrap();
        for (name, want) in [
            ("journal.damaged", &plain[..]),
            ("journal.damaged.2", &plain[..]),
            ("pins.damaged", &b"plain pins"[..]),
        ] {
            let item = items.iter().find(|i| i.rel == rel(name)).unwrap();
            assert!(matches!(item.kind, Kind::Damaged(_)), "{name}");
            let Source::Whole(got) = open(&dir, item, Some(&key)).unwrap() else {
                panic!("{name} is read whole");
            };
            assert_eq!(&got[..], want, "{name}");
            let mut sink = create(&stage, &item.rel, item.kind.clone(), Some(&new_key)).unwrap();
            sink.write(&got).unwrap();
            sink.finish(Some(&new_key), |_, _| None).unwrap();
            let arrived = fs::read(stage.join(&item.rel)).unwrap();
            assert_eq!(
                &new_key.open_whole(DAMAGED, &arrived).unwrap()[..],
                want,
                "{name}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A copy of a sealed journal damaged in the middle keeps the records that still open
    /// after the damage: past a record whose box was changed, the next one is bound to that
    /// box's tag, still as written; past a changed tag, the record bound to it is lost and the
    /// one after it is found again.
    #[test]
    fn a_damaged_sealed_journal_keeps_what_opens_past_the_damage() {
        use crate::direct::{
            model::{Body, Chat, Item as ChatItem},
            store::{DirectStore, Record},
        };
        let dir = std::env::temp_dir().join(format!("fogata-salvage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key = DataKey::generate().unwrap();
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let chat = hex::encode(friend.as_bytes());
        let records: Vec<Record> = (1..=4u8)
            .map(|id| Record::Item {
                item: ChatItem {
                    id: [id; 16],
                    mine: true,
                    sent_ms: u64::from(id),
                    got_ms: u64::from(id),
                    seq: u64::from(id),
                    at_ms: u64::from(id),
                    body: Body::Message {
                        text: format!("message {id}"),
                        files: Vec::new(),
                    },
                    ttl_ms: 0,
                    delivered: true,
                },
            })
            .collect();
        let mut whole = Chat::default();
        for r in &records {
            r.apply(&mut whole, &mut None);
        }
        DirectStore::open_sealed(&dir, Some(key.clone()))
            .append(&friend, &records, &whole)
            .unwrap();
        let journal = fs::read(dir.join("direct").join(&chat).join("journal")).unwrap();
        // Where each record's box is.
        let mut boxes = Vec::new();
        let mut at = fogata_crypto::at_rest::HEADER_LEN;
        while at < journal.len() {
            let len = u32::from_be_bytes(journal[at..at + 4].try_into().unwrap()) as usize;
            boxes.push(at + 4..at + 4 + len);
            at += 4 + len;
        }
        assert_eq!(boxes.len(), 4);
        let plain_of = |ids: &[usize]| {
            let mut out = Vec::new();
            for &i in ids {
                let json = serde_json::to_vec(&records[i]).unwrap();
                out.extend_from_slice(&(json.len() as u32).to_be_bytes());
                out.extend_from_slice(&json);
            }
            out
        };
        let damaged = |at: usize| {
            let mut file = journal.clone();
            file[at] ^= 0x40;
            file
        };
        let cases = [
            // The second record's body: the third is bound to its tag, as kept.
            (damaged(boxes[1].start + 30), vec![0, 2, 3]),
            // The second record's tag: the third is bound to what it was, lost.
            (damaged(boxes[1].end - 1), vec![0, 3]),
            // The third record's length.
            (damaged(boxes[2].start - 2), vec![0, 1, 3]),
        ];
        for (i, (file, kept)) in cases.iter().enumerate() {
            // Read as the chat reads it, it stops at the damage.
            let before = plain_records(Some(&key), "journal", &chat, file).unwrap();
            assert_eq!(
                before,
                plain_of(&kept[..1 + usize::from(i == 2)]),
                "case {i}"
            );
            let salvaged = salvaged_records(&key, "journal", &chat, file).unwrap();
            assert_eq!(salvaged, plain_of(kept), "case {i}");
            let copy = Damaged::Chain {
                file: "journal",
                chat: chat.clone(),
            };
            assert_eq!(
                &open_damaged(Some(&key), &copy, file).unwrap()[..],
                &plain_of(kept)[..],
                "case {i}"
            );
        }
        // Whole, it reads as it does as the chat reads it.
        assert_eq!(
            salvaged_records(&key, "journal", &chat, &journal).unwrap(),
            plain_records(Some(&key), "journal", &chat, &journal).unwrap()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A journal damaged after the chat was last read (no load saw it, so no copy of it was
    /// put aside) moves with a copy of it, as one a load saw does. The copy holds the records
    /// after the damage, which the journal read as it goes stops before: in a plain folder
    /// as they are, in a sealed one opened past the damage. A
    /// journal that only ends cut short, as a crash leaves it, gets one too, as a load gives
    /// it; one that reads whole gets none.
    #[test]
    fn a_journal_damaged_since_it_was_read_moves_with_its_copy() {
        use crate::direct::{
            model::{Body, Chat, Item as ChatItem},
            store::{DirectStore, Record},
        };
        for key in [None, Some(DataKey::generate().unwrap())] {
            let dir = std::env::temp_dir().join(format!(
                "fogata-unseen-damage-{}-{}",
                key.is_some(),
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            let friend = fogata_crypto::DeviceIdentity::generate()
                .unwrap()
                .public_key();
            let chat = hex::encode(friend.as_bytes());
            let record = |n: u8| Record::Item {
                item: ChatItem {
                    id: [n; 16],
                    mine: false,
                    sent_ms: u64::from(n),
                    got_ms: u64::from(n),
                    seq: u64::from(n),
                    at_ms: u64::from(n),
                    body: Body::Message {
                        text: format!("message {n}"),
                        files: Vec::new(),
                    },
                    ttl_ms: 0,
                    delivered: true,
                },
            };
            let store = DirectStore::open_sealed(&dir, key.clone());
            let mut whole = Chat::default();
            let first = [record(1), record(2)];
            for r in &first {
                r.apply(&mut whole, &mut None);
            }
            store.append(&friend, &first, &whole).unwrap();
            let path = dir.join("direct").join(&chat).join("journal");
            let rel = |name: &str| format!("direct/{chat}/{name}");
            assert!(
                !to_move(&dir, key.as_ref())
                    .unwrap()
                    .iter()
                    .any(|i| i.rel.contains(".damaged")),
                "a copy of a journal that reads whole"
            );
            // Damage, then a record written after it, as the chat writes it: in a sealed
            // folder bound to the last record before the damage, which it remembers.
            let journal = fs::read(&path).unwrap();
            let mut damaged = journal.clone();
            damaged.extend_from_slice(&[0, 0, 0, 3, 0xff, 0xfe, 0xfd]);
            let after = serde_json::to_vec(&record(3)).unwrap();
            let written = match &key {
                Some(key) => {
                    let tag = journal[journal.len() - 16..].try_into().unwrap();
                    key.seal_link(&format!("journal/{chat}"), &tag, &after)
                        .unwrap()
                }
                None => after.clone(),
            };
            damaged.extend_from_slice(&(written.len() as u32).to_be_bytes());
            damaged.extend_from_slice(&written);
            fs::write(&path, &damaged).unwrap();

            let items = to_move(&dir, key.as_ref()).unwrap();
            let item = items
                .iter()
                .find(|i| i.rel == rel("journal.damaged"))
                .expect("no copy of the damaged journal moves");
            assert!(matches!(item.kind, Kind::Damaged(_)));
            assert_eq!(fs::read(&path).unwrap(), damaged, "the journal changed");
            let Source::Whole(got) = open(&dir, item, key.as_ref()).unwrap() else {
                panic!("a copy is read whole");
            };
            // The records after the damage go too: in a plain folder as the file holds them;
            // in a sealed one opened here, for the new computer to seal with its own key.
            let want = match &key {
                Some(key) => {
                    let mut want = plain_records(Some(key), "journal", &chat, &journal).unwrap();
                    want.extend_from_slice(&(after.len() as u32).to_be_bytes());
                    want.extend_from_slice(&after);
                    want
                }
                None => damaged.clone(),
            };
            assert_eq!(&got[..], &want[..], "the records after the damage");
            let new_key = key.as_ref().map(|_| DataKey::generate().unwrap());
            let stage = dir.join("stage");
            fs::create_dir_all(&stage).unwrap();
            let mut sink = create(&stage, &item.rel, item.kind.clone(), new_key.as_ref()).unwrap();
            sink.write(&got).unwrap();
            sink.finish(new_key.as_ref(), |_, _| None).unwrap();
            let arrived = fs::read(stage.join(&item.rel)).unwrap();
            let arrived = match &new_key {
                Some(new_key) => new_key.open_whole(DAMAGED, &arrived).unwrap().to_vec(),
                None => arrived,
            };
            assert_eq!(arrived, want, "what arrives on the new computer");
            fs::remove_dir_all(&stage).unwrap();
            // Listed again (a move tried again): no second copy.
            let again = to_move(&dir, key.as_ref()).unwrap();
            assert!(!again.iter().any(|i| i.rel == rel("journal.damaged.2")));
            // The move given up, the chat read: its copy is that one.
            assert_eq!(store.load(&friend).unwrap().chat.items().len(), 2);
            let chat_dir = path.parent().unwrap();
            assert_eq!(fs::read(chat_dir.join("journal.damaged")).unwrap(), damaged);
            assert!(!chat_dir.join("journal.damaged.2").exists(), "copied twice");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A chat's journal goes a record at a time, in a plain folder and in a sealed one,
    /// whatever its size: read as [`plain_records`] gives it whole (up to damage), and
    /// sealed on arrival as the new folder keeps it, whatever pieces it comes in. A last
    /// record cut short on the way is refused.
    #[test]
    fn a_journal_moves_a_record_at_a_time() {
        use crate::direct::{
            model::{Body, Chat, Item as ChatItem},
            store::{DirectStore, Record},
        };
        for key in [None, Some(DataKey::generate().unwrap())] {
            let dir = std::env::temp_dir().join(format!(
                "fogata-chain-stream-{}-{}",
                key.is_some(),
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            let friend = fogata_crypto::DeviceIdentity::generate()
                .unwrap()
                .public_key();
            let chat = hex::encode(friend.as_bytes());
            let records: Vec<Record> = (1..=300u16)
                .map(|n| Record::Item {
                    item: ChatItem {
                        id: [n as u8; 16].map(|b| b ^ (n >> 8) as u8),
                        mine: n % 2 == 0,
                        sent_ms: u64::from(n),
                        got_ms: u64::from(n),
                        seq: u64::from(n),
                        at_ms: u64::from(n),
                        body: Body::Message {
                            text: format!("message {n} ").repeat(usize::from(n % 40) + 1),
                            files: Vec::new(),
                        },
                        ttl_ms: 0,
                        delivered: true,
                    },
                })
                .collect();
            let mut whole = Chat::default();
            for r in &records {
                r.apply(&mut whole, &mut None);
            }
            let store = DirectStore::open_sealed(&dir, key.clone());
            store.append(&friend, &records, &whole).unwrap();
            let path = dir.join("direct").join(&chat).join("journal");
            let journal = fs::read(&path).unwrap();
            // Damage after the records: what follows it does not go.
            let mut damaged = journal.clone();
            damaged.extend_from_slice(&[0, 0, 0, 9, 0xff, 1]);
            fs::write(&path, &damaged).unwrap();
            let want = plain_records(key.as_ref(), "journal", &chat, &damaged).unwrap();
            let items = list(&dir).unwrap();
            let item = items.iter().find(|i| i.rel.ends_with("/journal")).unwrap();
            assert!(!item.kind.whole());
            let Source::Reader(mut reader) = open(&dir, item, key.as_ref()).unwrap() else {
                panic!("a journal is read as it goes");
            };
            let mut got = Vec::new();
            let mut buf = [0u8; 97];
            loop {
                let n = reader.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            assert_eq!(got, want);

            for (piece, new_key) in [(1, None), (13, Some(DataKey::generate().unwrap()))] {
                let stage = dir.join(format!("stage-{piece}"));
                fs::create_dir_all(&stage).unwrap();
                let mut sink =
                    create(&stage, &item.rel, item.kind.clone(), new_key.as_ref()).unwrap();
                for part in got.chunks(piece) {
                    sink.write(part).unwrap();
                }
                sink.finish(new_key.as_ref(), |_, _| None).unwrap();
                let arrived = DirectStore::open_sealed(&stage, new_key.clone())
                    .load(&friend)
                    .unwrap();
                assert_eq!(arrived.chat, whole, "pieces of {piece}");
                assert!(!arrived.altered);
            }

            let stage = dir.join("stage-cut");
            fs::create_dir_all(&stage).unwrap();
            let mut sink = create(&stage, &item.rel, item.kind.clone(), None).unwrap();
            sink.write(&got[..got.len() - 3]).unwrap();
            assert!(sink.finish(None, |_, _| None).is_err());
            let stage = dir.join("stage-garbage");
            fs::create_dir_all(&stage).unwrap();
            let mut sink = create(&stage, &item.rel, item.kind.clone(), None).unwrap();
            assert!(
                sink.write(b"\0\0\0\x02{x").is_err(),
                "a record that does not read"
            );
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Any other file goes as it is, whatever it starts with: a group's picture a member
    /// chose cannot keep the account from moving.
    #[test]
    fn a_plain_file_that_starts_like_a_sealed_one_goes_as_it_is() {
        let dir = std::env::temp_dir().join(format!("fogata-plain-looks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("logs")).unwrap();
        let mut looks_sealed = fogata_crypto::at_rest::MAGIC.to_vec();
        looks_sealed.extend_from_slice(&[1, 9, 9, 9]);
        fs::write(dir.join("logs/ab.banner"), &looks_sealed).unwrap();
        let items = list(&dir).unwrap();
        let Source::Reader(mut reader) = open(&dir, &items[0], None).unwrap() else {
            panic!("read as it goes");
        };
        let mut back = Vec::new();
        reader.read_to_end(&mut back).unwrap();
        assert_eq!(back, looks_sealed);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_file_is_known_by_its_path() {
        assert_eq!(
            kind_of("identity.key"),
            Some(Kind::Whole("identity".into()))
        );
        assert_eq!(
            kind_of("recovery.bin"),
            Some(Kind::Whole("recovery".into()))
        );
        assert_eq!(
            kind_of("friends.bin.bak"),
            Some(Kind::Whole("friends".into()))
        );
        assert_eq!(
            kind_of("friends.bin.damaged.1"),
            Some(Kind::Damaged(Damaged::Friends))
        );
        assert_eq!(kind_of("logs/crew.log"), Some(Kind::Plain));
        // Rooms' shares kept on disk by the run that wrote them, with a key of its own.
        assert_eq!(
            kind_of(&format!("{}/shares-0", crate::rooms::SPILL_DIR)),
            None
        );
        assert_eq!(kind_of(crate::rooms::KEPT_LINES_FILE), None);
        assert_eq!(kind_of("app.json"), Some(Kind::Plain));
        assert_eq!(
            kind_of(&format!("direct/{CHAT}/journal")),
            Some(Kind::Chain {
                file: "journal",
                chat: CHAT.into()
            })
        );
        assert_eq!(
            kind_of(&format!("direct/{CHAT}/profile")),
            Some(Kind::Whole("profile".into()))
        );
        assert_eq!(
            kind_of(&format!("direct/{CHAT}/group.log")),
            Some(Kind::Plain)
        );
        let id = "ab".repeat(32);
        assert_eq!(
            kind_of(&format!("direct/{CHAT}/files/{id}.jpg")),
            Some(Kind::Stream(kept_context(&[0xab; 32])))
        );
        for left in [
            "sealed.json",
            "sealing.json",
            "running.lock",
            "moved.json",
            "moved-in.json",
            "restored.json",
            "recovery.bin.damaged",
            "recovery.bin.damaged.2",
            "before-sealing/identity.key",
            "refused/recovery.bin",
            "incoming/identity.key",
            "replaced/identity.key",
            "videos/x.mp4",
            "window/restart",
            "diagnostics/fogata-2026-10-30.log",
            "updates/linux.pack",
            "updates/manifest",
            "direct/open/x.mp4",
            "friends.bin.123.4.tmp",
            &format!("direct/{CHAT}/tails"),
            &format!("direct/{CHAT}/group.log.judged"),
            "logs/crew.log.judged",
            &format!("direct/{CHAT}/files/{id}.jpg.abcd1234.part"),
            "a//b",
            "../x",
            "incoming.json",
            ".transfer.json",
            ".aside",
            "logs/.hidden",
            ".git/config",
        ] {
            assert_eq!(kind_of(left), None, "{left}");
        }
        // Names in another case, which a disk without cases takes for the move's own or for
        // a sealed file, and names Windows cannot keep or reads as another.
        for bad in [
            "SEALED.JSON",
            "Moved.json",
            "MOVED-IN.JSON",
            "RUNNING.LOCK",
            "INCOMING/identity.key",
            "Replaced/identity.key",
            "Before-Sealing/identity.key",
            "Videos/x.mp4",
            "IDENTITY.KEY",
            "Friends.bin",
            &format!("direct/{}/journal", CHAT.to_uppercase()),
            &format!("direct/{CHAT}/JOURNAL"),
            "logs/CON",
            "logs/NUL.log",
            "logs/com1",
            "logs/x.log.",
            "logs/x.log ",
            "logs/...",
            "ab:stream",
            "logs/a?b",
            "logs/a\u{1}b",
            // The move's own records, as they are, in another case, or as Windows' short
            // form of a name.
            ".transfer.json",
            ".TRANSFER.JSON",
            ".aside",
            "incoming.json",
            "INCOMING.JSON",
            "Incoming.Json",
            "INCOMI~1.JSO",
            "MOVED-~1.JSO",
            "logs/.x",
            // Letters a disk without cases may fold onto ASCII ones (a Kelvin sign is a
            // `k`), or that another system may write in another form.
            "logs/\u{212a}ey.log",
            "\u{212a}eys.json",
            "logs/caf\u{e9}.log",
            "logs/a b.log",
        ] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
        // An attachment's ending may be anything a name may hold.
        let id = "ab".repeat(32);
        assert!(matches!(
            check_path(&format!("direct/{CHAT}/files/{id}.caf\u{e9}")),
            Ok(Kind::Stream(_))
        ));
        assert!(check_path(&format!("direct/{CHAT}/files/x\u{e9}.jpg")).is_err());
        // Plain files keep any case.
        assert_eq!(check_path("logs/Notes.log").unwrap(), Kind::Plain);
        for bad in [
            "/etc/passwd",
            "../identity.key",
            "a/../../b",
            "a\\b",
            "a/b/c/d/e",
        ] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
        assert!(check_path("logs/x.log").is_ok());
    }
}
