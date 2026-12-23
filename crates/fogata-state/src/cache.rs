//! What a group log works out from its entries: the common order, the group as the losses
//! settle it (room rules left for last), and the state with the room rules on top. Each is kept until the entries
//! change. A new entry signed on everything the log had is carried forward on what was
//! worked out (it goes last and outranks nothing); any other change works the order out
//! again from the first place it can move, and the group from the start, when asked.

use std::{
    borrow::Cow,
    cell::OnceCell,
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use fogata_crypto::{DeviceIdentity, DevicePublicKey, GroupSecret};

use crate::{
    budget::{Budget, Entries, MOVES_IN_RESERVE},
    entry::{Body, EntryHash, Moved, NamedInvite, secret_context},
    log::{GroupLog, raises_to_four},
    state::{GroupState, Level, OUTRANKED, RuleStand},
};

/// The group as the entries before an entry make it, and the runs they make (see
/// [`Budget`]): what the entry is judged on.
pub(crate) type View = (GroupState, Budget);

/// An order of entries, with the place of each.
#[derive(Clone, Debug, Default)]
pub(crate) struct Order {
    pub(crate) hashes: Vec<EntryHash>,
    pub(crate) place: HashMap<EntryHash, usize>,
}

impl Order {
    fn of(hashes: Vec<EntryHash>) -> Self {
        let place = hashes.iter().enumerate().map(|(i, h)| (*h, i)).collect();
        Self { hashes, place }
    }

    /// Replaces everything from place `from` on with `tail`.
    fn replace_from(&mut self, from: usize, tail: Vec<EntryHash>) {
        for hash in self.hashes.drain(from..) {
            self.place.remove(&hash);
        }
        for hash in tail {
            self.place.insert(hash, self.hashes.len());
            self.hashes.push(hash);
        }
    }

    fn push(&mut self, hash: EntryHash) {
        self.place.insert(hash, self.hashes.len());
        self.hashes.push(hash);
    }
}

/// The common order of every entry ([`GroupLog::ordered`]), and the entries left out of it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Full {
    pub(crate) order: Order,
    /// Entries with a parent not known, or not placed.
    pub(crate) waiting: BTreeSet<EntryHash>,
    /// How many entries in the order are room rules.
    pub(crate) rules: usize,
    /// Entries in the order that no other entry in it names as parent
    /// ([`GroupLog::placed_heads`]): an entry signed on all of them comes after every
    /// entry of the order.
    pub(crate) tips: Vec<EntryHash>,
    /// Who came in when, and each device's run (see [`crate::budget`]), after the order.
    pub(crate) budget: Arc<Budget>,
}

/// The entries of the common order that are not spare ([`GroupLog::spare`]): the live ones
/// (part of a run, see [`Budget::live`]), and every entry before one of them.
#[derive(Debug, Default)]
pub(crate) struct Needed {
    pub(crate) hashes: HashSet<EntryHash>,
    /// Those that no other of them names as parent ([`GroupLog::needed_heads`]).
    pub(crate) tips: Vec<EntryHash>,
}

/// The group without its room rules, once the losses have settled what is outranked.
#[derive(Clone, Debug)]
pub(crate) struct Settled {
    pub(crate) state: Arc<GroupState>,
    /// Entries outranked, each with the loss that outranks it.
    pub(crate) outranked: BTreeMap<EntryHash, EntryHash>,
    /// Whether the rounds reached one that changed nothing (they stop after a round per loss
    /// otherwise): only then does an entry signed on everything apply on top.
    pub(crate) still: bool,
    /// The rotations and removals held to level four (see [`GroupLog::held_to_four`]).
    pub(crate) held: Arc<BTreeSet<EntryHash>>,
    /// Entries past the ceiling that apply all the same: those the move that applies is
    /// signed on, which were under it where that move was written (see
    /// [`GroupLog::settle_holding`]).
    pub(crate) back: Arc<Entries>,
}

/// Most moves of one member tried in a log, in case the first do not hold (written before
/// it was taken out and let in again, say): each costs settling the whole log, and one
/// manager may write as many as the log holds.
const MOVES_TRIED_EACH: usize = 4;

/// Which moves of a log may apply as it is settled (see [`GroupLog::settle_holding`]).
#[derive(Clone, Copy)]
enum Moving {
    /// Any: the first in the order does.
    First,
    /// None.
    None,
    /// That one.
    Only(EntryHash),
}

impl Moving {
    fn may(self, hash: &EntryHash) -> bool {
        match self {
            Moving::First => true,
            Moving::None => false,
            Moving::Only(only) => only == *hash,
        }
    }
}

/// Where each room rule of the common order not past its author's run stands from the
/// losses of its author in the group as the rest settles it (see
/// [`GroupState::apply_rule`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct Stands {
    /// Those that stand apart from a loss or before one; the others stand after every loss.
    of: HashMap<EntryHash, RuleStand>,
    /// The rules of each author, in the order.
    by: BTreeMap<DevicePublicKey, Vec<EntryHash>>,
}

impl Stands {
    pub(crate) fn of(&self, rule: &EntryHash) -> RuleStand {
        self.of.get(rule).copied().unwrap_or_default()
    }
}

/// What a log worked out, each part filled when first asked for. Copies of a log share what
/// was worked out until one of them changes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cache {
    full: OnceLock<Arc<Full>>,
    settled: OnceLock<Arc<Settled>>,
    /// Where the room rules stand from their authors' losses in the settled group.
    stands: OnceLock<Arc<Stands>>,
    state: OnceLock<Arc<GroupState>>,
    /// The live entries of the order that no live entry names as parent, all of them: new
    /// entries are signed on the first few ([`GroupLog::heads`]).
    pub(crate) heads: OnceLock<Vec<EntryHash>>,
    /// The entries of the common order that are not spare (see [`GroupLog::spare`]).
    needed: OnceLock<Arc<Needed>>,
    /// Who did what (see [`GroupLog::shared_activity`]).
    pub(crate) activity: OnceLock<Arc<Vec<crate::activity::Activity>>>,
    /// What the author of each `Rotate` and `Remove` judged so far saw (see
    /// [`GroupLog::rotation_needed`]). That depends only on the entry and what came before
    /// it, which its hash fixes, so it is kept when the log changes, and shared with copies.
    pub(crate) judged: Arc<Mutex<BTreeMap<EntryHash, crate::state::Seen>>>,
    /// The group as entries signed on each set of parents saw it, and the runs (see
    /// [`GroupLog::insert`]): they depend only on those parents, which their hashes fix.
    pub(crate) views: Arc<Mutex<HashMap<Vec<EntryHash>, Arc<View>>>>,
    /// Where the author of a move stood where it wrote it (see
    /// [`GroupLog::reserved_moves`]), fixed as [`Self::judged`] is.
    ranks: Arc<Mutex<HashMap<EntryHash, usize>>>,
    /// What was past the ceiling where a move was written (see
    /// [`GroupLog::back_with`]), fixed as [`Self::judged`] is.
    past: Arc<Mutex<HashMap<EntryHash, Arc<Entries>>>>,
    /// Boxes this device opened, by entry and device, and what each gave: opening one costs
    /// a key agreement, and a box never changes.
    opened: Opened,
}

impl Cache {
    /// Nothing worked out; what never changes for an entry (rotations judged, boxes opened)
    /// kept.
    pub(crate) fn kept(&self) -> Self {
        Self {
            judged: self.judged.clone(),
            views: self.views.clone(),
            ranks: self.ranks.clone(),
            past: self.past.clone(),
            opened: self.opened.clone(),
            ..Self::default()
        }
    }
}

type Opened = Arc<Mutex<HashMap<(EntryHash, DevicePublicKey), Option<Arc<GroupSecret>>>>>;

/// The common order as a graph of places, to walk ancestors and descendants of losses.
struct Graph {
    parents: Vec<Vec<usize>>,
    children: Vec<Vec<usize>>,
}

impl Graph {
    fn of(log: &GroupLog, order: &Order) -> Self {
        let mut parents = vec![Vec::new(); order.hashes.len()];
        let mut children = vec![Vec::new(); order.hashes.len()];
        for (i, hash) in order.hashes.iter().enumerate() {
            for parent in &log.entries[hash].parents {
                // Every parent of an entry in the order is in it.
                if let Some(&p) = order.place.get(parent) {
                    parents[i].push(p);
                    children[p].push(i);
                }
            }
        }
        Self { parents, children }
    }

    /// The places reached from `from` through `next`, never past `bound` (an ancestor comes
    /// before an entry in the order, a descendant after it).
    fn reach(next: &[Vec<usize>], from: usize, within: impl Fn(usize) -> bool) -> Vec<bool> {
        let mut seen = vec![false; next.len()];
        let mut todo = vec![from];
        while let Some(at) = todo.pop() {
            for &other in &next[at] {
                if within(other) && !seen[other] {
                    seen[other] = true;
                    todo.push(other);
                }
            }
        }
        seen
    }
}

/// Whether `entry` changes how the whole log is ordered, in a log ordered at `at`: a
/// `Level` entry naming a level above it, or, at seven, one naming seven or more, which
/// changes what every raise to seven is signed on (see [`crate::budget`]).
fn orders_again(entry: &crate::entry::Entry, at: Level) -> bool {
    let Body::Level { level } = entry.body else {
        return false;
    };
    let named = Level::numbered(level);
    named > Some(at) || (at >= Level::Seven && named >= Some(Level::Seven))
}

/// The entries `budget` holds past a run or the ceiling, but those in `back`.
fn over_but<'a>(budget: &'a Budget, back: &Entries) -> Cow<'a, Entries> {
    if back.is_empty() {
        return Cow::Borrowed(&budget.over);
    }
    Cow::Owned((budget.over.iter().filter(|h| !back.contains(*h)).copied()).collect())
}

impl GroupLog {
    /// Whether entry `hash` is past its author's run or the ceiling, and applies to nothing.
    pub(crate) fn is_over(&self, hash: &EntryHash) -> bool {
        self.full().budget.over.contains(hash) && !self.settled_cache().back.contains(hash)
    }

    pub(crate) fn full(&self) -> &Full {
        self.cache.full.get_or_init(|| {
            let all: Vec<EntryHash> = self.entries.keys().copied().collect();
            let (hashes, budget) = self.order_after(&[], |_| None, all);
            let order = Order::of(hashes);
            let waiting = self
                .entries
                .keys()
                .filter(|h| !order.place.contains_key(*h))
                .copied()
                .collect();
            let rules = order
                .hashes
                .iter()
                .filter(|h| self.entries[*h].body.is_room_rule())
                .count();
            let tips = self.tips_in(&order.hashes);
            Arc::new(Full {
                order,
                waiting,
                rules,
                tips,
                budget: Arc::new(budget),
            })
        })
    }

    pub(crate) fn settled_cache(&self) -> &Settled {
        self.cache.settled.get_or_init(|| {
            let full = self.full();
            Arc::new(self.settle(&full.order, &full.budget))
        })
    }

    /// Where the room rules stand from their authors' losses (see [`Stands`]).
    pub(crate) fn stands_cache(&self) -> &Arc<Stands> {
        self.cache.stands.get_or_init(|| {
            let full = self.full();
            let settled = self.settled_cache();
            let over = over_but(&full.budget, &settled.back);
            Arc::new(self.stands_of(&full.order, &settled.state, &over))
        })
    }

    /// The group with the room rules on top of it as the rest settles it: each rule judged
    /// on that group and where it stands from its author's losses, worked out once until
    /// those change and carried forward over new entries, so this costs as many steps as
    /// there are entries, whatever their kinds.
    pub(crate) fn state_cache(&self) -> &Arc<GroupState> {
        self.cache.state.get_or_init(|| {
            let settled = &self.settled_cache().state;
            let full = self.full();
            if full.rules == 0 {
                return settled.clone();
            }
            let stands = self.stands_cache();
            let mut state = GroupState::clone(settled);
            // Once the group moved, only the rules the move is signed on apply: those are
            // the group the new log starts as.
            let moved = settled.moved.map(|(h, _)| self.ancestors(&h));
            for hash in &full.order.hashes {
                let entry = &self.entries[hash];
                if !entry.body.is_room_rule() {
                    continue;
                }
                if self.is_over(hash) {
                    state.refuse(*hash, full.budget.why_over(hash));
                } else if moved.as_ref().is_some_and(|before| !before.contains(hash)) {
                    state.refuse(*hash, crate::state::MOVED_AWAY);
                } else {
                    state.apply_rule(*hash, entry, stands.of(hash));
                }
            }
            Arc::new(state)
        })
    }

    /// The entries that are not spare (see [`Needed`]), worked out from the last entry of
    /// the order back: an entry is needed if it is live or named by a later one that is
    /// needed.
    pub(crate) fn needed_cache(&self) -> &Arc<Needed> {
        self.cache.needed.get_or_init(|| {
            let budget = &self.full().budget;
            let live = |h: &EntryHash| {
                budget.live.contains(h) || budget.settles_seven(h) || budget.reserves(h)
            };
            let mut hashes = HashSet::new();
            let mut named = HashSet::new();
            let mut tips = Vec::new();
            for hash in self.full().order.hashes.iter().rev() {
                let entry = &self.entries[hash];
                let is_named = named.contains(hash);
                if !is_named && !live(hash) {
                    continue;
                }
                if !is_named {
                    tips.push(*hash);
                }
                hashes.insert(*hash);
                named.extend(entry.parents.iter().copied());
            }
            tips.reverse();
            Arc::new(Needed { hashes, tips })
        })
    }

    /// What entries are signed on.
    pub(crate) fn heads_cache(&self) -> &Vec<EntryHash> {
        self.cache.heads.get_or_init(|| {
            let full = self.full();
            self.live_tips(&full.order.hashes, &full.budget.live)
        })
    }

    /// The entries of `ordered` that no other names as parent.
    fn tips_in(&self, ordered: &[EntryHash]) -> Vec<EntryHash> {
        let referenced: HashSet<&EntryHash> = ordered
            .iter()
            .flat_map(|h| self.entries[h].parents.iter())
            .collect();
        ordered
            .iter()
            .filter(|h| !referenced.contains(h))
            .copied()
            .collect()
    }

    /// Whether `entry`, judged now, is a `Level` entry naming a level above the one the log
    /// worked out so far is ordered at: then the whole log is ordered again at it. So too
    /// for one naming seven or more in a log ordered at seven, which changes what every
    /// raise to seven is signed on (see [`crate::budget`]).
    pub(crate) fn orders_higher(&self, entry: &crate::entry::Entry) -> bool {
        (self.cache.full.get()).is_some_and(|f| orders_again(entry, f.budget.level()))
    }

    /// Forgets everything worked out: the entries changed in a way not carried forward.
    pub(crate) fn work_out_again(&mut self) {
        *self.cache = self.cache.kept();
    }

    /// Entry `hash` was taken out of the log: one that waited changes nothing placed;
    /// any other, everything.
    pub(crate) fn forgot(&mut self, hash: &EntryHash) {
        match self.cache.full.get_mut() {
            Some(full) if full.waiting.contains(hash) => {
                Arc::make_mut(full).waiting.remove(hash);
                self.cache.activity.take();
            }
            _ => self.work_out_again(),
        }
    }

    /// Carries what was worked out forward over new entry `hash`, just added. What cannot be
    /// carried forward is dropped, to be worked out again when asked for.
    pub(crate) fn note_new(&mut self, hash: EntryHash) {
        self.cache.needed.take();
        self.cache.activity.take();
        let heads = self.cache.heads.take();
        let state = self.cache.state.take();
        let settled = self.cache.settled.take();
        let mut stands = self.cache.stands.take();
        let Some(mut full) = self.cache.full.take() else {
            *self.cache = self.cache.kept();
            return;
        };
        let entry = &self.entries[&hash];
        // A `Level` entry naming a level above the one the log is ordered at changes how the
        // whole log is ordered (from five, under a ceiling).
        // So does one naming seven or more in a log ordered at seven (see `orders_again`).
        // And, from seven, a move: which of them go past the ceiling is settled among them all.
        if orders_again(entry, full.budget.level())
            || (full.budget.level() >= Level::Seven && Moved::of(&entry.body).is_some())
        {
            *self.cache = self.cache.kept();
            return;
        }
        // An entry that waited for this one may now go anywhere after it.
        if full
            .waiting
            .iter()
            .any(|w| self.entries[w].parents.contains(&hash))
        {
            *self.cache = self.cache.kept();
            return;
        }
        if entry
            .parents
            .iter()
            .any(|p| !full.order.place.contains_key(p))
        {
            // It waits too: nothing placed changes.
            Arc::make_mut(&mut full).waiting.insert(hash);
            self.cache.full = full.into();
            self.cache.settled = settled.map_or_else(OnceLock::new, OnceLock::from);
            self.cache.stands = stands.map_or_else(OnceLock::new, OnceLock::from);
            self.cache.state = state.map_or_else(OnceLock::new, OnceLock::from);
            self.cache.heads = heads.map_or_else(OnceLock::new, OnceLock::from);
            return;
        }
        // The state with the room rules is the settled one when there are none: let go of it
        // here, so that carrying the settled one forward changes it in place.
        drop(state);
        let on_top = full.tips.iter().all(|h| entry.parents.contains(h));
        let f = Arc::make_mut(&mut full);
        // Whether it went last, everything before staying where it was.
        let last = if on_top {
            // Every entry of the order is before it.
            f.order.push(hash);
            Arc::make_mut(&mut f.budget).place(self, &hash);
            true
        } else {
            let from = entry
                .parents
                .iter()
                .map(|p| f.order.place[p] + 1)
                .max()
                .unwrap_or(0);
            let mut was = f.order.hashes[from..].to_vec();
            self.place(&mut f.order, &mut f.budget, hash);
            was.push(hash);
            f.order.hashes[from..] == was[..]
        };
        if last {
            f.tips.retain(|h| !entry.parents.contains(h));
            f.tips.push(hash);
        } else {
            f.tips = self.tips_in(&f.order.hashes);
        }
        let budget = f.budget.clone();
        if entry.body.is_room_rule() {
            // Rules apply on top of the group as the rest settles it, which a rule changes
            // in nothing (no entry is signed on a new one yet, so the rest keep their order
            // and ancestors) but the runs: one that goes last changes only the state with
            // the rules; one before others may end a run they were past, or fill one.
            f.rules += 1;
            if last && let Some(settled) = settled {
                // It stands before every loss of its author it is signed on, and apart from
                // the others: nothing comes after it. Signed on every entry, it is signed on
                // them all.
                if let Some(mut stands) = stands {
                    if !budget.over.contains(&hash) {
                        let s = Arc::make_mut(&mut stands);
                        s.by.entry(entry.author).or_default().push(hash);
                        let losses: Vec<&EntryHash> =
                            settled.state.losses_of(&entry.author).collect();
                        let low = losses.iter().map(|l| f.order.place[*l]).min();
                        if let Some(low) = low.filter(|_| !on_top) {
                            let before = self.before_within(&f.order.place, &entry.parents, low);
                            if losses.iter().any(|l| !before.contains(*l)) {
                                s.of.insert(
                                    hash,
                                    RuleStand {
                                        apart: true,
                                        first_after: None,
                                    },
                                );
                            }
                        }
                    }
                    self.cache.stands = stands.into();
                }
                self.cache.settled = settled.into();
            }
            self.cache.full = full.into();
            return;
        }
        // Applied on top of the group as it settled, when it goes last and no loss before it
        // outranks it nor does it, if a loss, outrank any of them: then every round of the
        // losses comes out as before, with it applied last.
        // A raise to level four goes on top only signed on every entry: otherwise entries
        // before it that it did not see are held to it, whatever applied of them. And a
        // rotation or removal does only where every raise to four kept applies: one that
        // does not may have applied in the group worked out holding nothing, which decides
        // what is held (see `settle`).
        let raise_unsure = matches!(entry.body, Body::Rotate { .. } | Body::Remove { .. })
            && settled.as_ref().is_some_and(|s| {
                (f.order.hashes.iter())
                    .any(|h| raises_to_four(&self.entries[h]) && !s.state.applied.contains(h))
            });
        if last
            && (on_top || self.outranks_nothing_new(&f.order, &hash))
            && (on_top || !raises_to_four(entry))
            && !raise_unsure
            // Which move applies is settled on the group with none (see `settle_holding`).
            && !f.budget.has_moves()
            && let Some(mut settled) = settled.filter(|s| s.still)
        {
            let s = Arc::make_mut(&mut settled);
            let state = Arc::make_mut(&mut s.state);
            let lost = match &entry.body {
                Body::Remove { member, .. } | Body::Demote { member } => Some(*member),
                Body::Leave => Some(entry.author),
                _ => None,
            };
            let losses_before = lost.map_or(0, |d| state.loss_count(&d));
            if budget.over.contains(&hash) {
                state.refuse(hash, budget.why_over(&hash));
            } else {
                // Placed last, it is before nothing: a raise to level four that applied did
                // not see it (see `held_to_four`).
                let bound = matches!(entry.body, Body::Rotate { .. } | Body::Remove { .. })
                    && state
                        .applied
                        .iter()
                        .any(|h| raises_to_four(&self.entries[h]));
                if bound {
                    Arc::make_mut(&mut s.held).insert(hash);
                }
                let needed = (bound || state.rotation_to_judge(entry)).then(|| {
                    let seen = if on_top {
                        // The group as it saw it is the group now.
                        self.rotation_needed_on(&hash, state)
                    } else {
                        self.rotation_needed(&hash)
                    };
                    crate::state::Seen { bound, ..seen }
                });
                let before = |h: &EntryHash| self.is_before(&f.order.place, &entry.parents, h);
                state.apply(hash, entry, needed, &before);
            }
            // A loss that applied comes after every rule of the device that lost signed
            // before it, and apart from the others: nothing comes after it. Signed on every
            // entry, it is signed on them all.
            if let (Some(device), Some(stands)) = (lost, &mut stands)
                && state.loss_count(&device) > losses_before
                && let Some(rules) = stands.by.get(&device).filter(|r| !r.is_empty())
            {
                let low = rules.iter().map(|r| f.order.place[r]).min().unwrap_or(0);
                let before = if on_top {
                    HashSet::new()
                } else {
                    self.before_within(&f.order.place, &entry.parents, low)
                };
                let rules = rules.clone();
                let s = Arc::make_mut(stands);
                for rule in rules {
                    let stand = s.of.entry(rule).or_default();
                    if on_top || before.contains(&rule) {
                        stand.first_after.get_or_insert(losses_before);
                    } else {
                        stand.apart = true;
                    }
                }
            }
            // It takes the place of its parents among the live entries no other names, if it
            // is live itself (see `Budget::live`).
            if let Some(mut tips) = heads {
                if budget.live.contains(&hash) {
                    tips.retain(|h| !entry.parents.contains(h));
                    tips.push(hash);
                }
                self.cache.heads = tips.into();
            }
            self.cache.settled = settled.into();
            if let Some(stands) = stands {
                self.cache.stands = stands.into();
            }
        }
        self.cache.full = full.into();
    }

    /// Whether entry `hash`, last in the common `order`, neither stands apart from a loss of
    /// its author (or, for a join, of its ticket's issuer) nor, if a loss itself, from an
    /// entry of the device that lost: every such entry is one of its ancestors. Room rules,
    /// which no loss outranks, do not count.
    fn outranks_nothing_new(&self, order: &Order, hash: &EntryHash) -> bool {
        let entry = &self.entries[hash];
        let lost = match &entry.body {
            Body::Remove { member, .. } | Body::Demote { member } => Some(*member),
            Body::Leave => Some(entry.author),
            _ => None,
        };
        let mut devices = vec![entry.author];
        if let Body::Join { ticket, .. } = &entry.body {
            devices.push(ticket.issuer);
        }
        let check: Vec<usize> = order
            .hashes
            .iter()
            .enumerate()
            .filter(|(_, h)| *h != hash)
            .filter(|(_, h)| !self.entries[*h].body.is_room_rule())
            .filter(|(_, h)| {
                let other = &self.entries[*h];
                let by_lost = lost.is_some_and(|d| {
                    other.author == d
                        || matches!(&other.body, Body::Join { ticket, .. } if ticket.issuer == d)
                });
                let loss_of_author = match &other.body {
                    Body::Remove { member, .. } | Body::Demote { member } => {
                        devices.contains(member)
                    }
                    Body::Leave => devices.contains(&other.author),
                    _ => false,
                };
                by_lost || loss_of_author
            })
            .map(|(i, _)| i)
            .collect();
        let Some(&low) = check.iter().min() else {
            return true;
        };
        // Its ancestors back to the first entry to check.
        let mut seen = vec![false; order.hashes.len()];
        let mut todo = vec![*hash];
        while let Some(at) = todo.pop() {
            for parent in &self.entries[&at].parents {
                if let Some(&i) = order.place.get(parent)
                    && i >= low
                    && !seen[i]
                {
                    seen[i] = true;
                    todo.push(*parent);
                }
            }
        }
        check.iter().all(|i| seen[*i])
    }

    /// Puts entry `hash`, whose parents are all in `order` and which no entry names as parent,
    /// in its place: everything up to its last parent stays, what comes after is ordered
    /// again with it.
    /// `budget` is what the order made of the runs, before and after.
    fn place(&self, order: &mut Order, budget: &mut Arc<Budget>, hash: EntryHash) {
        let entry = &self.entries[&hash];
        let from = entry
            .parents
            .iter()
            .map(|p| order.place[p] + 1)
            .max()
            .unwrap_or(0);
        if from == order.hashes.len() {
            order.push(hash);
            Arc::make_mut(budget).place(self, &hash);
            return;
        }
        let rest = order.hashes[from..].iter().copied().chain([hash]).collect();
        let (tail, after) = self.order_after(
            &order.hashes[..from],
            |h| order.place.get(h).copied().filter(|i| *i < from),
            rest,
        );
        // Below a judged `Level` entry naming five, the entries before were placed at the
        // level below, and whether that entry is part of a run at five depends on the whole
        // order at five: worked out from the start, as a fresh copy does.
        // So too below one naming seven, which counts entries anywhere in the order
        // otherwise than six.
        let below = |at: Level| {
            after.level() < at
                && (order.hashes.iter().chain([&hash])).any(|h| {
                    !self.unjudged.contains(h)
                        && matches!(self.entries[h].body, Body::Level { level }
                            if Level::numbered(level) >= Some(at))
                })
        };
        let below_five = below(Level::Five) || below(Level::Seven);
        if below_five || after.level() != budget.level() {
            // A `Level` entry ordered again went past a run, or back into one: the entries
            // before were placed at another level.
            let all = order.hashes.iter().copied().chain([hash]).collect();
            let (hashes, after) = self.order_after(&[], |_| None, all);
            *order = Order::of(hashes);
            *budget = Arc::new(after);
            return;
        }
        order.replace_from(from, tail);
        *budget = Arc::new(after);
    }

    /// The common order of `rest` after `before`, entries already in order (`placed` gives
    /// the place in it of an entry that is one of them): an entry comes after its parents; among entries
    /// ready at the same time, those of the devices that came in last go first, then the
    /// smallest hash. An entry with a parent neither placed nor in `rest` is left out, and
    /// so is every entry after it.
    ///
    /// The result is the order the whole log would have from where `before` ends: an entry
    /// is ranked against the others when its last parent is placed, with the comings in up
    /// to there; and who came in when and each device's run after the whole order (see
    /// [`Budget`]). An entry past its author's run counts in neither.
    ///
    /// It is worked out at the level of the order (see [`Self::order_levels`]): the highest
    /// one a `Level` entry this copy judged names, but for five, which only a `Level` entry
    /// part of a run when the log is ordered at five orders at. One past its author's run,
    /// or past the ceiling, is spare: a copy may never have it, and lets it go, and from
    /// five the order decides what fits under the ceiling, and whether a group moved. (The
    /// levels before keep the rule they were written with.)
    pub(crate) fn order_after(
        &self,
        before: &[EntryHash],
        placed: impl Fn(&EntryHash) -> Option<usize>,
        rest: Vec<EntryHash>,
    ) -> (Vec<EntryHash>, Budget) {
        for level in self.order_levels(before, &rest) {
            let (order, budget) = self.order_at(before, &placed, rest.clone(), level);
            let names = |h: &EntryHash| match self.entries[h].body {
                Body::Level { level: named } => {
                    Level::numbered(named).is_some_and(|named| named >= level)
                }
                _ => false,
            };
            // Levels before five order as they always did: by every `Level` entry judged.
            if level < Level::Five
                || (before.iter().chain(&order)).any(|h| budget.live.contains(h) && names(h))
            {
                return (order, budget);
            }
        }
        // Level two is always among the levels, and orders.
        self.order_at(before, &placed, rest, Level::Two)
    }

    /// [`Self::order_after`] at `level`.
    fn order_at(
        &self,
        before: &[EntryHash],
        placed: &impl Fn(&EntryHash) -> Option<usize>,
        rest: Vec<EntryHash>,
        level: Level,
    ) -> (Vec<EntryHash>, Budget) {
        let in_rest: HashSet<EntryHash> = rest.iter().copied().collect();
        let mut waiting: HashMap<EntryHash, usize> = HashMap::new();
        let mut children: HashMap<EntryHash, Vec<EntryHash>> = HashMap::new();
        // Entries ready once `before` is placed, by the place of their last parent in it.
        let mut ready_at: BTreeMap<usize, Vec<EntryHash>> = BTreeMap::new();
        let mut ready_first = Vec::new();
        for hash in &rest {
            let entry = &self.entries[hash];
            if entry
                .parents
                .iter()
                .any(|p| placed(p).is_none() && !in_rest.contains(p))
            {
                continue;
            }
            let mut left = 0;
            let mut last = None;
            for p in &entry.parents {
                match placed(p) {
                    Some(at) => last = last.max(Some(at)),
                    None => {
                        left += 1;
                        children.entry(*p).or_default().push(*hash);
                    }
                }
            }
            waiting.insert(*hash, left);
            if left == 0 {
                match last {
                    Some(last) => ready_at.entry(last).or_default().push(*hash),
                    None => ready_first.push(*hash),
                }
            }
        }
        let mut budget = Budget::new(self.run_room, self.ceiling, level);
        if level >= Level::Seven
            && let Some((before, by)) = self.before_seven(before.iter().chain(&rest))
        {
            budget.set_before_seven(before, by);
        }
        if level >= Level::Seven {
            budget.set_reserved(self.reserved_moves(before.iter().chain(&rest)));
        }
        let mut ready: BTreeSet<(Reverse<u64>, EntryHash)> = BTreeSet::new();
        let key = |hash: &EntryHash, budget: &Budget| match level {
            Level::Two | Level::Three | Level::Four | Level::Five | Level::Six | Level::Seven => {
                budget.key(&self.entries[hash].author, *hash)
            }
        };
        ready.extend(ready_first.iter().map(|h| key(h, &budget)));
        for (i, hash) in before.iter().enumerate() {
            budget.place(self, hash);
            if let Some(now_ready) = ready_at.remove(&i) {
                ready.extend(now_ready.iter().map(|h| key(h, &budget)));
            }
        }
        let mut order = Vec::with_capacity(waiting.len());
        while let Some((_, hash)) = ready.pop_first() {
            order.push(hash);
            budget.place(self, &hash);
            for child in children.get(&hash).into_iter().flatten() {
                if let Some(n) = waiting.get_mut(child) {
                    *n -= 1;
                    if *n == 0 {
                        ready.insert(key(child, &budget));
                    }
                }
            }
        }
        (order, budget)
    }

    /// The entries every raise to seven among `hashes` is signed on, directly or through
    /// others (see [`crate::budget`]): of the `Level` entries naming seven or more that this
    /// copy judged and that have every entry before them here. `None` if there is none.
    /// Raises to seven are judged on a group below seven, so none is signed on another:
    /// what one is signed on and another not was written apart from that other. A raise
    /// written later on entries from before only takes entries out of these, never in.
    ///
    /// With them, the raises that settle them: each takes out some the others before it, by
    /// how much they are signed on and then hash, leave. Those are never spare, so that a
    /// copy that lacks one gets it with the next sync, and every copy settles the same
    /// (audit 21-Dec, CS204); there are at most as many as entries they take out.
    fn before_seven<'a>(
        &self,
        hashes: impl Iterator<Item = &'a EntryHash>,
    ) -> Option<(Entries, Entries)> {
        let mut raised: Vec<(BTreeSet<EntryHash>, EntryHash)> = Vec::new();
        for hash in hashes {
            let raises = matches!(self.entries[hash].body, Body::Level { level }
                if Level::numbered(level) >= Some(Level::Seven));
            if !raises || self.unjudged.contains(hash) {
                continue;
            }
            let seen = self.ancestors(hash);
            if !seen.iter().all(|h| self.entries.contains_key(h)) {
                continue;
            }
            raised.push((seen, *hash));
        }
        raised.sort_by_key(|(seen, hash)| (seen.len(), *hash));
        let mut raised = raised.into_iter();
        let (mut common, first) = raised.next()?;
        let mut by = vec![first];
        for (seen, hash) in raised {
            let before = common.len();
            common.retain(|h| seen.contains(h));
            if common.len() < before {
                by.push(hash);
            }
        }
        Some((common.into_iter().collect(), by.into_iter().collect()))
    }

    /// Of the moves among `hashes`, those that go past the ceiling in a log ordered at seven
    /// (see [`crate::budget`]): one of each member that did not leave, that of the smallest
    /// hash, and of [`MOVES_IN_RESERVE`] members at most, those highest on the ladder where
    /// they wrote theirs (nobody stands higher there than a member above lets it), then by
    /// hash. Only those with every entry before them here. Which they are depends only on the
    /// moves kept, and leaving out one that is not among them changes nothing of it.
    fn reserved_moves<'a>(&self, hashes: impl Iterator<Item = &'a EntryHash>) -> Entries {
        let mut by: BTreeMap<DevicePublicKey, EntryHash> = BTreeMap::new();
        for hash in hashes {
            let entry = &self.entries[hash];
            if Moved::of(&entry.body).is_none()
                || by.get(&entry.author).is_some_and(|had| had <= hash)
                || self.left(&entry.author)
                || !(self.ancestors(hash).iter()).all(|h| self.entries.contains_key(h))
                || !self.moves(hash)
            {
                continue;
            }
            by.insert(entry.author, *hash);
        }
        if by.len() <= MOVES_IN_RESERVE {
            return by.into_values().collect();
        }
        let mut ranked: Vec<(usize, EntryHash)> = by
            .into_iter()
            .map(|(author, hash)| (self.rank_where_written(&hash, &author), hash))
            .collect();
        ranked.sort_unstable();
        ranked.truncate(MOVES_IN_RESERVE);
        ranked.into_iter().map(|(_, hash)| hash).collect()
    }

    /// Where `author` stood on the ladder as entry `hash`, its own, saw the group; kept once
    /// every entry before it is judged, as [`Self::moves`] is.
    fn rank_where_written(&self, hash: &EntryHash, author: &DevicePublicKey) -> usize {
        let lock = || {
            self.cache
                .ranks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        if let Some(rank) = lock().get(hash) {
            return *rank;
        }
        let before = self.ancestors(hash);
        let judged = !self.unjudged.contains(hash) && before.is_disjoint(&self.unjudged);
        let rank = (self.state_of(before.into_iter().collect()))
            .rank(author)
            .unwrap_or(usize::MAX);
        if judged {
            lock().insert(*hash, rank);
        }
        rank
    }

    /// The levels the common order of `before` and `rest` may be worked out at, highest
    /// first: those `Level` entries among them that this copy judged name, and level two.
    /// The order places every entry at once, those before a `Level` entry too, so a level
    /// that orders otherwise orders so the whole log of a group raised to it.
    fn order_levels(&self, before: &[EntryHash], rest: &[EntryHash]) -> Vec<Level> {
        let named: BTreeSet<Level> = (before.iter().chain(rest))
            .filter(|h| !self.unjudged.contains(*h))
            .filter_map(|h| match self.entries[h].body {
                Body::Level { level } => Level::numbered(level),
                _ => None,
            })
            .chain([Level::Two])
            .collect();
        named.into_iter().rev().collect()
    }

    /// The group without its room rules that the entries `before` make on their own, every
    /// entry before each of them among them: what a log of just those settles (see
    /// [`GroupLog::state`]), without copying them into one. What it is used for (judging an
    /// entry, whether a rotation was needed, what a Commit saw) never reads the rules.
    pub(crate) fn state_of(&self, before: Vec<EntryHash>) -> GroupState {
        self.view_of(before).0
    }

    /// [`Self::state_of`], and the runs those entries make (see [`Budget`]).
    pub(crate) fn view_of(&self, before: Vec<EntryHash>) -> View {
        let (hashes, budget) = self.order_after(&[], |_| None, before);
        let order = Order::of(hashes);
        let state = GroupState::clone(&self.settle(&order, &budget).state);
        (state, budget)
    }

    /// The group without its room rules after the entries of `order`, the common order (see
    /// [`GroupLog::state`]): the rules in it apply later, on top, and no loss outranks them.
    /// `over` are the entries of `order` past their author's run, which never apply.
    ///
    /// Level four holds some rotations and removals to every member their authors saw, those
    /// a raise to four that applies was not signed on ([`GroupLog::held_to_four`]): which
    /// raises apply is taken from the group worked out holding none, so that what the rule
    /// refuses (a removal of the raise's author, say) never decides whether it holds. The
    /// group is worked out again holding them only when one of them leaves someone out.
    fn settle(&self, order: &Order, budget: &Budget) -> Settled {
        let free = self.settle_holding(order, budget, Arc::default());
        let raises: Vec<&EntryHash> = (free.state.applied.iter())
            .filter(|h| raises_to_four(&self.entries[*h]))
            .collect();
        if raises.is_empty() {
            return free;
        }
        let held = self.held_to_four(&order.hashes, &raises);
        if held.iter().all(|h| self.rotation_needed(h).for_all) {
            return Settled {
                held: Arc::new(held),
                ..free
            };
        }
        self.settle_holding(order, budget, Arc::new(held))
    }

    /// [`Self::settle`] holding to level four the rotations and removals in `held`.
    ///
    /// One move at most applies. Below level seven only the first member moves a group, and
    /// the first move in the order applies. From seven any manager moves a nearly full log,
    /// and of moves written apart from each other the one by the member highest on the ladder
    /// applies, however late it was signed: otherwise a manager could sign one onto entries
    /// from before the move the members follow, and take the group back from the log they went
    /// to (audit 21-Dec, CS201). That ladder is the one the group has with no move applied at
    /// all, so which move applies never changes it (audit 22-Dec, M2); a member no longer in it
    /// (removed apart from its move) goes after the others. A move that does not hold where
    /// it alone may apply (a loss before it outranks it) leaves it to the next, for good, and
    /// of each member only the first [`MOVES_TRIED_EACH`] are tried, the one that goes into
    /// the reserve first.
    ///
    /// The ceiling decides none of it (audit 23-Dec, H1): what a move is signed on applies
    /// with it though a flood its author had not seen puts those entries past the ceiling
    /// ([`Self::back_with`]), and on the ladder that settles which move applies, what each of
    /// them is signed on. Otherwise a member below could undo its own way down the ladder, or
    /// the other author's way up, by filling the log on what it saw before.
    fn settle_holding(
        &self,
        order: &Order,
        budget: &Budget,
        held: Arc<BTreeSet<EntryHash>>,
    ) -> Settled {
        if budget.level() < Level::Seven || !budget.has_moves() {
            return self.settle_moving(order, budget, held, Moving::First, Entries::default());
        }
        let mut by: HashMap<DevicePublicKey, usize> = HashMap::new();
        let mut moves: Vec<EntryHash> = (order.hashes.iter())
            .filter(|h| Moved::of(&self.entries[*h].body).is_some())
            .filter(|h| !budget.over.contains(*h) && self.moves(h))
            .copied()
            .collect();
        // Those of one member, but the one in the reserve, and of members no longer in, stay
        // as the order has them.
        moves.sort_by_key(|h| !budget.reserves(h));
        moves.retain(|h| {
            let tried = by.entry(self.entries[h].author).or_default();
            *tried += 1;
            *tried <= MOVES_TRIED_EACH
        });
        by.retain(|author, _| !self.left(author));
        moves.retain(|h| by.contains_key(&self.entries[h].author));
        moves.sort_by_key(|h| order.place[h]);
        let backs: HashMap<EntryHash, Entries> =
            (moves.iter().map(|h| (*h, self.back_with(h, budget)))).collect();
        let all: Entries = backs.values().flatten().copied().collect();
        let on = self.settle_moving(order, budget, held.clone(), Moving::None, all);
        moves.sort_by_key(|h| {
            let author = &self.entries[h].author;
            let rank = on.state.rank(author).unwrap_or(usize::MAX);
            (rank, !budget.reserves(h))
        });
        for hash in moves {
            let back = backs[&hash].clone();
            let settled = self.settle_moving(order, budget, held.clone(), Moving::Only(hash), back);
            if settled.still && settled.state.moved.is_some() {
                return settled;
            }
        }
        if on.back.is_empty() {
            return on;
        }
        self.settle_moving(order, budget, held, Moving::None, Entries::default())
    }

    /// Of the entries `budget` holds past the ceiling, those move `hash` is signed on, directly
    /// or through others, that were not past it where that move was written: they apply with
    /// it. Every copy that keeps the move keeps them.
    fn back_with(&self, hash: &EntryHash, budget: &Budget) -> Entries {
        if budget.past_ceiling().is_empty() {
            return Entries::default();
        }
        let before = self.ancestors(hash);
        let mut back: Entries = (before.iter())
            .filter(|h| budget.past_ceiling().contains(*h))
            .copied()
            .collect();
        if back.is_empty() {
            return back;
        }
        let lock = || {
            self.cache
                .past
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let noted = lock().get(hash).cloned();
        let past = noted.unwrap_or_else(|| {
            let judged = !self.unjudged.contains(hash) && before.is_disjoint(&self.unjudged);
            let (_, there) = self.view_of(before.into_iter().collect());
            let past = Arc::new(there.past_ceiling().clone());
            if judged {
                lock().insert(*hash, past.clone());
            }
            past
        });
        back.retain(|h| !past.contains(h));
        back
    }

    /// [`Self::settle_holding`], where of the moves those `moving` says may apply, and the
    /// entries in `back` do though they are past the ceiling.
    fn settle_moving(
        &self,
        order: &Order,
        budget: &Budget,
        held: Arc<BTreeSet<EntryHash>>,
        moving: Moving,
        back: Entries,
    ) -> Settled {
        let over: &Entries = &over_but(budget, &back);
        #[cfg(any(test, feature = "counts"))]
        crate::work::settled();
        let hashes = &order.hashes;
        let graph = OnceCell::new();
        let mut outranked = BTreeMap::new();
        let mut state = self.apply_in_order(order, &outranked, (budget, over), &held, moving);
        // Losses come from what applied, and what applies depends on what was refused: go on
        // until nothing changes. A loss is only ever signed by someone above, so that comes
        // within a round for each loss; past that, the last round stands, the same everywhere.
        // Those past their run never apply, so they do not count.
        let losses = hashes
            .iter()
            .filter(|h| {
                matches!(
                    self.entries[*h].body,
                    Body::Remove { .. } | Body::Leave | Body::Demote { .. }
                ) && !over.contains(*h)
            })
            .count();
        let mut still = false;
        for _ in 0..=losses {
            let next = self.outranked(order, &graph, &state, over);
            if next == outranked {
                still = true;
                break;
            }
            outranked = next;
            state = self.apply_in_order(order, &outranked, (budget, over), &held, moving);
        }
        Settled {
            state: Arc::new(state),
            outranked,
            still,
            held,
            back: Arc::new(back),
        }
    }

    /// The group after the entries of `order`, where of the moves those `moving` says may
    /// apply, one at most.
    fn apply_in_order(
        &self,
        order: &Order,
        outranked: &BTreeMap<EntryHash, EntryHash>,
        (budget, over): (&Budget, &Entries),
        held: &BTreeSet<EntryHash>,
        moving: Moving,
    ) -> GroupState {
        let mut state = GroupState::default();
        state.log_level = budget.level();
        // Who left, anywhere in the log: a move by one of them never applies, so that a
        // first member that left cannot move the group on what it saw before (see
        // [`Level::Five`]).
        let left = std::cell::OnceCell::new();
        let leavers = || -> BTreeSet<DevicePublicKey> {
            (order.hashes.iter())
                .filter(|h| !over.contains(*h))
                .filter(|h| matches!(self.entries[*h].body, Body::Leave))
                .map(|h| self.entries[h].author)
                .collect()
        };
        for hash in &order.hashes {
            let entry = &self.entries[hash];
            if entry.body.is_room_rule() {
                continue;
            }
            if over.contains(hash) {
                state.refuse(*hash, budget.why_over(hash));
            } else if state.log_level >= Level::Five
                && Moved::of(&entry.body).is_some()
                && !(self.moves(hash) && !left.get_or_init(leavers).contains(&entry.author))
            {
                state.refuse(*hash, crate::state::NOT_A_MOVE);
            } else if outranked.contains_key(hash) {
                state.refuse_kept(*hash, entry, OUTRANKED);
            } else if !moving.may(hash) && Moved::of(&entry.body).is_some() {
                state.refuse(*hash, crate::state::MOVED_BY_ONE_ABOVE);
            } else {
                let needed = self.seen_to_apply(&state, hash, entry, held);
                let before = |h: &EntryHash| self.is_before(&order.place, &entry.parents, h);
                state.apply(*hash, entry, needed, &before);
            }
        }
        state
    }

    /// Whether `target` is one of `parents` or before one of them, all placed in the order
    /// whose places `place` gives: the walk back stops at `target`'s place, since nothing
    /// before it in the order comes after it in the graph.
    pub(crate) fn is_before(
        &self,
        place: &HashMap<EntryHash, usize>,
        parents: &[EntryHash],
        target: &EntryHash,
    ) -> bool {
        let Some(&low) = place.get(target) else {
            return false;
        };
        let mut seen = HashSet::new();
        let mut todo = parents.to_vec();
        while let Some(hash) = todo.pop() {
            if hash == *target {
                return true;
            }
            match place.get(&hash) {
                Some(&at) if at > low && seen.insert(hash) => {
                    todo.extend(self.entries[&hash].parents.iter().copied());
                }
                _ => {}
            }
        }
        false
    }

    /// `parents` and every entry before them, placed in the order whose places `place`
    /// gives, down to place `low`: those before an entry signed on `parents`.
    fn before_within(
        &self,
        place: &HashMap<EntryHash, usize>,
        parents: &[EntryHash],
        low: usize,
    ) -> HashSet<EntryHash> {
        let mut seen = HashSet::new();
        let mut todo = parents.to_vec();
        while let Some(hash) = todo.pop() {
            if place.get(&hash).is_some_and(|at| *at >= low) && seen.insert(hash) {
                todo.extend(self.entries[&hash].parents.iter().copied());
            }
        }
        seen
    }

    /// Where each room rule of `order`, the common order, stands from the losses of its
    /// author in `state`, the group as the rest of the order settles it (see [`Stands`]).
    /// `over` are the entries of `order` past their author's run, which never apply. For each
    /// author with rules and losses, the graph is walked once from each of its rules, or
    /// once from each of its losses if it has fewer, and only as far as the first or last
    /// place of the other side.
    fn stands_of(&self, order: &Order, state: &GroupState, over: &Entries) -> Stands {
        let mut stands = Stands::default();
        for hash in &order.hashes {
            let entry = &self.entries[hash];
            if entry.body.is_room_rule() && !over.contains(hash) {
                stands.by.entry(entry.author).or_default().push(*hash);
            }
        }
        let mut graph = None;
        for (author, rules) in &stands.by {
            let losses: Vec<usize> = state.losses_of(author).map(|h| order.place[h]).collect();
            let (Some(&first_loss), Some(&last_loss)) = (losses.iter().min(), losses.iter().max())
            else {
                continue;
            };
            let graph = graph.get_or_insert_with(|| Graph::of(self, order));
            let rules: Vec<usize> = rules.iter().map(|h| order.place[h]).collect();
            let mut found = vec![RuleStand::default(); rules.len()];
            if rules.len() <= losses.len() {
                for (stand, &rule) in found.iter_mut().zip(&rules) {
                    let before = Graph::reach(&graph.parents, rule, |i| i >= first_loss);
                    let after = Graph::reach(&graph.children, rule, |i| i <= last_loss);
                    for (n, &loss) in losses.iter().enumerate() {
                        if before[loss] {
                            continue;
                        }
                        if after[loss] {
                            stand.first_after.get_or_insert(n);
                        } else {
                            stand.apart = true;
                            break;
                        }
                    }
                }
            } else {
                let (first_rule, last_rule) = (rules[0], rules[rules.len() - 1]);
                for (n, &loss) in losses.iter().enumerate() {
                    let later = Graph::reach(&graph.children, loss, |i| i <= last_rule);
                    let earlier = Graph::reach(&graph.parents, loss, |i| i >= first_rule);
                    for (stand, &rule) in found.iter_mut().zip(&rules) {
                        if stand.apart || later[rule] {
                            continue;
                        }
                        if earlier[rule] {
                            stand.first_after.get_or_insert(n);
                        } else {
                            stand.apart = true;
                        }
                    }
                }
            }
            for (&rule, stand) in rules.iter().zip(found) {
                if stand != RuleStand::default() {
                    stands.of.insert(order.hashes[rule], stand);
                }
            }
        }
        stands
    }

    /// Entries that a removal, demotion or leave applied in `state` outranks (see
    /// [`GroupLog::state`]), each with the first such loss in the order. An entry's
    /// ancestors and descendants are all in the order, room rules among them, so the walks
    /// stay there.
    fn outranked(
        &self,
        order: &Order,
        graph: &OnceCell<Graph>,
        state: &GroupState,
        over: &Entries,
    ) -> BTreeMap<EntryHash, EntryHash> {
        // What a demotion outranks: from level three, an invite that names who lets its
        // device in too, which level two reads as a kind it does not know.
        // And from level five, a move, which only the first member writes.
        let needs_rank = |body: &Body| {
            body.needs_rank()
                || (state.level >= Level::Three && NamedInvite::of(body).is_some())
                || (state.log_level >= Level::Five && Moved::of(body).is_some())
        };
        // The device that lost something, the entry, and whether it lost only its place.
        let losses: Vec<(DevicePublicKey, EntryHash, bool)> = state
            .applied
            .iter()
            .filter_map(|h| match &self.entries[h].body {
                Body::Remove { member, .. } => Some((*member, *h, false)),
                Body::Leave => Some((self.entries[h].author, *h, false)),
                Body::Demote { member } => Some((*member, *h, true)),
                _ => None,
            })
            .collect();
        let mut out = BTreeMap::new();
        if losses.is_empty() {
            return out;
        }
        // What each device signed, and the joins with each device's invites: the only
        // entries a loss of that device can outrank.
        let mut signed: BTreeMap<DevicePublicKey, Vec<usize>> = BTreeMap::new();
        let mut invited: BTreeMap<DevicePublicKey, Vec<usize>> = BTreeMap::new();
        for (i, hash) in order.hashes.iter().enumerate() {
            let entry = &self.entries[hash];
            if entry.body.is_room_rule() || over.contains(hash) {
                continue;
            }
            signed.entry(entry.author).or_default().push(i);
            if let Body::Join { ticket, .. } = &entry.body {
                invited.entry(ticket.issuer).or_default().push(i);
            }
        }
        for (device, loss, place_only) in losses {
            let at = order.place[&loss];
            let suspects: Vec<usize> = signed
                .get(&device)
                .into_iter()
                .flatten()
                .filter(|i| !place_only || needs_rank(&self.entries[&order.hashes[**i]].body))
                .chain(invited.get(&device).into_iter().flatten())
                .filter(|i| **i != at)
                .copied()
                .collect();
            // Most who lose something signed nothing else: no need to walk the log for them.
            let (Some(&low), Some(&high)) = (suspects.iter().min(), suspects.iter().max()) else {
                continue;
            };
            let graph = graph.get_or_init(|| Graph::of(self, order));
            let before = Graph::reach(&graph.parents, at, |i| i >= low);
            let after = Graph::reach(&graph.children, at, |i| i <= high);
            for i in suspects {
                if !before[i] && !after[i] {
                    out.entry(order.hashes[i]).or_insert(loss);
                }
            }
        }
        out
    }

    /// The secret in the box entry `hash` holds for `identity`, if it opens: opened once
    /// per entry and device.
    pub(crate) fn open_box(
        &self,
        hash: &EntryHash,
        epoch: &crate::entry::EpochId,
        sealed: &fogata_crypto::Sealed,
        identity: &DeviceIdentity,
    ) -> Option<Arc<GroupSecret>> {
        self.opened_once(hash, identity, || {
            sealed
                .open(identity, &secret_context(&self.group_id(), epoch))
                .ok()
        })
    }

    /// [`Self::open_box`] for a hybrid box, of a [`crate::PqBoxes`] entry `hash`.
    pub(crate) fn open_hybrid_box(
        &self,
        hash: &EntryHash,
        epoch: &crate::entry::EpochId,
        sealed: &fogata_crypto::HybridSealed,
        identity: &DeviceIdentity,
    ) -> Option<Arc<GroupSecret>> {
        self.opened_once(hash, identity, || {
            sealed
                .open(identity, &secret_context(&self.group_id(), epoch))
                .ok()
        })
    }

    fn opened_once(
        &self,
        hash: &EntryHash,
        identity: &DeviceIdentity,
        open: impl FnOnce() -> Option<zeroize::Zeroizing<Vec<u8>>>,
    ) -> Option<Arc<GroupSecret>> {
        let key = (*hash, identity.public_key());
        let lock = || {
            self.cache
                .opened
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        if let Some(opened) = lock().get(&key) {
            return opened.clone();
        }
        let opened = open()
            .and_then(|bytes| GroupSecret::from_bytes(&bytes).ok())
            .map(Arc::new);
        lock().insert(key, opened.clone());
        opened
    }
}
