//! Direct messages between two friends. Each chat runs over a group of just the two of them,
//! so it has a group's encryption, signatures and checks of who is in it: its messages are
//! sealed with the group's key and signed by their author, and only the two devices can
//! read or write them. What is said is kept on both devices and goes when both are online;
//! meanwhile it waits on the device that wrote it, and nothing is stored anywhere else.
//!
//! The chat's group is made by whichever of the two first writes, and its log goes to the
//! other over their friend connection. Two made at once settle on the one with the lowest
//! id. Messages carry their own id and time and are sent again until the other device says
//! it keeps them (a receipt), so none is lost to a connection that drops, and none is kept
//! twice. Attachments are fetched from the friend's device over the file protocol, as room
//! files are: pictures as they arrive, videos and files when they are opened.
//!
//! Either of the two can pin a message: the pin travels as an item of its own, and the last
//! pin or unpin of a message counts on both devices. A pinned message does not disappear;
//! once unpinned its own time counts again. Pins go only to a copy of the app that reads
//! them ([`PINS_PROTOCOL`]); one from before pins would skip them without a receipt, so
//! they wait here until it is updated.
//!
//! Each can also delete one of its own messages for both: the deletion travels the same
//! way, to a copy that reads it ([`UNSEND_PROTOCOL`]), and goes from here once it arrived;
//! the friend's device deletes the message as it gets it.
//!
//! Writing in a chat is in sending.rs, fetching attachments in fetch.rs, and what the node
//! tells the chats in node_events.rs.

mod fetch;
pub mod model;
mod node_events;
mod sending;
pub mod store;

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use fogata_crypto::{DevicePublicKey, GroupId, names, random_bytes};
use fogata_friends::{FriendBook, Profile};
use fogata_net::{
    NodeHandle, StreamProtocol, TYPING_PROTOCOL,
    files::{self, SharedFiles},
};
use fogata_proto::{DirectFileKind, DirectPayload};
use fogata_state::{GroupLog, MAX_CHAT_CHARS, MAX_THUMB_BYTES, fair_name};

use self::fetch::{Coming, FETCHES, Limit, fetch};
pub use self::fetch::{FILES_DAILY_BYTES, MIN_CHARGE, VOICE_DAILY_BYTES};
use self::node_events::expire;
pub(crate) use self::node_events::{
    flush_waiting, forget_gone, friend_of, on_friends_changed, on_group_changed,
    on_member_connected, on_member_disconnected, on_messages, on_offered, on_removed, start,
    take_connected,
};
pub use self::sending::{Outgoing, VOICE_NAME, VoiceNote};
use self::sending::{fair_voice, payload};
use self::{
    model::{
        Attachment, Body, Chat, FileId, FileKind, Item, ItemId, Local, MAX_FILE_BYTES,
        MAX_FILE_NAME_BYTES, MAX_FILES, Summary, Usage, VideoInfo, VoiceInfo, valid_timer,
    },
    store::{DirectStore, LIMITS, Record, Settings, Split},
};
use crate::{Core, CoreEvent, Inner, Person, now_ms, person, person_of, writer::Writer};

/// Marks a device that takes pins in direct chats ([`DirectPayload::Pin`]). No stream of it
/// is ever opened: it only shows among the protocols a device says it takes when it connects
/// (identify), so pins go only to devices that read them. Copies from before it that take
/// typing signals ([`TYPING_PROTOCOL`]) read pins too, which came first.
pub const PINS_PROTOCOL: StreamProtocol = StreamProtocol::new("/fogata/direct-pins/1");

/// Marks a device that takes deletions for both in direct chats ([`DirectPayload::Unsend`]),
/// as [`PINS_PROTOCOL`] marks one that takes pins.
pub const UNSEND_PROTOCOL: StreamProtocol = StreamProtocol::new("/fogata/direct-unsend/1");

/// Tells the devices `node` connects to, from now on, that this one takes pins
/// ([`PINS_PROTOCOL`]) and deletions for both ([`UNSEND_PROTOCOL`]). Called as the node
/// starts, so the first exchange of what each side takes carries it. Streams of them are
/// taken and dropped.
pub(crate) fn advertise_pins(node: &NodeHandle) {
    for protocol in [PINS_PROTOCOL, UNSEND_PROTOCOL] {
        if let Ok(mut incoming) = node.streams().accept(protocol) {
            let node = node.background();
            tokio::spawn(async move { while node.next_stream(&mut incoming).await.is_some() {} });
        }
    }
}

/// How long a message sent and not yet confirmed waits before it goes again.
const RESEND_AFTER: Duration = Duration::from_secs(15);

/// How often messages that wait for a receipt are sent again; every third time, chats are
/// also checked for messages whose time ran out (which writes a chat's journal again).
const TICK: Duration = Duration::from_secs(20);

/// Most messages sealed in one request; more go in further ones.
const BATCH: usize = 32;

/// Name endings shown as pictures and as videos in the chat.
const PICTURES: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];
const VIDEOS: [&str; 6] = ["mp4", "m4v", "mov", "webm", "mkv", "avi"];

/// The words for a change of the timer, in a chat's last line.
pub fn timer_words(ms: u64) -> String {
    match ms {
        0 => "Disappearing messages off".to_string(),
        ms if ms == model::DAY_MS => "Disappearing messages: 24 hours".to_string(),
        ms => format!("Disappearing messages: {} days", ms / model::DAY_MS),
    }
}

/// A chat in the list of chats.
#[derive(Clone, Debug)]
pub struct ChatSummary {
    pub friend: Person,
    /// The friend shows as online now.
    pub online: bool,
    /// Online, but nobody used the friend's computer for a while.
    pub away: bool,
    /// The last line and whether this device wrote it.
    pub last: Option<(String, bool)>,
    /// The last line is a voice message alone, this long.
    pub last_voice_ms: Option<u64>,
    /// When the last line reached this device (or was written here), by this device's
    /// clock: chats with something new come first, whatever the friend's clock says.
    pub last_ms: u64,
    pub unread: usize,
    pub timer_ms: u64,
    /// The two stopped being friends then: the chat can only be read.
    pub ended_ms: Option<u64>,
}

/// An attachment as the chat shows it.
#[derive(Clone, Debug)]
pub struct FileView {
    pub file: Attachment,
    /// Bytes fetched so far, while it comes.
    pub received: Option<u64>,
    /// Where it is, once here.
    pub path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ItemView {
    pub item: Item,
    pub files: Vec<FileView>,
    /// A message pinned now: it does not disappear meanwhile.
    pub pinned: bool,
}

/// A chat's page.
#[derive(Clone, Debug)]
pub struct ChatView {
    pub friend: Person,
    pub online: bool,
    /// Online, but nobody used the friend's computer for a while.
    pub away: bool,
    /// When the friend was last seen online, while offline.
    pub last_seen_ms: Option<u64>,
    /// The chat's group is connected: what is written goes at once.
    pub connected: bool,
    /// The newest items, oldest first.
    pub items: Vec<ItemView>,
    /// Older items are there too.
    pub more: bool,
    /// The messages pinned now, the most recently pinned first, wherever they are in the
    /// chat.
    pub pinned: Vec<ItemView>,
    pub timer_ms: u64,
    pub ended_ms: Option<u64>,
    pub usage: Usage,
    /// The chat's history on this device's disk was changed, or part of it lost, since
    /// this device last wrote it: found when it was read at this start.
    pub altered: bool,
    /// When it was read: what changed since is asked for with it
    /// ([`Core::direct_chat_changes`]).
    pub version: u64,
}

/// Older items of a chat, before one a screen holds ([`Core::direct_chat_older`]).
#[derive(Clone, Debug)]
pub struct OlderItems {
    /// Oldest first.
    pub items: Vec<ItemView>,
    /// Older items are there too.
    pub more: bool,
}

/// What changed in a chat since a view of it was read ([`Core::direct_chat_changes`]).
#[derive(Clone, Debug)]
pub struct ChatChanges {
    /// The chat now. Its items are those that came or changed since the view was read,
    /// oldest first, unless `whole`; its pinned messages are there only when
    /// `pinned_changed`; `more` says whether items are there before the oldest the view
    /// holds.
    pub view: ChatView,
    /// Items the view may hold that no longer show: gone, or a pin whose message went.
    pub removed: Vec<ItemId>,
    /// What changed is not known: the items are the chat's from the oldest the view held
    /// on, or its newest, to take in place of the view's.
    pub whole: bool,
    /// The messages pinned are given, and may have changed.
    pub pinned_changed: bool,
}

/// Which items of a chat a view of it reads.
#[derive(Clone, Copy, Debug)]
enum Pick {
    /// The newest, at most this many.
    Newest(usize),
    /// What changed since stamp `since` from item `from` on, or among the newest `count`
    /// when the view holds none.
    Changes {
        since: u64,
        from: Option<(u64, ItemId)>,
        count: usize,
    },
    /// The `count` items before the place `before`, and more down to `seq` `down_to` (see
    /// [`Core::direct_chat_older`]).
    Older {
        before: (u64, ItemId),
        count: usize,
        down_to: Option<u64>,
    },
}

/// The items a view of a chat reads and what goes with them, from the chat held or by pages
/// from its journal ([`Chats::paged_view`]).
struct Page {
    items: Vec<ItemView>,
    /// Older items are there too.
    more: bool,
    removed: Vec<ItemId>,
    whole: bool,
    /// The messages pinned now, when they are given.
    pinned: Option<Vec<ItemView>>,
    timer_ms: u64,
    usage: Usage,
    altered: bool,
}

/// Each item as it shows, for tests: whether it shows pinned, and each file's progress and
/// place here.
#[cfg(test)]
type Shown = Vec<(Item, bool, Vec<(Option<u64>, Option<PathBuf>)>)>;

#[cfg(test)]
impl Page {
    /// What the page shows, to tell two apart: its items, the messages pinned, whether older
    /// items are there, what went, whether it is whole, the timer and what the chat takes.
    #[allow(clippy::type_complexity)]
    fn shown(
        &self,
    ) -> (
        Shown,
        Option<Shown>,
        bool,
        &[ItemId],
        bool,
        u64,
        Usage,
        bool,
    ) {
        let shown = |views: &[ItemView]| -> Shown {
            views
                .iter()
                .map(|v| {
                    let files = v.files.iter().map(|f| (f.received, f.path.clone()));
                    (v.item.clone(), v.pinned, files.collect())
                })
                .collect()
        };
        (
            shown(&self.items),
            self.pinned.as_deref().map(shown),
            self.more,
            &self.removed,
            self.whole,
            self.timer_ms,
            self.usage,
            self.altered,
        )
    }
}

/// Whether `item` shows in its chat: not a pin whose message is gone (an unpin on its way
/// to the friend), nor a deletion for both, which waits for the friend unseen.
fn shows(chat: &Chat, item: &Item) -> bool {
    item.pin_target().is_none_or(|t| chat.contains(t)) && item.unsend_target().is_none()
}

/// What direct messages take on this device.
#[derive(Clone, Debug)]
pub struct StorageView {
    pub total: Usage,
    pub chats: Vec<(Person, Usage)>,
    pub settings: Settings,
}

/// A chat with what goes with it here.
#[derive(Default)]
struct Entry {
    /// Its items, read from the disk when something needs them.
    chat: Held,
    ended_ms: Option<u64>,
    group: Option<GroupLog>,
    /// The friend's profile as last known, for when the two are no longer friends.
    profile: Option<Profile>,
}

impl Entry {
    fn group_id(&self) -> Option<GroupId> {
        self.group.as_ref().map(GroupLog::group_id)
    }

    /// The chat when it is held.
    fn held(&self) -> Option<&Chat> {
        self.chat.chat.get().map(|(chat, _)| chat)
    }

    /// Whether the chat has no items, without reading it.
    fn is_empty(&self) -> bool {
        self.held()
            .map_or(self.chat.summary.is_empty(), Chat::is_empty)
    }

    /// What the chat's attachments take here, without reading it.
    fn usage(&self) -> Usage {
        self.held().map_or(self.chat.summary.usage, Chat::usage)
    }

    /// Whether this device's own items wait for the friend, without reading the chat.
    fn waits(&self) -> bool {
        self.held().map_or(self.chat.summary.waiting > 0, |c| {
            c.waiting().next().is_some()
        })
    }

    /// When something in the chat goes ([`Chat::due_ms`]), without reading it.
    fn due_ms(&self) -> Option<u64> {
        self.held().map_or(self.chat.summary.due_ms, Chat::due_ms)
    }

    /// The oldest charge kept in the chat, without reading it.
    fn oldest_charge(&self) -> Option<u64> {
        self.held()
            .map_or(self.chat.summary.oldest_charge, Chat::oldest_charge)
    }

    /// What is known of the chat without reading it.
    fn summary(&self) -> std::borrow::Cow<'_, Summary> {
        match self.chat.chat.get() {
            Some((chat, _)) => std::borrow::Cow::Owned(Summary::of(chat, self.ended_ms)),
            None => std::borrow::Cow::Borrowed(&self.chat.summary),
        }
    }
}

/// How many chats keep their items in memory once something else was used: the one on
/// screen and the few used last. Others are read again from the disk when needed (some
/// 20 ms for 10,000 messages).
const CHATS_HELD: usize = 4;

/// A chat's items: held in memory, or read from the disk the first time something needs
/// them, through the chat (as [`Chat`]), and let go of again when others were used since
/// ([`ChatsState::trim`]). Only the chats' state holds them, so they are read and let go
/// of with the chats held; a chat with records still to write is never let go of, so one
/// read again is the chat as written.
#[derive(Default)]
struct Held {
    /// The chat, and whether its history on the disk was not as this device last wrote it
    /// when it was read (see [`store::Loaded::altered`]).
    chat: std::cell::OnceCell<(Chat, bool)>,
    /// Where it is read from once let go of; a chat never let go of is a new one.
    source: Option<(Arc<DirectStore>, DevicePublicKey)>,
    /// The chat when it was let go of, or as its summary on the disk says.
    summary: Summary,
    /// Writes of its records asked for and not done yet.
    pending: Arc<AtomicUsize>,
    /// When it was last used, for which to let go of first.
    used: std::cell::Cell<u64>,
    /// Since when it is not held, as a stamp ([`model::version`]): a chat not held cannot
    /// change without being read, so a view of it read at or after this stamp is as it is.
    /// An attachment's download, which shows with its messages without reading the chat,
    /// moves it on.
    away_since: u64,
    /// Records its views may still open while it is not held ([`AWAY_RECORDS`]); at none,
    /// the next view reads it whole and holds it.
    budget: std::cell::Cell<usize>,
    /// Whether items are before a place, as last read while it is not held (the place, the
    /// count asked for when the place is none, and the answer): what a screen that changed
    /// nothing asks again and again, which cannot change until the chat is read.
    before: std::cell::Cell<Option<Before>>,
}

/// Whether items are before a place of a chat ([`Held::before`]).
type Before = (Option<(u64, ItemId)>, usize, bool);

/// Records a chat not held may have opened for its views (its pages, older pages, pins and
/// attachments) since it was let go of. About four of the screen's pages of 200 items: past
/// them, scrolling back in it, refreshes of a view from far back or a pin of a message gone
/// (looked for back to the start) would cost more than reading the chat whole, so the view
/// that would pass them reads it whole and holds it, as every view did before chats were
/// read by pages. So a chat shown costs at most these records more than it did then, each
/// time it is let go of.
const AWAY_RECORDS: usize = 800;

/// Counts uses of chats (see [`Held::used`]).
static USES: AtomicU64 = AtomicU64::new(0);

impl Held {
    /// A chat read already.
    fn here(chat: Chat, altered: bool) -> Self {
        let held = Self::default();
        let _ = held.chat.set((chat, altered));
        held.used.set(USES.fetch_add(1, Ordering::Relaxed));
        held
    }

    /// A chat not read, of which only its summary is known.
    fn away(store: Arc<DirectStore>, friend: DevicePublicKey, summary: Summary) -> Self {
        Self {
            source: Some((store, friend)),
            summary,
            // Later than any view read before (of a core started before this one, say), as
            // a chat read now is.
            away_since: model::stamp(),
            budget: std::cell::Cell::new(AWAY_RECORDS),
            ..Self::default()
        }
    }

    /// Whether the chat's items are not held: let go of, or not read since the start.
    fn is_away(&self) -> bool {
        self.chat.get().is_none() && self.source.is_some()
    }

    /// The chat, read now if it is not held.
    fn read(&self) -> &(Chat, bool) {
        self.used.set(USES.fetch_add(1, Ordering::Relaxed));
        self.chat.get_or_init(|| match &self.source {
            Some((store, friend)) => match store.load(friend) {
                Ok(loaded) => (loaded.chat, loaded.altered),
                Err(e) => {
                    // Nothing is written in its place: what comes waits for a later start.
                    tracing::warn!("a chat cannot be read: {e:#}");
                    store.refuse_writes(friend);
                    (Chat::default(), false)
                }
            },
            None => (Chat::default(), false),
        })
    }

    /// The chat when it is held, without reading it.
    fn held_mut(&mut self) -> Option<&mut Chat> {
        self.chat.get_mut().map(|(chat, _)| chat)
    }

    /// Whether the chat's history on the disk was not as this device last wrote it.
    fn altered(&self) -> bool {
        self.read().1
    }

    /// Lets go of the chat's items, keeping its summary, unless records of it are still to
    /// be written (or could not be): it must read again as it is.
    fn let_go(&mut self, store: &Arc<DirectStore>, friend: &DevicePublicKey, ended: Option<u64>) {
        if self.pending.load(Ordering::Acquire) > 0
            || store.lagging(friend)
            || store.refuses_writes(friend)
        {
            return;
        }
        if let Some((chat, _)) = self.chat.take() {
            self.summary = Summary::of(&chat, ended);
            self.source = Some((store.clone(), *friend));
            // Any change of the chat took a stamp up to now: a view read at this one is
            // still the chat as it is.
            self.away_since = model::version();
            self.budget.set(AWAY_RECORDS);
            self.before.set(None);
        }
    }
}

impl std::ops::Deref for Held {
    type Target = Chat;

    fn deref(&self) -> &Chat {
        &self.read().0
    }
}

impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Chat {
        self.read();
        &mut self.chat.get_mut().expect("just read").0
    }
}

#[derive(Default)]
struct ChatsState {
    chats: HashMap<DevicePublicKey, Entry>,
    by_group: HashMap<GroupId, DevicePublicKey>,
    settings: Settings,
    /// Friends whose chat's group is connected now.
    connected: HashSet<DevicePublicKey>,
    /// Attachments being fetched, with the bytes so far.
    downloads: HashMap<(DevicePublicKey, FileId), u64>,
    /// Attachments the person asked for while they came by themselves: asked for again
    /// once that download ends, so what it did not keep comes all the same (see `fetch`).
    asked_meanwhile: HashSet<(DevicePublicKey, FileId)>,
    /// Told each time a download ends.
    download_ended: Arc<tokio::sync::Notify>,
    /// When each message was last sent, while it waits for its receipt.
    sent: HashMap<ItemId, Instant>,
    /// Friends whose device, connected now, sent a pin or confirmed one: it takes them,
    /// whatever it said when it connected.
    takes_pins: HashSet<DevicePublicKey>,
    /// The same for deletions for both.
    takes_unsends: HashSet<DevicePublicKey>,
    /// What each friend's items took in the chat's journal in the last day, once counted
    /// ([`Taken`]).
    taken: HashMap<DevicePublicKey, Taken>,
    /// Each friend's turns for attachments that come by themselves
    /// (`FETCHES_PER_FRIEND` in fetch.rs).
    turns: HashMap<DevicePublicKey, Arc<tokio::sync::Semaphore>>,
    /// Attachments that did not come by themselves: when they may be tried again by
    /// themselves, and how many times they did not come.
    retry: HashMap<(DevicePublicKey, FileId), (Instant, u32)>,
    /// Attachments being sent: a copy in the chat's folder is not removed while a send uses
    /// it (see `Copies` in sending.rs).
    copying: InUse,
}

impl ChatsState {
    /// Lets go of the items of the chats used least lately, past the [`CHATS_HELD`] used
    /// last (see [`Held`]).
    fn trim(&mut self, store: &Arc<DirectStore>) {
        let mut held: Vec<(u64, DevicePublicKey)> = self
            .chats
            .iter()
            .filter(|(_, e)| e.chat.chat.get().is_some())
            .map(|(f, e)| (e.chat.used.get(), *f))
            .collect();
        if held.len() <= CHATS_HELD {
            return;
        }
        held.sort_unstable_by_key(|(used, _)| std::cmp::Reverse(*used));
        for (_, friend) in held.into_iter().skip(CHATS_HELD) {
            if let Some(entry) = self.chats.get_mut(&friend) {
                let ended = entry.ended_ms;
                entry.chat.let_go(store, &friend, ended);
            }
        }
    }

    /// Notes how much of `file` came from `friend` so far, or that its download ended
    /// (`None`): the messages with it show it changed.
    fn set_download(&mut self, friend: DevicePublicKey, file: FileId, got: Option<u64>) {
        match got {
            Some(got) => {
                self.downloads.insert((friend, file), got);
            }
            None => {
                self.downloads.remove(&(friend, file));
                self.download_ended.notify_waiters();
            }
        }
        let Some(entry) = self.chats.get_mut(&friend) else {
            return;
        };
        match entry.chat.held_mut() {
            Some(chat) => chat.touch_file(&file),
            // A view read before now is read again by the next ask for what changed.
            None => entry.chat.away_since = model::stamp(),
        }
    }
}

/// Attachments being sent, by how many sends use them, with the copies a removal left for
/// them in the meantime.
#[derive(Default)]
struct InUse {
    sends: HashMap<(DevicePublicKey, FileId), usize>,
    /// The names of the copies of each file in use that a removal left (an earlier message
    /// with the file deleted, or whose time ran out, the chat's files cleared): the send's
    /// message keeps them, or they go as it ends.
    left: HashMap<(DevicePublicKey, FileId), BTreeSet<String>>,
}

impl InUse {
    /// Removes the copies of `file` under `names` from the chat's folder, or, while a send
    /// uses the file, leaves them to it: a message about to be sent with the file found its
    /// copy here, and would refer to one just gone.
    fn remove<'a>(
        &mut self,
        store: &DirectStore,
        friend: &DevicePublicKey,
        file: &FileId,
        names: impl IntoIterator<Item = &'a str>,
    ) {
        if self.uses(friend, file) {
            self.leave(friend, file, names);
        } else {
            store.remove_file(friend, file, names);
        }
    }

    /// Leaves the copies of `file`, which a send uses, under `names` to it.
    fn leave<'a>(
        &mut self,
        friend: &DevicePublicKey,
        file: &FileId,
        names: impl IntoIterator<Item = &'a str>,
    ) {
        tracing::debug!("a copy of a file a send uses stays until it ends");
        self.left
            .entry((*friend, *file))
            .or_default()
            .extend(names.into_iter().map(str::to_string));
    }

    fn uses(&self, friend: &DevicePublicKey, file: &FileId) -> bool {
        self.sends.contains_key(&(*friend, *file))
    }
}

/// The chats of this device. What changes in them is written on the files' thread
/// ([`Writer`]), in the order it happened, asked for while the chats are held: reading a
/// chat never waits for the disk.
pub(crate) struct Chats {
    store: Arc<DirectStore>,
    state: Arc<Mutex<ChatsState>>,
    writer: Arc<Writer>,
    /// Writes of records asked for, and of those done, counted in the order they were
    /// asked for (with the chats held), so what waits for them knows when none is left.
    asked: AtomicU64,
    done: Arc<AtomicU64>,
    /// Held while a chat's items are handed to the node, so two sends at once (a new
    /// message and the tick, say) hand them over in the order they were taken.
    sending: tokio::sync::Mutex<()>,
    /// Turns for attachments that come by themselves, of every chat ([`FETCHES`]).
    turns: Arc<tokio::sync::Semaphore>,
}

/// What a chat's records that could not be written undo, with the chats held.
type Undo = Box<dyn FnOnce(&mut ChatsState) + Send>;

impl std::fmt::Debug for Chats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chats").finish_non_exhaustive()
    }
}

impl Chats {
    /// Reads every chat kept in the data folder, sealed with `key` when it has one; what
    /// changes is written by `writer`.
    pub(crate) fn open(
        data_dir: &Path,
        key: Option<fogata_crypto::at_rest::DataKey>,
        writer: Arc<Writer>,
    ) -> Self {
        let store = Arc::new(DirectStore::open_sealed(data_dir, key));
        // Copies made to play attachments last until the core stops.
        store.forget_copies();
        let mut state = ChatsState {
            settings: store.settings(),
            ..Default::default()
        };
        for friend in store.friends() {
            // A chat whose summary is as its journal stands is not read: its items are read
            // when something needs them. Any other is read whole, and its summary kept.
            let (chat, ended_ms, group, profile) = match store.resume(&friend) {
                Some(summary) => {
                    let (group, profile) = store.group_and_profile(&friend);
                    let ended_ms = summary.ended_ms;
                    let chat = Held::away(store.clone(), friend, summary);
                    (chat, ended_ms, group, profile)
                }
                None => match store.load(&friend) {
                    Ok(loaded) => {
                        keep_summary(&store, &friend, &Summary::of(&loaded.chat, loaded.ended_ms));
                        let chat = Held::here(loaded.chat, loaded.altered);
                        (chat, loaded.ended_ms, loaded.group, loaded.profile)
                    }
                    Err(e) => {
                        // Nothing is written in its place, as when a chat read later does
                        // not read: a write to it would otherwise make it be written again
                        // whole with only what came after, its history lost with no copy.
                        tracing::warn!("a chat not read: {e:#}");
                        store.refuse_writes(&friend);
                        continue;
                    }
                },
            };
            let entry = Entry {
                chat,
                ended_ms,
                profile: profile
                    .and_then(|bytes| Profile::decode(&bytes).ok())
                    .filter(|p| p.device == friend),
                group,
            };
            if let Some(group) = entry.group_id() {
                state.by_group.insert(group, friend);
            }
            state.chats.insert(friend, entry);
        }
        // What was read whole to make its summary is let go of past the few kept.
        state.trim(&store);
        Self {
            store,
            state: Arc::new(Mutex::new(state)),
            writer,
            asked: Default::default(),
            done: Default::default(),
            sending: tokio::sync::Mutex::new(()),
            turns: Arc::new(tokio::sync::Semaphore::new(FETCHES)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ChatsState> {
        lock_chats(&self.state)
    }

    /// Counts `file` as in use by a send to `friend` (see `Copies` in sending.rs).
    fn start_using(&self, friend: &DevicePublicKey, file: &FileId) {
        *self
            .lock()
            .copying
            .sends
            .entry((*friend, *file))
            .or_default() += 1;
    }

    /// Ends a send's use of files `using`, of which it copied `made` into the chat's folder.
    /// A copy it made that no item of the chat keeps and no other send uses goes, and so
    /// does one a removal left to it meanwhile that no item says is here.
    fn stop_using(&self, friend: &DevicePublicKey, using: &[FileId], made: &[Attachment]) {
        let mut chats = self.lock();
        let ChatsState {
            chats: entries,
            copying,
            ..
        } = &mut *chats;
        let mut left = Vec::new();
        for file in using {
            let key = (*friend, *file);
            if let Some(n) = copying.sends.get_mut(&key) {
                *n -= 1;
                if *n == 0 {
                    copying.sends.remove(&key);
                    left.extend(
                        copying
                            .left
                            .remove(&key)
                            .into_iter()
                            .flatten()
                            .map(|name| (*file, name)),
                    );
                }
            }
        }
        let files = || {
            entries
                .get(friend)
                .into_iter()
                .flat_map(|e| e.chat.items())
                .flat_map(Item::files)
        };
        for (file, name) in left {
            let here = files().any(|f| f.id == file && f.name == name && f.local == Local::Here);
            if !here {
                tracing::debug!("a copy of a file removed while a send used it goes");
                self.store.remove_file(friend, &file, [name.as_str()]);
            }
        }
        for made in made {
            let kept = files().any(|f| f.id == made.id && f.name == made.name);
            if !kept && !copying.uses(friend, &made.id) {
                tracing::debug!("a copy of a file a send did not keep goes");
                self.store
                    .remove_file(friend, &made.id, [made.name.as_str()]);
            }
        }
    }

    /// Serves an attachment kept here under the chat's group.
    fn share(
        &self,
        shared: &SharedFiles,
        group: GroupId,
        friend: &DevicePublicKey,
        file: &Attachment,
    ) {
        self.share_named(shared, group, friend, &file.id, &file.name);
    }

    /// [`Self::share`] of file `id` kept here for an attachment named `name`.
    fn share_named(
        &self,
        shared: &SharedFiles,
        group: GroupId,
        friend: &DevicePublicKey,
        id: &FileId,
        name: &str,
    ) {
        shared.insert_kept(
            group,
            *id,
            self.store.file_path_named(friend, id, name),
            self.store.key().cloned(),
        );
    }

    /// Whether `group` is a chat's group, which is neither listed nor saved as a group.
    pub(crate) fn is_chat_group(&self, group: &GroupId) -> bool {
        self.lock().by_group.contains_key(group)
    }

    /// Adds records to a chat's journal, writing it again whole when it grew enough or an
    /// earlier write failed. `entry` already holds what they say; they are written in turn,
    /// after what was asked for before (see [`Chats`]).
    fn journal(&self, friend: &DevicePublicKey, entry: &Entry, records: &[Record]) {
        drop(self.save(friend, entry, records, None));
    }

    /// As [`Self::journal`]; what is returned says, once they are written, whether the
    /// records are on the disk. Those that are not are undone with `undo`, before anything
    /// asked for after them is written.
    fn save(
        &self,
        friend: &DevicePublicKey,
        entry: &Entry,
        records: &[Record],
        undo: Option<Undo>,
    ) -> tokio::sync::oneshot::Receiver<bool> {
        let (done, kept) = tokio::sync::oneshot::channel();
        let split = Split::of(records, &entry.chat);
        // The chat as the journal and pins will hold it once these are added.
        let summary = Summary::of(&entry.chat, entry.ended_ms);
        let (store, state, friend) = (self.store.clone(), self.state.clone(), *friend);
        let counted = self.count();
        let pending = entry.chat.pending.clone();
        pending.fetch_add(1, Ordering::AcqRel);
        let all = records.to_vec();
        self.writer.after(move || {
            // A journal behind what its chat holds is only brought up to date whole.
            let lagging = store.lagging(&friend);
            let saved = if store.refuses_writes(&friend) {
                // A chat that could not be read is tried again; until it reads, what came
                // is kept for it, but for what is undone here.
                let readmitted = readmit(&store, &state, &friend, &pending, &all);
                if !readmitted && undo.is_none() {
                    store.hold_refused(&friend, &all);
                }
                readmitted
            } else {
                match store.append_split(&friend, split) {
                    Ok(true) => {
                        let whole = rewrite(&store, &state, &friend);
                        !lagging || whole
                    }
                    Ok(false) => {
                        keep_summary(&store, &friend, &summary);
                        true
                    }
                    Err(e) => {
                        tracing::warn!("cannot save a chat: {e:#}");
                        false
                    }
                }
            };
            if !saved && let Some(undo) = undo {
                undo(&mut lock_chats(&state));
            }
            pending.fetch_sub(1, Ordering::AcqRel);
            counted();
            let _ = done.send(saved);
        });
        kept
    }

    /// Reads the chat with `friend` again if it could not be read, before something is worked
    /// out on what it holds (where a message goes, how long it lasts, whether it was taken
    /// out here): whether it reads now (audit 21-Dec, CO202).
    async fn read_again(&self, friend: &DevicePublicKey) -> bool {
        let tried = {
            let chats = self.lock();
            let Some(entry) = chats.chats.get(friend) else {
                return true;
            };
            // Read here if it was not yet: that is what finds out.
            let _ = entry.chat.is_empty();
            if !self.store.refuses_writes(friend) {
                return true;
            }
            self.save(friend, entry, &[], None)
        };
        tried.await.unwrap_or(false)
    }

    /// Counts a write of records asked for now, with the chats held; what is returned
    /// counts it done.
    fn count(&self) -> impl FnOnce() + Send + 'static + use<> {
        let at = self.asked.fetch_add(1, Ordering::Relaxed) + 1;
        let done = self.done.clone();
        move || done.store(at, Ordering::Release)
    }

    /// How many writes of records were asked for so far; with the chats held.
    fn asked(&self) -> u64 {
        self.asked.load(Ordering::Relaxed)
    }

    /// Waits until the writes of records asked for, up to `asked`, are done.
    async fn written_up_to(&self, asked: u64) -> Result<()> {
        if self.done.load(Ordering::Acquire) >= asked {
            return Ok(());
        }
        self.written().await
    }

    /// Writes a chat's journal again whole, in turn, as the chat (`entry`) is then; then
    /// does `after`.
    fn rewrite(
        &self,
        friend: &DevicePublicKey,
        entry: &Entry,
        after: impl FnOnce(&DirectStore) + Send + 'static,
    ) {
        let (store, state, friend) = (self.store.clone(), self.state.clone(), *friend);
        let counted = self.count();
        let pending = entry.chat.pending.clone();
        pending.fetch_add(1, Ordering::AcqRel);
        self.writer.after(move || {
            rewrite(&store, &state, &friend);
            after(&store);
            pending.fetch_sub(1, Ordering::AcqRel);
            counted();
        });
    }

    /// Lets go of the items of the chats used least lately (see [`ChatsState::trim`]).
    fn trim(&self) {
        self.lock().trim(&self.store);
    }

    /// Runs `job` on the chats' files in turn, after the records asked for before it.
    /// [`Self::rewrite`] after items `gone` were taken out of the chat. A chat that could
    /// not be read is not written whole: what disappeared is kept for it until it reads
    /// again, or it would be back then (audit 21-Dec, CO102).
    fn rewrite_without(
        &self,
        friend: &DevicePublicKey,
        entry: &Entry,
        gone: Vec<ItemId>,
        after: impl FnOnce(&DirectStore) + Send + 'static,
    ) {
        if !gone.is_empty() {
            let friend = *friend;
            self.then_on_disk(move |store| {
                if store.refuses_writes(&friend) {
                    store.hold_refused(&friend, &[Record::Gone { ids: gone }]);
                }
            });
        }
        self.rewrite(friend, entry, after);
    }

    fn then_on_disk(&self, job: impl FnOnce(&DirectStore) + Send + 'static) {
        let store = self.store.clone();
        self.writer.after(move || job(&store));
    }

    /// Waits until everything asked for before is written.
    async fn written(&self) -> Result<()> {
        self.writer.then(|| ()).await
    }

    /// Waits, blocking, until everything asked for before is written.
    #[cfg(test)]
    fn settle(&self) {
        let (done, wait) = std::sync::mpsc::channel();
        self.writer.after(move || {
            let _ = done.send(());
        });
        let _ = wait.recv();
    }
}

fn lock_chats(state: &Mutex<ChatsState>) -> std::sync::MutexGuard<'_, ChatsState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps the friend's profile with the chat, in turn.
fn save_profile(direct: &Chats, friend: &DevicePublicKey, profile: &Profile) {
    let (friend, bytes) = (*friend, profile.encode());
    direct.then_on_disk(move |store| {
        if let Err(e) = store.save_profile(&friend, &bytes) {
            tracing::warn!("cannot keep a friend's profile with the chat: {e:#}");
        }
    });
}

/// Keeps the chat's group, in turn.
fn save_group(direct: &Chats, friend: &DevicePublicKey, log: &GroupLog) {
    let (friend, log) = (*friend, log.clone());
    direct.then_on_disk(move |store| {
        if let Err(e) = store.save_group(&friend, &log) {
            tracing::warn!("cannot save a chat's group: {e:#}");
        }
    });
}

/// Writes a chat's journal and pins again whole with what the chat holds now, if it is
/// still here; returns whether they were written. Only the copy is made with the chats
/// held. On the files' thread.
fn rewrite(store: &DirectStore, state: &Mutex<ChatsState>, friend: &DevicePublicKey) -> bool {
    let Some((chat, ended_ms)) = lock_chats(state)
        .chats
        .get(friend)
        .map(|e| (e.chat.clone(), e.ended_ms))
    else {
        return true;
    };
    let written = store
        .rewrite(friend, &chat, ended_ms)
        .inspect_err(|e| tracing::warn!("cannot save a chat: {e:#}"))
        .is_ok();
    if written {
        keep_summary(store, friend, &Summary::of(&chat, ended_ms));
    }
    written
}

/// Reads again a chat that could not be read and to which `records` came now, the last of
/// its writes asked for: once it reads, the records kept for it ([`DirectStore::readmit`])
/// and these are added to what it holds on the disk, which it holds from then on, and it is
/// written again whole; returns whether it was. While other writes to it are asked for
/// after this one, it waits for the last of them: its records would be missing from what
/// it holds. On the files' thread.
///
/// It is read with writes let through, so that the read may mend a journal it finds
/// damaged once its copy is made; a read that fails, or that refuses writes again (the
/// damage could still not be copied aside: written whole, the journal would lose what
/// follows it), leaves it refused, with what was kept for it. Audit 21-Dec, CO101, CO103.
fn readmit(
    store: &DirectStore,
    state: &Mutex<ChatsState>,
    friend: &DevicePublicKey,
    pending: &AtomicUsize,
    records: &[Record],
) -> bool {
    let kept = store.readmit(friend).unwrap_or_default();
    let refuse_again = || {
        store.refuse_writes(friend);
        store.hold_refused(friend, &kept);
    };
    let loaded = match store.load(friend) {
        Ok(loaded) if !store.refuses_writes(friend) => loaded,
        _ => {
            refuse_again();
            return false;
        }
    };
    {
        let mut state = lock_chats(state);
        // Every change of the chat asks for a write with the chats held: with none after
        // this one, it holds what the records kept and these say, and nothing else.
        if pending.load(Ordering::Acquire) > 1 {
            refuse_again();
            return false;
        }
        let (mut chat, mut ended_ms) = (loaded.chat, loaded.ended_ms);
        take_apart(&mut chat, &mut ended_ms, kept.iter().chain(records));
        tracing::info!("a chat that could not be read reads again");
        let entry = state.chats.entry(*friend).or_default();
        entry.chat = Held::here(chat, loaded.altered);
        entry.ended_ms = ended_ms;
        if entry.profile.is_none() {
            entry.profile = loaded
                .profile
                .and_then(|bytes| Profile::decode(&bytes).ok())
                .filter(|p| p.device == *friend);
        }
        if entry.group.is_none()
            && let Some(group) = loaded.group
        {
            let id = group.group_id();
            entry.group = Some(group);
            state.by_group.insert(id, *friend);
        }
    }
    rewrite(store, state, friend)
}

/// Takes into `chat`, just read, what `records` say was done while an empty chat stood in
/// for it. What they number (an item's place, what was read) counts from that empty chat, so
/// it is worked out again on this one: an item goes after everything here, as when it
/// arrives, unless it is here already or was taken out here, and what the person wrote here
/// counts everything as read, as writing does; a call noted, or an unpin this device sends by
/// itself, does not (audit 22-Dec). A pin of a message that is not here goes
/// (audit 21-Dec, CO202).
fn take_apart<'a>(
    chat: &mut Chat,
    ended_ms: &mut Option<u64>,
    records: impl Iterator<Item = &'a Record>,
) {
    for record in records {
        match record {
            Record::Item { item } => {
                let known = chat.contains(&item.id) || chat.forgot(&item.id);
                let pins_nothing = item
                    .pin_target()
                    .is_some_and(|t| !chat.get(t).is_some_and(Item::is_message));
                if known || pins_nothing {
                    continue;
                }
                let written = matches!(
                    item.body,
                    Body::Message { .. } | Body::Timer { .. } | Body::Pin { pinned: true, .. }
                );
                if let Some(added) = chat.add(item.clone())
                    && added.mine
                    && written
                {
                    chat.read_up_to(added.seq);
                }
            }
            Record::Read { .. } => {}
            other => other.apply(chat, ended_ms),
        }
    }
}

/// Keeps a chat's summary beside its journal, just written as `summary` says. One that
/// cannot be kept is no loss: the chat is read whole at the next start.
fn keep_summary(store: &DirectStore, friend: &DevicePublicKey, summary: &Summary) {
    if let Err(e) = store.write_summary(friend, summary) {
        tracing::warn!("a chat's summary not kept: {e:#}");
    }
}

/// Whether `log` can be the group of a chat between this device and `friend`: the two of
/// them and nobody else, made by one of them, with a key this device can read.
fn fits(inner: &Inner, log: &GroupLog, friend: &DevicePublicKey) -> bool {
    let me = inner.identity.public_key();
    let state = log.state();
    state.members.len() == 2
        && state.is_member(&me)
        && state.is_member(friend)
        && state.creator.is_some_and(|c| c == me || c == *friend)
        && log.current_keys(&inner.identity).is_some()
}

fn file_kind(name: &str, video: bool) -> FileKind {
    let ending = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if video || VIDEOS.contains(&ending.as_str()) {
        FileKind::Video
    } else if PICTURES.contains(&ending.as_str()) {
        FileKind::Picture
    } else {
        FileKind::File
    }
}

/// How a file the friend sent shows: as a picture or a video only if its name says so too.
/// What shows as a video is played, and what plays a file is chosen by its name: one sent as
/// a video under another name (a playlist, say) would be read by whatever player takes it.
fn received_kind(sent: DirectFileKind, name: &str) -> FileKind {
    match (sent, file_kind(name, false)) {
        (DirectFileKind::Picture, FileKind::Picture) => FileKind::Picture,
        (DirectFileKind::Video, FileKind::Video) => FileKind::Video,
        _ => FileKind::File,
    }
}

/// A file's name as it travels: its last part, without control characters, marks that hide
/// or turn text around, or path separators, as it shows (no padding of blank characters).
fn clean_file_name(path: &Path) -> String {
    let name: String = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !fogata_state::hiding_mark(*c) && !matches!(c, '/' | '\\'))
        .collect();
    let mut name = names::tidy(&name);
    let mut end = name.len().min(MAX_FILE_NAME_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    match name.trim() {
        "" => "file".to_string(),
        name => name.to_string(),
    }
}

/// An item from the friend, checked: text and names within bounds and without hiding marks
/// in names, names that show something (kept as they show), sizes that can be files, a
/// known timer. `None` for one that is not kept.
/// How far past the time it arrived the friend may date a change of the timer or a pin. The
/// last change by its author's time counts on both devices, so one dated years ahead would
/// win over every later one, made here or there: a timer no one could change, a message
/// no one could unpin and that would never disappear. A clock this far off is wrong anyway.
const MAX_AHEAD_MS: u64 = 24 * 3600 * 1000;

fn far_ahead(sent_ms: u64, now: u64) -> bool {
    sent_ms > now.saturating_add(MAX_AHEAD_MS)
}

/// This device's unpin of what the friend's `pin` pins, when that message is not here: dated
/// after the pin, so that it counts after it on both devices. `None` for an unpin, or when
/// no id can be made.
fn undo_pin(pin: &Item, now: u64) -> Option<Item> {
    let Body::Pin {
        target,
        pinned: true,
    } = pin.body
    else {
        return None;
    };
    Some(Item {
        id: new_id().ok()?,
        mine: true,
        sent_ms: now.max(pin.sent_ms.saturating_add(1)),
        got_ms: now,
        seq: 0,
        at_ms: 0,
        body: Body::Pin {
            target,
            pinned: false,
        },
        ttl_ms: 0,
        delivered: false,
    })
}

pub(crate) fn received(payload: DirectPayload, now: u64) -> Option<Item> {
    let item = |id, sent_ms, body, ttl_ms| Item {
        id,
        mine: false,
        sent_ms,
        got_ms: now,
        seq: 0,
        at_ms: 0,
        body,
        ttl_ms,
        delivered: true,
    };
    match payload {
        DirectPayload::Message {
            id,
            sent_ms,
            text,
            files,
            ttl_ms,
        } => {
            let text = names::shown_text(&text);
            let fine = text.chars().count() <= MAX_CHAT_CHARS
                && (!text.trim().is_empty() || !files.is_empty())
                && files.len() <= MAX_FILES
                && valid_timer(ttl_ms)
                && files.iter().all(|f| {
                    !names::tidy(&f.name).is_empty()
                        && f.name.len() <= MAX_FILE_NAME_BYTES
                        && fair_name(&f.name, MAX_FILE_NAME_BYTES)
                        && !f.name.contains(['/', '\\'])
                        && f.size <= MAX_FILE_BYTES
                        && f.video
                            .as_ref()
                            .is_none_or(|v| v.thumb.len() <= MAX_THUMB_BYTES)
                });
            if !fine {
                return None;
            }
            let files = files
                .into_iter()
                .map(|f| (received_kind(f.kind, &f.name), f))
                .map(|(kind, f)| Attachment {
                    id: f.id,
                    // A voice message is a file; one that does not look like one shows as
                    // the file it is.
                    voice: f
                        .voice
                        .filter(|v| {
                            f.kind == DirectFileKind::File && fair_voice(&f.name, f.size, v)
                        })
                        .map(|v| VoiceInfo {
                            duration_ms: v.duration_ms,
                            bars: v.bars,
                            played: false,
                        }),
                    kind,
                    name: names::tidy(&f.name),
                    size: f.size,
                    // Only a video shows a first picture: one sent with anything else would
                    // only take room in the chat's journal.
                    video: f
                        .video
                        .filter(|_| kind == FileKind::Video)
                        .map(|v| VideoInfo {
                            thumb: v.thumb,
                            width: v.width,
                            height: v.height,
                            duration_ms: v.duration_ms,
                        }),
                    local: Local::Missing,
                })
                .collect();
            Some(item(id, sent_ms, Body::Message { text, files }, ttl_ms))
        }
        DirectPayload::Timer { id, sent_ms, ms } => (valid_timer(ms) && !far_ahead(sent_ms, now))
            .then(|| item(id, sent_ms, Body::Timer { ms }, 0)),
        DirectPayload::Pin {
            id,
            sent_ms,
            target,
            pinned,
        } => (!far_ahead(sent_ms, now)).then(|| item(id, sent_ms, Body::Pin { target, pinned }, 0)),
        DirectPayload::Unsend {
            id,
            sent_ms,
            target,
        } => Some(item(id, sent_ms, Body::Unsend { target }, 0)),
        DirectPayload::Receipt { .. } => None,
    }
}

/// Most bytes of a friend's items (messages with what describes their files, timers and
/// pins, as the chat's journal keeps them) this device keeps in a day: past them the
/// friend's next items are not confirmed, and the friend's device sends them again until
/// they fit. Each chat's journal and what it holds in memory grow no faster than this. 16 MiB
/// is some eighteen of the largest messages (ten videos, each with its first picture), or
/// thousands of messages of text.
pub const RECORDS_DAILY_BYTES: u64 = 16 << 20;

/// Most a friend's items kept in a chat may take in all ([`Item::weight`]): past it, as past
/// the day's room, the friend's next items wait on the friend's device, until messages here
/// disappear or are deleted. 256 MiB is sixteen days at the day's most, a million messages
/// of text, or some three thousand videos each with the largest first picture: what bounds
/// the chat's journal and what it holds in memory.
pub const RECORDS_MAX_BYTES: u64 = 256 << 20;

/// Whether the friend's `item`, arriving at `now`, fits in what `chat` keeps of the friend's
/// in all and in the day's room (`taken`), which counts it when it does.
fn room_for(chat: &Chat, taken: &mut Taken, now: u64, item: &Item) -> bool {
    chat.theirs().saturating_add(item.weight()) <= RECORDS_MAX_BYTES
        && taken.fits(now, record_bytes(item))
}

/// What a friend's items took in the chat's journal in the last day: when each arrived here
/// and its bytes, and their sum.
#[derive(Debug, Default)]
struct Taken {
    items: VecDeque<(u64, u64)>,
    bytes: u64,
}

impl Taken {
    /// Counts the friend's items in `chat` that arrived in the day before `now`.
    fn of(chat: &Chat, now: u64) -> Self {
        let mut taken = Taken::default();
        let mut items: Vec<&Item> = chat
            .items()
            .iter()
            .filter(|i| !i.mine && i.got_ms.saturating_add(model::DAY_MS) > now)
            .collect();
        items.sort_by_key(|i| i.got_ms);
        for item in items {
            taken.items.push_back((item.got_ms, record_bytes(item)));
            taken.bytes = taken.bytes.saturating_add(record_bytes(item));
        }
        taken
    }

    /// Whether an item of `bytes` arriving at `now` fits in the day's room, and counts it
    /// when it does.
    fn fits(&mut self, now: u64, bytes: u64) -> bool {
        while let Some(&(at, old)) = self.items.front()
            && at.saturating_add(model::DAY_MS) <= now
        {
            self.items.pop_front();
            self.bytes = self.bytes.saturating_sub(old);
        }
        if self.bytes.saturating_add(bytes) > RECORDS_DAILY_BYTES {
            return false;
        }
        self.items.push_back((now, bytes));
        self.bytes = self.bytes.saturating_add(bytes);
        true
    }
}

/// What an item takes in the chat's journal.
fn record_bytes(item: &Item) -> u64 {
    serde_json::to_vec(&Record::Item { item: item.clone() }).map_or(0, |b| b.len() as u64)
}

fn new_id() -> Result<ItemId> {
    let mut id = [0u8; 16];
    random_bytes(&mut id)?;
    Ok(id)
}

impl Chats {
    /// How an item of the chat with `friend` shows, with its files as they stand here; it
    /// shows pinned when it is among the messages `pinned`.
    fn item_view<'a>(
        &'a self,
        state: &'a ChatsState,
        friend: &'a DevicePublicKey,
        pinned: HashSet<ItemId>,
    ) -> impl Fn(&Item) -> ItemView + 'a {
        move |item: &Item| ItemView {
            item: item.clone(),
            files: item
                .files()
                .iter()
                .map(|f| FileView {
                    file: f.clone(),
                    received: state.downloads.get(&(*friend, f.id)).copied(),
                    path: (f.local == Local::Here).then(|| self.store.file_path(friend, f)),
                })
                .collect(),
            pinned: pinned.contains(&item.id),
        }
    }

    /// The view `pick` asks for of the chat with `friend` (`entry`), from the chat, read
    /// whole now if it is not held.
    fn held_page(
        &self,
        state: &ChatsState,
        friend: &DevicePublicKey,
        entry: &Entry,
        pick: &Pick,
    ) -> Page {
        let chat = &entry.chat;
        let pinned_ids = chat.pinned();
        let view = self.item_view(state, friend, pinned_ids.iter().copied().collect());
        let items = chat.items();
        let newest = |count: usize| items.len().saturating_sub(count);
        let shown = |range: &[Item]| -> Vec<ItemView> {
            range.iter().filter(|i| shows(chat, i)).map(&view).collect()
        };
        let (start, items, removed, whole, pinned_changed) = match *pick {
            Pick::Newest(limit) => {
                let start = newest(limit);
                (start, shown(&items[start..]), Vec::new(), true, true)
            }
            Pick::Changes { since, from, count } => {
                let start = from.map_or_else(|| newest(count), |from| chat.place(from));
                if chat.knows_since(since) {
                    let mut removed: Vec<ItemId> = chat.removed_since(since).copied().collect();
                    let mut changed = Vec::new();
                    for item in chat.changed_since(since, start) {
                        if shows(chat, item) {
                            changed.push(view(item));
                        } else {
                            // Shown no longer, as a pin whose message went.
                            removed.push(item.id);
                        }
                    }
                    (
                        start,
                        changed,
                        removed,
                        false,
                        chat.pins_changed_since(since),
                    )
                } else {
                    (start, shown(&items[start..]), Vec::new(), true, true)
                }
            }
            Pick::Older {
                before,
                count,
                down_to,
            } => {
                let end = chat.place(before);
                let mut start = end.saturating_sub(count);
                if let Some(seq) = down_to {
                    start = start.min(chat.place((seq, [0; 16])));
                }
                (start, shown(&items[start..end]), Vec::new(), false, false)
            }
        };
        let pinned = pinned_changed.then(|| {
            pinned_ids
                .iter()
                .filter_map(|id| chat.get(id))
                .map(&view)
                .collect()
        });
        let mut usage = chat.usage();
        usage.messages = self.store.journal_bytes(friend);
        Page {
            items,
            more: start > 0,
            removed,
            whole,
            pinned,
            timer_ms: chat.timer().max(if chat.is_empty() {
                state.settings.timer_ms
            } else {
                0
            }),
            usage,
            altered: chat.altered(),
        }
    }

    /// The view `pick` asks for of the chat with `friend` while its items are not held, read
    /// by pages back from the end of its journal, with its pins, in place of the chat whole:
    /// opening a long chat and scrolling back in it read about what shows. The chat is not
    /// held after it, until its views opened [`AWAY_RECORDS`] records: the view that would
    /// pass them reads it whole and holds it, as every view did before.
    ///
    /// `None` when the chat is held (or new), when its views opened that many records since
    /// it was let go of, when its journal or pins do not read back as last written where
    /// they are read (read whole, the chat keeps what can be kept and says it was altered),
    /// or when they are from before items kept their time in the chat, which only a read
    /// from the start works out: the view comes from the chat read whole then.
    ///
    /// With the chats held, as reading a chat whole is: a chat not held has no record being
    /// written, as one is let go of only with none to write, and anything that writes to it
    /// reads it first.
    fn paged_view(
        &self,
        state: &ChatsState,
        friend: &DevicePublicKey,
        pick: &Pick,
    ) -> Option<Page> {
        let entry = state.chats.get(friend)?;
        if !entry.chat.is_away() {
            return None;
        }
        debug_assert_eq!(entry.chat.pending.load(Ordering::Acquire), 0);
        let mut budget = entry.chat.budget.get();
        let page = self.away_page(state, friend, entry, pick, &mut budget);
        entry.chat.budget.set(budget);
        page.inspect_err(|e| tracing::debug!("a chat is read whole, not by pages: {e:#}"))
            .ok()
            .flatten()
    }

    /// [`Self::paged_view`] of a chat not held, opening at most `budget` records, counted
    /// down from it.
    fn away_page(
        &self,
        state: &ChatsState,
        friend: &DevicePublicKey,
        entry: &Entry,
        pick: &Pick,
        budget: &mut usize,
    ) -> Result<Option<Page>> {
        let store = &self.store;
        let held = &entry.chat;
        let order = |item: &Item| (item.seq, item.id);
        let summary = &held.summary;
        let mut usage = summary.usage;
        usage.messages = store.journal_bytes(friend);
        let page = |items, more, whole, pinned| Page {
            items,
            more,
            removed: Vec::new(),
            whole,
            pinned,
            timer_ms: summary.timer_ms.max(if summary.is_empty() {
                state.settings.timer_ms
            } else {
                0
            }),
            usage,
            // A chat not held was taken from its summary (its files as last written), or let
            // go of after it was read whole, which made its files as last written again: read
            // whole now, it would not say it was altered either. Files changed since and read
            // here do not read by pages, and the chat is read whole.
            altered: false,
        };
        // A chat not held changes only once read: nothing changed since a view read after it
        // was let go of. Only whether items are before the view's oldest is told: as read
        // last for that place, or read back to it.
        if let Pick::Changes { since, from, count } = *pick
            && since >= held.away_since
            && since <= model::version()
        {
            let more = match held.before.get() {
                Some((at, n, more)) if at == from && (from.is_some() || n == count) => more,
                _ => {
                    let aside = store.read_pins_within(friend, budget)?;
                    let (_, more) = match from {
                        Some(from) => {
                            store.walk_back(friend, &aside, Some(from), budget, |_, _| false)?
                        }
                        None => store.walk_back(friend, &aside, None, budget, |n, _| n < count)?,
                    };
                    held.before.set(Some((from, count, more)));
                    more
                }
            };
            return Ok(Some(page(Vec::new(), more, false, None)));
        }
        if *budget == 0 {
            bail!("its views read as much as the chat whole");
        }
        let aside = store.read_pins_within(friend, budget)?;
        let mut walk = |before, take: &mut dyn FnMut(usize, &Item) -> bool| {
            store.walk_back(friend, &aside, before, budget, take)
        };
        let (items, more, whole, with_pins) = match *pick {
            Pick::Newest(limit) => {
                let (items, more) = walk(None, &mut |n, _| n < limit)?;
                (items, more, true, true)
            }
            // What changed since is not known: the items from the view's oldest on, whole,
            // as when the chat was read again since.
            Pick::Changes { from, count, .. } => {
                let (items, more) = match from {
                    Some(from) => walk(None, &mut |_, item| order(item) >= from)?,
                    None => walk(None, &mut |n, _| n < count)?,
                };
                (items, more, true, true)
            }
            Pick::Older {
                before,
                count,
                down_to,
            } => {
                let floor = down_to.map(|seq| (seq, [0; 16]));
                let (items, more) = walk(Some(before), &mut |n, item| {
                    n < count || floor.is_some_and(|floor| order(item) >= floor)
                })?;
                (items, more, false, false)
            }
        };
        let (pinned, present) = self.pins_of(friend, &aside, &items, with_pins, budget)?;
        if items.iter().chain(&pinned).any(|i| i.at_ms == 0) {
            return Ok(None);
        }
        let view = self.item_view(state, friend, pinned.iter().map(|i| i.id).collect());
        // As [`shows`], with the chat's items known to be there.
        let shows = |item: &Item| {
            item.pin_target().is_none_or(|t| present.contains(t)) && item.unsend_target().is_none()
        };
        // The oldest item shown is the place the screen asks from next: whether items are
        // before it is known now.
        if let Some(at) = items.iter().position(shows) {
            held.before
                .set(Some((Some(order(&items[at])), 0, more || at > 0)));
        }
        let shown = items.iter().filter(|i| shows(i)).map(&view).collect();
        let pinned = with_pins.then(|| pinned.iter().map(&view).collect());
        Ok(Some(page(shown, more, whole, pinned)))
    }

    /// The messages pinned now in the chat with `friend` (as [`Chat::pinned`]), from `aside`
    /// (its pins, unpins and deletions for both) and `page` (items read from the end of its
    /// journal), with the ids of the chat's items found that a pin may be about. What is not
    /// in `page` is read back from the end of the journal until found, opening at most
    /// `budget` records: a pin of an old message reads back to it, and one of a message gone
    /// to the journal's start. Only the pins of `page`'s items are looked for unless `all`
    /// (or more messages are pinned than are kept, so which are depends on the rest).
    fn pins_of(
        &self,
        friend: &DevicePublicKey,
        aside: &[Item],
        page: &[Item],
        all: bool,
        budget: &mut usize,
    ) -> Result<(Vec<Item>, HashSet<ItemId>)> {
        // The last pin or unpin of each message, by its author's time (ties by id).
        let mut last: HashMap<ItemId, ((u64, ItemId), bool)> = HashMap::new();
        for item in aside {
            if let Body::Pin { target, pinned } = item.body {
                let key = (item.sent_ms, item.id);
                last.entry(target)
                    .and_modify(|old| {
                        if key > old.0 {
                            *old = (key, pinned);
                        }
                    })
                    .or_insert((key, pinned));
            }
        }
        let mut on: Vec<((u64, ItemId), ItemId)> = last
            .into_iter()
            .filter(|(_, (_, pinned))| *pinned)
            .map(|(target, (key, _))| (key, target))
            .collect();
        on.sort_unstable_by(|a, b| b.cmp(a));
        let search_on = all || on.len() > model::MAX_PINS;
        let in_page: HashMap<ItemId, &Item> = page.iter().map(|i| (i.id, i)).collect();
        let aside_ids: HashSet<ItemId> = aside.iter().map(|i| i.id).collect();
        let mut found: HashMap<ItemId, Item> = HashMap::new();
        let mut missing: HashSet<ItemId> = HashSet::new();
        let wanted = page
            .iter()
            .filter_map(Item::pin_target)
            .map(|t| (*t, true))
            .chain(on.iter().map(|(_, t)| (*t, search_on)));
        for (target, search) in wanted {
            if let Some(item) = in_page.get(&target) {
                found.insert(target, (*item).clone());
            } else if search && !aside_ids.contains(&target) {
                missing.insert(target);
            }
        }
        if !missing.is_empty() {
            self.store.scan_back_within(friend, budget, |item| {
                if missing.remove(&item.id) {
                    found.insert(item.id, item);
                }
                !missing.is_empty()
            })?;
        }
        let pinned: Vec<Item> = on
            .iter()
            .filter_map(|(_, target)| found.get(target).filter(|i| i.is_message()))
            .take(model::MAX_PINS)
            .cloned()
            .collect();
        let present = found.into_keys().chain(aside_ids).collect();
        Ok((pinned, present))
    }
}

impl Core {
    /// The chats with something in them, the newest first.
    pub async fn direct_chats(&self) -> Result<Vec<ChatSummary>> {
        let book = self.inner.node.friends().await?;
        let shown = self.inner.shown_online();
        let away = self.inner.shown_away();
        let chats = self.inner.direct.lock();
        let mut out: Vec<ChatSummary> = chats
            .chats
            .iter()
            .filter(|(_, e)| !e.is_empty())
            .map(|(friend, entry)| {
                // From what is known of each chat, none read for it.
                let summary = entry.summary();
                // A pin or a deletion is not news: the last line is the last message or timer.
                let last = summary.last.as_ref();
                let person = chat_person(friend, entry, book.as_ref());
                ChatSummary {
                    online: shown.contains(friend),
                    away: away.contains(friend),
                    last: last.map(|i| (model::preview(i, &person.name, timer_words), i.mine)),
                    last_voice_ms: last.and_then(model::voice_preview),
                    friend: person,
                    last_ms: last.map_or(0, |i| i.got_ms.max(i.at_ms)),
                    unread: summary.unread,
                    timer_ms: summary.timer_ms,
                    ended_ms: entry.ended_ms,
                }
            })
            .collect();
        out.sort_by_key(|c| std::cmp::Reverse(c.last_ms));
        Ok(out)
    }

    /// A chat's newest `limit` items, and what goes with the chat. A friend never written
    /// with gives an empty chat.
    pub async fn direct_chat(&self, friend: DevicePublicKey, limit: usize) -> Result<ChatView> {
        let view = self.chat_view(friend, Pick::Newest(limit)).await;
        self.inner.direct.trim();
        Ok(view?.view)
    }

    /// The items of a chat just before the item at `before` (its `seq` and id) in the chat's
    /// order, whether that one is still there or not: `count` of them, and more to reach
    /// `seq` `down_to` when given, oldest first. The place of an item never changes, so the
    /// items before it are the same however many came, changed or went after it.
    pub fn direct_chat_older(
        &self,
        friend: DevicePublicKey,
        before: (u64, ItemId),
        count: usize,
        down_to: Option<u64>,
    ) -> Result<OlderItems> {
        let direct = &self.inner.direct;
        let chats = direct.lock();
        let Some(entry) = chats.chats.get(&friend) else {
            return Ok(OlderItems {
                items: Vec::new(),
                more: false,
            });
        };
        let pick = Pick::Older {
            before,
            count,
            down_to,
        };
        let page = direct
            .paged_view(&chats, &friend, &pick)
            .unwrap_or_else(|| direct.held_page(&chats, &friend, entry, &pick));
        let older = OlderItems {
            items: page.items,
            more: page.more,
        };
        drop(chats);
        self.inner.direct.trim();
        Ok(older)
    }

    /// What changed in a chat since a view of it read at `since` (its `version`) that holds
    /// the items from `from` (the oldest it holds) on, or none: what came or changed among
    /// them, what went, and what goes with the chat. Only when the chat no longer knows what
    /// changed since then (it was read again, or many went) does it give the items from
    /// `from` on whole; a view that holds none gets at most the newest `count`.
    pub async fn direct_chat_changes(
        &self,
        friend: DevicePublicKey,
        since: u64,
        from: Option<(u64, ItemId)>,
        count: usize,
    ) -> Result<ChatChanges> {
        let changes = self
            .chat_view(friend, Pick::Changes { since, from, count })
            .await;
        self.inner.direct.trim();
        changes
    }

    async fn chat_view(&self, friend: DevicePublicKey, pick: Pick) -> Result<ChatChanges> {
        let book = self.inner.node.friends().await?;
        let in_book = book
            .as_ref()
            .is_some_and(|b| b.friends.contains_key(&friend));
        let online = self.inner.shown_online().contains(&friend);
        let away = self.inner.shown_away().contains(&friend);
        let last_seen_ms = self
            .inner
            .lock()
            .meta
            .last_seen
            .get(&hex::encode(friend.as_bytes()))
            .copied();
        let direct = &self.inner.direct;
        let chats = direct.lock();
        let empty = Entry::default();
        let entry = match chats.chats.get(&friend) {
            Some(entry) => entry,
            None if in_book => &empty,
            None => bail!("no chat with that device"),
        };
        // With the chats held: whatever changes after this has a later stamp.
        let version = model::version();
        let page = direct
            .paged_view(&chats, &friend, &pick)
            .unwrap_or_else(|| direct.held_page(&chats, &friend, entry, &pick));
        let pinned_changed = page.pinned.is_some();
        Ok(ChatChanges {
            view: ChatView {
                friend: chat_person(&friend, entry, book.as_ref()),
                online,
                away,
                last_seen_ms,
                // A friend appearing offline is not shown as connected either.
                connected: online && chats.connected.contains(&friend),
                items: page.items,
                more: page.more,
                pinned: page.pinned.unwrap_or_default(),
                timer_ms: page.timer_ms,
                ended_ms: entry.ended_ms,
                usage: page.usage,
                altered: page.altered,
                version,
            },
            removed: page.removed,
            whole: page.whole,
            pinned_changed,
        })
    }

    /// Marks everything in a chat as read.
    pub fn mark_direct_read(&self, friend: DevicePublicKey) {
        let direct = &self.inner.direct;
        let mut chats = direct.lock();
        let Some(entry) = chats.chats.get_mut(&friend) else {
            return;
        };
        // A chat not held is as its summary says. With none of the friend's messages unread,
        // a later read mark would change nothing: only those count as unread (not calls, nor
        // this device's own items), and whatever comes next is placed after every item here
        // anyway. So it is not read for one.
        if entry.chat.is_away() && entry.chat.summary.unread == 0 {
            return;
        }
        let last = entry.chat.last_seq();
        if entry.chat.read_seq >= last {
            return;
        }
        entry.chat.read_seq = last;
        direct.journal(&friend, entry, &[Record::Read { seq: last }]);
        drop(chats);
        self.inner.emit(CoreEvent::DirectChanged { friend });
    }

    /// Notes the friend's voice message with this file as played here: its dot goes.
    pub fn mark_direct_played(&self, friend: DevicePublicKey, file: FileId) {
        let direct = &self.inner.direct;
        let mut chats = direct.lock();
        let Some(entry) = chats.chats.get_mut(&friend) else {
            return;
        };
        if !entry.chat.set_played(&file) {
            return;
        }
        direct.journal(&friend, entry, &[Record::Played { file }]);
        drop(chats);
        self.inner.emit(CoreEvent::DirectChanged { friend });
    }

    /// Fetches an attachment from the friend: one not fetched yet, or removed here. Progress
    /// and the end come as events.
    pub async fn fetch_direct_file(&self, friend: DevicePublicKey, file: FileId) -> Result<()> {
        fetch(&self.inner, friend, file, true).await
    }

    /// Removes a chat's pictures, videos and files from this device; the messages stay, and
    /// the friend keeps its copies.
    pub fn clear_direct_files(&self, friend: DevicePublicKey) -> Result<()> {
        let direct = &self.inner.direct;
        let mut chats = direct.lock();
        let ChatsState {
            chats: entries,
            copying,
            ..
        } = &mut *chats;
        let entry = entries.get_mut(&friend).context("no such chat")?;
        let here: Vec<Attachment> = entry
            .chat
            .items()
            .iter()
            .flat_map(Item::files)
            .filter(|f| f.local == Local::Here)
            .cloned()
            .collect();
        direct.remove_files(&self.inner.shared, copying, &friend, entry, &here);
        drop(chats);
        self.inner.emit(CoreEvent::DirectChanged { friend });
        Ok(())
    }

    /// Deletes message `item` of the chat from this device, with the files no other message
    /// refers to; the friend keeps its copy. One of this device's own not sent yet is never
    /// sent.
    pub fn delete_direct_message(&self, friend: DevicePublicKey, item: ItemId) -> Result<()> {
        let mut chats = self.inner.direct.lock();
        let ChatsState {
            chats: entries,
            sent,
            copying,
            ..
        } = &mut *chats;
        let entry = entries.get_mut(&friend).context("no such chat")?;
        ensure!(
            entry.chat.get(&item).is_some_and(Item::is_message),
            "no such message"
        );
        node_events::remove_items(&self.inner, &friend, entry, sent, copying, &[item]);
        drop(chats);
        self.inner.emit(CoreEvent::DirectChanged { friend });
        Ok(())
    }

    /// Deletes this device's own message `item` for both: here at once, with the files no
    /// other message refers to, and on the friend's device when the deletion gets there. It
    /// waits here, like a message, until it does; a copy of the friend's from before such
    /// deletions gets it once it is updated.
    pub async fn unsend_direct(&self, friend: DevicePublicKey, item: ItemId) -> Result<()> {
        {
            let direct = &self.inner.direct;
            let mut chats = direct.lock();
            let ChatsState {
                chats: entries,
                sent,
                copying,
                ..
            } = &mut *chats;
            let entry = entries.get_mut(&friend).context("no such chat")?;
            ensure!(
                entry.ended_ms.is_none(),
                "only a chat with a friend sends a deletion"
            );
            ensure!(
                entry
                    .chat
                    .get(&item)
                    .is_some_and(|i| i.is_message() && i.mine),
                "only your own message can be deleted for both"
            );
            let now = now_ms();
            let unsend = Item {
                id: new_id()?,
                mine: true,
                sent_ms: now,
                got_ms: now,
                seq: 0,
                at_ms: 0,
                body: Body::Unsend { target: item },
                ttl_ms: 0,
                delivered: false,
            };
            let records: Vec<Record> = entry
                .chat
                .add(unsend)
                .map(|item| Record::Item { item })
                .into_iter()
                .collect();
            direct.journal(&friend, entry, &records);
            node_events::remove_items(&self.inner, &friend, entry, sent, copying, &[item]);
        }
        flush(&self.inner, friend).await;
        self.inner.emit(CoreEvent::DirectChanged { friend });
        Ok(())
    }

    /// Deletes a chat that can only be read, as after the two stopped being friends: its
    /// messages and files, here only.
    pub async fn delete_direct_chat(&self, friend: DevicePublicKey) -> Result<()> {
        let direct = &self.inner.direct;
        let removed = {
            let mut chats = direct.lock();
            let entry = chats.chats.get(&friend).context("no such chat")?;
            ensure!(
                entry.ended_ms.is_some(),
                "only a chat with someone who is no longer a friend can be deleted"
            );
            if let Some(group) = entry.group_id() {
                self.inner.shared.clear_group(group);
                chats.by_group.remove(&group);
            }
            chats.chats.remove(&friend);
            chats.connected.remove(&friend);
            // After what was asked for before, so nothing of the chat is written again.
            let store = direct.store.clone();
            direct.writer.then(move || store.remove_chat(&friend))
        };
        let removed = removed.await;
        self.inner.emit(CoreEvent::DirectChanged { friend });
        removed?
    }

    /// Copies an attachment kept here into `dir`, under its own name made safe (as room
    /// downloads are, see [`crate::saved_name`]), and returns where it went. The copy (of up
    /// to the whole room for direct messages, opened as it goes when sealed) is made off the
    /// core's own threads, which also keep the connections and calls going.
    pub async fn save_direct_file(
        &self,
        friend: DevicePublicKey,
        file: FileId,
        dir: &Path,
    ) -> Result<PathBuf> {
        let attachment = self.kept_attachment(friend, file)?;
        // The copy leaves the disk the room the core's own files need, as a room download
        // into the same folder does.
        let room = crate::shares::hold_disk(
            &self.inner,
            attachment.size,
            dir,
            "not enough free space for this file",
        )?;
        let (inner, dir) = (self.inner.clone(), dir.to_path_buf());
        tokio::task::spawn_blocking(move || {
            let _room = room;
            let (mut kept, _) = inner
                .direct
                .store
                .open_file(&friend, &attachment)
                .with_context(|| format!("cannot save {}", attachment.name))?;
            crate::downloads::save_received(&mut kept, &dir, &attachment.name)
                .with_context(|| format!("cannot save {}", attachment.name))
        })
        .await?
    }

    /// An attachment kept here, read whole into memory (for a picture on the screen), if it
    /// is at most `max_bytes`.
    pub async fn direct_file_bytes(
        &self,
        friend: DevicePublicKey,
        file: FileId,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        let attachment = self.kept_attachment(friend, file)?;
        ensure!(attachment.size <= max_bytes, "too big to show");
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let (mut kept, size) = inner.direct.store.open_file(&friend, &attachment)?;
            ensure!(size <= max_bytes, "too big to show");
            let mut bytes = Vec::with_capacity(size as usize);
            std::io::Read::read_to_end(&mut kept, &mut bytes)?;
            Ok(bytes)
        })
        .await?
    }

    /// Where an attachment kept here can be played from by the system's player: its own file,
    /// or, when it is sealed, a plain copy for this player alone, which goes with
    /// [`Self::forget_direct_file_copy`] and at the next start. The copy leaves the disk the
    /// room the core's own files need, as a download does.
    pub async fn direct_file_to_play(
        &self,
        friend: DevicePublicKey,
        file: FileId,
    ) -> Result<PathBuf> {
        let attachment = self.kept_attachment(friend, file)?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            inner
                .direct
                .store
                .open_to_play_holding(&friend, &attachment, |size, dir| {
                    crate::shares::hold_disk(
                        &inner,
                        size,
                        dir,
                        "not enough free space for this file",
                    )
                })
        })
        .await?
    }

    /// Whether an attachment of the chat with `friend` is kept here: no longer once its
    /// message is deleted or ran out, or its file was removed.
    pub fn direct_file_kept(&self, friend: DevicePublicKey, file: FileId) -> bool {
        self.kept_attachment(friend, file).is_ok()
    }

    /// Removes the plain copy made to play an attachment at `copy`, once its player let it
    /// go; any other path is left alone.
    pub fn forget_direct_file_copy(&self, copy: &Path) {
        self.inner.direct.store.forget_copy(copy);
    }

    fn kept_attachment(&self, friend: DevicePublicKey, file: FileId) -> Result<Attachment> {
        let chats = self.inner.direct.lock();
        let entry = chats.chats.get(&friend).context("no such chat")?;
        if entry.chat.is_away() {
            // Not held, the chat is as its summary says, which names every file kept here.
            let names = entry
                .chat
                .summary
                .here
                .iter()
                .filter(|n| n.id == file)
                .count();
            if names == 0 {
                bail!("that file is not on this computer");
            }
            // Read back from the end of the journal to the first message with the file. Under
            // several names, the chat's first message with it gives it, as below: read back
            // to the start. What it opens counts against what the chat's views may open
            // ([`AWAY_RECORDS`]); past it, the chat is read whole below and held.
            let mut kept = None;
            let mut budget = entry.chat.budget.get();
            let read = self
                .inner
                .direct
                .store
                .scan_back_within(&friend, &mut budget, |item| {
                    if let Some(f) = item
                        .files()
                        .iter()
                        .find(|f| f.id == file && f.local == Local::Here)
                    {
                        kept = Some(f.clone());
                    }
                    names > 1 || kept.is_none()
                });
            entry.chat.budget.set(budget);
            match read {
                Ok(_) => return kept.context("that file is not on this computer"),
                // Read whole below, which keeps what can be kept.
                Err(e) => tracing::debug!("a chat is read whole for a file: {e:#}"),
            }
        }
        entry
            .chat
            .items()
            .iter()
            .flat_map(Item::files)
            .find(|f| f.id == file && f.local == Local::Here)
            .cloned()
            .context("that file is not on this computer")
    }

    /// What direct messages take here, in all and by chat, and the settings.
    pub async fn direct_storage(&self) -> Result<StorageView> {
        let book = self.inner.node.friends().await?;
        let chats = self.inner.direct.lock();
        let mut total = Usage::default();
        let mut by_chat = Vec::new();
        for (friend, entry) in &chats.chats {
            if entry.is_empty() {
                continue;
            }
            let mut usage = entry.usage();
            usage.messages = self.inner.direct.store.journal_bytes(friend);
            total.add(&usage);
            by_chat.push((chat_person(friend, entry, book.as_ref()), usage));
        }
        by_chat.sort_by_key(|(_, u)| std::cmp::Reverse(u.attachments()));
        Ok(StorageView {
            total,
            chats: by_chat,
            settings: chats.settings.clone(),
        })
    }

    /// Removes at once what ran out by `now_ms`, and waits until the chats are written
    /// without it; the core also does it by itself every few seconds.
    pub async fn expire_direct(&self, now_ms: u64) {
        expire(&self.inner, now_ms);
        let _ = self.inner.direct.written().await;
    }

    pub fn direct_settings(&self) -> Settings {
        self.inner.direct.lock().settings.clone()
    }

    /// Changes the settings of direct messages; a smaller room frees space at once.
    pub fn set_direct_settings(&self, settings: Settings) -> Result<()> {
        ensure!(
            LIMITS.contains(&settings.limit),
            "that is not one of the sizes"
        );
        ensure!(
            valid_timer(settings.timer_ms),
            "that is not one of the timers"
        );
        self.inner.direct.store.save_settings(&settings)?;
        self.inner.direct.lock().settings = settings;
        free_space(&self.inner, None, None);
        Ok(())
    }
}

impl Inner {
    /// Refuses what has to reach `friend` unless both show as online now: nothing new waits
    /// for a friend who is away, or goes from a device that appears offline.
    fn ensure_both_online(&self, friend: &DevicePublicKey, name: &str) -> Result<()> {
        let state = self.lock();
        ensure!(
            !state.appear_offline,
            "you appear offline; go online to write"
        );
        ensure!(
            state.friends_online.contains_key(friend) && !state.hidden.contains(friend),
            "{name} is offline; you can write when you are both online"
        );
        Ok(())
    }

    /// Friends that show as online now: connected, and not appearing offline.
    fn shown_online(&self) -> HashSet<DevicePublicKey> {
        let state = self.lock();
        state
            .friends_online
            .keys()
            .filter(|d| !state.hidden.contains(*d))
            .copied()
            .collect()
    }

    /// Friends that show as online now and are away from their computers.
    fn shown_away(&self) -> HashSet<DevicePublicKey> {
        let state = self.lock();
        state
            .friends_online
            .keys()
            .filter(|d| state.shows_away(d, state.friend_rooms.contains_key(*d)))
            .copied()
            .collect()
    }
}

/// Notes in the chat with `friend` that a call the two were in ended, as a line kept on this
/// device only (each device notes the call as it saw it): this device started it (`mine`),
/// the friend did, or `starter` names who did. It lasts as the chat's messages do. Nothing
/// is noted with someone who is not a friend.
pub(crate) fn note_call(
    inner: &Inner,
    book: &FriendBook,
    friend: DevicePublicKey,
    mine: bool,
    starter: Option<String>,
    lasted_ms: u64,
) {
    let Some(profile) = book.friends.get(&friend).map(|f| &f.profile) else {
        return;
    };
    let Ok(id) = new_id() else {
        return;
    };
    let now = now_ms();
    {
        let direct = &inner.direct;
        let mut chats = direct.lock();
        let entry = chats.chats.entry(friend).or_default();
        if entry.ended_ms.is_some() {
            return;
        }
        if entry.profile.is_none() {
            entry.profile = Some(profile.clone());
            save_profile(direct, &friend, profile);
        }
        let item = Item {
            id,
            mine,
            sent_ms: now,
            got_ms: now,
            seq: 0,
            at_ms: 0,
            body: Body::Call { lasted_ms, starter },
            ttl_ms: entry.chat.timer(),
            delivered: true,
        };
        let records: Vec<Record> = entry
            .chat
            .add(item)
            .map(|item| Record::Item { item })
            .into_iter()
            .collect();
        direct.journal(&friend, entry, &records);
    }
    inner.emit(CoreEvent::DirectChanged { friend });
}

/// The friend of a chat as the chat shows it: from the friends' list, or as last known.
fn chat_person(friend: &DevicePublicKey, entry: &Entry, book: Option<&FriendBook>) -> Person {
    if let Some(f) = book.and_then(|b| b.friends.get(friend)) {
        return person_of(&f.profile);
    }
    match &entry.profile {
        Some(profile) => person_of(profile),
        None => person(*friend, &friend.short_fingerprint()),
    }
}

impl Chats {
    /// Writes again the journals of the chats with charges of attachments that came by
    /// themselves more than two days before `now`, without any older than a day: when and
    /// how big a friend's voice messages and pictures were stays on the disk no longer than
    /// it counts, and a day at most past that. Returns the chats written again.
    fn forget_old_charges(&self, now: u64) -> Vec<DevicePublicKey> {
        let mut chats = self.lock();
        let mut written = Vec::new();
        for (friend, entry) in chats.chats.iter_mut() {
            // Read only when it holds such a charge.
            if entry
                .oldest_charge()
                .is_some_and(|at| at.saturating_add(2 * model::DAY_MS) <= now)
            {
                entry.chat.prune_charges(now);
                self.rewrite(friend, entry, |_| {});
                written.push(*friend);
            }
        }
        written
    }

    /// Removes attachments kept here: their files, and they are no longer served. The
    /// messages stay, saying where each went.
    fn remove_files(
        &self,
        shared: &SharedFiles,
        copying: &mut InUse,
        friend: &DevicePublicKey,
        entry: &mut Entry,
        files: &[Attachment],
    ) {
        let mut records = Vec::new();
        let mut done = HashSet::new();
        for file in files {
            if !done.insert(file.id) {
                continue;
            }
            entry.chat.set_local(&file.id, Local::Removed);
            let names = entry.chat.names_of(&file.id);
            copying.remove(
                &self.store,
                friend,
                &file.id,
                names.iter().map(String::as_str),
            );
            if let Some(group) = entry.group_id() {
                shared.remove(group, file.id);
            }
            records.push(Record::File {
                file: file.id,
                local: Local::Removed,
            });
        }
        self.journal(friend, entry, &records);
    }

    /// Removes the oldest attachments until what is kept fits the room set for them, as
    /// [`model::to_free`] chooses; `keep` (one that just came, or is being sent) stays, and
    /// with `only` none but that chat's go. Returns the chats changed.
    fn free_space(
        &self,
        shared: &SharedFiles,
        keep: Option<(&DevicePublicKey, &FileId)>,
        only: Option<&DevicePublicKey>,
    ) -> HashSet<DevicePublicKey> {
        let mut chats = self.lock();
        let mut changed = HashSet::new();
        let Some(limit) = chats.settings.limit else {
            return changed;
        };
        // What fits needs no chat read; what does not is chosen from every chat read whole.
        let takes = chats
            .chats
            .iter()
            .map(|(f, e)| {
                e.usage()
                    .attachments()
                    .saturating_add(self.store.journal_bytes(f))
            })
            .fold(0, u64::saturating_add);
        if takes <= limit {
            return changed;
        }
        let list: Vec<(DevicePublicKey, &Chat, u64)> = chats
            .chats
            .iter()
            .map(|(f, e)| (*f, &*e.chat, self.store.journal_bytes(f)))
            .collect();
        let gone = model::to_free(&list, limit, keep, only).unwrap_or_default();
        let ChatsState {
            chats: entries,
            copying,
            ..
        } = &mut *chats;
        for (friend, file) in gone {
            // A file a send uses stays: it is about to be the send's, newest of all.
            if copying.uses(&friend, &file) {
                continue;
            }
            let Some(entry) = entries.get_mut(&friend) else {
                continue;
            };
            let attachment = entry
                .chat
                .items()
                .iter()
                .flat_map(Item::files)
                .find(|f| f.id == file)
                .cloned();
            if let Some(attachment) = attachment {
                tracing::info!("an old attachment was removed here to free space");
                self.remove_files(shared, copying, &friend, entry, &[attachment]);
                changed.insert(friend);
            }
        }
        changed
    }
}

/// Frees space as [`Chats::free_space`] does (from chat `only` alone, when given), and
/// tells the screens.
fn free_space(
    inner: &Inner,
    keep: Option<(&DevicePublicKey, &FileId)>,
    only: Option<&DevicePublicKey>,
) {
    for friend in inner.direct.free_space(&inner.shared, keep, only) {
        inner.emit(CoreEvent::DirectChanged { friend });
    }
}

/// Makes the chat's group if it has none (this device writes first) and runs it.
async fn ensure_group(inner: &Arc<Inner>, friend: DevicePublicKey, name: &str) -> Result<()> {
    if inner
        .direct
        .lock()
        .chats
        .get(&friend)
        .is_some_and(|e| e.group.is_some())
    {
        return Ok(());
    }
    let identity = &inner.identity;
    let now = now_ms();
    let mut log = GroupLog::create(identity, "Direct", now)?;
    let shown: String = name
        .chars()
        .take(fogata_state::MAX_MEMBER_NAME_CHARS)
        .collect();
    log.add(identity, friend, &shown, now)?;
    take_group(inner, friend, log, true).await;
    Ok(())
}

/// Makes `log` the chat's group: kept, its files served under it, and run by the node. Two
/// made at once settle on the one with the lowest id, and one made here (`made_here`) gives
/// way to any the chat took from the friend meanwhile.
async fn take_group(inner: &Arc<Inner>, friend: DevicePublicKey, log: GroupLog, made_here: bool) {
    let group = log.group_id();
    let old = {
        let mut chats = inner.direct.lock();
        let entry = chats.chats.entry(friend).or_default();
        if entry
            .group_id()
            .is_some_and(|ours| made_here || ours.as_bytes() < group.as_bytes())
        {
            return;
        }
        let old = entry.group.replace(log.clone());
        // What is kept here, from what is known of the chat: none is read for it.
        for file in &entry.summary().here {
            inner
                .direct
                .share_named(&inner.shared, group, &friend, &file.id, &file.name);
        }
        save_group(&inner.direct, &friend, &log);
        let old = old.map(|o| o.group_id()).filter(|o| *o != group);
        if let Some(old) = old {
            chats.by_group.remove(&old);
            chats.connected.remove(&friend);
        }
        chats.by_group.insert(group, friend);
        old
    };
    if let Some(old) = old {
        inner.shared.clear_group(old);
        let _ = inner.node.drop_group(old).await;
    }
    if let Err(e) = inner.node.add_direct(log).await {
        tracing::warn!("cannot run a chat's group: {e}");
    }
}

/// Whether the friend's device, connected now, takes pins: it says so when it connects, or
/// it sent or confirmed one.
async fn takes_pins(inner: &Inner, friend: DevicePublicKey) -> bool {
    if inner.direct.lock().takes_pins.contains(&friend) {
        return true;
    }
    let Ok(Some(peer)) = inner.node.member_peer(friend).await else {
        return false;
    };
    inner.node.advertises(&peer, &PINS_PROTOCOL) || inner.node.advertises(&peer, &TYPING_PROTOCOL)
}

/// Whether the friend's device, connected now, takes deletions for both: it says so when it
/// connects, or it sent or confirmed one.
async fn takes_unsends(inner: &Inner, friend: DevicePublicKey) -> bool {
    if inner.direct.lock().takes_unsends.contains(&friend) {
        return true;
    }
    let Ok(Some(peer)) = inner.node.member_peer(friend).await else {
        return false;
    };
    inner.node.advertises(&peer, &UNSEND_PROTOCOL)
}

/// What the friend's device takes of what not every copy reads.
#[derive(Clone, Copy)]
struct Takes {
    pins: bool,
    unsends: bool,
}

/// This device's items to send the friend now: not confirmed, and pins and deletions for
/// both only if the friend's device takes them; none while all of them were sent a moment
/// ago. Once one is due, those
/// sent a moment ago go again with it, in order: one may have gone into a connection that
/// was already gone (this device asleep, say), and an item must not reach the friend before
/// those written before it.
fn due<'a>(
    chat: &'a Chat,
    sent: &HashMap<ItemId, Instant>,
    now: Instant,
    takes: Takes,
) -> Vec<&'a Item> {
    let waiting: Vec<&Item> = chat
        .waiting()
        .filter(|i| takes.pins || i.pin_target().is_none())
        .filter(|i| takes.unsends || i.unsend_target().is_none())
        .collect();
    let any_due = waiting
        .iter()
        .any(|i| sent.get(&i.id).is_none_or(|at| now - *at >= RESEND_AFTER));
    if any_due { waiting } else { Vec::new() }
}

/// Sends the friend this device's messages it has not confirmed yet, if the chat's group is
/// connected; one sent a moment ago waits for its receipt a little longer. Pins wait while
/// the friend's device does not take them, and go once it does.
async fn flush(inner: &Arc<Inner>, friend: DevicePublicKey) {
    // Appearing offline, nothing goes: a friend would see this device online by what it gets.
    // It all goes again once this device shows ([`Core::set_hidden`]).
    if inner.lock().appear_offline {
        return;
    }
    let _sending = inner.direct.sending.lock().await;
    let takes = Takes {
        pins: takes_pins(inner, friend).await,
        unsends: takes_unsends(inner, friend).await,
    };
    let (group, payloads, asked) = {
        let mut chats = inner.direct.lock();
        if !chats.connected.contains(&friend) {
            return;
        }
        let ChatsState {
            chats: entries,
            sent,
            ..
        } = &mut *chats;
        let Some(entry) = entries.get(&friend) else {
            return;
        };
        let Some(group) = entry.group_id() else {
            return;
        };
        // Nothing waits: the chat need not be read.
        if !entry.waits() {
            return;
        }
        let now = Instant::now();
        let due = due(&entry.chat, sent, now, takes);
        for item in &due {
            sent.insert(item.id, now);
        }
        if !takes.unsends && entry.chat.waiting().any(|i| i.unsend_target().is_some()) {
            tracing::debug!("deletions wait for a copy of the friend's that takes them");
        }
        if !takes.pins {
            let held = entry
                .chat
                .waiting()
                .filter(|i| i.pin_target().is_some())
                .count();
            if held > 0 {
                tracing::debug!(held, "pins wait for a copy of the friend's that takes them");
            }
        }
        let pins = due.iter().filter(|i| i.pin_target().is_some()).count();
        if !due.is_empty() {
            tracing::debug!(items = due.len(), pins, "direct items sent");
        }
        let payloads: Vec<(ItemId, Vec<u8>)> = due
            .into_iter()
            .filter_map(|item| Some((item.id, payload(item)?.encode())))
            .collect();
        (group, payloads, inner.direct.asked())
    };
    if payloads.is_empty() {
        return;
    }
    // Only what is on the disk goes: the records of these items were asked for before
    // they were taken. One whose record could not be written is no longer in the chat.
    if inner.direct.written_up_to(asked).await.is_err() {
        return;
    }
    let payloads: Vec<Vec<u8>> = {
        let chats = inner.direct.lock();
        let Some(entry) = chats.chats.get(&friend) else {
            return;
        };
        payloads
            .into_iter()
            .filter(|(id, _)| entry.chat.contains(id))
            .map(|(_, payload)| payload)
            .collect()
    };
    for batch in payloads.chunks(BATCH) {
        match inner.node.send_direct(group, friend, batch.to_vec()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::debug!("direct messages not sent now: {e}");
                return;
            }
            Err(_) => return,
        }
    }
}

/// `fetching`, given up past `limit`; `coming` hears of the bytes as they come.
async fn within<T>(
    limit: Limit,
    coming: &Coming,
    fetching: impl std::future::Future<Output = Result<T, files::FileError>>,
) -> Result<T, String> {
    let quiet = match limit {
        Limit::Total(limit) => {
            return match tokio::time::timeout(limit, fetching).await {
                Ok(fetched) => fetched.map_err(|e| e.to_string()),
                Err(_) => Err(format!(
                    "it took more than {} seconds to come",
                    limit.as_secs()
                )),
            };
        }
        Limit::Quiet(quiet) => quiet,
    };
    let mut fetching = std::pin::pin!(fetching);
    loop {
        tokio::select! {
            fetched = &mut fetching => return fetched.map_err(|e| e.to_string()),
            () = tokio::time::sleep_until(coming.last() + quiet) => {
                if coming.last() + quiet <= tokio::time::Instant::now() {
                    return Err(format!(
                        "nothing of it came for {} seconds",
                        quiet.as_secs()
                    ));
                }
            }
        }
    }
}

impl Chats {
    /// Whether attachments kept from before the data folder was sealed are still plain:
    /// being sealed in the background (`seal_files` in node_events.rs), or left so by a start
    /// that could not.
    pub(crate) fn holds_plain_files(&self) -> bool {
        self.store.holds_plain_file()
    }
}

#[cfg(test)]
mod tests {
    use fogata_proto::{DirectFile, WireVideo};

    use super::*;
    use super::{
        fetch::journals,
        model::{Charge, Pool},
    };

    #[test]
    fn kinds_come_from_the_name_or_a_video_preview() {
        assert_eq!(file_kind("lake.JPG", false), FileKind::Picture);
        assert_eq!(file_kind("weekend.mp4", false), FileKind::Video);
        assert_eq!(file_kind("clip.bin", true), FileKind::Video);
        assert_eq!(file_kind("budget.pdf", false), FileKind::File);
        assert_eq!(file_kind("no-extension", false), FileKind::File);
    }

    #[test]
    fn names_that_travel_are_made_safe() {
        assert_eq!(clean_file_name(Path::new("/tmp/a\nb.txt")), "ab.txt");
        assert_eq!(
            clean_file_name(Path::new("photo\u{202E}gnp.exe")),
            "photognp.exe"
        );
        assert_eq!(clean_file_name(Path::new("/")), "file");
        assert_eq!(clean_file_name(Path::new("/tmp/\u{3164}\u{2800}")), "file");
        assert_eq!(
            clean_file_name(Path::new("lake\u{3164}\u{3164}.jpg\u{3164}")),
            "lake .jpg"
        );
        // At most 255 bytes, never cut inside a character.
        let long = clean_file_name(Path::new(&"\u{1F600}".repeat(100)));
        assert_eq!(long.len(), 252);
        assert_eq!(long.chars().count(), 63);
    }

    #[test]
    fn what_shows_as_a_picture_or_a_video_goes_by_its_name_too() {
        use DirectFileKind as Sent;
        assert_eq!(received_kind(Sent::Picture, "lake.JPG"), FileKind::Picture);
        assert_eq!(received_kind(Sent::Video, "weekend.mp4"), FileKind::Video);
        assert_eq!(received_kind(Sent::Video, "weekend.m3u8"), FileKind::File);
        assert_eq!(received_kind(Sent::Picture, "setup.exe"), FileKind::File);
        assert_eq!(received_kind(Sent::Picture, "weekend.mp4"), FileKind::File);
        assert_eq!(received_kind(Sent::File, "lake.jpg"), FileKind::File);
        let sent = DirectPayload::Message {
            id: [1; 16],
            sent_ms: 5,
            text: String::new(),
            files: vec![DirectFile {
                id: [2; 32],
                name: "setup.exe".into(),
                size: 10,
                kind: DirectFileKind::Picture,
                video: None,
                voice: None,
            }],
            ttl_ms: 0,
        };
        assert_eq!(received(sent, 1).unwrap().files()[0].kind, FileKind::File);
    }

    #[test]
    fn a_timer_or_a_pin_dated_far_ahead_is_not_kept() {
        let now = 1_000_000;
        let timer = |sent_ms| DirectPayload::Timer {
            id: [3; 16],
            sent_ms,
            ms: model::DAY_MS,
        };
        let pin = |sent_ms| DirectPayload::Pin {
            id: [4; 16],
            sent_ms,
            target: [1; 16],
            pinned: true,
        };
        for far in [u64::MAX, now + MAX_AHEAD_MS + 1] {
            assert!(received(timer(far), now).is_none());
            assert!(received(pin(far), now).is_none());
        }
        // A clock some hours ahead is still taken as it is.
        let ahead = now + 3 * 3600 * 1000;
        assert_eq!(received(timer(ahead), now).unwrap().sent_ms, ahead);
        assert_eq!(received(pin(ahead), now).unwrap().sent_ms, ahead);
    }

    #[test]
    fn only_a_video_keeps_its_first_picture() {
        let sent = |kind, name: &str| DirectPayload::Message {
            id: [1; 16],
            sent_ms: 5,
            text: String::new(),
            files: vec![DirectFile {
                id: [2; 32],
                name: name.into(),
                size: 10,
                kind,
                video: Some(WireVideo {
                    thumb: vec![7; 1000],
                    width: 4,
                    height: 3,
                    duration_ms: 9,
                }),
                voice: None,
            }],
            ttl_ms: 0,
        };
        let kept = |kind, name| received(sent(kind, name), 1).unwrap().files()[0].clone();
        assert!(kept(DirectFileKind::Video, "weekend.mp4").video.is_some());
        for (kind, name) in [
            (DirectFileKind::File, "notes.txt"),
            (DirectFileKind::Picture, "lake.jpg"),
            (DirectFileKind::Video, "weekend.m3u8"),
        ] {
            assert!(kept(kind, name).video.is_none(), "{name}");
        }
    }

    #[test]
    fn a_friends_items_take_a_bounded_room_in_all() {
        let item = |n: u32, text: String| Item {
            id: {
                let mut id = [0; 16];
                id[..4].copy_from_slice(&n.to_be_bytes());
                id
            },
            mine: false,
            sent_ms: u64::from(n),
            got_ms: u64::from(n),
            seq: 0,
            at_ms: 0,
            body: Body::Message {
                text,
                files: vec![],
            },
            ttl_ms: 0,
            delivered: true,
        };
        // A chat holding nearly all the room: the next item waits, whatever the day.
        let mut chat = Chat::default();
        let big = "x".repeat(4 << 20);
        let mut n = 0;
        while chat.theirs() + item(n, big.clone()).weight() <= RECORDS_MAX_BYTES {
            chat.add(item(n, big.clone()));
            n += 1;
        }
        let now = 100 * model::DAY_MS;
        let mut taken = Taken::default();
        assert!(!room_for(&chat, &mut taken, now, &item(n, big.clone())));
        assert_eq!(taken.bytes, 0, "an item that waits is not counted");
        // Small ones still fit, up to the room in all.
        assert!(room_for(&chat, &mut taken, now, &item(n, "hi".into())));
        // Items gone make room again; this device's own do not count.
        let gone = chat.remove(&[item(0, String::new()).id]);
        assert_eq!(gone.len(), 1);
        assert!(room_for(&chat, &mut taken, now, &item(n, big.clone())));
        let mut mine = item(n + 1, big.clone());
        mine.mine = true;
        let before = chat.theirs();
        chat.add(mine);
        assert_eq!(chat.theirs(), before);
        // A weight is about what a record takes.
        let one = item(1, "hi Leo".into());
        let record = record_bytes(&one);
        assert!(
            one.weight() >= record / 2 && one.weight() <= record * 2,
            "{record}"
        );
    }

    #[test]
    fn a_friends_items_take_a_bounded_room_a_day() {
        let now = 10 * model::DAY_MS;
        let mut taken = Taken::default();
        let half = RECORDS_DAILY_BYTES / 2;
        assert!(taken.fits(now - model::DAY_MS, half));
        assert!(taken.fits(now - 1000, half));
        // A day after the first, its room is free again.
        assert!(!taken.fits(now - 500, 10));
        assert!(taken.fits(now, half));
        assert!(!taken.fits(now, 1));
        // What a chat holds counts once read back: the friend's items of the last day.
        let mut chat = Chat::default();
        let item = |n: u8, got_ms, mine| Item {
            id: [n; 16],
            mine,
            sent_ms: got_ms,
            got_ms,
            seq: 0,
            at_ms: 0,
            body: Body::Message {
                text: "hi".into(),
                files: vec![],
            },
            ttl_ms: 0,
            delivered: true,
        };
        chat.add(item(1, now - model::DAY_MS, false));
        chat.add(item(2, now - 10, false));
        chat.add(item(3, now - 5, true));
        let taken = Taken::of(&chat, now);
        assert_eq!(taken.items.len(), 1);
        assert_eq!(taken.bytes, record_bytes(chat.get(&[2; 16]).unwrap()));
    }

    #[test]
    fn what_comes_from_the_friend_is_checked() {
        let message = |text: &str, name: &str, ttl_ms: u64| DirectPayload::Message {
            id: [1; 16],
            sent_ms: 5,
            text: text.into(),
            files: vec![DirectFile {
                id: [2; 32],
                name: name.into(),
                size: 10,
                kind: DirectFileKind::Picture,
                video: None,
                voice: None,
            }],
            ttl_ms,
        };
        let item = received(message("hi", "lake.jpg", 0), 100).unwrap();
        assert_eq!((item.mine, item.got_ms), (false, 100));
        assert_eq!(item.files()[0].local, Local::Missing);
        assert!(received(message("hi", "photo\u{202E}gnp.exe", 0), 1).is_none());
        assert!(received(message("hi", "../x", 0), 1).is_none());
        assert!(received(message("hi", "\u{3164}\u{FFA0}", 0), 1).is_none());
        let padded = received(message("hi", "\u{2800}lake.jpg\u{3164}", 0), 1).unwrap();
        assert_eq!(padded.files()[0].name, "lake.jpg");
        assert!(received(message("hi", "a.jpg", 5), 1).is_none());
        assert!(received(message(&"x".repeat(MAX_CHAT_CHARS + 1), "a.jpg", 0), 1).is_none());
        let empty = DirectPayload::Message {
            id: [1; 16],
            sent_ms: 5,
            text: "  ".into(),
            files: vec![],
            ttl_ms: 0,
        };
        assert!(received(empty, 1).is_none());
        let odd_timer = DirectPayload::Timer {
            id: [3; 16],
            sent_ms: 1,
            ms: 12,
        };
        assert!(received(odd_timer, 1).is_none());
        // What this device sends reads back as the same item on the other side.
        let mine = Item {
            id: [4; 16],
            mine: true,
            sent_ms: 9,
            got_ms: 9,
            seq: 1,
            at_ms: 9,
            body: Body::Timer { ms: model::DAY_MS },
            ttl_ms: 0,
            delivered: false,
        };
        let back = received(payload(&mine).unwrap(), 20).unwrap();
        assert_eq!((back.id, back.sent_ms, back.body), (mine.id, 9, mine.body));
    }

    /// What every chat's messages take is known without asking the disk, which the chats'
    /// lock is held for: with hundreds of chats, every attachment that comes would otherwise
    /// hold a thread up for as many reads. It follows what is written.
    #[test]
    fn what_messages_take_is_known_without_asking_the_disk() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-sizes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friends: Vec<DevicePublicKey> = (0..50)
            .map(|_| {
                fogata_crypto::DeviceIdentity::generate()
                    .unwrap()
                    .public_key()
            })
            .collect();
        let item = |id: u8| Item {
            id: [id; 16],
            mine: false,
            sent_ms: 100,
            got_ms: 100,
            seq: u64::from(id),
            at_ms: 100,
            body: Body::Message {
                text: format!("message {id}"),
                files: Vec::new(),
            },
            ttl_ms: 0,
            delivered: true,
        };
        for friend in &friends {
            let mut state = chats.lock();
            let entry = state.chats.entry(*friend).or_default();
            let added = entry.chat.add(item(1)).unwrap();
            chats.journal(friend, entry, &[Record::Item { item: added }]);
        }
        chats.settle();
        let on_disk = |friend: &DevicePublicKey| {
            let dir = chats.store.chat_dir(friend);
            ["journal", "pins"]
                .iter()
                .map(|f| std::fs::metadata(dir.join(f)).map_or(0, |m| m.len()))
                .sum::<u64>()
        };
        let read = || {
            chats
                .store
                .sizes_read
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = read();
        let total = journals(&chats.lock(), &chats.store);
        assert_eq!(read(), before, "the disk was asked");
        assert_eq!(total, friends.iter().map(on_disk).sum::<u64>());
        // One chat grows: the total follows.
        {
            let mut state = chats.lock();
            let entry = state.chats.get_mut(&friends[0]).unwrap();
            let added = entry.chat.add(item(2)).unwrap();
            chats.journal(&friends[0], entry, &[Record::Item { item: added }]);
        }
        chats.settle();
        let before = read();
        let total = journals(&chats.lock(), &chats.store);
        assert_eq!(read(), before, "the disk was asked");
        assert_eq!(total, friends.iter().map(on_disk).sum::<u64>());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two friends whose messages take the whole room for direct messages do not push out
    /// what a third chat keeps, nor their own chats' pinned files and the files sent to them:
    /// only the files they sent that are not pinned go.
    #[test]
    fn a_friend_s_messages_do_not_push_out_what_other_chats_keep() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let key = || {
            fogata_crypto::DeviceIdentity::generate()
                .unwrap()
                .public_key()
        };
        let (ana, leo, bea) = (key(), key(), key());
        let file = |id: u8| Attachment {
            id: [id; 32],
            name: format!("photo{id}.jpg"),
            size: 400,
            kind: FileKind::Picture,
            video: None,
            local: Local::Here,
            voice: None,
        };
        let item = |id: u8, mine: bool, body: Body| Item {
            id: [id; 16],
            mine,
            sent_ms: u64::from(id),
            got_ms: u64::from(id),
            seq: u64::from(id),
            at_ms: u64::from(id),
            body,
            ttl_ms: 0,
            delivered: true,
        };
        let with = |id: u8| Body::Message {
            text: String::new(),
            files: vec![file(id)],
        };
        // Each chat: a file the friend sent, one sent to the friend, and a pinned one the
        // friend sent; Ana and Leo write a lot besides.
        for (friend, base, chatty) in [(ana, 10, true), (leo, 20, true), (bea, 30, false)] {
            chats.store.files_dir(&friend).unwrap();
            let mut items = vec![
                item(base, false, with(base)),
                item(base + 1, true, with(base + 1)),
                item(base + 2, false, with(base + 2)),
                item(
                    base + 3,
                    true,
                    Body::Pin {
                        target: [base + 2; 16],
                        pinned: true,
                    },
                ),
            ];
            if chatty {
                let text = "messages ".repeat(3_000);
                let files = Vec::new();
                items.push(item(base + 4, false, Body::Message { text, files }));
            }
            let mut state = chats.lock();
            let entry = state.chats.entry(friend).or_default();
            let mut records = Vec::new();
            for item in items {
                for f in item.files() {
                    std::fs::write(chats.store.file_path(&friend, f), [0; 400]).unwrap();
                }
                entry.chat.insert(item.clone());
                records.push(Record::Item { item });
            }
            chats.journal(&friend, entry, &records);
        }
        chats.settle();
        let [of_ana, of_leo] = [ana, leo].map(|f| chats.store.journal_bytes(&f));
        // Each of the two takes more than half the room with its messages alone.
        let limit = of_ana.min(of_leo) * 2 - 2;
        chats.lock().settings.limit = Some(limit);
        chats.free_space(&SharedFiles::default(), None, None);
        chats.settle();
        let here =
            |friend: &DevicePublicKey, id: u8| chats.store.file_path(friend, &file(id)).exists();
        assert!(!here(&ana, 10) && !here(&leo, 20), "what they sent goes");
        assert!(
            here(&ana, 11) && here(&ana, 12),
            "Ana's chat keeps the rest"
        );
        assert!(
            here(&leo, 21) && here(&leo, 22),
            "Leo's chat keeps the rest"
        );
        assert!(
            here(&bea, 30) && here(&bea, 31) && here(&bea, 32),
            "Bea's chat keeps all"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn space_goes_from_the_oldest_attachments_on_disk_too() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-space-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let file = |id: u8| Attachment {
            id: [id; 32],
            name: format!("photo{id}.jpg"),
            size: 400,
            kind: FileKind::Picture,
            video: None,
            local: Local::Here,
            voice: None,
        };
        let item = |id: u8, at: u64| Item {
            id: [id; 16],
            mine: false,
            sent_ms: at,
            got_ms: at,
            seq: u64::from(id),
            at_ms: at,
            body: Body::Message {
                text: String::new(),
                files: vec![file(id)],
            },
            ttl_ms: 0,
            delivered: true,
        };
        chats.store.files_dir(&friend).unwrap();
        {
            let mut state = chats.lock();
            let entry = state.chats.entry(friend).or_default();
            let mut records = Vec::new();
            // The newest first: the order they arrived in does not count, their time does.
            for (id, at) in [(3, 300), (1, 100), (2, 200)] {
                std::fs::write(chats.store.file_path(&friend, &file(id)), [id; 400]).unwrap();
                entry.chat.insert(item(id, at));
                records.push(Record::Item { item: item(id, at) });
            }
            chats.journal(&friend, entry, &records);
        }
        // The messages count against the room too, and stay.
        chats.settle();
        let messages = chats.store.journal_bytes(&friend);
        assert!(messages > 0);
        chats.lock().settings.limit = Some(900 + messages);
        let shared = SharedFiles::default();
        // What just came stays even when it is the oldest.
        let changed = chats.free_space(&shared, Some((&friend, &[1; 32])), None);
        assert_eq!(changed.into_iter().collect::<Vec<_>>(), [friend]);
        let gone = |id: u8| !chats.store.file_path(&friend, &file(id)).exists();
        assert!(!gone(1) && gone(2) && !gone(3));
        // Then the oldest goes first.
        chats.settle();
        let messages = chats.store.journal_bytes(&friend);
        chats.lock().settings.limit = Some(500 + messages);
        chats.free_space(&shared, None, None);
        assert!(gone(1) && gone(2) && !gone(3));
        // Without room for more than the messages, every attachment goes; they stay.
        chats.settle();
        chats.lock().settings.limit = Some(chats.store.journal_bytes(&friend));
        chats.free_space(&shared, None, None);
        assert!(gone(3));
        // The messages stay, and say so after a restart as well.
        chats.settle();
        let again = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let state = again.lock();
        let kept = &state.chats[&friend].chat;
        assert_eq!(kept.items().len(), 3);
        let local: Vec<Local> = kept.items().iter().map(|i| i.files()[0].local).collect();
        assert_eq!(local, [Local::Removed; 3]);
        drop(state);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Past the few chats used last, a chat's items are let go of; what runs over every chat
    /// then reads none (what each holds, waits, takes, when something in it goes), and one
    /// is read again, as written, only when something needs its items: a copy of an item
    /// sent again is still known, and room to free is chosen from every chat, read for it.
    #[test]
    fn chats_let_go_of_are_read_again_only_when_needed() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("fogata-direct-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friends: Vec<DevicePublicKey> = (0..6)
            .map(|_| {
                fogata_crypto::DeviceIdentity::generate()
                    .unwrap()
                    .public_key()
            })
            .collect();
        let now = now_ms();
        let file = |n: u8| Attachment {
            id: [n; 32],
            name: format!("photo{n}.jpg"),
            size: 400,
            kind: FileKind::Picture,
            video: None,
            local: Local::Here,
            voice: None,
        };
        {
            let mut state = chats.lock();
            for (n, friend) in (1u8..).zip(&friends) {
                chats.store.files_dir(friend).unwrap();
                std::fs::write(chats.store.file_path(friend, &file(n)), [n; 400]).unwrap();
                let entry = state.chats.entry(*friend).or_default();
                let added = entry
                    .chat
                    .add(Item {
                        id: [n; 16],
                        mine: true,
                        sent_ms: now,
                        got_ms: now,
                        seq: 0,
                        at_ms: 0,
                        body: Body::Message {
                            text: format!("message {n}"),
                            files: vec![file(n)],
                        },
                        // The first chat's goes in an hour.
                        ttl_ms: if n == 1 { 3_600_000 } else { 0 },
                        delivered: true,
                    })
                    .unwrap();
                chats.journal(friend, entry, &[Record::Item { item: added }]);
            }
        }
        chats.settle();
        chats.trim();
        let held = || {
            chats
                .lock()
                .chats
                .values()
                .filter(|e| e.held().is_some())
                .count()
        };
        assert_eq!(held(), CHATS_HELD);
        let loads = || chats.store.loads.load(Relaxed);
        let before = loads();
        {
            let state = chats.lock();
            for (n, friend) in (1u8..).zip(&friends) {
                let entry = &state.chats[friend];
                assert!(!entry.is_empty() && !entry.waits());
                assert_eq!(entry.usage().pictures, 400);
                let due = (n == 1).then_some(now + 3_600_000);
                assert_eq!(entry.due_ms(), due);
                assert_eq!(entry.summary().last.as_ref().map(|i| i.id), Some([n; 16]));
            }
        }
        assert!(chats.forget_old_charges(now).is_empty());
        let shared = SharedFiles::default();
        chats.lock().settings.limit = Some(1 << 30);
        assert!(chats.free_space(&shared, None, None).is_empty());
        assert_eq!(loads(), before, "a chat was read for what its summary says");
        // A chat let go of reads again as it was: an item sent again is not kept twice.
        let away = *friends
            .iter()
            .find(|f| chats.lock().chats[*f].held().is_none())
            .unwrap();
        {
            let mut state = chats.lock();
            let entry = state.chats.get_mut(&away).unwrap();
            assert_eq!(entry.chat.items().len(), 1);
            let again = entry.chat.items()[0].clone();
            assert!(!entry.chat.insert(again));
        }
        assert_eq!(loads(), before + 1);
        // Past the room, the oldest attachment of all goes, every chat read to choose it
        // (the messages past it take nothing this device sent).
        chats.lock().settings.limit = Some(5 * 400);
        let changed = chats.free_space(&shared, None, None);
        assert_eq!(changed.into_iter().collect::<Vec<_>>(), [friends[0]]);
        assert!(!chats.store.file_path(&friends[0], &file(1)).exists());
        chats.settle();
        chats.trim();
        assert_eq!(held(), CHATS_HELD);
        // A start reads no chat: each is taken from its summary, and read when needed, as
        // it was written.
        let again = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        assert_eq!(again.store.loads.load(Relaxed), 0);
        let state = again.lock();
        for (n, friend) in (1u8..).zip(&friends) {
            assert_eq!(
                state.chats[friend].usage().pictures,
                if n == 1 { 0 } else { 400 }
            );
            let local = state.chats[friend].chat.items()[0].files()[0].local;
            assert_eq!(local, if n == 1 { Local::Removed } else { Local::Here });
        }
        drop(state);
        drop(again);
        // A folder from before summaries reads every chat once, and keeps their summaries.
        for friend in &friends {
            std::fs::remove_file(chats.store.chat_dir(friend).join("summary")).unwrap();
        }
        let first = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        assert_eq!(first.store.loads.load(Relaxed), friends.len());
        assert!(
            first
                .lock()
                .chats
                .values()
                .filter(|e| e.held().is_some())
                .count()
                <= CHATS_HELD
        );
        let then = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        assert_eq!(then.store.loads.load(Relaxed), 0);
        assert_eq!(then.lock().chats.len(), friends.len());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A message of a chat's `n`th, at `now`.
    fn nth(n: u64, now: u64, files: Vec<Attachment>) -> Item {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&n.to_be_bytes());
        Item {
            id,
            mine: n.is_multiple_of(3),
            sent_ms: now,
            got_ms: now,
            seq: 0,
            at_ms: 0,
            body: Body::Message {
                text: format!("message {n}"),
                files,
            },
            ttl_ms: 0,
            delivered: true,
        }
    }

    /// Writes `items` into the chat with `friend`, as the core adds them.
    fn write(chats: &Chats, friend: &DevicePublicKey, items: impl IntoIterator<Item = Item>) {
        let mut state = chats.lock();
        let entry = state.chats.entry(*friend).or_default();
        let records: Vec<Record> = items
            .into_iter()
            .filter_map(|item| entry.chat.add(item))
            .map(|item| Record::Item { item })
            .collect();
        chats.journal(friend, entry, &records);
    }

    /// A chat whose journal does not read at the start (sealed in a form a newer build
    /// wrote, say) takes no writes in that run: a message written to it must not make the
    /// journal be written again whole with only what came after, which would lose its whole
    /// history with no copy of it.
    #[test]
    fn a_chat_that_does_not_read_at_the_start_is_not_written_over() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = fogata_crypto::at_rest::DataKey::generate().unwrap();
        let chats = Chats::open(&dir, Some(key.clone()), Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let now = now_ms();
        write(
            &chats,
            &friend,
            (0..5).map(|i| nth(i, now - 10 + i, Vec::new())),
        );
        chats.settle();
        let journal = chats.store.chat_dir(&friend).join("journal");
        drop(chats);
        // As a newer build would leave it: sealed in a form not known here.
        let good = std::fs::read(&journal).unwrap();
        let mut bytes = good.clone();
        bytes[fogata_crypto::at_rest::MAGIC.len()] = 99;
        std::fs::write(&journal, &bytes).unwrap();

        let chats = Chats::open(&dir, Some(key.clone()), Arc::new(Writer::start().unwrap()));
        // The first write fails to add to the journal and leaves it lagging; later ones
        // would write it whole.
        for i in 10..15 {
            write(&chats, &friend, [nth(i, now + i, Vec::new())]);
            chats.settle();
        }
        assert!(std::fs::read(&journal).unwrap() == bytes, "written over");
        assert!(chats.store.refuses_writes(&friend));

        // Once it reads again (the disk answered again, say), the next message brings it
        // back: its history, what came meanwhile and the message, held and on the disk.
        std::fs::write(&journal, &good).unwrap();
        write(&chats, &friend, [nth(15, now + 15, Vec::new())]);
        chats.settle();
        assert!(!chats.store.refuses_writes(&friend));
        let held = view(&chats, &friend, Pick::Newest(50)).items;
        assert_eq!(held.len(), 11);
        // In the order they came, after its history (audit 21-Dec, CO202).
        let texts: Vec<String> = {
            let state = chats.lock();
            let chat = &state.chats[&friend].chat;
            let mut items: Vec<&Item> = chat.items().iter().collect();
            items.sort_by_key(|i| i.seq);
            assert!(chat.items().iter().zip(&items).all(|(a, b)| a.id == b.id));
            (items.iter())
                .map(|i| match &i.body {
                    Body::Message { text, .. } => text.clone(),
                    _ => String::new(),
                })
                .collect()
        };
        let expected: Vec<String> = (0..5)
            .chain(10..16)
            .map(|n| format!("message {n}"))
            .collect();
        assert_eq!(texts, expected);
        drop(chats);
        let chats = Chats::open(&dir, Some(key), Arc::new(Writer::start().unwrap()));
        assert_eq!(view(&chats, &friend, Pick::Newest(50)).items.len(), 11);
        drop(chats);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What came to an empty chat that stood in for one that could not be read is worked out
    /// again on that one: the friend's messages after what it holds and not read, one taken
    /// out here not back, one here already once, a pin of nothing gone (audit 21-Dec, CO202).
    #[test]
    fn what_came_to_a_stand_in_is_worked_out_again_on_the_chat() {
        let theirs = |n: u64| Item {
            mine: false,
            ..nth(n, 1_000 + n, Vec::new())
        };
        let mut chat = Chat::default();
        for n in [1, 2, 4, 5] {
            chat.add(theirs(n)).unwrap();
        }
        chat.read_up_to(chat.last_seq());
        let gone = theirs(4).id;
        chat.remove(&[gone]);
        chat.forget([gone]);
        // Numbered from an empty chat.
        let mut stand_in = Chat::default();
        let mut records: Vec<Record> = [4, 5, 7, 8]
            .map(|n| Record::Item {
                item: stand_in.add(theirs(n)).unwrap(),
            })
            .into();
        records.push(Record::Read { seq: 4 });
        let mut ended = None;
        take_apart(&mut chat, &mut ended, records.iter());
        let ids: Vec<ItemId> = chat.items().iter().map(|i| i.id).collect();
        assert_eq!(ids, [1, 2, 5, 7, 8].map(|n| theirs(n).id));
        assert_eq!(chat.unread(), 2);
        // A call noted, or an unpin sent by itself, reads nothing; a pin of nothing goes.
        let of = |n: u64, body: Body| Record::Item {
            item: Item {
                body,
                ..nth(n, 1_900 + n, Vec::new())
            },
        };
        let unpin = |target, pinned| Body::Pin { target, pinned };
        let call = Body::Call {
            lasted_ms: 5,
            starter: None,
        };
        let alone = [
            of(10, call),
            of(11, unpin(theirs(7).id, false)),
            of(12, unpin(theirs(99).id, true)),
        ];
        take_apart(&mut chat, &mut ended, alone.iter());
        assert_eq!(chat.unread(), 2);
        assert!(!chat.contains(&nth(12, 0, Vec::new()).id));
        // One the person wrote reads it all, as writing it does.
        let own = Record::Item {
            item: Chat::default().add(nth(9, 2_000, Vec::new())).unwrap(),
        };
        take_apart(&mut chat, &mut ended, [&own].into_iter());
        assert_eq!(chat.unread(), 0);
    }

    /// A message of this device's own that a chat which could not be read refused is undone,
    /// and stays out of the chat once it reads again.
    #[test]
    fn an_own_message_a_refused_chat_undid_stays_out_once_it_reads() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-undone-{}", std::process::id()));
        let (chats, friend) = long_chat(&dir, None, 5);
        let journal = chats.store.chat_dir(&friend).join("journal");
        let good = std::fs::read(&journal).unwrap();
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();
        assert!(view(&chats, &friend, Pick::Newest(50)).items.is_empty());
        assert!(chats.store.refuses_writes(&friend));
        let now = now_ms();
        let saved = {
            let mut state = chats.lock();
            let entry = state.chats.get_mut(&friend).unwrap();
            let item = entry.chat.add(nth(20, now, Vec::new())).unwrap();
            let id = item.id;
            let undo: Undo = Box::new(move |state: &mut ChatsState| {
                if let Some(entry) = state.chats.get_mut(&friend) {
                    entry.chat.remove(&[id]);
                }
            });
            chats.save(&friend, entry, &[Record::Item { item }], Some(undo))
        };
        chats.settle();
        assert_eq!(saved.blocking_recv(), Ok(false));
        std::fs::remove_dir(&journal).unwrap();
        std::fs::write(&journal, &good).unwrap();
        write(&chats, &friend, [nth(21, now + 1, Vec::new())]);
        chats.settle();
        assert!(!chats.store.refuses_writes(&friend));
        assert_eq!(view(&chats, &friend, Pick::Newest(50)).items.len(), 6);
        drop(chats);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A refused chat whose journal reads again damaged, its copy not made (a full disk, a
    /// folder in the way), stays refused: written whole, it would lose what follows the
    /// damage with no copy of it. Once the copy is made, it reads again, mended, with what
    /// came meanwhile; and what disappeared meanwhile does not come back. Audit 21-Dec,
    /// CO101, CO102, CO103.
    #[test]
    fn a_refused_chat_whose_damage_cannot_be_copied_stays_refused() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-nocopy-{}", std::process::id()));
        let (chats, friend) = long_chat(&dir, None, 5);
        let journal = chats.store.chat_dir(&friend).join("journal");
        let good = std::fs::read(&journal).unwrap();
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();
        assert!(view(&chats, &friend, Pick::Newest(50)).items.is_empty());
        assert!(chats.store.refuses_writes(&friend));
        // It reads again, damaged at its end, and its copy cannot be made.
        std::fs::remove_dir(&journal).unwrap();
        let mut damaged = good.clone();
        damaged.extend_from_slice(&[0, 0, 0, 40, b'{']);
        std::fs::write(&journal, &damaged).unwrap();
        let part = journal.with_file_name("journal.damaged.part");
        std::fs::create_dir_all(part.join("in the way")).unwrap();
        let now = now_ms();
        write(&chats, &friend, [nth(20, now, Vec::new())]);
        chats.settle();
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            damaged,
            "written with no copy"
        );
        assert!(chats.store.refuses_writes(&friend));
        // Taken out meanwhile: kept out.
        {
            let mut state = chats.lock();
            let entry = state.chats.get_mut(&friend).unwrap();
            let gone = nth(20, now, Vec::new()).id;
            assert_eq!(entry.chat.remove(&[gone]).len(), 1);
            chats.rewrite_without(&friend, entry, vec![gone], |_| {});
        }
        chats.settle();
        // The copy can be made now: the next message brings it back, mended.
        std::fs::remove_dir_all(&part).unwrap();
        write(&chats, &friend, [nth(21, now + 1, Vec::new())]);
        chats.settle();
        assert!(!chats.store.refuses_writes(&friend));
        assert_eq!(
            std::fs::read(journal.with_file_name("journal.damaged")).unwrap(),
            damaged
        );
        assert_eq!(view(&chats, &friend, Pick::Newest(50)).items.len(), 6);
        drop(chats);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        assert_eq!(view(&chats, &friend, Pick::Newest(50)).items.len(), 6);
        drop(chats);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Lets go of the chat with `friend` once what was asked for is written.
    fn let_go(chats: &Chats, friend: &DevicePublicKey) {
        chats.settle();
        let mut state = chats.lock();
        let entry = state.chats.get_mut(friend).unwrap();
        let ended = entry.ended_ms;
        entry.chat.let_go(&chats.store, friend, ended);
        assert!(entry.chat.is_away());
    }

    /// The view `pick` asks for of the chat with `friend`, by pages (which must read so).
    /// As the first view since the chat was let go of: what earlier ones read is not counted
    /// ([`AWAY_RECORDS`]).
    fn paged(chats: &Chats, friend: &DevicePublicKey, pick: Pick) -> Page {
        let state = chats.lock();
        state.chats[friend].chat.budget.set(AWAY_RECORDS);
        chats.paged_view(&state, friend, &pick).unwrap()
    }

    /// The view `pick` asks for of the chat with `friend`, as a screen gets it: by pages
    /// while that reads so, or from the chat read whole.
    fn view(chats: &Chats, friend: &DevicePublicKey, pick: Pick) -> Page {
        let state = chats.lock();
        chats
            .paged_view(&state, friend, &pick)
            .unwrap_or_else(|| chats.held_page(&state, friend, &state.chats[friend], &pick))
    }

    /// The view `pick` asks for of the chat with `friend`, read whole.
    fn whole(chats: &Chats, friend: &DevicePublicKey, pick: Pick) -> Page {
        let state = chats.lock();
        chats.held_page(&state, friend, &state.chats[friend], &pick)
    }

    /// A long chat not held shows its newest items read back from the end of its journal:
    /// about the page is read, not the chat whole, and they are what the chat read whole
    /// shows. The chat is still not held after.
    #[test]
    fn a_long_chat_not_held_shows_its_newest_page_without_reading_it_whole() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("fogata-direct-paged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let now = now_ms();
        const N: u64 = 5_000;
        write(
            &chats,
            &friend,
            (0..N).map(|n| nth(n, now - N + n, Vec::new())),
        );
        // Used after it, the few chats held leave it out.
        for _ in 0..CHATS_HELD {
            let other = fogata_crypto::DeviceIdentity::generate()
                .unwrap()
                .public_key();
            write(&chats, &other, [nth(0, now, Vec::new())]);
        }
        chats.settle();
        chats.trim();
        assert!(chats.lock().chats[&friend].chat.is_away());
        let loads = || chats.store.loads.load(Relaxed);
        let records = || chats.store.records_back.load(Relaxed);
        let (loads_before, records_before) = (loads(), records());
        let page = paged(&chats, &friend, Pick::Newest(50));
        assert_eq!(loads(), loads_before, "the chat was read whole");
        // The journal holds the 5,000 items alone, written at once: the 50 newest are
        // read, and one more, which tells that older ones are there.
        assert_eq!(records() - records_before, 51);
        assert!(chats.lock().chats[&friend].chat.is_away());
        assert_eq!(page.items.len(), 50);
        assert!(page.more);
        let read_whole = whole(&chats, &friend, Pick::Newest(50));
        assert_eq!(loads(), loads_before + 1);
        assert_eq!(page.shown(), read_whole.shown());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Pinned messages of a chat not held show without reading it whole, however old: the
    /// last pin or unpin of each message counts, and each pin shows at its place.
    #[test]
    fn pins_of_old_messages_show_without_reading_the_chat_whole() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("fogata-direct-pinned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let now = now_ms();
        let id = |n: u64| nth(n, now, Vec::new()).id;
        let pin = |n: u64, target: u64, pinned: bool| Item {
            body: Body::Pin {
                target: id(target),
                pinned,
            },
            sent_ms: now + n,
            got_ms: now + n,
            ..nth(n, now, Vec::new())
        };
        write(&chats, &friend, (0..300).map(|n| nth(n, now, Vec::new())));
        // Old messages pinned among new ones; one pinned then unpinned.
        write(&chats, &friend, [pin(1000, 3, true), pin(1001, 10, true)]);
        write(&chats, &friend, (300..310).map(|n| nth(n, now, Vec::new())));
        write(
            &chats,
            &friend,
            [pin(1002, 305, true), pin(1003, 10, false)],
        );
        write(&chats, &friend, (310..330).map(|n| nth(n, now, Vec::new())));
        let_go(&chats, &friend);
        let loads = || chats.store.loads.load(Relaxed);
        let before = loads();
        let picks = || {
            [
                Pick::Newest(25),
                Pick::Newest(40),
                Pick::Older {
                    before: (u64::MAX, [0xff; 16]),
                    count: 0,
                    down_to: Some(0),
                },
            ]
        };
        let pages: Vec<Page> = picks()
            .into_iter()
            .map(|pick| paged(&chats, &friend, pick))
            .collect();
        assert_eq!(loads(), before, "the chat was read whole");
        let pinned: Vec<ItemId> = pages[0]
            .pinned
            .iter()
            .flatten()
            .map(|v| v.item.id)
            .collect();
        assert_eq!(pinned, [id(305), id(3)]);
        let page = &pages[2];
        assert!(page.items.iter().any(|v| v.item.id == id(3) && v.pinned));
        for (page, pick) in pages.iter().zip(picks()) {
            assert_eq!(page.shown(), whole(&chats, &friend, pick).shown());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A chat of `n` messages written at once in a new folder at `dir` (sealed with `key`),
    /// then let go of.
    fn long_chat(
        dir: &Path,
        key: Option<fogata_crypto::at_rest::DataKey>,
        n: u64,
    ) -> (Chats, DevicePublicKey) {
        let _ = std::fs::remove_dir_all(dir);
        let chats = Chats::open(dir, key, Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let now = now_ms();
        write(
            &chats,
            &friend,
            (0..n).map(|i| nth(i, now - n + i, Vec::new())),
        );
        let_go(&chats, &friend);
        (chats, friend)
    }

    /// A chat on screen, not held, refreshed again and again with nothing changed in it (as
    /// every event of any chat asks): after its first view, nothing more is read.
    #[test]
    fn a_chat_on_screen_refreshed_with_nothing_changed_reads_nothing() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("fogata-direct-same-{}", std::process::id()));
        let (chats, friend) = long_chat(&dir, None, 5_000);
        let loads = || chats.store.loads.load(Relaxed);
        let records = || chats.store.records_back.load(Relaxed);
        let before = records();
        let first = view(&chats, &friend, Pick::Newest(200));
        let version = model::version();
        // The 200 newest, and one that tells older ones are there.
        assert_eq!(records() - before, 201);
        let oldest = &first.items[0].item;
        let from = Some((oldest.seq, oldest.id));
        let read = records();
        for _ in 0..100 {
            let same = view(
                &chats,
                &friend,
                Pick::Changes {
                    since: version,
                    from,
                    count: 200,
                },
            );
            assert!(same.items.is_empty() && !same.whole && same.more);
            assert!(same.pinned.is_none() && same.removed.is_empty());
        }
        assert_eq!(records(), read, "a refresh read the journal");
        assert_eq!(loads(), 0);
        assert!(chats.lock().chats[&friend].chat.is_away());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Scrolling far back in a chat not held reads it by pages until its views read
    /// [`AWAY_RECORDS`] records; the view that would read more reads the chat whole, once,
    /// and holds it, and from then on nothing is read from the disk for it.
    #[test]
    fn scrolling_far_back_reads_the_chat_whole_once_then_nothing() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("fogata-direct-far-{}", std::process::id()));
        let (chats, friend) = long_chat(&dir, None, 5_000);
        let loads = || chats.store.loads.load(Relaxed);
        let records = || chats.store.records_back.load(Relaxed);
        let before = records();
        let mut shown = view(&chats, &friend, Pick::Newest(200));
        let mut held = 0;
        let mut pages = 1;
        while shown.more {
            let oldest = &shown.items[0].item;
            shown = view(
                &chats,
                &friend,
                Pick::Older {
                    before: (oldest.seq, oldest.id),
                    count: 200,
                    down_to: None,
                },
            );
            pages += 1;
            if held == 0 && !chats.lock().chats[&friend].chat.is_away() {
                held = pages;
                // 201 records for the newest page, 401 for the one before it; the third
                // would read 601 but only the 198 left are opened before it reads whole.
                assert_eq!(records() - before, AWAY_RECORDS);
                assert_eq!(loads(), 1);
            }
        }
        assert_eq!(pages, 25);
        assert_eq!(held, 3);
        let version = model::version();
        view(
            &chats,
            &friend,
            Pick::Changes {
                since: version,
                from: None,
                count: 200,
            },
        );
        view(&chats, &friend, Pick::Newest(200));
        assert_eq!(
            records() - before,
            AWAY_RECORDS,
            "read again after the whole read"
        );
        assert_eq!(loads(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A chat whose journal does not read back as last written, or is from before items
    /// kept their time in the chat, is not shown by pages: it is read whole, which keeps
    /// what reads, puts a copy aside, writes it again, says it was altered, or refuses
    /// writes to a chat that cannot be read.
    #[test]
    fn a_journal_that_does_not_read_by_pages_is_read_whole() {
        let base =
            std::env::temp_dir().join(format!("fogata-direct-fallback-{}", std::process::id()));
        let aside = |chats: &Chats, friend: &DevicePublicKey| {
            std::fs::read_dir(chats.store.chat_dir(friend))
                .unwrap()
                .flatten()
                .any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("journal.damaged")
                })
        };
        let pick = Pick::Newest(10);
        let not_paged = |chats: &Chats, friend: &DevicePublicKey| {
            let state = chats.lock();
            assert!(state.chats[friend].chat.is_away());
            chats.paged_view(&state, friend, &pick).is_none()
        };
        // Cut inside its last record.
        let (chats, friend) = long_chat(&base.join("cut"), None, 50);
        let journal = chats.store.chat_dir(&friend).join("journal");
        let bytes = std::fs::read(&journal).unwrap();
        std::fs::write(&journal, &bytes[..bytes.len() - 3]).unwrap();
        assert!(not_paged(&chats, &friend));
        let page = view(&chats, &friend, pick);
        assert!(page.altered && aside(&chats, &friend));
        assert_eq!(chats.store.scan_back(&friend, |_| true).unwrap(), 49);
        // Another chat's in its place, sealed.
        let key = fogata_crypto::at_rest::DataKey::generate().unwrap();
        let (chats, friend) = long_chat(&base.join("other"), Some(key), 50);
        let other = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        write(&chats, &other, [nth(1, now_ms(), Vec::new())]);
        chats.settle();
        let journal = chats.store.chat_dir(&friend).join("journal");
        let theirs = chats.store.chat_dir(&other).join("journal");
        std::fs::copy(&theirs, &journal).unwrap();
        assert!(not_paged(&chats, &friend));
        let page = view(&chats, &friend, pick);
        assert!(page.altered && aside(&chats, &friend));
        assert!(page.items.is_empty());
        // One that cannot be read at all: nothing is written to it.
        let (chats, friend) = long_chat(&base.join("unread"), None, 50);
        let journal = chats.store.chat_dir(&friend).join("journal");
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();
        assert!(not_paged(&chats, &friend));
        assert!(view(&chats, &friend, pick).items.is_empty());
        assert!(chats.store.refuses_writes(&friend));
        // Items from before their time in the chat was kept: worked out reading it whole.
        let dir = base.join("old");
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        {
            let mut state = chats.lock();
            let entry = state.chats.entry(friend).or_default();
            let records: Vec<Record> = (1..=20)
                .map(|n| {
                    let item = Item {
                        seq: n,
                        ..nth(n, 1_000 + n, Vec::new())
                    };
                    entry.chat.insert(item.clone());
                    Record::Item { item }
                })
                .collect();
            chats.journal(&friend, entry, &records);
        }
        let_go(&chats, &friend);
        assert!(not_paged(&chats, &friend));
        let page = view(&chats, &friend, pick);
        assert_eq!(page.items.len(), 10);
        assert!(page.items.iter().all(|v| v.item.at_ms > 0) && !page.altered);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// An attachment's download shows in a chat not held: a view of it from before gets
    /// the chat again, with how much of the file came.
    #[test]
    fn a_download_shows_in_a_chat_not_held() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-coming-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let now = now_ms();
        let file = Attachment {
            id: [7; 32],
            name: "clip.mp4".into(),
            size: 100,
            kind: FileKind::Video,
            video: None,
            local: Local::Missing,
            voice: None,
        };
        write(
            &chats,
            &friend,
            (0..20).map(|n| {
                nth(
                    n,
                    now,
                    if n == 18 {
                        vec![file.clone()]
                    } else {
                        Vec::new()
                    },
                )
            }),
        );
        let_go(&chats, &friend);
        let first = view(&chats, &friend, Pick::Newest(10));
        let version = model::version();
        let oldest = &first.items[0].item;
        let changes = Pick::Changes {
            since: version,
            from: Some((oldest.seq, oldest.id)),
            count: 10,
        };
        assert!(view(&chats, &friend, changes).items.is_empty());
        chats.lock().set_download(friend, file.id, Some(40));
        let page = view(&chats, &friend, changes);
        assert!(page.whole);
        let coming = page
            .items
            .iter()
            .flat_map(|v| &v.files)
            .find(|f| f.file.id == file.id);
        assert_eq!(coming.and_then(|f| f.received), Some(40));
        assert!(chats.lock().chats[&friend].chat.is_away());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// While a chat is not held, what changed since a view of it, its read mark and its
    /// attachments are told without reading it whole; once something comes, which reads it,
    /// a view from before gets the chat whole again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_chat_not_held_is_not_read_whole_for_its_view_marks_or_files() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("fogata-direct-away-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let options = crate::NetOptions {
            listen_port: 0,
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        };
        let (core, _events) = crate::Core::start(dir.clone(), options).unwrap();
        let direct = &core.inner.direct;
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        direct.store.files_dir(&friend).unwrap();
        let now = now_ms();
        let photo = |n: u8| Attachment {
            id: [n; 32],
            name: format!("photo{n}.jpg"),
            size: 3,
            kind: FileKind::Picture,
            video: None,
            local: Local::Here,
            voice: None,
        };
        std::fs::write(direct.store.file_path(&friend, &photo(1)), [1; 3]).unwrap();
        write(
            direct,
            &friend,
            (0..200).map(|n| nth(n, now, if n == 5 { vec![photo(1)] } else { Vec::new() })),
        );
        core.mark_direct_read(friend);
        let_go(direct, &friend);
        let loads = || direct.store.loads.load(Relaxed);
        let before = loads();

        let view = core.direct_chat(friend, 20).await.unwrap();
        assert_eq!(view.items.len(), 20);
        let oldest = (view.items[0].item.seq, view.items[0].item.id);
        let from = Some(oldest);
        let older = core.direct_chat_older(friend, oldest, 20, None).unwrap();
        assert_eq!(older.items.len(), 20);
        assert!(older.more);
        // Nothing changed since the view.
        let changes = core
            .direct_chat_changes(friend, view.version, from, 20)
            .await
            .unwrap();
        assert!(!changes.whole && !changes.pinned_changed);
        assert!(changes.view.items.is_empty() && changes.removed.is_empty());
        assert!(changes.view.more);
        // Nothing of the friend's is unread: no mark to write.
        core.mark_direct_read(friend);
        // The picture of an old message, kept here; one that is not.
        let bytes = core.direct_file_bytes(friend, [1; 32], 100).await.unwrap();
        assert_eq!(bytes, [1; 3]);
        assert!(core.direct_file_kept(friend, [1; 32]));
        assert!(!core.direct_file_kept(friend, [2; 32]));
        assert_eq!(loads(), before, "the chat was read whole");
        assert!(direct.lock().chats[&friend].chat.is_away());

        // A message comes: the chat is read for it, and a view from before gets it whole.
        let mut came = nth(201, now, Vec::new());
        came.mine = false;
        write(direct, &friend, [came.clone()]);
        assert_eq!(loads(), before + 1);
        let changes = core
            .direct_chat_changes(friend, view.version, from, 20)
            .await
            .unwrap();
        assert!(changes.whole && changes.pinned_changed);
        assert_eq!(changes.view.items.len(), 21);
        assert_eq!(changes.view.items.last().unwrap().item.id, came.id);
        // Not held again, the friend's message unread reads the chat to mark it.
        let_go(direct, &friend);
        assert_eq!(direct.lock().chats[&friend].chat.summary.unread, 1);
        core.mark_direct_read(friend);
        assert_eq!(loads(), before + 2);
        assert_eq!(direct.lock().chats[&friend].chat.unread(), 0);

        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A slow disk does not hold up reading a chat: what changes in it is written on the
    /// files' thread, in turn, not with the chats held.
    #[test]
    fn reading_a_chat_does_not_wait_for_the_disk() {
        let dir = std::env::temp_dir().join(format!("fogata-direct-slow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        chats
            .store
            .slow_ms
            .store(500, std::sync::atomic::Ordering::Relaxed);
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let item = |id: u8| Item {
            id: [id; 16],
            mine: true,
            sent_ms: 100,
            got_ms: 100,
            seq: 0,
            at_ms: 0,
            body: Body::Message {
                text: format!("message {id}"),
                files: Vec::new(),
            },
            ttl_ms: 0,
            delivered: false,
        };
        let (taken, held) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut state = chats.lock();
                let entry = state.chats.entry(friend).or_default();
                for id in 1..=2 {
                    let added = entry.chat.add(item(id)).unwrap();
                    if id == 1 {
                        taken.send(()).unwrap();
                    }
                    chats.journal(&friend, entry, &[Record::Item { item: added }]);
                }
            });
            held.recv().unwrap();
            let at = Instant::now();
            let items = chats.lock().chats[&friend].chat.items().len();
            let waited = at.elapsed();
            assert_eq!(items, 2);
            assert!(waited < Duration::from_millis(250), "{waited:?}");
        });
        // Both are on the disk once written, in order.
        chats.settle();
        let again = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let texts: Vec<String> = again.lock().chats[&friend]
            .chat
            .items()
            .iter()
            .map(|i| match &i.body {
                Body::Message { text, .. } => text.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(texts, ["message 1", "message 2"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn old_charges_do_not_stay_in_the_journal() {
        let dir =
            std::env::temp_dir().join(format!("fogata-direct-charges-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chats = Chats::open(&dir, None, Arc::new(Writer::start().unwrap()));
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        let now = now_ms();
        let charge = |at_ms, file| Charge {
            at_ms,
            bytes: 1 << 20,
            file: Some(file),
        };
        let journal = dir
            .join("direct")
            .join(hex::encode(friend.as_bytes()))
            .join("journal");
        let holds = |file: [u8; 32]| {
            let bytes = std::fs::read(&journal).unwrap();
            let hex = hex::encode(file);
            bytes.windows(hex.len()).any(|w| w == hex.as_bytes())
        };
        {
            let mut state = chats.lock();
            let entry = state.chats.entry(friend).or_default();
            let (old, new) = (
                charge(now - 3 * model::DAY_MS, [1; 32]),
                charge(now - 1000, [2; 32]),
            );
            entry.chat.charge(Pool::Voice, old);
            entry.chat.charge(Pool::Files, new);
            let records = [
                Record::charge(Pool::Voice, old),
                Record::charge(Pool::Files, new),
            ];
            chats.journal(&friend, entry, &records);
        }
        chats.settle();
        assert!(holds([1; 32]) && holds([2; 32]));
        // One a day old or less stays; nothing is written again for it.
        assert!(chats.forget_old_charges(now - 2 * model::DAY_MS).is_empty());
        assert_eq!(chats.forget_old_charges(now), [friend]);
        chats.settle();
        assert!(!holds([1; 32]) && holds([2; 32]));
        assert!(chats.forget_old_charges(now).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pins_wait_for_a_device_that_takes_them() {
        const NONE: Takes = Takes {
            pins: false,
            unsends: false,
        };
        const ALL: Takes = Takes {
            pins: true,
            unsends: true,
        };
        let mut chat = Chat::default();
        let mine = |id: u8, body| Item {
            id: [id; 16],
            mine: true,
            sent_ms: 10,
            got_ms: 10,
            seq: 0,
            at_ms: 0,
            body,
            ttl_ms: 0,
            delivered: false,
        };
        chat.add(mine(
            1,
            Body::Message {
                text: "hi".into(),
                files: vec![],
            },
        ));
        chat.add(mine(
            2,
            Body::Pin {
                target: [1; 16],
                pinned: true,
            },
        ));
        let now = Instant::now();
        let mut sent = HashMap::new();
        let ids = |due: Vec<&Item>| due.iter().map(|i| i.id[0]).collect::<Vec<_>>();
        assert_eq!(ids(due(&chat, &sent, now, NONE)), [1]);
        assert_eq!(ids(due(&chat, &sent, now, ALL)), [1, 2]);
        // One sent a moment ago waits for its receipt a little longer, alone...
        sent.insert([1; 16], now);
        assert_eq!(ids(due(&chat, &sent, now, NONE)), Vec::<u8>::new());
        // ...but goes again before one written after it, so the two arrive in order.
        assert_eq!(ids(due(&chat, &sent, now, ALL)), [1, 2]);
        sent.insert([2; 16], now);
        assert_eq!(ids(due(&chat, &sent, now, ALL)), Vec::<u8>::new());
        assert_eq!(ids(due(&chat, &sent, now + RESEND_AFTER, ALL)), [1, 2]);
    }

    #[test]
    fn timer_lines_say_the_time_in_words() {
        assert_eq!(timer_words(0), "Disappearing messages off");
        assert_eq!(
            timer_words(model::DAY_MS),
            "Disappearing messages: 24 hours"
        );
        assert_eq!(
            timer_words(7 * model::DAY_MS),
            "Disappearing messages: 7 days"
        );
    }

    /// A file a send found kept here (for an earlier message) stays while the send runs,
    /// whatever removes that earlier message's copy meanwhile: deleting it, its time running
    /// out, the chat's files cleared, or room made for others. The send's message keeps it
    /// then; one that is not sent lets it go.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_a_send_uses_stays_until_the_send_ends() {
        let dir = std::env::temp_dir().join(format!("fogata-send-uses-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let options = crate::NetOptions {
            listen_port: 0,
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        };
        let (core, _events) = crate::Core::start(dir.clone(), options).unwrap();
        let inner = core.inner.clone();
        let direct = &inner.direct;
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        direct.store.files_dir(&friend).unwrap();
        let file = |id: u8| Attachment {
            id: [id; 32],
            name: format!("photo{id}.jpg"),
            size: 400,
            kind: FileKind::Picture,
            video: None,
            local: Local::Here,
            voice: None,
        };
        let item = |id: u8, file_id: u8, ttl_ms: u64| Item {
            id: [id; 16],
            mine: false,
            sent_ms: 1,
            got_ms: 1,
            seq: u64::from(id),
            at_ms: 1,
            body: Body::Message {
                text: String::new(),
                files: vec![file(file_id)],
            },
            ttl_ms,
            delivered: true,
        };
        let add = |item: Item| {
            let mut chats = direct.lock();
            let entry = chats.chats.entry(friend).or_default();
            for f in item.files() {
                std::fs::write(direct.store.file_path(&friend, f), [0; 400]).unwrap();
            }
            entry.chat.insert(item.clone());
            direct.journal(&friend, entry, &[Record::Item { item }]);
        };
        let here = |id: u8| direct.store.file_path(&friend, &file(id)).exists();
        let local = |id: u8| {
            direct.lock().chats[&friend]
                .chat
                .items()
                .iter()
                .flat_map(Item::files)
                .find(|f| f.id == [id; 32])
                .map(|f| f.local)
        };

        // Deleted while a send uses its file: the copy stays, and the send's message keeps it.
        add(item(1, 1, 0));
        direct.start_using(&friend, &[1; 32]);
        core.delete_direct_message(friend, [1; 16]).unwrap();
        assert!(
            here(1),
            "the copy a send uses went with the earlier message"
        );
        add(item(2, 1, 0));
        direct.stop_using(&friend, &[[1; 32]], &[]);
        assert!(here(1), "the copy the send's message refers to went");

        // Its time ran out while a send used it, and the send failed: the copy goes then.
        // Dated now with a day to live, so the core's own pass, on its clock, never finds
        // it due before the send uses its file: only the pass asked for here, two days on.
        let now = now_ms();
        add(Item {
            sent_ms: now,
            got_ms: now,
            at_ms: now,
            ..item(3, 3, model::DAY_MS)
        });
        direct.start_using(&friend, &[3; 32]);
        expire(&inner, now + 2 * model::DAY_MS);
        assert!(
            here(3),
            "the copy a send uses went with the earlier message"
        );
        direct.stop_using(&friend, &[[3; 32]], &[]);
        assert!(!here(3), "a copy no message keeps stayed");

        // The chat's files cleared while a send used one: it stays until the send ends, and
        // goes if the send did not keep it.
        add(item(4, 4, 0));
        direct.start_using(&friend, &[4; 32]);
        core.clear_direct_files(friend).unwrap();
        assert!(here(4) && !here(1));
        assert_eq!(local(4), Some(Local::Removed));
        direct.stop_using(&friend, &[[4; 32]], &[]);
        assert!(!here(4), "a copy no message says is here stayed");

        // Room made for others leaves a file a send uses alone.
        add(item(5, 5, 0));
        direct.start_using(&friend, &[5; 32]);
        direct.lock().settings.limit = Some(1);
        free_space(&inner, None, None);
        assert!(here(5));
        assert_eq!(local(5), Some(Local::Here));
        direct.stop_using(&friend, &[[5; 32]], &[]);
        assert!(here(5), "its message still keeps it");
        free_space(&inner, None, None);
        assert!(!here(5));

        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that came, kept under the other names its messages give it, on a disk that
    /// takes no links: each copy holds its room on the disk as the file did, taken before
    /// the chats are held (holding takes the core's own lock). Without room it shows only
    /// under its own name; with room, under every name.
    #[tokio::test(flavor = "multi_thread")]
    async fn copies_under_other_names_need_room_on_the_disk() {
        let dir = std::env::temp_dir().join(format!("fogata-other-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let options = crate::NetOptions {
            listen_port: 0,
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        };
        let (core, _events) = crate::Core::start(dir.clone(), options).unwrap();
        let inner = core.inner.clone();
        let direct = &inner.direct;
        direct
            .store
            .no_links
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let friend = fogata_crypto::DeviceIdentity::generate()
            .unwrap()
            .public_key();
        direct.store.files_dir(&friend).unwrap();
        let named = |name: &str| Attachment {
            id: [7; 32],
            name: name.into(),
            size: 400,
            kind: FileKind::Picture,
            video: None,
            local: Local::Missing,
            voice: None,
        };
        {
            let mut chats = direct.lock();
            let entry = chats.chats.entry(friend).or_default();
            for (id, name) in [(1u8, "photo.jpg"), (2, "photo.jpeg")] {
                entry.chat.insert(Item {
                    id: [id; 16],
                    mine: false,
                    sent_ms: 1,
                    got_ms: 1,
                    seq: u64::from(id),
                    at_ms: 1,
                    body: Body::Message {
                        text: String::new(),
                        files: vec![named(name)],
                    },
                    ttl_ms: 0,
                    delivered: true,
                });
            }
        }
        let (came, other) = (named("photo.jpg"), named("photo.jpeg"));
        let dest = direct.store.file_path(&friend, &came);
        let copy = direct.store.file_path(&friend, &other);
        let group = fogata_crypto::GroupId::random().unwrap();
        core.use_free_space(|_| Some(0));
        std::fs::write(&dest, [3; 400]).unwrap();
        fetch::fetched_file(&inner, friend, &came, group, &dest, false);
        assert!(dest.exists() && !copy.exists());
        core.use_free_space(|_| None);
        fetch::fetched_file(&inner, friend, &came, group, &dest, false);
        assert_eq!(std::fs::read(&copy).unwrap(), [3; 400]);
        // Nothing stays held once the copies are made.
        assert!(inner.copying.lock().unwrap().is_empty());
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
