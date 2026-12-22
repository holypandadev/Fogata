//! Direct calls between friends. The caller makes a group with the two of them for the call,
//! rings the friend over their friend connection with that group's log, and both meet in the
//! group's room, with everything a room has: voice, cameras, screens, chat and files. The
//! group is never saved nor listed, and it goes when the call ends.
//!
//! Anyone in a call can ring their own friends into it, up to [`MAX_IN_CALL`] people: the
//! friend is added to the call's group (every member is a manager, appointed by the one who
//! made it) and invited with its log. A call goes on while anyone is in it; the last one
//! left waits [`ALONE_MS`] for the others to come back, and someone who left can come back
//! while it goes on by calling one who is still in it.
//!
//! Those still in a call tell the friends who left it, now and then, that it goes on
//! ([`CallSignal::Going`]), and that they left it when they do: so a device that left knows
//! which friends it can go back to. When a call is over for a device, a line in its chat
//! with each friend it was in the call with says who started it and how long it lasted.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use fogata_crypto::{DevicePublicKey, GroupId};
use fogata_friends::{CallMessage, CallSignal, FriendBook};
use fogata_state::{Body, Entry, GroupLog};

use crate::{Core, CoreEvent, Inner, Person, State, direct, now_ms};

/// What tests run on a call with a friend just before this device starts entering its
/// room, given the call's group, to end the call meanwhile.
#[cfg(test)]
type Meanwhile = Box<dyn FnOnce(&Inner, GroupId) + Send>;
#[cfg(test)]
static ENTERING: std::sync::Mutex<Option<HashMap<DevicePublicKey, Meanwhile>>> =
    std::sync::Mutex::new(None);

/// What tests run at a point of a call's handling (see [`meanwhile`]): something that comes
/// between this device deciding what to do with a call and doing it.
#[cfg(test)]
type Pause =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;
#[cfg(test)]
static PAUSES: std::sync::Mutex<Option<HashMap<(&'static str, GroupId), Pause>>> =
    std::sync::Mutex::new(None);

/// Runs what a test set to happen at `point` of the handling of call `group`.
async fn meanwhile(_point: &'static str, _group: GroupId) {
    #[cfg(test)]
    {
        let pause = PAUSES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_default()
            .remove(&(_point, _group));
        if let Some(pause) = pause {
            pause().await;
        }
    }
}

/// Runs what a test set to happen as this device starts entering the room of call `group`
/// with `with`.
fn entering(_inner: &Inner, _with: DevicePublicKey, _group: GroupId) {
    #[cfg(test)]
    {
        let meanwhile = ENTERING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_default()
            .remove(&_with);
        if let Some(meanwhile) = meanwhile {
            meanwhile(_inner, _group);
        }
    }
}

/// How long a call rings before it counts as not answered.
pub const RING_MS: u64 = 30_000;

/// The one called gives up waiting a little later, in case the caller's "stop" is lost.
const RING_GRACE_MS: u64 = 10_000;

/// How long the room of a call just answered has to show who is in it before this device
/// counts as alone there. The one that rang was in it already.
const SEEN_MS: u64 = 5_000;

/// How long the last one left in a call waits for the others to come back, and how long
/// someone who left can come back by calling one who is still in it.
pub const ALONE_MS: u64 = 60_000;

/// Most people in a call at once, those rung into it included.
pub const MAX_IN_CALL: usize = 8;

/// How often those in a call tell the friends who left it that it goes on.
const GOING_EVERY_MS: u64 = 15_000;

/// Someone in a call this device left counts as still in it this long after it last said
/// so: past it, a lost message or a device gone quiet no longer keeps the call going here.
const GONE_AFTER_MS: u64 = 40_000;

/// Steps travel apart and may come out of order: that someone is still in a call this
/// device left counts only this long after it said it left.
const LEFT_SETTLES_MS: u64 = 5_000;

/// How often a call this device left is checked for those gone quiet.
const LEFT_CHECK_MS: u64 = 5_000;

/// The longest a call counts as lasting: someone in it who says it started earlier is
/// taken to mean this long.
const LONGEST_CALL_MS: u64 = 48 * 3600 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPhase {
    /// This device rings the friend.
    Ringing,
    /// The friend rings this device.
    Incoming,
    /// This device is in the call.
    Connected,
}

/// Why a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallEnd {
    /// Nobody answered in time.
    NoAnswer,
    /// The friend could not talk.
    Declined,
    /// The friend was in another call.
    Busy,
    /// The ring did not reach the friend.
    Unreachable,
    /// This device stopped ringing, or the friend stopped a ring crossed by this device's
    /// own call to it, which goes on.
    Cancelled,
    /// The friend rang and stopped before this device answered.
    Missed,
    /// The friend rang while this device was in another call, and heard it was busy.
    MissedInCall,
    /// The friend rang while this device appeared offline (it had not heard yet), and the
    /// ring was declined.
    MissedOffline,
    /// Another session of this device (the same identity open on another computer)
    /// answered or declined the friend's ring first.
    Elsewhere,
    /// The friend hung up (an older device, whose calls end when one of the two leaves).
    HungUp,
    /// This device hung up.
    Ended,
    /// The friend's device is too old to join a call of more than two.
    Outdated,
    /// Everyone else left, and nobody came back in [`ALONE_MS`].
    Alone,
}

#[derive(Clone, Debug)]
pub struct CallView {
    pub group: GroupId,
    /// Who rang this device, or the friend this device rang first.
    pub with: Person,
    pub outgoing: bool,
    pub phase: CallPhase,
    /// When it started ringing, or when it was answered.
    pub since_ms: u64,
    /// Everyone else in the call's group, in the order they were added.
    pub members: Vec<Person>,
    /// Friends this device rings into the call now.
    pub adding: Vec<Person>,
    /// Those who left the call's room in the last [`ALONE_MS`], and may come back.
    pub away: Vec<Person>,
    /// Since when this device is the only one left, waiting for the others.
    pub alone_since_ms: Option<u64>,
    /// Why this device cannot ring anyone into the call now; none when it can.
    pub add_blocked: Option<String>,
}

pub(crate) struct CallEntry {
    /// Which call of this run it is: one that rings again after it ended is another.
    serial: u64,
    with: DevicePublicKey,
    outgoing: bool,
    phase: CallPhase,
    since_ms: u64,
    log: GroupLog,
    /// Friends this device rings into the call, since when.
    adding: HashMap<DevicePublicKey, u64>,
    /// Friends in the call that said they take calls of more than two.
    capable: HashSet<DevicePublicKey>,
    /// Friends told that this device does.
    told: HashSet<DevicePublicKey>,
    /// Those who left the call's room, and when.
    left: HashMap<DevicePublicKey, u64>,
    /// Since when this device is the only one left in the call.
    alone_since: Option<u64>,
    /// When the call was answered, by this device's clock: the earliest of when it was
    /// answered here and what those in it said when this device came in.
    started_ms: Option<u64>,
    /// Everyone seen in the call's room.
    seen: HashSet<DevicePublicKey>,
    /// The name the one who started the call went under in its room, as seen here: what
    /// it is noted under when nothing else here names it (see [`name_of`]).
    starter_nick: Option<String>,
    /// Whether anything came from another device since the call was answered, or one came
    /// into its room: a call answered here whose answer never arrived has had none.
    heard: bool,
    /// Those who left are told now and then that the call goes on.
    telling: bool,
    /// Whether this device started entering the call's room (see [`enter`]).
    entered: bool,
    /// Whether this device hangs up the call: it is no longer waited in, nor hung up twice.
    ending: bool,
    /// A friend's ring answered by itself (see [`answered_at_once`]), until the friend is
    /// told: hung up meanwhile, it is declined as a ring not answered.
    answering: bool,
    /// The call this one is answered in place of (see [`take_back`]): hanging that one up
    /// means this one, for as long as this one lasts.
    replaces: Option<GroupId>,
    /// A friend's ring answered here at once (see [`answered_at_once`]).
    at_once: bool,
    /// The friend this device rang counted as answering by coming into the call's room (see
    /// [`on_joined`]), and its own answer not heard yet: a `Decline` still to come (it hung
    /// up as it answered by itself) ends the call as declined.
    joined_answer: bool,
    /// Those who said they left the call (`Cancel`, `End`) and did not come back since: no
    /// longer in it, though its room may still show them a moment.
    said_left: HashSet<DevicePublicKey>,
}

impl CallEntry {
    fn new(with: DevicePublicKey, outgoing: bool, phase: CallPhase, log: GroupLog) -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let now = now_ms();
        Self {
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
            with,
            outgoing,
            phase,
            since_ms: now,
            log,
            adding: HashMap::new(),
            capable: HashSet::new(),
            told: HashSet::new(),
            left: HashMap::new(),
            alone_since: None,
            started_ms: (phase == CallPhase::Connected).then_some(now),
            seen: if phase == CallPhase::Connected {
                HashSet::from([with])
            } else {
                HashSet::new()
            },
            starter_nick: None,
            heard: false,
            telling: false,
            entered: false,
            ending: false,
            answering: false,
            replaces: None,
            at_once: false,
            joined_answer: false,
            said_left: HashSet::new(),
        }
    }

    /// What tells someone that the call goes on with this device in it.
    fn going(&self, now: u64) -> CallSignal {
        let started = self.started_ms.unwrap_or(self.since_ms);
        CallSignal::Going {
            age_ms: now.saturating_sub(started),
            together_ms: self.alone_since.unwrap_or(now).saturating_sub(started),
        }
    }

    /// Whether `device` takes part in this call: a member of its group, or a friend rung
    /// into it from here.
    fn knows(&self, device: &DevicePublicKey) -> bool {
        *device == self.with
            || self.adding.contains_key(device)
            || self.log.shared_state().is_member(device)
    }

    /// This device rings, is rung, or talks with someone: a ring from anyone else is busy.
    /// The last one left in a call, waiting, is not, nor a call being hung up, which stays
    /// listed beside the next call a moment, until its hang-up is done.
    fn busy(&self) -> bool {
        !self.ending && (self.phase != CallPhase::Connected || self.alone_since.is_none())
    }
}

/// A call this device left while others were still in it: calling one of them while they
/// are still in it brings this device back into that call.
pub(crate) struct LeftCall {
    log: GroupLog,
    /// When this device left; it also tells this record from a later one of the same call.
    at_ms: u64,
    capable: HashSet<DevicePublicKey>,
    /// When the call was answered, by this device's clock.
    started_ms: u64,
    /// The last moment two or more people were in the call, as far as this device knows.
    together_until: u64,
    /// Everyone seen in the call.
    seen: HashSet<DevicePublicKey>,
    /// The name its starter went under in its room (see [`CallEntry::starter_nick`]).
    starter_nick: Option<String>,
    /// Those still in the call as far as this device knows, with when each last said so (or
    /// was seen in it), and whether someone else was in it with them then.
    inside: HashMap<DevicePublicKey, (u64, bool)>,
    /// Those who said they left it, and when.
    gone: HashMap<DevicePublicKey, u64>,
}

impl LeftCall {
    /// `from`, in the call, says it goes on (see [`CallSignal::Going`]). Returns whether it
    /// was not known to be in it.
    fn going(&mut self, from: DevicePublicKey, age_ms: u64, together_ms: u64, now: u64) -> bool {
        if self
            .gone
            .get(&from)
            .is_some_and(|at| now.saturating_sub(*at) < LEFT_SETTLES_MS)
        {
            return false;
        }
        let their_start = said_start(&self.log, age_ms, now);
        let together_until = their_start.saturating_add(together_ms).min(now);
        self.started_ms = self.started_ms.min(their_start);
        self.together_until = self.together_until.max(together_until);
        self.seen.insert(from);
        // Two or more until this moment, give or take the way here.
        let together = now.saturating_sub(together_until) < LEFT_SETTLES_MS;
        self.inside.insert(from, (now, together)).is_none()
    }

    /// `from` left the call. Returns whether it was known to be in it.
    fn left(&mut self, from: DevicePublicKey, now: u64) -> bool {
        self.gone.insert(from, now);
        match self.inside.remove(&from) {
            Some((_, together)) => {
                // It was not alone: two or more were in the call until now.
                if together {
                    self.together_until = self.together_until.max(now);
                }
                true
            }
            None => false,
        }
    }

    /// Forgets those not heard from in [`GONE_AFTER_MS`]. Returns whether anyone is still
    /// in the call.
    fn prune(&mut self, now: u64) -> bool {
        self.inside
            .retain(|_, (at, _)| now.saturating_sub(*at) < GONE_AFTER_MS);
        !self.inside.is_empty()
    }

    /// Whether calling `friend` now brings this device back into the call: it is still in
    /// it, and its device takes a call of more than two when this one was of two.
    fn returnable(&self, friend: &DevicePublicKey, now: u64) -> bool {
        let state = self.log.shared_state();
        let members = &state.members;
        self.inside
            .get(friend)
            .is_some_and(|(at, _)| now.saturating_sub(*at) < GONE_AFTER_MS)
            && members.contains_key(friend)
            && (members.len() > 2 || self.capable.contains(friend))
    }

    /// How long the call lasted, as far as this device knows.
    fn lasted_ms(&self) -> u64 {
        self.together_until.saturating_sub(self.started_ms)
    }
}

/// When someone in the call `log` says it started, `age_ms` before `now`: never before its
/// group was made (by the clock of the one who made it), nor more than [`LONGEST_CALL_MS`]
/// before now. Anyone in a call says so, and the start shows in every chat the call is
/// noted in.
fn said_start(log: &GroupLog, age_ms: u64, now: u64) -> u64 {
    let made = log
        .root()
        .and_then(|root| log.get(&root))
        .map_or(0, |e| e.time_ms);
    now.saturating_sub(age_ms.min(LONGEST_CALL_MS))
        .max(made.min(now))
}

/// The call `group` is answered here, or this device is back in it: a record of having left
/// it goes, and the call keeps that record's start and those seen in it.
fn answered(state: &mut State, group: GroupId) {
    let left = state.left_calls.remove(&group);
    let Some(call) = state.calls.get_mut(&group) else {
        return;
    };
    let now = now_ms();
    call.phase = CallPhase::Connected;
    call.since_ms = now;
    let earlier = left.as_ref().map(|l| l.started_ms);
    call.started_ms = Some(
        [call.started_ms, earlier]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(now),
    );
    call.seen.insert(call.with);
    if let Some(left) = left {
        call.seen.extend(left.seen);
        call.capable.extend(left.capable);
        call.starter_nick = call.starter_nick.take().or(left.starter_nick);
    }
}

impl Core {
    /// Rings a friend who is online: makes the call's group, enters its room (leaving any
    /// other) and rings for [`RING_MS`]. Returns the call's group. A call ringing here from
    /// another friend is declined first: one call at a time. A call ringing here from this
    /// friend is answered instead, and its group returned. A friend still in a call this
    /// device left, or one who left the call this device waits in, is rung into that call.
    pub async fn start_call(&self, friend: DevicePublicKey) -> Result<GroupId> {
        let book = self
            .inner
            .node
            .friends()
            .await?
            .context("this device has no profile")?;
        let name = book
            .friends
            .get(&friend)
            .map(|f| f.profile.name.clone())
            .context("only friends can be called")?;
        let now = now_ms();
        let (waiting_here, back) = {
            let state = self.inner.lock();
            if !state.friends_online.contains_key(&friend) || state.hidden.contains(&friend) {
                bail!("{name} is offline");
            }
            let waiting_here = state
                .calls
                .iter()
                .find(|(_, c)| {
                    c.phase == CallPhase::Connected
                        && !c.ending
                        && c.alone_since.is_some()
                        && c.log.shared_state().is_member(&friend)
                })
                .map(|(group, _)| *group);
            let back = state
                .left_calls
                .iter()
                .find(|(_, l)| l.returnable(&friend, now))
                .map(|(group, l)| {
                    (
                        *group,
                        l.log.clone(),
                        l.capable.clone(),
                        l.started_ms,
                        l.seen.clone(),
                    )
                });
            (waiting_here, back)
        };
        // The one this device waits for, alone in the call: rung back into it.
        if let Some(group) = waiting_here {
            ring_into(&self.inner, group, friend, &name).await?;
            return Ok(group);
        }
        let identity = &self.inner.identity;
        let (group, log, signal, capable, earlier) = match back {
            Some((group, log, capable, started, seen)) => {
                let entries = encode(&log);
                (
                    group,
                    log,
                    CallSignal::Invite { log: entries },
                    capable,
                    Some((started, seen)),
                )
            }
            None => {
                let mut log = GroupLog::create(identity, "Call", now)?;
                // Every member manages it, so anyone in the call can ring friends in.
                log.add(identity, friend, &name, now)?;
                let entries = encode(&log);
                (
                    log.group_id(),
                    log,
                    CallSignal::Ring { log: entries },
                    HashSet::new(),
                    None,
                )
            }
        };
        // Looked at and noted at once: a ring from the friend that comes in meanwhile is
        // either found here, or finds this call and crosses it.
        let (theirs, waiting, alone) = {
            let mut state = self.inner.lock();
            if state
                .calls
                .values()
                .any(|c| c.phase != CallPhase::Incoming && c.busy())
            {
                bail!("you are already in a call");
            }
            let theirs = state
                .calls
                .iter()
                .find(|(_, c)| c.with == friend && c.phase == CallPhase::Incoming)
                .map(|(group, _)| *group);
            let waiting: Vec<GroupId> = state
                .calls
                .iter()
                .filter(|(_, c)| c.with != friend && c.phase == CallPhase::Incoming)
                .map(|(group, _)| *group)
                .collect();
            // A call this device waits in alone ends for the new one.
            let alone: Vec<GroupId> = state
                .calls
                .iter()
                .filter(|(_, c)| c.phase == CallPhase::Connected)
                .map(|(group, _)| *group)
                .collect();
            // Going back into a call left keeps its record until the call is answered: a
            // ring that does not get through leaves it as it was.
            if theirs.is_none() {
                let mut entry = CallEntry::new(friend, true, CallPhase::Ringing, log.clone());
                entry.capable = capable;
                if let Some((started, seen)) = earlier {
                    entry.started_ms = Some(started);
                    entry.seen = seen;
                }
                state.calls.insert(group, entry);
            }
            (theirs, waiting, alone)
        };
        for other in waiting {
            let _ = self.decline_call(other).await;
        }
        // The friend rang first: both want to talk, so this device answers that call.
        if let Some(theirs) = theirs {
            self.accept_call(theirs).await?;
            return Ok(theirs);
        }
        for other in alone {
            let _ = self.end_call(other).await;
        }
        entering(&self.inner, friend, group);
        // The friend is rung only once this device is in the call's room. A ring no longer
        // here (hung up, or crossed by the friend's, answered instead) is not entered, looked
        // at with the call rooms held: entering would leave the room of the friend's call.
        let join = async {
            if !self.inner.lock().calls.contains_key(&group) {
                return Ok(());
            }
            self.join_room(group).await
        };
        let rung = enter(&self.inner, group, log, join).await;
        let rung = match rung {
            Ok(()) => send(&self.inner, friend, group, signal).await,
            Err(e) => Err(e),
        };
        // A friend already in the call's room when this device came in (a call it went back
        // to) answered it by being there (see `on_joined`): the ring not sent does not end it.
        let in_room = || {
            self.inner
                .lock()
                .calls
                .get(&group)
                .is_some_and(|c| c.phase == CallPhase::Connected)
        };
        if let Err(e) = rung
            && !in_room()
        {
            finish(&self.inner, group, CallEnd::Unreachable).await;
            let_go(&self.inner, group).await;
            return Err(e);
        }
        if !self.inner.lock().calls.contains_key(&group) {
            // Hung up, or crossed by the friend's call, before its room was entered here:
            // the friend hears it ended, after the ring.
            let _ = send(&self.inner, friend, group, CallSignal::Cancel).await;
            let_go(&self.inner, group).await;
            self.inner.emit(CoreEvent::CallsChanged);
            return Ok(group);
        }
        expire(
            Arc::downgrade(&self.inner),
            group,
            RING_MS,
            CallPhase::Ringing,
            CallEnd::NoAnswer,
        );
        self.inner.emit(CoreEvent::CallsChanged);
        Ok(group)
    }

    /// Answers a call that rings here: enters its room (leaving any other). A call this
    /// device rings or is in ends first: one call at a time.
    pub async fn accept_call(&self, group: GroupId) -> Result<()> {
        let others: Vec<GroupId> = {
            let state = self.inner.lock();
            state
                .calls
                .get(&group)
                .filter(|c| c.phase == CallPhase::Incoming)
                .context("that call no longer rings")?;
            state
                .calls
                .iter()
                .filter(|(g, c)| **g != group && c.phase != CallPhase::Incoming)
                .map(|(g, _)| *g)
                .collect()
        };
        for other in others {
            let _ = self.end_call(other).await;
        }
        let (with, log) = {
            let state = self.inner.lock();
            let call = state
                .calls
                .get(&group)
                .filter(|c| c.phase == CallPhase::Incoming)
                .context("that call no longer rings")?;
            (call.with, call.log.clone())
        };
        entering(&self.inner, with, group);
        // Answered here only once in its room and the friend told: a call whose room cannot
        // be entered ends as not answered (the friend hears it cannot be now), and keeps a
        // record of having left it before.
        let joined = enter(&self.inner, group, log, self.join_room(group)).await;
        if let Err(e) = joined {
            let _ = send(&self.inner, with, group, CallSignal::Decline).await;
            finish(&self.inner, group, CallEnd::Unreachable).await;
            let_go(&self.inner, group).await;
            return Err(e);
        }
        if let Err(e) = send(&self.inner, with, group, CallSignal::Accept).await {
            finish(&self.inner, group, CallEnd::Unreachable).await;
            let_go(&self.inner, group).await;
            return Err(e);
        }
        let ended = {
            let mut state = self.inner.lock();
            match state.calls.get(&group).map(|c| c.phase) {
                Some(CallPhase::Incoming) => {
                    answered(&mut state, group);
                    false
                }
                // Answered meanwhile, by a click before this one.
                Some(_) => return Ok(()),
                // The ring stopped meanwhile: the call ended, perhaps before its room was
                // entered here.
                None => true,
            }
        };
        if ended {
            let_go(&self.inner, group).await;
            bail!("that call no longer rings");
        }
        tell_capable(&self.inner, group, with).await;
        // The one that rang may be gone from its room by now, without a word that reached
        // this device: then this one waits there alone, and not for ever (audit 21-Dec,
        // CO210). Not looked at right now: the room takes a moment to show who is in it, and
        // meanwhile this device would seem to wait alone, and take a ring from someone else.
        check_alone_later(&self.inner, group);
        self.inner.emit(CoreEvent::CallsChanged);
        Ok(())
    }

    /// Does not answer a call that rings here; the caller hears that it cannot be now.
    pub async fn decline_call(&self, group: GroupId) -> Result<()> {
        let call = {
            let mut state = self.inner.lock();
            match state.calls.get(&group) {
                Some(c) if c.phase == CallPhase::Incoming => state.calls.remove(&group),
                _ => None,
            }
        };
        let call = call.context("that call no longer rings")?;
        let _ = send(&self.inner, call.with, group, CallSignal::Decline).await;
        self.inner.emit(CoreEvent::CallsChanged);
        Ok(())
    }

    /// Stops ringing, or hangs up. The others in the call go on without this device, which
    /// can come back by calling one of them while they are still in it.
    pub async fn end_call(&self, group: GroupId) -> Result<()> {
        // Looked at and noted at once: a call being hung up is not hung up twice, nor
        // waited in (see [`waited_for`]). A friend's ring answered by itself and not yet
        // told so is declined, as a ring not answered.
        let (group, with, phase) = {
            let mut state = self.inner.lock();
            // Hanging up a call another is answered in place of means that other one, which
            // the person is in or about to be in; a call being hung up already counts as gone.
            let instead = state
                .calls
                .iter()
                .find(|(_, c)| c.replaces == Some(group))
                .map(|(g, _)| *g);
            let group = match (state.calls.get(&group), instead) {
                (Some(call), _) if !call.ending => group,
                (_, Some(instead)) => instead,
                (Some(_), None) => return Ok(()),
                (None, None) => bail!("no such call"),
            };
            let call = state.calls.get_mut(&group).context("no such call")?;
            if call.answering {
                call.answering = false;
                call.phase = CallPhase::Incoming;
            } else if call.phase == CallPhase::Connected {
                if call.ending {
                    return Ok(());
                }
                call.ending = true;
            }
            (group, call.with, call.phase)
        };
        match phase {
            CallPhase::Incoming => return self.decline_call(group).await,
            CallPhase::Ringing => {
                let _ = send(&self.inner, with, group, CallSignal::Cancel).await;
                finish(&self.inner, group, CallEnd::Cancelled).await;
            }
            CallPhase::Connected => {
                hang_up(&self.inner, group, with).await;
            }
        }
        Ok(())
    }

    /// Rings a friend into the call this device is in (see [`CallView::add_blocked`]).
    pub async fn add_to_call(&self, group: GroupId, friend: DevicePublicKey) -> Result<()> {
        let book = self
            .inner
            .node
            .friends()
            .await?
            .context("this device has no profile")?;
        let name = book
            .friends
            .get(&friend)
            .map(|f| f.profile.name.clone())
            .context("only friends can be rung into a call")?;
        {
            let state = self.inner.lock();
            if !state.friends_online.contains_key(&friend) || state.hidden.contains(&friend) {
                bail!("{name} is offline");
            }
            let call = state.calls.get(&group).context("no such call")?;
            if call.adding.contains_key(&friend) {
                bail!("{name}’s call is ringing already");
            }
        }
        if let Some(blocked) = add_blocked(&self.inner, group, Some(&book)).await {
            bail!(blocked);
        }
        let room = self
            .inner
            .node
            .room(group, fogata_state::FIRST_ROOM)
            .await?;
        if room.is_some_and(|r| r.participants.iter().any(|(d, _, _)| *d == friend)) {
            bail!("{name} is in the call already");
        }
        ring_into(&self.inner, group, friend, &name).await
    }

    /// Stops ringing a friend into the call.
    pub async fn cancel_add(&self, group: GroupId, friend: DevicePublicKey) -> Result<()> {
        let rang = self
            .inner
            .lock()
            .calls
            .get_mut(&group)
            .and_then(|c| c.adding.remove(&friend));
        rang.context("that friend is not being rung")?;
        let _ = send(&self.inner, friend, group, CallSignal::Cancel).await;
        self.inner.emit(CoreEvent::CallsChanged);
        Ok(())
    }

    /// The calls ringing or going on. The friend shows as known now: a name or picture
    /// changed during the call, or the friend removed meanwhile, still shows rightly.
    pub async fn calls(&self) -> Result<Vec<CallView>> {
        let book = self.inner.node.friends().await?;
        let me = self.me();
        let now = now_ms();
        struct Seen {
            group: GroupId,
            with: DevicePublicKey,
            outgoing: bool,
            phase: CallPhase,
            since_ms: u64,
            log: GroupLog,
            adding: Vec<(DevicePublicKey, u64)>,
            away: Vec<DevicePublicKey>,
            alone_since_ms: Option<u64>,
        }
        let calls: Vec<Seen> = self
            .inner
            .lock()
            .calls
            .iter()
            .map(|(group, call)| {
                let mut adding: Vec<(DevicePublicKey, u64)> =
                    call.adding.iter().map(|(d, at)| (*d, *at)).collect();
                adding.sort_by_key(|(_, at)| *at);
                Seen {
                    group: *group,
                    with: call.with,
                    outgoing: call.outgoing,
                    phase: call.phase,
                    since_ms: call.since_ms,
                    log: call.log.clone(),
                    adding,
                    away: call
                        .left
                        .iter()
                        .filter(|(_, at)| now.saturating_sub(**at) < ALONE_MS)
                        .map(|(d, _)| *d)
                        .collect(),
                    alone_since_ms: call.alone_since,
                }
            })
            .collect();
        let mut out = Vec::with_capacity(calls.len());
        for seen in calls {
            let shared = seen.log.shared_state();
            let shown = |device| self.person_with(device, None, book.as_ref(), &shared);
            // Someone this device knows neither as a friend nor by a profile of its own shows
            // under the name whoever added it gave it: said so.
            let known = |device: &DevicePublicKey| {
                book.as_ref()
                    .is_some_and(|b| b.friends.contains_key(device))
                    || self.inner.lock().profiles.contains_key(device)
            };
            let person = |device: DevicePublicKey| {
                let person = shown(device);
                match named_by_another(&seen.log, device, me) {
                    Some(namer) if !known(&device) => Person {
                        name: format!("{} (named by {})", person.name, shown(namer).name),
                        ..person
                    },
                    _ => person,
                }
            };
            let members = seen
                .log
                .state()
                .members
                .keys()
                .filter(|d| **d != me)
                .map(|d| person(*d))
                .collect();
            let add_blocked = add_blocked(&self.inner, seen.group, book.as_ref()).await;
            out.push(CallView {
                group: seen.group,
                with: person(seen.with),
                outgoing: seen.outgoing,
                phase: seen.phase,
                since_ms: seen.since_ms,
                members,
                adding: seen.adding.iter().map(|(d, _)| person(*d)).collect(),
                away: seen.away.iter().map(|d| person(*d)).collect(),
                alone_since_ms: seen.alone_since_ms,
                add_blocked,
            });
        }
        out.sort_by_key(|c| c.since_ms);
        Ok(out)
    }

    /// Friends still in a call this device left: calling one of them brings this device
    /// back into that call.
    pub fn call_returns(&self) -> Vec<DevicePublicKey> {
        let now = now_ms();
        let state = self.inner.lock();
        let mut out: Vec<DevicePublicKey> = state
            .left_calls
            .values()
            .flat_map(|l| l.inside.keys().filter(move |d| l.returnable(d, now)))
            .copied()
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Stops ringing or hangs up every call with `device`.
    pub(crate) async fn end_calls_with(&self, device: DevicePublicKey) {
        let calls: Vec<GroupId> = self
            .inner
            .lock()
            .calls
            .iter()
            .filter(|(_, c)| c.with == device)
            .map(|(g, _)| *g)
            .collect();
        for group in calls {
            let _ = self.end_call(group).await;
        }
    }

    /// Whether `group` is a call's group, which is neither saved nor listed.
    pub fn is_call(&self, group: GroupId) -> bool {
        self.inner.is_call(group)
    }
}

impl Inner {
    pub(crate) fn is_call(&self, group: GroupId) -> bool {
        self.lock().calls.contains_key(&group)
    }
}

fn encode(log: &GroupLog) -> Vec<Vec<u8>> {
    log.entries_in_order()
        .into_iter()
        .map(Entry::encode)
        .collect()
}

/// Why this device cannot ring anyone into the call `group` now; none when it can.
async fn add_blocked(inner: &Inner, group: GroupId, book: Option<&FriendBook>) -> Option<String> {
    let me = inner.identity.public_key();
    let (phase, log, adding, capable, with) = {
        let state = inner.lock();
        let call = state.calls.get(&group)?;
        (
            call.phase,
            call.log.clone(),
            call.adding.len(),
            call.capable.clone(),
            call.with,
        )
    };
    if phase != CallPhase::Connected {
        return Some("People can be added once the call is answered".into());
    }
    let state = log.state();
    if state.members.len() == 2 && !capable.contains(&with) {
        let name = book
            .and_then(|b| b.friends.get(&with))
            .map_or_else(|| "The other person".into(), |f| f.profile.name.clone());
        return Some(format!(
            "{name}’s Fogata is too old for calls of more than two"
        ));
    }
    if !state.is_manager(&me) {
        return Some("Only someone in the call before you can add people now".into());
    }
    let room = inner
        .node
        .room(group, fogata_state::FIRST_ROOM)
        .await
        .ok()
        .flatten();
    let inside = room.map_or(1, |r| r.participants.len().max(1));
    if inside + adding >= MAX_IN_CALL {
        return Some(format!("A call takes {MAX_IN_CALL} people at most"));
    }
    None
}

/// Rings `friend` into the call `group` this device is in: adds it to the call's group if
/// it is not a member yet, and invites it with the group's log.
async fn ring_into(
    inner: &Arc<Inner>,
    group: GroupId,
    friend: DevicePublicKey,
    name: &str,
) -> Result<()> {
    let identity = &inner.identity;
    let mut log = inner
        .node
        .group(group)
        .await?
        .context("that call is over")?;
    let now = now_ms();
    let state = log.state();
    let mut changed = false;
    if !state.is_member(&friend) {
        // Someone new gets the call's group with every member it ever had: no more than a
        // call takes, or the friend would refuse it (see `ring_fits`).
        if state.members.len() >= MAX_IN_CALL {
            bail!("No one new can be added to this call");
        }
        log.add(identity, friend, name, now)?;
        // A group takes so many members, those who left the call included, and an add
        // past them is ignored: the friend could not read the invitation.
        if !log.state().is_member(&friend) {
            bail!("No one else can be added to this call");
        }
        changed = true;
    }
    if changed {
        inner.node.merge_group(log.clone()).await?;
    }
    {
        let mut state = inner.lock();
        let call = state.calls.get_mut(&group).context("that call is over")?;
        call.log = log.clone();
        call.adding.insert(friend, now);
    }
    let invite = CallSignal::Invite { log: encode(&log) };
    if let Err(e) = send(inner, friend, group, invite).await {
        if let Some(call) = inner.lock().calls.get_mut(&group) {
            call.adding.remove(&friend);
        }
        return Err(e);
    }
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(RING_MS)).await;
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let gone = inner.lock().calls.get_mut(&group).is_some_and(|c| {
            c.adding.get(&friend) == Some(&now) && c.adding.remove(&friend).is_some()
        });
        if gone {
            let _ = send(&inner, friend, group, CallSignal::Cancel).await;
            added_ended(&inner, group, friend, CallEnd::NoAnswer);
        }
    });
    inner.emit(CoreEvent::CallsChanged);
    Ok(())
}

/// A friend rung into a call did not come in.
fn added_ended(inner: &Inner, group: GroupId, friend: DevicePublicKey, reason: CallEnd) {
    inner.emit(CoreEvent::CallAddEnded {
        group,
        friend,
        reason,
    });
    inner.emit(CoreEvent::CallsChanged);
}

/// Tells a friend in the call that this device takes calls of more than two, once.
async fn tell_capable(inner: &Inner, group: GroupId, friend: DevicePublicKey) {
    let first = inner
        .lock()
        .calls
        .get_mut(&group)
        .is_some_and(|c| c.told.insert(friend));
    if first {
        // An older device refuses it, and nobody waits for it.
        let _ = send(inner, friend, group, CallSignal::GroupCalls).await;
    }
}

/// A call step from a friend.
pub(crate) async fn on_call(inner: &Arc<Inner>, from: DevicePublicKey, message: CallMessage) {
    let Ok(group) = GroupId::from_bytes(&message.call) else {
        return;
    };
    let signal = match message.signal {
        CallSignal::Ring { log } => return on_ring(inner, from, group, &log, true).await,
        CallSignal::Invite { log } => return on_ring(inner, from, group, &log, false).await,
        signal => signal,
    };
    on_left_signal(inner, from, group, &signal).await;
    let (phase, with, adding, at_once, joined_answer) = {
        let state = inner.lock();
        match state.calls.get(&group) {
            Some(call) if call.knows(&from) => (
                call.phase,
                call.with,
                call.adding.contains_key(&from),
                call.at_once,
                call.joined_answer,
            ),
            _ => return,
        }
    };
    if let Some(call) = inner.lock().calls.get_mut(&group) {
        call.heard = true;
    }
    match (signal, phase) {
        (CallSignal::GroupCalls, _) => {
            if let Some(call) = inner.lock().calls.get_mut(&group) {
                call.capable.insert(from);
            }
            tell_capable(inner, group, from).await;
            inner.emit(CoreEvent::CallsChanged);
        }
        // Someone in the call says since when it goes: this device came in later.
        (CallSignal::Going { age_ms, .. }, _) => {
            if let Some(call) = inner.lock().calls.get_mut(&group) {
                let start = said_start(&call.log, age_ms, now_ms());
                call.started_ms = Some(call.started_ms.map_or(start, |s| s.min(start)));
            }
        }
        (CallSignal::Accept, CallPhase::Ringing) if from == with => {
            answered(&mut inner.lock(), group);
            tell_capable(inner, group, from).await;
            // The friend's app may end before this device sees it in the room.
            check_alone_later(inner, group);
            inner.emit(CoreEvent::CallAccepted { group });
            inner.emit(CoreEvent::CallsChanged);
        }
        // A friend rung into the call answers; it shows once it is in the room, and hears
        // since when the call goes.
        (CallSignal::Accept, CallPhase::Connected) if adding => {
            if let Some(call) = inner.lock().calls.get_mut(&group) {
                call.adding.remove(&from);
                call.said_left.remove(&from);
            }
            tell_capable(inner, group, from).await;
            tell_going(inner, group, &[from]).await;
            inner.emit(CoreEvent::CallsChanged);
        }
        // A friend rung into the call cannot come.
        (signal @ (CallSignal::Decline | CallSignal::Busy), CallPhase::Connected) if adding => {
            if let Some(call) = inner.lock().calls.get_mut(&group) {
                call.adding.remove(&from);
            }
            let reason = if signal == CallSignal::Busy {
                CallEnd::Busy
            } else {
                CallEnd::Declined
            };
            added_ended(inner, group, from, reason);
        }
        (CallSignal::Decline, CallPhase::Ringing) if from == with => {
            finish(inner, group, CallEnd::Declined).await
        }
        // The friend rung came into the call's room, which counted as its answer, and then
        // said it cannot come (it was hung up as its device answered by itself): the ring
        // was declined, and no call took place.
        (CallSignal::Decline, CallPhase::Connected) if from == with && joined_answer => {
            let declined = {
                let mut state = inner.lock();
                match state.calls.get_mut(&group) {
                    Some(call) if call.joined_answer => {
                        call.phase = CallPhase::Ringing;
                        true
                    }
                    _ => false,
                }
            };
            if declined {
                finish_if(inner, group, CallEnd::Declined, |c| {
                    c.phase == CallPhase::Ringing
                })
                .await;
            }
        }
        // The friend rung, already counted in by coming into the room, says it answered.
        (CallSignal::Accept, CallPhase::Connected) if from == with && joined_answer => {
            if let Some(call) = inner.lock().calls.get_mut(&group) {
                call.joined_answer = false;
            }
        }
        (CallSignal::Busy, CallPhase::Ringing) if from == with => {
            finish(inner, group, CallEnd::Busy).await
        }
        (CallSignal::Cancel, CallPhase::Incoming) if from == with => {
            // A ring stopped because the friend took this device's own call to it instead,
            // which goes on: nothing was missed.
            let crossed = inner
                .lock()
                .calls
                .iter()
                .any(|(g, c)| *g != group && c.with == from && c.phase != CallPhase::Incoming);
            let reason = if crossed {
                CallEnd::Cancelled
            } else {
                CallEnd::Missed
            };
            finish(inner, group, reason).await
        }
        // A friend's ring answered here at once, stopped by the friend (a stop is sent only
        // while it rings: it never heard the answer) was missed: no call took place.
        (CallSignal::Cancel, CallPhase::Connected) if from == with && at_once => {
            if let Some(call) = inner.lock().calls.get_mut(&group) {
                call.phase = CallPhase::Incoming;
            }
            finish_if(inner, group, CallEnd::Missed, |c| {
                c.phase == CallPhase::Incoming
            })
            .await;
        }
        // The friend left; the others go on, and the last one waits for them a while.
        (CallSignal::Cancel | CallSignal::End, CallPhase::Connected) => {
            if let Some(call) = inner.lock().calls.get_mut(&group) {
                call.said_left.insert(from);
            }
            someone_left(inner, group, from).await
        }
        // Only the node of the friend who rang says another session took its ring.
        (CallSignal::Elsewhere, CallPhase::Incoming | CallPhase::Connected) if from == with => {
            finish(inner, group, CallEnd::Elsewhere).await
        }
        _ => {}
    }
}

/// A ring (`new_call`) or an invitation into a call that goes on.
async fn on_ring(
    inner: &Arc<Inner>,
    from: DevicePublicKey,
    group: GroupId,
    entries: &[Vec<u8>],
    new_call: bool,
) {
    // A call this device is in, or left a short while ago, is rung or invited into only by
    // someone in it: a friend that learnt its id could otherwise make up a group of its own
    // under it, and be answered as one coming back (told the call goes on, and since when),
    // or take the place of the call left here.
    let stranger = {
        let state = inner.lock();
        match (state.calls.get(&group), state.left_calls.get(&group)) {
            (Some(call), _) => !call.knows(&from),
            (None, Some(left)) => !left.log.shared_state().is_member(&from),
            (None, None) => false,
        }
    };
    if stranger {
        tracing::debug!(
            "a ring from {} into a call it is not in",
            from.fingerprint()
        );
        return;
    }
    let me = inner.identity.public_key();
    let Some(log) = ring_log(inner, group, from, me, entries, new_call) else {
        tracing::debug!(
            "a ring from {} with a group that does not fit",
            from.fingerprint()
        );
        return;
    };
    // Someone who left comes back, or the friend rung back into this call rings this device
    // into it at the same moment: answered at once.
    let back = {
        let mut state = inner.lock();
        match state.calls.get_mut(&group) {
            Some(call) => {
                let back = match call.phase {
                    CallPhase::Connected => true,
                    CallPhase::Ringing => call.with == from,
                    CallPhase::Incoming => false,
                };
                if !back {
                    return;
                }
                let ringing = call.phase == CallPhase::Ringing;
                call.left.remove(&from);
                call.said_left.remove(&from);
                call.adding.remove(&from);
                if ringing {
                    answered(&mut state, group);
                }
                Some(ringing)
            }
            None => None,
        }
    };
    if let Some(ringing) = back {
        let _ = send(inner, from, group, CallSignal::Accept).await;
        tell_capable(inner, group, from).await;
        tell_going(inner, group, &[from]).await;
        if ringing {
            inner.emit(CoreEvent::CallAccepted { group });
        }
        inner.emit(CoreEvent::CallsChanged);
        return;
    }
    // Looked at and noted at once, as start_call does: this device's own call to the friend
    // is either found here, or finds this ring and answers it.
    let (crossed, with_them) = {
        let mut state = inner.lock();
        if state.calls.contains_key(&group) {
            return;
        }
        let with_them = state.calls.values().any(|c| c.with == from);
        let crossed = if state.appear_offline {
            Err(CallSignal::Decline)
        } else if let Some(mine) = crossing(&state.calls, from) {
            Ok(Taken::Crossed(mine))
        } else if state.calls.values().any(CallEntry::busy) {
            Err(CallSignal::Busy)
        } else if let Some(waited) = waited_for(&state.calls, from, now_ms()).filter(|_| new_call) {
            // Answered here at once: no ring shows, nor one that rang and stopped. The call
            // waited in is hung up by this alone.
            if let Some(call) = state.calls.get_mut(&waited) {
                call.ending = true;
            }
            let mut call = answered_at_once(from, log.clone());
            call.replaces = Some(waited);
            state.calls.insert(group, call);
            Ok(Taken::Back(waited))
        } else {
            state.calls.insert(
                group,
                CallEntry::new(from, false, CallPhase::Incoming, log.clone()),
            );
            Ok(Taken::Rings)
        };
        (crossed, with_them)
    };
    match crossed {
        Err(answer) => {
            let reason = if answer == CallSignal::Busy {
                CallEnd::MissedInCall
            } else {
                CallEnd::MissedOffline
            };
            let _ = send(inner, from, group, answer).await;
            // The friend hears this device is in another call, or is declined while this
            // device appears offline; here it shows as a missed call, unless the friend is
            // the one this device is calling or talking to.
            if !with_them {
                inner.emit(CoreEvent::CallEnded {
                    group,
                    with: from,
                    reason,
                });
            }
            return;
        }
        // Both rang each other at once: the call with the lower id goes on, on both sides,
        // instead of each hearing that the other is busy. The friend answers this device's
        // own call when that is the lower one.
        Ok(Taken::Crossed(mine)) if mine < group => return,
        Ok(Taken::Crossed(mine)) => return take_crossed(inner, from, group, mine, log).await,
        Ok(Taken::Back(waited)) => {
            if !take_back(inner, from, group, waited, log).await {
                return;
            }
        }
        Ok(Taken::Rings) => {}
    }
    expire(
        Arc::downgrade(inner),
        group,
        RING_MS + RING_GRACE_MS,
        CallPhase::Incoming,
        CallEnd::Missed,
    );
    inner.emit(CoreEvent::CallIncoming { group, from });
    inner.emit(CoreEvent::CallsChanged);
}

/// Hangs up call `group`, which this device is in with `with`, noted as being hung up
/// ([`CallEntry::ending`]). Returns whether this ended it: something else may have meanwhile.
async fn hang_up(inner: &Arc<Inner>, group: GroupId, with: DevicePublicKey) -> bool {
    meanwhile("hanging up", group).await;
    // An older friend's call ends with this; a newer one waits for this device.
    let _ = send(inner, with, group, CallSignal::End).await;
    let others = people_in_room(inner, group).await;
    let now = now_ms();
    {
        let mut state = inner.lock();
        // Only friends say that the call goes on: with none of them left in it, it is over
        // here. One that said it left is gone, though the room may not show it yet (its word
        // can come before its leaving the room, or even its coming in, is seen here).
        let said_left = state
            .calls
            .get(&group)
            .map(|c| c.said_left.clone())
            .unwrap_or_default();
        let friends: Vec<DevicePublicKey> = others
            .iter()
            .filter(|d| state.friends_online.contains_key(*d) && !said_left.contains(*d))
            .copied()
            .collect();
        if !friends.is_empty() {
            let left = state.calls.get(&group).map(|c| {
                let mut seen = c.seen.clone();
                seen.extend(others.iter().copied());
                LeftCall {
                    log: c.log.clone(),
                    at_ms: now,
                    capable: c.capable.clone(),
                    started_ms: c.started_ms.unwrap_or(c.since_ms),
                    together_until: now,
                    seen,
                    starter_nick: c.starter_nick.clone(),
                    inside: friends
                        .iter()
                        .map(|d| (*d, (now, others.len() > 1)))
                        .collect(),
                    gone: HashMap::new(),
                }
            });
            if let Some(left) = left {
                state.left_calls.insert(group, left);
                watch_left(Arc::downgrade(inner), group, now);
            }
        }
    }
    finish_if(inner, group, CallEnd::Ended, |_| true).await
}

/// What becomes of a ring that this device takes.
enum Taken {
    /// It rings here.
    Rings,
    /// It crossed this device's own call to the same friend (see [`crossing`]).
    Crossed(GroupId),
    /// It comes from the friend this device waits for in that call (see [`waited_for`]).
    Back(GroupId),
}

/// This device's own call, when its only call rings `from`: a ring from that friend then
/// crossed it on the way.
fn crossing(calls: &HashMap<GroupId, CallEntry>, from: DevicePublicKey) -> Option<GroupId> {
    let mut calls = calls.iter().filter(|(_, c)| !c.ending);
    match (calls.next(), calls.next()) {
        (Some((group, call)), None)
            if call.with == from && call.outgoing && call.phase == CallPhase::Ringing =>
        {
            Some(*group)
        }
        _ => None,
    }
}

/// The call of two this device waits in, the only one left, for `from`, the other one in
/// it, who left less than [`ALONE_MS`] ago (the one the screen shows may come back), with
/// nobody being rung into it and nobody hanging it up. A new ring from `from` then comes from
/// a device that no longer knows that call: its application was closed and started again,
/// say. A friend in the call can say it left (`End`) and ring anew to be answered this way,
/// whatever its device knows: that gives it nothing it could not have, being the only other
/// one in the call, whose call back into the call waited in is answered at once too.
fn waited_for(
    calls: &HashMap<GroupId, CallEntry>,
    from: DevicePublicKey,
    now: u64,
) -> Option<GroupId> {
    calls
        .iter()
        .find(|(_, c)| {
            let state = c.log.shared_state();
            c.phase == CallPhase::Connected
                && !c.ending
                && c.alone_since.is_some()
                && c.adding.is_empty()
                && state.members.len() == 2
                && state.is_member(&from)
                && c.left
                    .get(&from)
                    .is_some_and(|at| now.saturating_sub(*at) < ALONE_MS)
        })
        .map(|(group, _)| *group)
}

/// Answers the friend's `group`, noted here as answered, as Accept would: this device hangs
/// up the call `waited` it waits in for that friend, noted as being hung up, and goes into
/// the new one. Returns whether the friend's call rings instead: the call waited in was
/// ended by something else meanwhile.
async fn take_back(
    inner: &Arc<Inner>,
    from: DevicePublicKey,
    group: GroupId,
    waited: GroupId,
    log: GroupLog,
) -> bool {
    let with = inner.lock().calls.get(&waited).map(|c| c.with);
    let hung_up = match with {
        Some(with) => hang_up(inner, waited, with).await,
        None => false,
    };
    {
        let mut state = inner.lock();
        // Stopped meanwhile, by the friend or the person: it ended as a ring not answered.
        let Some(call) = state.calls.get_mut(&group).filter(|c| c.answering) else {
            return false;
        };
        if !hung_up {
            call.answering = false;
            call.replaces = None;
            call.phase = CallPhase::Incoming;
            return true;
        }
    }
    answer_now(inner, from, group, log).await;
    false
}

/// Lets this device's own call `mine` go for the friend's `group`, which rang at the same
/// time and has the lower id, and answers it: both pressed Call, so both are in it at once.
async fn take_crossed(
    inner: &Arc<Inner>,
    from: DevicePublicKey,
    group: GroupId,
    mine: GroupId,
    log: GroupLog,
) {
    let _ = send(inner, from, mine, CallSignal::Cancel).await;
    if inner.lock().calls.remove(&mine).is_none() {
        return;
    }
    let_go(inner, mine).await;
    inner
        .lock()
        .calls
        .insert(group, answered_at_once(from, log.clone()));
    answer_now(inner, from, group, log).await;
}

/// The friend's call `log`, answered here at once: listed as connected from now, so it
/// rings nowhere, a moment before the friend is told (see [`answer_now`]). It counts as
/// answered, and its time runs, from when the friend is told.
fn answered_at_once(from: DevicePublicKey, log: GroupLog) -> CallEntry {
    let mut call = CallEntry::new(from, false, CallPhase::Incoming, log);
    call.phase = CallPhase::Connected;
    call.seen.insert(from);
    call.answering = true;
    call.at_once = true;
    call
}

/// Enters the room of the friend's call `group`, noted here as answered, and tells the
/// friend it is answered.
async fn answer_now(inner: &Arc<Inner>, from: DevicePublicKey, group: GroupId, log: GroupLog) {
    entering(inner, from, group);
    let joined = enter(inner, group, log, join_call_room(inner, group)).await;
    // Still wanted once in its room: not stopped or hung up meanwhile. Otherwise the friend
    // hears it cannot be now, as a ring declined. Its room is left here, or, while the call
    // is still listed (being hung up), as that ends it. A hang-up between this and the
    // answer going out hangs up a call answered, as with any call answered here.
    let wanted = joined.is_ok() && {
        let mut state = inner.lock();
        match state.calls.get_mut(&group) {
            Some(call) if call.phase == CallPhase::Connected && !call.ending => {
                let now = now_ms();
                call.answering = false;
                call.since_ms = now;
                call.started_ms = Some(now);
                true
            }
            _ => false,
        }
    };
    if joined.is_ok() && !wanted {
        let _ = send(inner, from, group, CallSignal::Decline).await;
        let_go(inner, group).await;
        return;
    }
    // The friend hears it is answered only once this device is in the call's room, and
    // that it cannot be now otherwise.
    let answered = match joined {
        Ok(()) => send(inner, from, group, CallSignal::Accept).await,
        Err(e) => {
            let _ = send(inner, from, group, CallSignal::Decline).await;
            Err(e)
        }
    };
    if let Err(e) = answered {
        tracing::debug!("a call answered at once did not go on: {e:#}");
        // It never went on: it ends as one not answered, which no chat notes.
        if let Some(call) = inner.lock().calls.get_mut(&group) {
            call.phase = CallPhase::Incoming;
        }
        finish(inner, group, CallEnd::Unreachable).await;
        let_go(inner, group).await;
        return;
    }
    if !inner.lock().calls.contains_key(&group) {
        // It ended meanwhile, perhaps before its room was entered here.
        let_go(inner, group).await;
        return;
    }
    tell_capable(inner, group, from).await;
    // As in [`Core::accept_call`].
    check_alone_later(inner, group);
    inner.emit(CoreEvent::CallAccepted { group });
    inner.emit(CoreEvent::CallsChanged);
}

/// Enters a call's room under the profile's name.
async fn join_call_room(inner: &Inner, group: GroupId) -> Result<()> {
    let nick = inner
        .node
        .friends()
        .await?
        .map_or_else(|| "anon".into(), |b| b.profile.name);
    inner.in_media_room(group, true);
    let joined = inner
        .node
        .join_room(group, fogata_state::FIRST_ROOM, nick)
        .await;
    if joined.is_err() {
        inner.in_media_room(group, false);
    }
    Ok(joined?)
}

/// The call's group from a ring (`new_call`) or an invitation: one that fits
/// ([`ring_fits`]), and readable here. Never one of this device's own groups, nor one it is
/// joining: hanging up would stop running it (audit 21-Dec, CO210).
fn ring_log(
    inner: &Inner,
    group: GroupId,
    from: DevicePublicKey,
    me: DevicePublicKey,
    entries: &[Vec<u8>],
    new_call: bool,
) -> Option<GroupLog> {
    if inner.store.group_name(&group).is_some()
        || inner.direct.is_chat_group(&group)
        || inner.lock().joining.contains_key(&group)
    {
        return None;
    }
    let decoded: Vec<Entry> = entries
        .iter()
        .map(|bytes| Entry::decode(bytes).ok())
        .collect::<Option<_>>()?;
    let count = decoded.len();
    let mut log = GroupLog::empty(group);
    if log.insert_all(decoded).len() != count {
        return None;
    }
    let rung = if new_call {
        Rung::New
    } else {
        let state = inner.lock();
        if state.calls.contains_key(&group) || state.left_calls.contains_key(&group) {
            Rung::Known
        } else {
            Rung::Invited
        }
    };
    let fits = ring_fits(&log, from, me, rung) && log.current_keys(&inner.identity).is_some();
    fits.then_some(log)
}

/// How a call's group came to this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rung {
    /// A ring: a new call.
    New,
    /// An invitation into a call this device is in, or left a short while ago.
    Known,
    /// An invitation into a call this device was never in.
    Invited,
}

/// Whether a call's group fits what came with it: the one ringing and this device among
/// its members; a new call made by the one ringing, with exactly the two of them; a call
/// this device is in or left, with at most as many members as a group takes (those who
/// left it stay members, and [`MAX_IN_CALL`] counts only those in it now, see
/// `add_blocked`); a call this device was never in, only when the one inviting is the one
/// who put this device in its group, and with no more members than a call takes (as
/// `ring_into` adds no one past them), or when this device made the call (it lost its record
/// of it, stopped meanwhile: it was in it with these people, whoever added each; audit
/// 21-Dec, CO204). Anything else would put this device, with its name
/// and picture, in a room with people it never chose to call, or that a friend took from
/// someone else's call.
fn ring_fits(log: &GroupLog, from: DevicePublicKey, me: DevicePublicKey, rung: Rung) -> bool {
    let state = log.state();
    let fits = state.creator.is_some()
        && state.members.contains_key(&from)
        && state.members.contains_key(&me);
    match rung {
        Rung::New => fits && state.members.len() == 2 && state.creator == Some(from),
        Rung::Known => fits && state.members.len() <= usize::from(fogata_state::MAX_MEMBERS),
        Rung::Invited => {
            let mine = state.creator == Some(me);
            fits && state.members.len() <= MAX_IN_CALL && (mine || added_by(log, &me) == Some(from))
        }
    }
}

/// Who gave `device` the name it has in the call's group, when that is someone else than it
/// and this device: the one who added it.
fn named_by_another(
    log: &GroupLog,
    device: DevicePublicKey,
    me: DevicePublicKey,
) -> Option<DevicePublicKey> {
    if device == me {
        return None;
    }
    added_by(log, &device).filter(|namer| *namer != me && *namer != device)
}

/// Who added `device` to the call's group, by the last entry that made it a member there;
/// `None` when it made the group or joined by itself.
fn added_by(log: &GroupLog, device: &DevicePublicKey) -> Option<DevicePublicKey> {
    let state = log.state();
    state.applied.iter().rev().find_map(|hash| {
        let entry = log.get(hash)?;
        match &entry.body {
            Body::Add { member, .. } if member == device => Some(Some(entry.author)),
            Body::Create { .. } | Body::Join { .. } if entry.author == *device => Some(None),
            _ => None,
        }
    })?
}

/// A call step that did not reach the friend; `refused` when the friend's device could not
/// read it, as an older one cannot read an invitation into a call of more than two.
pub(crate) async fn on_undelivered(
    inner: &Arc<Inner>,
    to: DevicePublicKey,
    call: [u8; 16],
    refused: bool,
) {
    let Ok(group) = GroupId::from_bytes(&call) else {
        return;
    };
    let (adding, ringing, accepted) = {
        let mut state = inner.lock();
        let Some(c) = state.calls.get_mut(&group) else {
            return;
        };
        (
            c.adding.remove(&to).is_some(),
            c.with == to && c.phase == CallPhase::Ringing,
            c.with == to && c.phase == CallPhase::Connected,
        )
    };
    if adding {
        let reason = if refused {
            CallEnd::Outdated
        } else {
            CallEnd::Unreachable
        };
        added_ended(inner, group, to, reason);
    } else if ringing || (accepted && others_in_room(inner, group).await == 0) {
        // Rung, or answered, and nobody else is there: unless it was answered, or it is no
        // longer the same call, meanwhile.
        let phase = if ringing {
            CallPhase::Ringing
        } else {
            CallPhase::Connected
        };
        finish_if(inner, group, CallEnd::Unreachable, |c| {
            c.with == to && c.phase == phase
        })
        .await;
    }
}

/// How many others are in the call's room now.
async fn others_in_room(inner: &Inner, group: GroupId) -> usize {
    people_in_room(inner, group).await.len()
}

/// The others in the call's room now.
async fn people_in_room(inner: &Inner, group: GroupId) -> Vec<DevicePublicKey> {
    let me = inner.identity.public_key();
    inner
        .node
        .room(group, fogata_state::FIRST_ROOM)
        .await
        .ok()
        .flatten()
        .map_or_else(Vec::new, |r| {
            r.participants
                .iter()
                .map(|(d, _, _)| *d)
                .filter(|d| *d != me)
                .collect()
        })
}

/// Someone came into the call's room as `nick`: no longer away, nor waited for, nor rung.
/// Those who left hear that the call goes on. The friend this device rings comes into the
/// room only by answering, so that counts as the answer: its `Accept` may never arrive (the
/// friend's application closed right after answering), and the call would otherwise ring
/// on with the friend in it, and never count it gone.
pub(crate) async fn on_joined(
    inner: &Arc<Inner>,
    group: GroupId,
    device: DevicePublicKey,
    nick: &str,
) {
    let (changed, accepted) = {
        let mut state = inner.lock();
        let accepted = state
            .calls
            .get(&group)
            .is_some_and(|c| c.outgoing && c.phase == CallPhase::Ringing && c.with == device);
        if accepted {
            answered(&mut state, group);
            if let Some(call) = state.calls.get_mut(&group) {
                call.joined_answer = true;
            }
        }
        let changed = state.calls.get_mut(&group).is_some_and(|c| {
            c.seen.insert(device);
            if !nick.is_empty() && c.log.shared_state().creator == Some(device) {
                c.starter_nick = Some(nick.to_owned());
            }
            c.heard = true;
            let away = c.left.remove(&device).is_some();
            let rung = c.adding.remove(&device).is_some();
            away || rung || c.alone_since.is_some()
        });
        (changed, accepted)
    };
    if accepted {
        tell_capable(inner, group, device).await;
        inner.emit(CoreEvent::CallAccepted { group });
        inner.emit(CoreEvent::CallsChanged);
    }
    if changed || accepted {
        check_alone(inner, group).await;
        tell_going(inner, group, &[]).await;
    }
}

/// Events from the node were dropped (see [`crate::NodeEvent::Resync`]): who is in each
/// call's room is read anew, as those who came and went would have told.
pub(crate) async fn resync(inner: &Arc<Inner>) {
    let groups: Vec<GroupId> = inner.lock().calls.keys().copied().collect();
    let me = inner.identity.public_key();
    for group in groups {
        let room = inner
            .node
            .room(group, fogata_state::FIRST_ROOM)
            .await
            .ok()
            .flatten();
        let mut here = HashSet::new();
        for (device, nick, _) in room.iter().flat_map(|r| &r.participants) {
            if *device != me {
                here.insert(*device);
                on_joined(inner, group, *device, nick).await;
            }
        }
        let gone: Vec<DevicePublicKey> =
            inner.lock().calls.get(&group).map_or_else(Vec::new, |c| {
                c.seen
                    .iter()
                    .filter(|d| !here.contains(d) && !c.left.contains_key(d))
                    .copied()
                    .collect()
            });
        for device in gone {
            on_left(inner, group, device).await;
        }
        check_alone(inner, group).await;
    }
    inner.emit(CoreEvent::CallsChanged);
}

/// Someone left the call's room: the others go on, and the last one waits a while.
pub(crate) async fn on_left(inner: &Arc<Inner>, group: GroupId, device: DevicePublicKey) {
    someone_left(inner, group, device).await;
}

async fn someone_left(inner: &Arc<Inner>, group: GroupId, device: DevicePublicKey) {
    let first = {
        let mut state = inner.lock();
        let Some(call) = state
            .calls
            .get_mut(&group)
            .filter(|c| c.phase == CallPhase::Connected)
        else {
            return;
        };
        call.left.insert(device, now_ms());
        !std::mem::replace(&mut call.telling, true)
    };
    check_alone(inner, group).await;
    tell_going(inner, group, &[]).await;
    if first {
        keep_telling(Arc::downgrade(inner), group);
    }
}

/// Tells `to`, or else the friends online who left the call `group`, that this device is
/// still in it, since when, and how long two or more people were.
async fn tell_going(inner: &Inner, group: GroupId, to: &[DevicePublicKey]) {
    let (to, signal) = {
        let state = inner.lock();
        let Some(call) = state
            .calls
            .get(&group)
            .filter(|c| c.phase == CallPhase::Connected)
        else {
            return;
        };
        let to: Vec<DevicePublicKey> = if to.is_empty() {
            call.left
                .keys()
                .filter(|d| state.friends_online.contains_key(*d))
                .copied()
                .collect()
        } else {
            to.to_vec()
        };
        (to, call.going(now_ms()))
    };
    for friend in to {
        let _ = send(inner, friend, group, signal.clone()).await;
    }
}

/// Tells those who left the call `group`, every [`GOING_EVERY_MS`] while it goes on here,
/// that it does.
fn keep_telling(inner: Weak<Inner>, group: GroupId) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(GOING_EVERY_MS)).await;
            let Some(inner) = inner.upgrade() else {
                return;
            };
            if !inner.lock().calls.contains_key(&group) {
                return;
            }
            tell_going(&inner, group, &[]).await;
        }
    });
}

/// A call step about a call this device left: someone still in it says it goes on, or left
/// it too. Once nobody is known to be in it, it is over here.
async fn on_left_signal(
    inner: &Arc<Inner>,
    from: DevicePublicKey,
    group: GroupId,
    signal: &CallSignal,
) {
    let now = now_ms();
    let (changed, over) = {
        let mut state = inner.lock();
        let Some(left) = state.left_calls.get_mut(&group) else {
            return;
        };
        if !left.log.shared_state().is_member(&from) {
            return;
        }
        let changed = match signal {
            CallSignal::Going {
                age_ms,
                together_ms,
            } => left.going(from, *age_ms, *together_ms, now),
            CallSignal::End => left.left(from, now),
            _ => return,
        };
        let over = if left.prune(now) {
            None
        } else {
            state.left_calls.remove(&group)
        };
        (changed, over)
    };
    if let Some(left) = over {
        left_over(inner, left).await;
    } else if changed {
        inner.emit(CoreEvent::CallsChanged);
    }
}

/// Checks a call this device left, every [`LEFT_CHECK_MS`] while it keeps its record from
/// `at_ms`, for those gone quiet; once nobody is known to be in it, it is over here.
fn watch_left(inner: Weak<Inner>, group: GroupId, at_ms: u64) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(LEFT_CHECK_MS)).await;
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let (changed, over) = {
                let mut state = inner.lock();
                let Some(left) = state
                    .left_calls
                    .get_mut(&group)
                    .filter(|l| l.at_ms == at_ms)
                else {
                    return;
                };
                let before = left.inside.len();
                if left.prune(now_ms()) {
                    (left.inside.len() != before, None)
                } else {
                    (true, state.left_calls.remove(&group))
                }
            };
            if let Some(left) = over {
                left_over(&inner, left).await;
                return;
            }
            if changed {
                inner.emit(CoreEvent::CallsChanged);
            }
        }
    });
}

/// A call this device left is over as far as it knows: noted in the chats.
async fn left_over(inner: &Inner, left: LeftCall) {
    let nick = left.starter_nick.as_deref();
    note(inner, &left.log, &left.seen, left.lasted_ms(), nick).await;
    inner.emit(CoreEvent::CallsChanged);
}

/// As the core stops: the calls this device left are over for it, as far as it knows.
pub(crate) async fn on_shutdown(inner: &Inner) {
    let left: Vec<LeftCall> = inner
        .lock()
        .left_calls
        .drain()
        .map(|(_, left)| left)
        .collect();
    for left in left {
        let nick = left.starter_nick.as_deref();
        note(inner, &left.log, &left.seen, left.lasted_ms(), nick).await;
    }
}

/// Notes a call that is over in this device's chats with those it was in it with (see
/// [`note_with`]): who started it, by the name it went under in the room (`starter_nick`)
/// when nothing else here names it, and how long it lasted.
async fn note(
    inner: &Inner,
    log: &GroupLog,
    seen: &HashSet<DevicePublicKey>,
    lasted_ms: u64,
    starter_nick: Option<&str>,
) {
    let Ok(Some(book)) = inner.node.friends().await else {
        return;
    };
    let me = inner.identity.public_key();
    let Some(starter) = log.state().creator else {
        return;
    };
    for friend in note_with(log, me, seen, |d| book.friends.contains_key(d)) {
        let (mine, name) = if starter == me {
            (true, None)
        } else if starter == friend {
            (false, None)
        } else {
            let name = name_of(inner, &book, starter, log, starter_nick);
            (false, Some(name))
        };
        direct::note_call(inner, &book, friend, mine, name, lasted_ms);
    }
}

/// Those a call is noted with, each in its chat with this device: of the friends seen in the
/// call, the one who started it, or all of them when this device did; and those this device
/// rang into it or that rang it in. Each of them notes it with this device by the same rule.
fn note_with(
    log: &GroupLog,
    me: DevicePublicKey,
    seen: &HashSet<DevicePublicKey>,
    is_friend: impl Fn(&DevicePublicKey) -> bool,
) -> Vec<DevicePublicKey> {
    let starter = log.state().creator;
    let added_by: HashMap<DevicePublicKey, DevicePublicKey> = log
        .entries_in_order()
        .into_iter()
        .filter_map(|e| match &e.body {
            Body::Add { member, .. } => Some((*member, e.author)),
            _ => None,
        })
        .collect();
    let mut out: Vec<DevicePublicKey> = seen
        .iter()
        .filter(|d| **d != me && is_friend(d))
        .filter(|d| {
            starter == Some(me)
                || starter == Some(**d)
                || added_by.get(*d) == Some(&me)
                || added_by.get(&me) == Some(*d)
        })
        .copied()
        .collect();
    out.sort();
    out
}

/// Someone's name as known here: a friend's, a member's profile, the one it went under in
/// the room (`nick`), or the one in the log. A member's profile may come after the call
/// is over, or never (one who left early, before it reached this device); the starter
/// has no name in the log. Noted once for good, the name is taken from all that is known.
fn name_of(
    inner: &Inner,
    book: &FriendBook,
    device: DevicePublicKey,
    log: &GroupLog,
    nick: Option<&str>,
) -> String {
    if let Some(friend) = book.friends.get(&device) {
        return friend.profile.name.clone();
    }
    if let Some(profile) = inner.lock().profiles.get(&device) {
        return profile.name.clone();
    }
    nick.filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            log.state()
                .members
                .get(&device)
                .map(|m| m.name.clone())
                .filter(|n| !n.is_empty())
        })
        .unwrap_or_else(|| device.short_fingerprint())
}

/// [`check_alone`] once the room of a call just answered had [`SEEN_MS`] to show who is in it,
/// if it is still that call.
fn check_alone_later(inner: &Arc<Inner>, group: GroupId) {
    let serial = move |inner: &Inner| inner.lock().calls.get(&group).map(|c| c.serial);
    let answered = serial(inner);
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(SEEN_MS)).await;
        if let Some(inner) = weak.upgrade()
            && answered.is_some()
            && serial(&inner) == answered
        {
            check_alone(&inner, group).await;
        }
    });
}

/// Notes whether this device is the only one left in the call, and ends it when nobody
/// came back in [`ALONE_MS`].
async fn check_alone(inner: &Arc<Inner>, group: GroupId) {
    let others = others_in_room(inner, group).await;
    let started = {
        let mut state = inner.lock();
        let Some(call) = state
            .calls
            .get_mut(&group)
            .filter(|c| c.phase == CallPhase::Connected)
        else {
            return;
        };
        if others > 0 {
            call.alone_since = None;
            call.heard = true;
            None
        } else if call.alone_since.is_none() {
            let now = now_ms();
            call.alone_since = Some(now);
            Some(now)
        } else {
            None
        }
    };
    inner.emit(CoreEvent::CallsChanged);
    let Some(since) = started else {
        return;
    };
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ALONE_MS)).await;
        let Some(inner) = weak.upgrade() else {
            return;
        };
        alone_over(&inner, group, since).await;
    });
}

/// Ends call `group` when this device is still the only one in it, as it has been since
/// `since`.
async fn alone_over(inner: &Arc<Inner>, group: GroupId, since: u64) {
    let still = inner
        .lock()
        .calls
        .get(&group)
        .is_some_and(|c| c.alone_since == Some(since));
    if still && others_in_room(inner, group).await == 0 {
        meanwhile("alone", group).await;
        // Someone may have come back while the room was looked at, or this device started
        // hanging up, which ends the call as that.
        finish_if(inner, group, CallEnd::Alone, |c| {
            c.alone_since == Some(since) && !c.ending
        })
        .await;
    }
}

/// The call's group changed: kept. Every member manages it, so anyone in the call can ring
/// friends in.
pub(crate) async fn on_group_changed(inner: &Arc<Inner>, group: GroupId) {
    let Ok(Some(log)) = inner.node.group(group).await else {
        return;
    };
    if let Some(call) = inner.lock().calls.get_mut(&group) {
        call.log = log;
    }
}

/// The friends changed: a call of two with someone who is no longer a friend ends,
/// whichever of the two removed the other; a larger one goes on. Group voice rooms are not
/// calls and go on.
pub(crate) async fn on_friends_changed(inner: &Arc<Inner>, book: &FriendBook) {
    let gone: Vec<(GroupId, DevicePublicKey, CallPhase)> = inner
        .lock()
        .calls
        .iter()
        .filter(|(_, c)| {
            !book.friends.contains_key(&c.with)
                && (c.phase != CallPhase::Connected || c.log.shared_state().members.len() <= 2)
        })
        .map(|(g, c)| (*g, c.with, c.phase))
        .collect();
    for (group, with, phase) in gone {
        let (signal, reason) = match phase {
            CallPhase::Connected => (CallSignal::End, CallEnd::HungUp),
            CallPhase::Ringing => (CallSignal::Cancel, CallEnd::Cancelled),
            CallPhase::Incoming => (CallSignal::Decline, CallEnd::Missed),
        };
        // Most likely refused, the other no longer being a friend; it ends its side when
        // the removal reaches it.
        let _ = send(inner, with, group, signal).await;
        finish(inner, group, reason).await;
    }
}

/// A friend went offline: a call still ringing with it stops, and so does its ring into a
/// call; it is no longer in a call this device left.
pub(crate) async fn on_offline(inner: &Arc<Inner>, device: DevicePublicKey) {
    let (changed, over) = {
        let mut state = inner.lock();
        let mut changed = false;
        for left in state.left_calls.values_mut() {
            changed |= left.inside.remove(&device).is_some();
        }
        let empty: Vec<GroupId> = state
            .left_calls
            .iter()
            .filter(|(_, l)| l.inside.is_empty())
            .map(|(g, _)| *g)
            .collect();
        let over: Vec<LeftCall> = empty
            .iter()
            .filter_map(|g| state.left_calls.remove(g))
            .collect();
        (changed, over)
    };
    for left in over {
        left_over(inner, left).await;
    }
    if changed {
        inner.emit(CoreEvent::CallsChanged);
    }
    let (ringing, adding): (Vec<(GroupId, CallPhase)>, Vec<GroupId>) = {
        let mut state = inner.lock();
        let ringing = state
            .calls
            .iter()
            .filter(|(_, c)| c.with == device && c.phase != CallPhase::Connected)
            .map(|(g, c)| (*g, c.phase))
            .collect();
        let adding = state
            .calls
            .iter_mut()
            .filter_map(|(g, c)| c.adding.remove(&device).map(|_| *g))
            .collect();
        (ringing, adding)
    };
    for group in adding {
        added_ended(inner, group, device, CallEnd::Unreachable);
    }
    for (group, phase) in ringing {
        let reason = if phase == CallPhase::Incoming {
            CallEnd::Missed
        } else {
            CallEnd::Unreachable
        };
        // Still ringing: one answered meanwhile goes on in its room.
        finish_if(inner, group, reason, |c| {
            c.with == device && c.phase == phase
        })
        .await;
    }
}

async fn send(
    inner: &Inner,
    to: DevicePublicKey,
    group: GroupId,
    signal: CallSignal,
) -> Result<()> {
    let message = CallMessage {
        call: *group.as_bytes(),
        signal,
    };
    inner
        .node
        .send_call(to, message)
        .await?
        .map_err(anyhow::Error::msg)
}

/// Enters the room of call `group`, running its group from `log`, with `join`: noted on
/// the call, while it is still here, as entered. With the call rooms held (see
/// [`Inner::call_rooms`]): a call of the same group let go of meanwhile lets go of its room
/// and group before or after this, never in the middle.
async fn enter(
    inner: &Inner,
    group: GroupId,
    log: GroupLog,
    join: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let _rooms = inner.call_rooms.lock().await;
    if let Some(call) = inner.lock().calls.get_mut(&group) {
        call.entered = true;
    }
    inner.node.add_call(log).await?;
    join.await
}

/// Leaves the room of call `group` and lets its group go, unless a call of that group
/// entered its room here since this was decided: one that came back (someone in it rang
/// this device back in, and it answered). Looked at and done with the call rooms held (see
/// [`Inner::call_rooms`]), as [`enter`] does: a call that comes back after it was looked
/// at enters its room after this, and runs its group again.
async fn let_go(inner: &Inner, group: GroupId) {
    let _rooms = inner.call_rooms.lock().await;
    if inner.lock().calls.get(&group).is_some_and(|c| c.entered) {
        return;
    }
    meanwhile("letting go", group).await;
    // Serving this device's files in it stops before and after (see `shares::leaving`).
    crate::shares::leaving(inner, group, async {
        if let Ok(Some(room)) = inner.node.room(group, fogata_state::FIRST_ROOM).await
            && room.joined
        {
            let _ = inner.node.leave_room(group).await;
        }
        inner.in_media_room(group, false);
        let _ = inner.node.drop_call(group).await;
    })
    .await;
}

/// Ends a call here: stops ringing friends into it, leaves its room and lets its group go.
/// The friends who left it before hear that this device left too. A call that went on and
/// that this device did not leave while others were in it is over: noted in the chats.
async fn finish(inner: &Inner, group: GroupId, reason: CallEnd) {
    finish_if(inner, group, reason, |_| true).await;
}

/// Ends call `group` as [`finish`] does, if `still` holds of it as it is taken: what
/// decided to end it and waited meanwhile (for a timer, for the room) leaves it be when it
/// changed since (answered, someone came back into it). Returns whether it ended it.
async fn finish_if(
    inner: &Inner,
    group: GroupId,
    reason: CallEnd,
    still: impl FnOnce(&CallEntry) -> bool,
) -> bool {
    let Some(ending) = take_call(inner, group, still) else {
        return false;
    };
    ended(inner, group, ending, reason).await;
    true
}

/// A call taken off this device's calls to be ended ([`take_call`], [`ended`]).
struct Ending {
    call: CallEntry,
    /// The friends online who left it.
    away: Vec<DevicePublicKey>,
    /// Whether this device left it while others were in it.
    left_it: bool,
}

/// Takes call `group` off this device's calls if `still` holds of it, looked at and taken
/// at once.
fn take_call(
    inner: &Inner,
    group: GroupId,
    still: impl FnOnce(&CallEntry) -> bool,
) -> Option<Ending> {
    let mut state = inner.lock();
    if !state.calls.get(&group).is_some_and(still) {
        return None;
    }
    let call = state.calls.remove(&group)?;
    let away: Vec<DevicePublicKey> = call
        .left
        .keys()
        .filter(|d| state.friends_online.contains_key(*d))
        .copied()
        .collect();
    let left_it = state.left_calls.contains_key(&group);
    Some(Ending {
        call,
        away,
        left_it,
    })
}

/// Ends call `group`, taken off this device's calls (see [`finish`]).
async fn ended(inner: &Inner, group: GroupId, ending: Ending, reason: CallEnd) {
    let now = now_ms();
    let Ending {
        call,
        away,
        left_it,
    } = ending;
    for friend in call.adding.keys() {
        let _ = send(inner, *friend, group, CallSignal::Cancel).await;
    }
    let mut seen = call.seen.clone();
    if let Ok(Some(room)) = inner.node.room(group, fogata_state::FIRST_ROOM).await {
        seen.extend(room.participants.iter().map(|(d, _, _)| *d));
    }
    let_go(inner, group).await;
    if call.phase == CallPhase::Connected {
        for friend in away {
            let _ = send(inner, friend, group, CallSignal::End).await;
        }
        // One that was never reached took no time: nobody was in it.
        let unheard = reason == CallEnd::Unreachable && !call.heard;
        if !left_it && reason != CallEnd::Elsewhere && !unheard {
            let started = call.started_ms.unwrap_or(call.since_ms);
            let lasted = call.alone_since.unwrap_or(now).saturating_sub(started);
            let nick = call.starter_nick.as_deref();
            note(inner, &call.log, &seen, lasted, nick).await;
        }
    }
    inner.emit(CoreEvent::CallEnded {
        group,
        with: call.with,
        reason,
    });
    inner.emit(CoreEvent::CallsChanged);
}

/// Ends the call with `reason` after `after_ms` if it is still in `phase`, and the same call:
/// one that ended and rang again since has a wait of its own (audit 21-Dec, CO210). A caller
/// that gave up tells the friend.
fn expire(inner: Weak<Inner>, group: GroupId, after_ms: u64, phase: CallPhase, reason: CallEnd) {
    let began = |inner: &Inner| inner.lock().calls.get(&group).map(|c| c.serial);
    let Some(serial) = inner.upgrade().and_then(|inner| began(&inner)) else {
        return;
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(after_ms)).await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        meanwhile("expiring", group).await;
        // Taken at once: an answer that comes as the friend is told leaves it ended.
        let Some(ending) = take_call(&inner, group, |c| c.phase == phase && c.serial == serial)
        else {
            return;
        };
        if phase == CallPhase::Ringing {
            let _ = send(&inner, ending.call.with, group, CallSignal::Cancel).await;
        }
        ended(&inner, group, ending, reason).await;
    });
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use fogata_friends::Friend;
    use tokio::time::timeout;

    use super::*;
    use crate::{NetOptions, Store};

    async fn wait_for(
        events: &mut crate::CoreEvents,
        what: &str,
        mut done: impl FnMut(&CoreEvent) -> bool,
    ) {
        let found = timeout(Duration::from_secs(60), async {
            while let Some(event) = events.recv().await {
                if done(&event) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(found, "timed out waiting for {what}");
    }

    /// Options for two cores on this machine that dial each other at ports of their own, rather
    /// than look for each other on the local network, which a busy or locked-down computer
    /// may not carry.
    fn dialling() -> [NetOptions; 2] {
        // Both bound at once, so the two get different ports.
        let sockets = [0, 1].map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        let ports = [&sockets[0], &sockets[1]].map(|s| s.local_addr().unwrap().port());
        drop(sockets);
        let to = |port: u16| {
            format!("/ip4/127.0.0.1/udp/{port}/quic-v1")
                .parse()
                .unwrap()
        };
        [(ports[0], ports[1]), (ports[1], ports[0])].map(|(mine, other)| NetOptions {
            listen_port: mine,
            use_dht: false,
            use_mdns: false,
            peers: vec![to(other)],
            ..Default::default()
        })
    }

    /// Two data folders whose profiles are already friends.
    fn friends(base: &Path) -> [PathBuf; 2] {
        let dirs = [base.join("ana"), base.join("bea")];
        for (dir, name) in dirs.iter().zip(["Ana", "Bea"]) {
            Core::create_profile(dir, name, None).unwrap();
        }
        let stores = dirs.clone().map(|dir| Store::open(dir).unwrap());
        let books = [&stores[0], &stores[1]].map(|s| s.friends().unwrap().unwrap());
        for (i, store) in stores.iter().enumerate() {
            let other = &books[1 - i];
            let mut book = books[i].clone();
            book.friends.insert(
                other.profile.device,
                Friend {
                    profile: other.profile.clone(),
                    secret: other.secret.clone(),
                    since_ms: 2,
                    delivered: true,
                    banner: None,
                    bio: None,
                },
            );
            store.save_friends(&book).unwrap();
        }
        dirs
    }

    fn identity() -> fogata_crypto::DeviceIdentity {
        fogata_crypto::DeviceIdentity::generate().unwrap()
    }

    #[test]
    fn a_call_left_goes_on_while_those_in_it_say_so() {
        let ana = identity();
        let (bea, carla) = (identity().public_key(), identity().public_key());
        let mut log = GroupLog::create(&ana, "Call", 1).unwrap();
        log.add(&ana, bea, "Bea", 1).unwrap();
        log.add(&ana, carla, "Carla", 1).unwrap();
        // Ana left at 100 s, the call having started at 40 s; Bea and Carla were in it.
        let mut left = LeftCall {
            log,
            at_ms: 100_000,
            capable: HashSet::new(),
            started_ms: 40_000,
            together_until: 100_000,
            seen: HashSet::from([bea, carla]),
            starter_nick: None,
            inside: HashMap::from([(bea, (100_000, true)), (carla, (100_000, true))]),
            gone: HashMap::new(),
        };
        // A call of three: anyone in it takes Ana back.
        assert!(left.returnable(&bea, 100_000) && left.returnable(&carla, 100_000));
        // Bea says it goes on, with two or more in it: the start by her clock counts if
        // earlier.
        assert!(!left.going(bea, 91_000, 91_000, 130_000));
        assert_eq!((left.started_ms, left.together_until), (39_000, 130_000));
        // Carla said nothing for too long: no longer counted in it.
        assert!(left.prune(145_000));
        assert!(!left.returnable(&carla, 145_000) && left.returnable(&bea, 145_000));
        // Bea is alone since 130 s: what she says no longer moves the end.
        assert!(!left.going(bea, 106_000, 91_000, 145_000));
        assert_eq!(left.together_until, 130_000);
        // She leaves too: nobody is in it, and it lasted from 39 s to 130 s.
        assert!(left.left(bea, 150_000));
        assert!(!left.prune(150_000));
        assert_eq!(left.lasted_ms(), 91_000);
        // A word of hers that comes after she left, out of order, does not bring her back.
        assert!(!left.going(bea, 112_000, 91_000, 151_000));
        assert!(left.inside.is_empty() && !left.returnable(&bea, 151_000));
        // Later on, she may well be back in it.
        assert!(left.going(bea, 160_000, 160_000, 200_000));
        assert_eq!(left.together_until, 200_000);
        // Leaving while with others moves the end to then.
        assert!(left.left(bea, 210_000));
        assert_eq!(left.together_until, 210_000);
    }

    #[test]
    fn a_ring_takes_only_a_call_of_the_two_made_by_the_one_ringing() {
        let (ana, bea, carla) = (identity(), identity(), identity());
        let me = bea.public_key();
        let mut log = GroupLog::create(&ana, "Call", 1).unwrap();
        log.add(&ana, me, "Bea", 1).unwrap();
        let from = ana.public_key();
        for rung in [Rung::New, Rung::Known, Rung::Invited] {
            assert!(ring_fits(&log, from, me, rung), "{rung:?}");
        }
        // Made by someone else, or with a stranger in it: refused as a new call.
        let mut theirs = GroupLog::create(&carla, "Call", 1).unwrap();
        theirs.add(&carla, from, "Ana", 1).unwrap();
        theirs.add(&carla, me, "Bea", 1).unwrap();
        assert!(!ring_fits(&theirs, from, me, Rung::New));
        log.add(&ana, carla.public_key(), "Carla", 1).unwrap();
        assert!(!ring_fits(&log, from, me, Rung::New));
        // An invitation into a call this device is in, or left, takes it with more members
        // than a call takes at once: those who left stay members, and only those in it now
        // count.
        assert!(ring_fits(&log, from, me, Rung::Known));
        while log.state().members.len() < usize::from(fogata_state::MAX_MEMBERS) {
            log.add(&ana, identity().public_key(), "Ana's friend", 1)
                .unwrap();
        }
        assert!(log.state().members.len() > MAX_IN_CALL);
        assert!(ring_fits(&log, from, me, Rung::Known));
        assert!(!ring_fits(&log, from, me, Rung::New));
        // Without the one ringing, or without this device: never.
        let mut without = GroupLog::create(&ana, "Call", 1).unwrap();
        without.add(&ana, carla.public_key(), "Carla", 1).unwrap();
        for rung in [Rung::New, Rung::Known, Rung::Invited] {
            assert!(!ring_fits(&without, from, me, rung));
            assert!(!ring_fits(&without, carla.public_key(), me, rung));
        }
    }

    #[test]
    fn an_invitation_does_not_open_a_call_made_by_someone_else() {
        let (ana, bea, carla) = (identity(), identity(), identity());
        let me = bea.public_key();
        let from = ana.public_key();
        // Carla's call, which Carla put this device and Ana in: Ana cannot ring this device
        // into it as a new call, though it is fine once this device is in it.
        let mut theirs = GroupLog::create(&carla, "Call", 1).unwrap();
        theirs.add(&carla, from, "Ana", 1).unwrap();
        theirs.add(&carla, me, "Bea", 1).unwrap();
        assert!(!ring_fits(&theirs, from, me, Rung::Invited));
        assert!(ring_fits(&theirs, carla.public_key(), me, Rung::Invited));
        assert!(ring_fits(&theirs, from, me, Rung::Known));
        // This device's own call, its record lost: Ana, whom it put there, rings it back, and
        // so does Carla, whom Ana put there; not Dan, who is not in it.
        let mut mine = GroupLog::create(&bea, "Call", 1).unwrap();
        mine.add(&bea, from, "Ana", 1).unwrap();
        mine.add(&ana, carla.public_key(), "Carla", 1).unwrap();
        assert!(ring_fits(&mine, from, me, Rung::Invited));
        assert!(ring_fits(&mine, carla.public_key(), me, Rung::Invited));
        assert!(!ring_fits(
            &mine,
            identity().public_key(),
            me,
            Rung::Invited
        ));
        assert!(!ring_fits(&mine, from, me, Rung::New));
        assert_eq!(added_by(&theirs, &me), Some(carla.public_key()));
        assert_eq!(added_by(&theirs, &carla.public_key()), None);
        // Ana's name there is Carla's word for her; Carla's, her own; this device's, its own.
        assert_eq!(
            named_by_another(&theirs, from, me),
            Some(carla.public_key())
        );
        assert_eq!(named_by_another(&theirs, carla.public_key(), me), None);
        assert_eq!(named_by_another(&theirs, me, me), None);
        assert_eq!(named_by_another(&theirs, from, carla.public_key()), None);

        // Ana rings this device into Carla's call herself: as a call goes on, with no more
        // people than a call takes.
        let mut call = GroupLog::create(&carla, "Call", 1).unwrap();
        call.add(&carla, from, "Ana", 1).unwrap();
        call.add(&ana, me, "Bea", 1).unwrap();
        assert!(ring_fits(&call, from, me, Rung::Invited));
        while call.state().members.len() < MAX_IN_CALL {
            call.add(&ana, identity().public_key(), "Ana's friend", 1)
                .unwrap();
        }
        assert!(ring_fits(&call, from, me, Rung::Invited));
        call.add(&ana, identity().public_key(), "One more", 1)
            .unwrap();
        assert!(!ring_fits(&call, from, me, Rung::Invited));
        assert!(ring_fits(&call, from, me, Rung::Known));
    }

    #[test]
    fn a_call_of_two_takes_back_only_a_device_that_takes_group_calls() {
        let ana = identity();
        let bea = identity().public_key();
        let mut log = GroupLog::create(&ana, "Call", 1).unwrap();
        log.add(&ana, bea, "Bea", 1).unwrap();
        let mut left = LeftCall {
            log,
            at_ms: 10,
            capable: HashSet::new(),
            started_ms: 0,
            together_until: 10,
            seen: HashSet::from([bea]),
            starter_nick: None,
            inside: HashMap::from([(bea, (10, false))]),
            gone: HashMap::new(),
        };
        assert!(!left.returnable(&bea, 20));
        left.capable.insert(bea);
        assert!(left.returnable(&bea, 20));
        assert!(!left.returnable(&bea, 10 + GONE_AFTER_MS));
        // Someone not in the call's group is never counted.
        assert!(!left.returnable(&identity().public_key(), 20));
    }

    #[test]
    fn a_call_being_hung_up_counts_as_gone() {
        let ana = identity();
        let (bea, carla) = (identity().public_key(), identity().public_key());
        let call = |with, phase, outgoing| {
            let mut log = GroupLog::create(&ana, "Call", 1).unwrap();
            log.add(&ana, with, "Someone", 1).unwrap();
            (log.group_id(), CallEntry::new(with, outgoing, phase, log))
        };
        // Ana hangs up a call with Carla, someone else still in it, and calls Bea.
        let (old, mut hanging) = call(carla, CallPhase::Connected, false);
        assert!(hanging.busy());
        hanging.ending = true;
        assert!(!hanging.busy());
        let (mine, ringing) = call(bea, CallPhase::Ringing, true);
        let calls = HashMap::from([(old, hanging), (mine, ringing)]);
        // A ring from Bea crosses Ana's call to her, rather than hearing Ana is busy.
        assert_eq!(crossing(&calls, bea), Some(mine));
    }

    #[test]
    fn only_the_one_waited_for_rings_into_a_new_call_answered_at_once() {
        let ana = identity();
        let (bea, carla) = (identity().public_key(), identity().public_key());
        let now = 1_000_000;
        let mut log = GroupLog::create(&ana, "Call", 1).unwrap();
        log.add(&ana, bea, "Bea", 1).unwrap();
        let group = log.group_id();
        let mut calls =
            HashMap::from([(group, CallEntry::new(bea, true, CallPhase::Connected, log))]);
        // Bea is still in the call: her ring hears this device is busy, as before.
        assert_eq!(waited_for(&calls, bea, now), None);
        // Ana waits alone for Bea, who just left: Bea's ring is answered, Carla's rings.
        let call = calls.get_mut(&group).unwrap();
        call.left.insert(bea, now - 1000);
        call.alone_since = Some(now - 1000);
        assert_eq!(waited_for(&calls, bea, now), Some(group));
        assert_eq!(waited_for(&calls, carla, now), None);
        // Bea left a minute ago or more: no longer shown as may come back.
        assert_eq!(waited_for(&calls, bea, now - 1000 + ALONE_MS), None);
        // Ana rings someone into the call: Bea's ring rings, as before.
        calls.get_mut(&group).unwrap().adding.insert(carla, now);
        assert_eq!(waited_for(&calls, bea, now), None);
        calls.get_mut(&group).unwrap().adding.clear();
        // Ana is hanging up the call: Bea's ring rings.
        calls.get_mut(&group).unwrap().ending = true;
        assert_eq!(waited_for(&calls, bea, now), None);
        calls.get_mut(&group).unwrap().ending = false;
        // Ana still rings Bea: not a call that waits.
        calls.get_mut(&group).unwrap().phase = CallPhase::Ringing;
        assert_eq!(waited_for(&calls, bea, now), None);
        // Ana hung up: nothing waits.
        calls.clear();
        assert_eq!(waited_for(&calls, bea, now), None);

        // A call of three Ana waits in alone, Bea and Carla gone a moment ago (or Carla
        // long ago, or rung in and never come): neither's ring is answered by itself.
        let mut log = GroupLog::create(&ana, "Call", 1).unwrap();
        log.add(&ana, bea, "Bea", 1).unwrap();
        log.add(&ana, carla, "Carla", 1).unwrap();
        let mut call = CallEntry::new(bea, true, CallPhase::Connected, log);
        call.left.insert(bea, now - 1000);
        call.left.insert(carla, now - 1000);
        call.alone_since = Some(now - 1000);
        let calls = HashMap::from([(group, call)]);
        assert_eq!(waited_for(&calls, bea, now), None);
        assert_eq!(waited_for(&calls, carla, now), None);
    }

    #[test]
    fn a_call_is_noted_with_its_starter_and_with_who_rang_whom_in() {
        let (ana, bea) = (identity(), identity());
        let (carla, dani, eva) = (
            identity().public_key(),
            identity().public_key(),
            identity().public_key(),
        );
        let (a, b) = (ana.public_key(), bea.public_key());
        // Ana starts it with Bea and rings Carla in; Bea rings Dani in.
        let mut log = GroupLog::create(&ana, "Call", 1).unwrap();
        log.add(&ana, b, "Bea", 1).unwrap();
        log.add(&ana, carla, "Carla", 2).unwrap();
        log.add(&bea, dani, "Dani", 3).unwrap();
        log.add(&bea, eva, "Eva", 4).unwrap();
        let all = HashSet::from([a, b, carla, dani, eva]);
        let friends = |of: &[DevicePublicKey]| {
            let of: HashSet<DevicePublicKey> = of.iter().copied().collect();
            move |d: &DevicePublicKey| of.contains(d)
        };
        let sorted = |mut v: Vec<DevicePublicKey>| {
            v.sort();
            v
        };
        // Ana started it: with every friend she saw in it.
        assert_eq!(
            note_with(&log, a, &all, friends(&[b, carla])),
            sorted(vec![b, carla])
        );
        // Bea: with Ana, who started it, and Dani, whom she rang in; not Carla, a friend
        // too, whom someone else rang in.
        assert_eq!(
            note_with(&log, b, &all, friends(&[a, carla, dani])),
            sorted(vec![a, dani])
        );
        // Carla: with Ana only.
        assert_eq!(note_with(&log, carla, &all, friends(&[a, dani])), vec![a]);
        // Dani, no friend of Ana's: with Bea, who rang her in.
        assert_eq!(note_with(&log, dani, &all, friends(&[b, eva])), vec![b]);
        // Eva, a friend of Ana's who never saw her in the call: with Bea only.
        let without_ana: HashSet<DevicePublicKey> =
            all.iter().filter(|d| **d != a).copied().collect();
        assert_eq!(
            note_with(&log, eva, &without_ana, friends(&[a, b])),
            vec![b]
        );
    }

    /// Rung into a call by a friend, this device notes it under the name its starter, no
    /// friend of its own, went under in the room: that one's profile may come after the call
    /// is over, or never, and the note is not left with a fingerprint for good.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_is_noted_under_the_name_its_starter_went_under_in_the_room() {
        let base = std::env::temp_dir().join(format!("fogata-call-starter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let [dir_a, dir_b] = friends(&base);
        let [options_a, options_b] = dialling();
        let (ana, _events_a) = Core::start(dir_a, options_a).unwrap();
        let (bea, _events_b) = Core::start(dir_b, options_b).unwrap();
        // Sofía, no friend of Bea's, starts a call with Ana, who rings Bea into it.
        let sofia = identity();
        let mut log = GroupLog::create(&sofia, "Call", 1).unwrap();
        log.add(&sofia, ana.me(), "Ana", 1).unwrap();
        log.add(&ana.inner.identity, bea.me(), "Bea", 2).unwrap();
        let group = log.group_id();
        let call = CallEntry::new(ana.me(), false, CallPhase::Connected, log);
        bea.inner.lock().calls.insert(group, call);
        // Bea sees her in the room under her name; no profile of hers comes.
        on_joined(&bea.inner, group, sofia.public_key(), "Sofía").await;
        assert!(!bea.inner.lock().profiles.contains_key(&sofia.public_key()));
        finish(&bea.inner, group, CallEnd::Ended).await;
        let chat = bea.direct_chat(ana.me(), 50).await.unwrap();
        let noted: Vec<_> = chat
            .items
            .iter()
            .filter_map(|i| match &i.item.body {
                crate::direct::model::Body::Call { starter, .. } => Some(starter.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(noted, vec![Some("Sofía".to_string())]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_ring_while_appearing_offline_is_declined_and_shows_as_missed() {
        let base = std::env::temp_dir().join(format!("fogata-ring-offline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let [dir_a, dir_b] = friends(&base);
        let [options_a, options_b] = dialling();
        let (ana, mut events_a) = Core::start(dir_a, options_a).unwrap();
        let (bea, mut events_b) = Core::start(dir_b, options_b).unwrap();
        let online = |e: &CoreEvent| matches!(e, CoreEvent::FriendOnline { .. });
        wait_for(&mut events_a, "Bea online", online).await;
        wait_for(&mut events_b, "Ana online", online).await;

        // Ana appears offline, and Bea has not heard yet (as a copy from before it would
        // not): her ring is declined, and Ana sees a missed call.
        ana.inner.lock().appear_offline = true;
        let call = bea.start_call(ana.me()).await.unwrap();
        wait_for(&mut events_b, "the decline", |e| {
            matches!(e, CoreEvent::CallEnded { group, reason: CallEnd::Declined, .. } if *group == call)
        })
        .await;
        wait_for(&mut events_a, "the missed call", |e| {
            matches!(
                e,
                CoreEvent::CallEnded { group, with, reason: CallEnd::MissedOffline }
                    if *group == call && *with == bea.me()
            )
        })
        .await;
        // It never rang here.
        assert!(ana.calls().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Ana's core alone, with Bea a friend of hers who is not online; and Bea's identity.
    fn ana_alone(base: &Path) -> (Core, fogata_crypto::DeviceIdentity) {
        let _ = std::fs::remove_dir_all(base);
        let [dir_a, dir_b] = friends(base);
        let (bea, _) = Store::open(dir_b).unwrap().identity().unwrap();
        let options = NetOptions {
            use_dht: false,
            use_mdns: false,
            ..Default::default()
        };
        let (ana, _events) = Core::start(dir_a, options).unwrap();
        (ana, bea)
    }

    fn step(group: GroupId, signal: CallSignal) -> CallMessage {
        CallMessage {
            call: *group.as_bytes(),
            signal,
        }
    }

    #[test]
    fn what_those_in_a_call_say_of_its_start_stays_within_the_call() {
        let ana = identity();
        let bea = identity().public_key();
        let now = 2_000_000_000_000;
        for (made, earliest) in [
            // Made a minute ago: it cannot have started before.
            (now - 60_000, now - 60_000),
            // Its maker dated it long ago: no call is taken to last more than two days.
            (1, now - LONGEST_CALL_MS),
        ] {
            let mut log = GroupLog::create(&ana, "Call", made).unwrap();
            log.add(&ana, bea, "Bea", made).unwrap();
            let mut left = LeftCall {
                log,
                at_ms: now - 1000,
                capable: HashSet::new(),
                started_ms: now - 30_000,
                together_until: now - 1000,
                seen: HashSet::from([bea]),
                starter_nick: None,
                inside: HashMap::from([(bea, (now - 1000, true))]),
                gone: HashMap::new(),
            };
            left.going(bea, u64::MAX, u64::MAX, now);
            assert_eq!(left.started_ms, earliest);
            assert!(left.lasted_ms() <= now - earliest + LEFT_SETTLES_MS);
            // What fits stays as it was said.
            left.started_ms = now - 30_000;
            left.going(bea, 40_000, 40_000, now);
            assert_eq!(left.started_ms, now - 40_000);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_start_a_member_says_of_a_call_this_device_is_in_stays_within_it() {
        let base = std::env::temp_dir().join(format!("fogata-call-start-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let made = now_ms() - 60_000;
        let mut log = GroupLog::create(&bea, "Call", made).unwrap();
        log.add(&bea, ana.me(), "Ana", made).unwrap();
        let group = log.group_id();
        ana.inner.lock().calls.insert(
            group,
            CallEntry::new(bea.public_key(), false, CallPhase::Connected, log),
        );
        let going = CallSignal::Going {
            age_ms: u64::MAX,
            together_ms: u64::MAX,
        };
        on_call(&ana.inner, bea.public_key(), step(group, going)).await;
        let started = ana.inner.lock().calls[&group].started_ms.unwrap();
        assert!(started >= made, "{started} is before the call was made");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A group made up by Dan under the id of a call he is not in, with him and Ana in it.
    fn made_up_under(
        group: GroupId,
        dan: &fogata_crypto::DeviceIdentity,
        ana: DevicePublicKey,
    ) -> Vec<Vec<u8>> {
        let (start, _) = fogata_state::Rotation::new(&group, [dan.public_key()]).unwrap();
        let create = fogata_state::Entry::sign(
            dan,
            group,
            Vec::new(),
            now_ms(),
            fogata_state::Body::Create {
                name: "Call".into(),
                start,
            },
        );
        let mut log = GroupLog::empty(group);
        log.insert(create).unwrap();
        log.add(dan, ana, "Ana", now_ms()).unwrap();
        log.entries().map(|e| e.encode()).collect()
    }

    /// A friend that learnt the id of a call it is not in rings or invites this device into
    /// it with a group it made up under that id: it is not answered as one coming back, and
    /// does not take the place of a call this device left.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_friend_not_in_a_call_cannot_ring_into_it_under_its_id() {
        let base = std::env::temp_dir().join(format!("fogata-call-id-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let dan = identity();
        let mut log = GroupLog::create(&bea, "Call", now_ms()).unwrap();
        log.add(&bea, ana.me(), "Ana", now_ms()).unwrap();
        let group = log.group_id();
        ana.inner.lock().calls.insert(
            group,
            CallEntry::new(bea.public_key(), false, CallPhase::Connected, log.clone()),
        );
        let made_up = made_up_under(group, &dan, ana.me());
        for signal in [
            CallSignal::Ring {
                log: made_up.clone(),
            },
            CallSignal::Invite {
                log: made_up.clone(),
            },
        ] {
            on_call(&ana.inner, dan.public_key(), step(group, signal)).await;
        }
        assert!(
            !ana.inner.lock().calls[&group]
                .told
                .contains(&dan.public_key())
        );
        // Left here: Dan's ring does not open a call under its id.
        let now = now_ms();
        let left = LeftCall {
            log,
            at_ms: now,
            capable: HashSet::new(),
            started_ms: now - 30_000,
            together_until: now,
            seen: HashSet::new(),
            starter_nick: None,
            inside: HashMap::new(),
            gone: HashMap::new(),
        };
        {
            let mut state = ana.inner.lock();
            state.calls.remove(&group);
            state.left_calls.insert(group, left);
        }
        let ring = CallSignal::Ring { log: made_up };
        on_call(&ana.inner, dan.public_key(), step(group, ring)).await;
        assert!(!ana.is_call(group));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_one_who_rang_says_the_call_was_taken_elsewhere() {
        let base =
            std::env::temp_dir().join(format!("fogata-call-elsewhere-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let cleo = identity().public_key();
        let mut log = GroupLog::create(&bea, "Call", now_ms()).unwrap();
        log.add(&bea, ana.me(), "Ana", now_ms()).unwrap();
        log.add(&bea, cleo, "Cleo", now_ms()).unwrap();
        let group = log.group_id();
        ana.inner.lock().calls.insert(
            group,
            CallEntry::new(bea.public_key(), false, CallPhase::Connected, log),
        );
        // Cleo, in the call too, cannot end it here.
        on_call(&ana.inner, cleo, step(group, CallSignal::Elsewhere)).await;
        assert!(ana.is_call(group));
        on_call(
            &ana.inner,
            bea.public_key(),
            step(group, CallSignal::Elsewhere),
        )
        .await;
        assert!(!ana.is_call(group));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A call answered here whose room cannot be entered (here kept out of it) does not stay
    /// as a call this device is in: every other ring would hear it is busy. A record of
    /// having left it before stays, and no line in the chat says a call took place.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_whose_room_cannot_be_entered_is_not_answered() {
        let base =
            std::env::temp_dir().join(format!("fogata-call-kept-out-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let now = now_ms();
        let mut log = GroupLog::create(&bea, "Call", now - 60_000).unwrap();
        log.add(&bea, ana.me(), "Ana", now - 60_000).unwrap();
        log.keep_out(&bea, fogata_state::FIRST_ROOM, ana.me(), None, now)
            .unwrap();
        let group = log.group_id();
        {
            let mut state = ana.inner.lock();
            state.left_calls.insert(
                group,
                LeftCall {
                    log: log.clone(),
                    at_ms: now - 10_000,
                    capable: HashSet::new(),
                    started_ms: now - 50_000,
                    together_until: now - 10_000,
                    seen: HashSet::from([bea.public_key()]),
                    starter_nick: None,
                    inside: HashMap::from([(bea.public_key(), (now, true))]),
                    gone: HashMap::new(),
                },
            );
            state.calls.insert(
                group,
                CallEntry::new(bea.public_key(), false, CallPhase::Incoming, log),
            );
        }
        assert!(ana.accept_call(group).await.is_err());
        {
            let state = ana.inner.lock();
            assert!(!state.calls.values().any(CallEntry::busy));
            assert!(state.calls.is_empty());
            assert!(state.left_calls.contains_key(&group));
        }
        let chat = ana.direct_chat(bea.public_key(), 50).await.unwrap();
        assert!(chat.items.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Whether this device is in the room of call `group`.
    async fn in_room(core: &Core, group: GroupId) -> bool {
        matches!(
            core.inner.node.room(group, fogata_state::FIRST_ROOM).await,
            Ok(Some(room)) if room.joined
        )
    }

    /// A call that ends while this device enters its room (the friend cancels it, the ring
    /// times out, the person hangs up, before the room is entered) leaves no room entered
    /// with nothing tracking the call: one answered, one that crossed this device's own, and
    /// one this device rings.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_ends_while_its_room_is_entered_leaves_it() {
        let base = std::env::temp_dir().join(format!("fogata-call-gone-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let now = now_ms();
        let ends_meanwhile = || {
            ENTERING.lock().unwrap().get_or_insert_default().insert(
                bea.public_key(),
                Box::new(|inner: &Inner, group: GroupId| {
                    inner.lock().calls.remove(&group);
                }),
            );
        };
        let mut log = GroupLog::create(&bea, "Call", now - 60_000).unwrap();
        log.add(&bea, ana.me(), "Ana", now - 60_000).unwrap();
        let group = log.group_id();
        ana.inner.lock().calls.insert(
            group,
            CallEntry::new(bea.public_key(), false, CallPhase::Incoming, log),
        );
        ends_meanwhile();
        assert!(ana.accept_call(group).await.is_err());
        assert!(ana.inner.lock().calls.is_empty());
        assert!(
            !in_room(&ana, group).await,
            "still in the room of a call gone"
        );

        let mut theirs = GroupLog::create(&bea, "Call", now).unwrap();
        theirs.add(&bea, ana.me(), "Ana", now).unwrap();
        let mine = GroupLog::create(&ana.inner.identity, "Call", now).unwrap();
        let mine_id = mine.group_id();
        ana.inner.lock().calls.insert(
            mine_id,
            CallEntry::new(bea.public_key(), true, CallPhase::Ringing, mine),
        );
        let group = theirs.group_id();
        ends_meanwhile();
        take_crossed(&ana.inner, bea.public_key(), group, mine_id, theirs).await;
        assert!(ana.inner.lock().calls.is_empty());
        assert!(
            !in_room(&ana, group).await,
            "still in the room of a crossed call gone"
        );

        // Ana's own call, hung up as its room is entered.
        ana.inner
            .lock()
            .friends_online
            .insert(bea.public_key(), fogata_net::Path::Direct);
        let started = Arc::new(std::sync::Mutex::new(None));
        let noted = started.clone();
        ENTERING.lock().unwrap().get_or_insert_default().insert(
            bea.public_key(),
            Box::new(move |inner: &Inner, group: GroupId| {
                inner.lock().calls.remove(&group);
                *noted.lock().unwrap() = Some(group);
            }),
        );
        let _ = ana.start_call(bea.public_key()).await;
        let group = started.lock().unwrap().expect("the call was started");
        assert!(ana.inner.lock().calls.is_empty());
        assert!(
            !in_room(&ana, group).await,
            "still in the room of a call hung up"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Ana and Bea online, each with their events.
    async fn ana_and_bea(base: &Path) -> (Core, crate::CoreEvents, Core, crate::CoreEvents) {
        let _ = std::fs::remove_dir_all(base);
        let [dir_a, dir_b] = friends(base);
        let [options_a, options_b] = dialling();
        let (ana, mut events_a) = Core::start(dir_a, options_a).unwrap();
        let (bea, mut events_b) = Core::start(dir_b, options_b).unwrap();
        let online = |e: &CoreEvent| matches!(e, CoreEvent::FriendOnline { .. });
        wait_for(&mut events_a, "Bea online", online).await;
        wait_for(&mut events_b, "Ana online", online).await;
        (ana, events_a, bea, events_b)
    }

    /// Ana waits alone in a call of two for Bea, who just left it; Bea's device no longer
    /// knows it. Returns the call.
    fn waits_for(ana: &Core, bea: DevicePublicKey) -> GroupId {
        let now = now_ms();
        let mut log = GroupLog::create(&ana.inner.identity, "Call", now - 60_000).unwrap();
        log.add(&ana.inner.identity, bea, "Bea", now - 60_000)
            .unwrap();
        let group = log.group_id();
        let mut call = CallEntry::new(bea, true, CallPhase::Connected, log);
        call.left.insert(bea, now);
        call.alone_since = Some(now);
        ana.inner.lock().calls.insert(group, call);
        group
    }

    /// Runs `then` at `point` of the handling of call `group`.
    fn at<F>(point: &'static str, group: GroupId, then: impl FnOnce() -> F + Send + 'static)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let pause: Pause = Box::new(move || Box::pin(then()));
        PAUSES
            .lock()
            .unwrap()
            .get_or_insert_default()
            .insert((point, group), pause);
    }

    /// Waits until `core` has a call with `phase` from `from` (a connected one being
    /// answered by itself), and returns it.
    async fn call_from(core: &Core, from: DevicePublicKey, phase: CallPhase) -> GroupId {
        timeout(Duration::from_secs(30), async {
            loop {
                let found = core
                    .inner
                    .lock()
                    .calls
                    .iter()
                    .find(|(_, c)| {
                        c.with == from
                            && c.phase == phase
                            && (phase != CallPhase::Connected || c.answering)
                    })
                    .map(|(g, _)| *g);
                if let Some(group) = found {
                    return group;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("no such call came")
    }

    /// Fails if `events` holds any of `what`.
    fn none_of(events: &mut crate::CoreEvents, who: &str, what: impl Fn(&CoreEvent) -> bool) {
        while let Ok(e) = events.try_recv() {
            assert!(!what(&e), "{who}: {e:?}");
        }
    }

    /// The call Ana waits in is ending already when Bea's ring comes: the person hangs it
    /// up, or the minute alone ran out. Bea's ring then rings as any other. When the minute
    /// runs out as Bea's ring is being answered, the call ends as hung up, with no word of
    /// it ending alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_ring_into_a_call_already_ending_rings_as_any_other() {
        let base = std::env::temp_dir().join(format!("fogata-call-ending-{}", std::process::id()));
        let (ana, mut events_a, bea, mut events_b) = ana_and_bea(&base).await;
        let from = bea.me();

        // The person hangs up; Bea's ring comes before the call is gone.
        let waited = waits_for(&ana, from);
        let (core, ringer) = (ana.clone(), bea.clone());
        at("hanging up", waited, move || async move {
            ringer.start_call(core.me()).await.unwrap();
            call_from(&core, from, CallPhase::Incoming).await;
        });
        ana.end_call(waited).await.unwrap();
        let rang = call_from(&ana, from, CallPhase::Incoming).await;
        wait_for(
            &mut events_a,
            "the ring shown",
            |e| matches!(e, CoreEvent::CallIncoming { group, .. } if *group == rang),
        )
        .await;
        assert_eq!(ana.inner.lock().calls.len(), 1);
        ana.decline_call(rang).await.unwrap();
        wait_for(&mut events_b, "Bea declined", |e| {
            matches!(e, CoreEvent::CallEnded { group, reason: CallEnd::Declined, .. } if *group == rang)
        })
        .await;

        // The minute alone ran out, and Bea's ring comes after.
        let waited = waits_for(&ana, from);
        let since = ana.inner.lock().calls[&waited].alone_since.unwrap();
        alone_over(&ana.inner, waited, since).await;
        assert!(ana.inner.lock().calls.is_empty());
        let rang = bea.start_call(ana.me()).await.unwrap();
        wait_for(
            &mut events_a,
            "the ring shown",
            |e| matches!(e, CoreEvent::CallIncoming { group, .. } if *group == rang),
        )
        .await;
        ana.decline_call(rang).await.unwrap();
        wait_for(&mut events_b, "Bea declined", |e| {
            matches!(e, CoreEvent::CallEnded { group, reason: CallEnd::Declined, .. } if *group == rang)
        })
        .await;
        while events_a.try_recv().is_ok() {}

        // The minute runs out as Bea's ring is taken: answered, and no word of it alone.
        let waited = waits_for(&ana, from);
        let since = ana.inner.lock().calls[&waited].alone_since.unwrap();
        let (core, ringer) = (ana.clone(), bea.clone());
        at("alone", waited, move || async move {
            ringer.start_call(core.me()).await.unwrap();
            // Taken: the call waited in is being hung up for it.
            let taken = timeout(Duration::from_secs(30), async {
                while core
                    .inner
                    .lock()
                    .calls
                    .get(&waited)
                    .is_some_and(|c| !c.ending)
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(taken.is_ok(), "Bea's ring was not taken");
        });
        alone_over(&ana.inner, waited, since).await;
        let mut rang = None;
        wait_for(&mut events_b, "Bea answered", |e| match e {
            CoreEvent::CallAccepted { group } => {
                rang = Some(*group);
                true
            }
            _ => false,
        })
        .await;
        let rang = rang.unwrap();
        wait_for(
            &mut events_a,
            "Ana answered",
            |e| matches!(e, CoreEvent::CallAccepted { group } if *group == rang),
        )
        .await;
        none_of(&mut events_a, "Ana", |e| {
            matches!(
                e,
                CoreEvent::CallIncoming { .. }
                    | CoreEvent::CallEnded {
                        reason: CallEnd::Alone,
                        ..
                    }
            )
        });
        let calls: Vec<GroupId> = ana.inner.lock().calls.keys().copied().collect();
        assert_eq!(calls, vec![rang]);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bea's ring is answered by itself, and stopped by Bea before she hears it was (her
    /// Cancel is taken here after the answer went): a missed call, with no wait alone and no
    /// call noted. Hung up by the person before Bea is told, by either call's id, Bea hears
    /// it was declined; after, by either id, the new call is hung up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_ring_answered_by_itself_and_stopped_meanwhile_is_not_answered() {
        let base = std::env::temp_dir().join(format!("fogata-call-stopped-{}", std::process::id()));
        let (ana, mut events_a, bea, mut events_b) = ana_and_bea(&base).await;
        let from = bea.me();
        let notes = |core: &Core| {
            let (core, bea) = (core.clone(), from);
            async move { core.direct_chat(bea, 50).await.unwrap().items.len() }
        };

        // Bea stops ringing while Ana's side takes her ring.
        let waited = waits_for(&ana, from);
        let ringer = bea.clone();
        at("hanging up", waited, move || async move {
            let rang = *ringer.inner.lock().calls.keys().next().unwrap();
            ringer.end_call(rang).await.unwrap();
        });
        let rang = bea.start_call(ana.me()).await.unwrap();
        wait_for(&mut events_a, "the ring missed", |e| match e {
            CoreEvent::CallEnded { group, reason, .. } if *group == rang => {
                assert_eq!(*reason, CallEnd::Missed);
                true
            }
            _ => false,
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(ana.inner.lock().calls.is_empty());
        assert!(!in_room(&ana, rang).await, "in the room of a ring stopped");
        // Only the call waited in is noted.
        assert_eq!(notes(&ana).await, 1);
        none_of(&mut events_a, "Ana", |e| {
            matches!(
                e,
                CoreEvent::CallIncoming { .. }
                    | CoreEvent::CallEnded {
                        reason: CallEnd::Alone,
                        ..
                    }
            )
        });

        // The person hangs up, by the new call's id or the one waited in, before Bea is told.
        for by_new in [true, false] {
            let waited = waits_for(&ana, from);
            let core = ana.clone();
            at("hanging up", waited, move || async move {
                let rang = call_from(&core, from, CallPhase::Connected).await;
                let hanging = core.clone();
                let hung = if by_new { rang } else { waited };
                let done = tokio::spawn(async move { hanging.end_call(hung).await });
                timeout(Duration::from_secs(30), done)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            });
            let rang = bea.start_call(ana.me()).await.unwrap();
            wait_for(&mut events_b, "Bea declined", |e| match e {
                CoreEvent::CallAccepted { .. } => panic!("Bea heard her ring was answered"),
                CoreEvent::CallEnded { group, reason, .. } if *group == rang => {
                    assert_eq!(*reason, CallEnd::Declined);
                    true
                }
                _ => false,
            })
            .await;
            // The call waited in is hung up once the pause is over, after Bea heard.
            let gone = timeout(Duration::from_secs(30), async {
                while !ana.inner.lock().calls.is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert!(gone.is_ok(), "by the new id: {by_new}");
            assert!(!in_room(&ana, rang).await, "in the room of a ring declined");
            none_of(&mut events_a, "Ana", |e| {
                matches!(
                    e,
                    CoreEvent::CallAccepted { .. } | CoreEvent::CallIncoming { .. }
                )
            });
        }

        // Once Bea is told, hanging up the call waited in hangs up the new one.
        let waited = waits_for(&ana, from);
        let rang = bea.start_call(ana.me()).await.unwrap();
        wait_for(
            &mut events_a,
            "Ana answered",
            |e| matches!(e, CoreEvent::CallAccepted { group } if *group == rang),
        )
        .await;
        ana.end_call(waited).await.unwrap();
        assert!(ana.inner.lock().calls.is_empty());
        let left = timeout(Duration::from_secs(60), async {
            while !bea
                .calls()
                .await
                .unwrap()
                .iter()
                .any(|c| c.group == rang && c.alone_since_ms.is_some())
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(left.is_ok(), "Bea did not see Ana leave");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Ana answers a call whose room Bea is gone from by then: her wait alone there starts
    /// soon, so the call ends on its own (audit 21-Dec, CO210).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_answered_in_an_empty_room_does_not_wait_for_ever() {
        let base = std::env::temp_dir().join(format!("fogata-call-empty-{}", std::process::id()));
        let (ana, mut events_a, bea, _events_b) = ana_and_bea(&base).await;
        // Bea rings from a call she is not in the room of.
        let mut log = GroupLog::create(&bea.inner.identity, "Call", now_ms()).unwrap();
        log.add(&bea.inner.identity, ana.me(), "Ana", now_ms())
            .unwrap();
        let group = log.group_id();
        let entries = log.entries_in_order().iter().map(|e| e.encode()).collect();
        let call = CallEntry::new(ana.me(), true, CallPhase::Ringing, log);
        bea.inner.lock().calls.insert(group, call);
        let ring = CallSignal::Ring { log: entries };
        send(&bea.inner, ana.me(), group, ring).await.unwrap();
        wait_for(
            &mut events_a,
            "Bea's ring",
            |e| matches!(e, CoreEvent::CallIncoming { group: g, .. } if *g == group),
        )
        .await;
        ana.accept_call(group).await.unwrap();
        // Not at once, as the room of any call just answered still shows nobody: a ring from
        // someone else meanwhile hears this device is busy.
        let busy = || ana.inner.lock().calls.get(&group).map(CallEntry::busy);
        assert_eq!(busy(), Some(true));
        for _ in 0..200 {
            if busy() == Some(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(busy(), Some(false));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The same for a call answered here at once, and for one of this device's own that the
    /// friend answers: the friend's app ends before it shows in the room (audit 22-Dec).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_answered_at_once_or_by_the_friend_does_not_wait_for_ever() {
        let base = std::env::temp_dir().join(format!("fogata-call-nobody-{}", std::process::id()));
        let (ana, _events_a, bea, _events_b) = ana_and_bea(&base).await;
        let waits = async |group: GroupId| {
            let busy = || ana.inner.lock().calls.get(&group).map(CallEntry::busy);
            assert_eq!(busy(), Some(true));
            for _ in 0..200 {
                if busy() == Some(false) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("still waits as if someone were there");
        };
        // Bea's word that she answers, from no room.
        let group = ana.start_call(bea.me()).await.unwrap();
        on_call(&ana.inner, bea.me(), step(group, CallSignal::Accept)).await;
        waits(group).await;
        ana.end_call(group).await.unwrap();
        // Bea's ring, answered here at once.
        let mut log = GroupLog::create(&bea.inner.identity, "Call", now_ms()).unwrap();
        log.add(&bea.inner.identity, ana.me(), "Ana", now_ms())
            .unwrap();
        let group = log.group_id();
        let call = answered_at_once(bea.me(), log.clone());
        ana.inner.lock().calls.insert(group, call);
        answer_now(&ana.inner, bea.me(), group, log).await;
        waits(group).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bea hangs up, and her word comes before the room here shows her leave it; Ana then
    /// hangs up too: the call is over, noted at once, with no call left to go back to.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_friend_that_said_it_left_is_not_counted_in_the_call() {
        let base = std::env::temp_dir().join(format!("fogata-call-said-{}", std::process::id()));
        let (ana, mut events_a, bea, mut events_b) = ana_and_bea(&base).await;
        let group = bea.start_call(ana.me()).await.unwrap();
        wait_for(
            &mut events_a,
            "Bea's ring",
            |e| matches!(e, CoreEvent::CallIncoming { group: g, .. } if *g == group),
        )
        .await;
        ana.accept_call(group).await.unwrap();
        wait_for(
            &mut events_b,
            "Ana answers",
            |e| matches!(e, CoreEvent::CallAccepted { group: g } if *g == group),
        )
        .await;
        let met = timeout(Duration::from_secs(30), async {
            while !people_in_room(&ana.inner, group).await.contains(&bea.me()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(met.is_ok(), "Bea did not come into the room");
        // Bea's word that she left, while the room still shows her in it.
        on_call(&ana.inner, bea.me(), step(group, CallSignal::End)).await;
        assert!(people_in_room(&ana.inner, group).await.contains(&bea.me()));
        ana.end_call(group).await.unwrap();
        assert!(ana.call_returns().is_empty(), "a call to go back to");
        assert!(!ana.inner.lock().left_calls.contains_key(&group));
        let chat = ana.direct_chat(bea.me(), 50).await.unwrap();
        assert_eq!(chat.items.len(), 1, "the call is not noted");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bea's ring answered at once: her hang-up (`End`) is a call that took place, noted on
    /// both sides, whether or not Ana saw her in the room yet; only her stop (`Cancel`, sent
    /// while she still rings) is a missed call, even once seen in the room.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_stopped_ring_answered_at_once_is_missed() {
        let base = std::env::temp_dir().join(format!("fogata-call-end-{}", std::process::id()));
        let (ana, mut events_a, bea, mut events_b) = ana_and_bea(&base).await;
        let from = bea.me();
        let notes = |core: &Core, with: DevicePublicKey| {
            let core = core.clone();
            async move { core.direct_chat(with, 50).await.unwrap().items.len() }
        };

        // Bea hangs up as soon as she hears the answer.
        waits_for(&ana, from);
        let rang = bea.start_call(ana.me()).await.unwrap();
        wait_for(
            &mut events_b,
            "Bea answered",
            |e| matches!(e, CoreEvent::CallAccepted { group } if *group == rang),
        )
        .await;
        bea.end_call(rang).await.unwrap();
        let alone = timeout(Duration::from_secs(30), async {
            while !ana
                .inner
                .lock()
                .calls
                .get(&rang)
                .is_some_and(|c| c.alone_since.is_some())
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(alone.is_ok(), "Ana does not wait for Bea");
        ana.end_call(rang).await.unwrap();
        none_of(&mut events_a, "Ana", |e| {
            matches!(
                e,
                CoreEvent::CallEnded {
                    reason: CallEnd::Missed,
                    ..
                }
            )
        });
        // The call waited in and this one.
        assert_eq!(notes(&ana, from).await, 2);
        let noted = timeout(Duration::from_secs(30), async {
            while notes(&bea, ana.me()).await < 1 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(noted.is_ok(), "Bea did not note the call");

        // A stop from Bea once she is in the room: missed, with no wait alone.
        waits_for(&ana, from);
        let rang = bea.start_call(ana.me()).await.unwrap();
        let met = timeout(Duration::from_secs(30), async {
            while ana.inner.lock().calls.get(&rang).map(|c| c.answering) != Some(false)
                || !people_in_room(&ana.inner, rang).await.contains(&from)
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(met.is_ok(), "Bea did not come into the call");
        while events_a.try_recv().is_ok() {}
        on_call(&ana.inner, from, step(rang, CallSignal::Cancel)).await;
        wait_for(&mut events_a, "the ring missed", |e| match e {
            CoreEvent::CallEnded { group, reason, .. } if *group == rang => {
                assert_eq!(*reason, CallEnd::Missed);
                true
            }
            _ => false,
        })
        .await;
        assert!(ana.inner.lock().calls.is_empty());
        assert!(!in_room(&ana, rang).await, "in the room of a ring stopped");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// While Ana waits for Bea: an invitation from Bea into another call rings as any
    /// other; with someone else still in the call, Bea's ring hears Ana is busy. Bea's new
    /// ring is answered by itself, and a ring of hers once she is in that call hears Ana is
    /// busy, with no missed call: Ana is talking to her.
    #[tokio::test(flavor = "multi_thread")]
    async fn other_rings_while_waiting_are_taken_as_before() {
        let base = std::env::temp_dir().join(format!("fogata-call-others-{}", std::process::id()));
        let (ana, mut events_a, bea, mut events_b) = ana_and_bea(&base).await;
        let from = bea.me();
        let ring = |invite: bool| {
            let now = now_ms();
            let mut log = GroupLog::create(&bea.inner.identity, "Call", now).unwrap();
            log.add(&bea.inner.identity, ana.me(), "Ana", now).unwrap();
            let group = log.group_id();
            let entries = encode(&log);
            let signal = if invite {
                CallSignal::Invite { log: entries }
            } else {
                CallSignal::Ring { log: entries }
            };
            (group, step(group, signal))
        };

        // An invitation, not a new call: it rings.
        let waited = waits_for(&ana, from);
        let (invited, message) = ring(true);
        on_call(&ana.inner, from, message).await;
        wait_for(
            &mut events_a,
            "the invitation shown",
            |e| matches!(e, CoreEvent::CallIncoming { group, .. } if *group == invited),
        )
        .await;
        assert_eq!(ana.inner.lock().calls[&invited].phase, CallPhase::Incoming);
        ana.decline_call(invited).await.unwrap();

        // Carla is still in the call: Bea's ring hears Ana is busy, a missed call here.
        let carla = identity().public_key();
        {
            let mut state = ana.inner.lock();
            let call = state.calls.get_mut(&waited).unwrap();
            call.with = carla;
            call.alone_since = None;
        }
        let (busy, message) = ring(false);
        on_call(&ana.inner, from, message).await;
        wait_for(&mut events_a, "the missed call", |e| {
            matches!(e, CoreEvent::CallEnded { group, reason: CallEnd::MissedInCall, .. } if *group == busy)
        })
        .await;
        let calls: Vec<GroupId> = ana.inner.lock().calls.keys().copied().collect();
        assert_eq!(calls, vec![waited]);
        ana.inner.lock().calls.clear();

        // Waited for: answered by itself.
        let waited = waits_for(&ana, from);
        let rang = bea.start_call(ana.me()).await.unwrap();
        wait_for(
            &mut events_b,
            "Bea answered",
            |e| matches!(e, CoreEvent::CallAccepted { group } if *group == rang),
        )
        .await;
        wait_for(
            &mut events_a,
            "Ana answered",
            |e| matches!(e, CoreEvent::CallAccepted { group } if *group == rang),
        )
        .await;
        assert!(!ana.inner.lock().calls.contains_key(&waited));
        // Bea's device rings again: busy, and nothing missed.
        while events_a.try_recv().is_ok() {}
        let (again, message) = ring(false);
        on_call(&ana.inner, from, message).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        none_of(&mut events_a, "Ana", |e| {
            matches!(
                e,
                CoreEvent::CallIncoming { .. } | CoreEvent::CallEnded { .. }
            )
        });
        let calls: Vec<(GroupId, CallPhase)> = ana
            .inner
            .lock()
            .calls
            .iter()
            .map(|(g, c)| (*g, c.phase))
            .collect();
        assert_eq!(calls, vec![(rang, CallPhase::Connected)]);
        assert_ne!(again, rang);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Ana's ring is let go of, for Bea's crossing it, before its room is entered: it is
    /// not entered, and Ana stays in the room of Bea's call.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_ring_let_go_of_before_its_room_is_entered_leaves_the_call_answered() {
        let base =
            std::env::temp_dir().join(format!("fogata-call-cross-room-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let now = now_ms();
        ana.inner
            .lock()
            .friends_online
            .insert(bea.public_key(), fogata_net::Path::Direct);
        // Bea's call, its room entered here already.
        let mut theirs = GroupLog::create(&bea, "Call", now).unwrap();
        theirs.add(&bea, ana.me(), "Ana", now).unwrap();
        let group = theirs.group_id();
        ana.inner.node.add_call(theirs.clone()).await.unwrap();
        join_call_room(&ana.inner, group).await.unwrap();
        assert!(in_room(&ana, group).await);
        let started = Arc::new(std::sync::Mutex::new(None));
        let noted = started.clone();
        let from = bea.public_key();
        ENTERING.lock().unwrap().get_or_insert_default().insert(
            from,
            Box::new(move |inner: &Inner, mine: GroupId| {
                let mut state = inner.lock();
                state.calls.remove(&mine);
                state.calls.insert(group, answered_at_once(from, theirs));
                *noted.lock().unwrap() = Some(mine);
            }),
        );
        let _ = ana.start_call(from).await;
        let mine = started.lock().unwrap().expect("the call was started");
        assert!(
            !in_room(&ana, mine).await,
            "in the room of a ring let go of"
        );
        assert!(in_room(&ana, group).await, "out of the room of Bea's call");
        let calls: Vec<GroupId> = ana.inner.lock().calls.keys().copied().collect();
        assert_eq!(calls, vec![group]);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A call that crossed this device's own and whose room cannot be entered never took
    /// place: no line in the chat says it did.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_crossed_call_that_does_not_go_on_is_not_noted() {
        let base = std::env::temp_dir().join(format!("fogata-call-crossed-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let now = now_ms();
        let mut theirs = GroupLog::create(&bea, "Call", now).unwrap();
        theirs.add(&bea, ana.me(), "Ana", now).unwrap();
        theirs
            .keep_out(&bea, fogata_state::FIRST_ROOM, ana.me(), None, now)
            .unwrap();
        let mine = GroupLog::create(&ana.inner.identity, "Call", now).unwrap();
        let mine_id = mine.group_id();
        ana.inner.lock().calls.insert(
            mine_id,
            CallEntry::new(bea.public_key(), true, CallPhase::Ringing, mine),
        );
        take_crossed(
            &ana.inner,
            bea.public_key(),
            theirs.group_id(),
            mine_id,
            theirs,
        )
        .await;
        assert!(ana.inner.lock().calls.is_empty());
        let chat = ana.direct_chat(bea.public_key(), 50).await.unwrap();
        assert!(chat.items.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// This device answers, its Accept does not reach the friend and nobody is in the
    /// room: the call never took place, and no line in the chat says it did.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_that_is_not_delivered_is_not_noted() {
        let base = std::env::temp_dir().join(format!("fogata-call-unheard-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let now = now_ms();
        let mut log = GroupLog::create(&bea, "Call", now).unwrap();
        log.add(&bea, ana.me(), "Ana", now).unwrap();
        let group = log.group_id();
        {
            let mut state = ana.inner.lock();
            state.calls.insert(
                group,
                CallEntry::new(bea.public_key(), false, CallPhase::Incoming, log),
            );
            answered(&mut state, group);
        }
        on_undelivered(&ana.inner, bea.public_key(), *group.as_bytes(), false).await;
        assert!(ana.inner.lock().calls.is_empty());
        let chat = ana.direct_chat(bea.public_key(), 50).await.unwrap();
        assert!(chat.items.is_empty(), "{:?}", chat.items.len());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Sets the call `group` to come back at `point` of its handling on `core`: `from`, in
    /// it, rings this device back into it, which answers. What the answer gave, once it did.
    fn rung_back_meanwhile(
        core: &Core,
        from: DevicePublicKey,
        group: GroupId,
        point: &'static str,
    ) -> Arc<std::sync::Mutex<Option<Result<()>>>> {
        let answered = Arc::new(std::sync::Mutex::new(None));
        let (core, kept) = (core.clone(), answered.clone());
        let pause: Pause = Box::new(move || {
            Box::pin(async move {
                let log = core.inner.node.group(group).await.unwrap().unwrap();
                let invite = CallSignal::Invite { log: encode(&log) };
                on_call(&core.inner, from, step(group, invite)).await;
                let answering = core.clone();
                let answer = kept.clone();
                tokio::spawn(async move {
                    let result = answering.accept_call(group).await;
                    *answer.lock().unwrap() = Some(result);
                });
                // Answered at once, unless what lets the call go holds its room meanwhile.
                for _ in 0..30 {
                    if kept.lock().unwrap().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
        });
        PAUSES
            .lock()
            .unwrap()
            .get_or_insert_default()
            .insert((point, group), pause);
        answered
    }

    /// Waits for the answer [`rung_back_meanwhile`] set up, and checks the call that came
    /// back is in its room, with its group running.
    async fn back_in(core: &Core, group: GroupId, answered: &std::sync::Mutex<Option<Result<()>>>) {
        let result = timeout(Duration::from_secs(30), async {
            loop {
                if let Some(result) = answered.lock().unwrap().take() {
                    return result;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the call that came back was not answered");
        result.unwrap();
        assert_eq!(
            core.inner.lock().calls.get(&group).map(|c| c.phase),
            Some(CallPhase::Connected)
        );
        assert!(
            in_room(core, group).await,
            "the call that came back is not in its room"
        );
        assert!(
            core.inner.node.group(group).await.unwrap().is_some(),
            "the group of the call that came back was let go of"
        );
    }

    /// The room and group of a call this device lets go of, while the same call comes back
    /// (someone in it rings this device back in, and it answers), stay for the call that
    /// came back: as a call ended while its room was entered is let go of, and as this
    /// device hangs up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_let_go_of_as_it_comes_back_keeps_its_room() {
        let base = std::env::temp_dir().join(format!("fogata-call-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let [dir_a, dir_b] = friends(&base);
        let [options_a, options_b] = dialling();
        let (ana, mut events_a) = Core::start(dir_a, options_a).unwrap();
        let (bea, mut events_b) = Core::start(dir_b, options_b).unwrap();
        let online = |e: &CoreEvent| matches!(e, CoreEvent::FriendOnline { .. });
        wait_for(&mut events_a, "Bea online", online).await;
        wait_for(&mut events_b, "Ana online", online).await;

        // Bea calls; the ring stops as Ana enters the room, and Bea rings her back in just
        // as Ana lets the room go.
        let group = bea.start_call(ana.me()).await.unwrap();
        wait_for(
            &mut events_a,
            "the ring",
            |e| matches!(e, CoreEvent::CallIncoming { group: g, .. } if *g == group),
        )
        .await;
        ENTERING.lock().unwrap().get_or_insert_default().insert(
            bea.me(),
            Box::new(|inner: &Inner, group: GroupId| {
                inner.lock().calls.remove(&group);
            }),
        );
        let answered = rung_back_meanwhile(&ana, bea.me(), group, "letting go");
        assert!(ana.accept_call(group).await.is_err());
        back_in(&ana, group, &answered).await;

        // Ana hangs up, and Bea rings her back in as she leaves.
        let answered = rung_back_meanwhile(&ana, bea.me(), group, "letting go");
        ana.end_call(group).await.unwrap();
        back_in(&ana, group, &answered).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The friend rung comes into the call's room, and its answer is lost (its application
    /// closed right after answering): the call counts as answered all the same, and once the
    /// friend leaves, this device waits in it alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_friend_rung_who_comes_into_the_room_has_answered() {
        let base = std::env::temp_dir().join(format!("fogata-call-joined-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let mut log = GroupLog::create(&ana.inner.identity, "Call", now_ms()).unwrap();
        log.add(&ana.inner.identity, bea.public_key(), "Bea", now_ms())
            .unwrap();
        let group = log.group_id();
        ana.inner.lock().calls.insert(
            group,
            CallEntry::new(bea.public_key(), true, CallPhase::Ringing, log),
        );
        on_joined(&ana.inner, group, bea.public_key(), "Bea").await;
        let phase = ana.inner.lock().calls.get(&group).map(|c| c.phase);
        assert_eq!(phase, Some(CallPhase::Connected));
        on_left(&ana.inner, group, bea.public_key()).await;
        let alone = ana
            .inner
            .lock()
            .calls
            .get(&group)
            .map(|c| c.alone_since.is_some());
        assert_eq!(alone, Some(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A friend rung who came into the call's room (counted as its answer) and then says it
    /// cannot come ends the call as declined; once its answer came, a decline changes
    /// nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_friend_rung_who_comes_into_the_room_then_declines_has_declined() {
        let base =
            std::env::temp_dir().join(format!("fogata-call-joined-no-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        for answer_first in [false, true] {
            let mut log = GroupLog::create(&ana.inner.identity, "Call", now_ms()).unwrap();
            log.add(&ana.inner.identity, bea.public_key(), "Bea", now_ms())
                .unwrap();
            let group = log.group_id();
            ana.inner.lock().calls.insert(
                group,
                CallEntry::new(bea.public_key(), true, CallPhase::Ringing, log),
            );
            on_joined(&ana.inner, group, bea.public_key(), "Bea").await;
            if answer_first {
                on_call(
                    &ana.inner,
                    bea.public_key(),
                    step(group, CallSignal::Accept),
                )
                .await;
            }
            on_call(
                &ana.inner,
                bea.public_key(),
                step(group, CallSignal::Decline),
            )
            .await;
            let phase = ana.inner.lock().calls.get(&group).map(|c| c.phase);
            if answer_first {
                assert_eq!(phase, Some(CallPhase::Connected));
            } else {
                assert_eq!(phase, None, "the call ended as declined");
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ring under the id of a group this device is joining is refused, whoever made it: the
    /// end of that call would have stopped the join. A call that ends lets go only of a group
    /// that runs as a call (audit 21-Dec, CO210).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_ring_never_takes_a_group_being_joined() {
        let base = std::env::temp_dir().join(format!("fogata-call-joining-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let mut log = GroupLog::create(&bea, "Call", now_ms()).unwrap();
        log.add(&bea, ana.me(), "Ana", now_ms()).unwrap();
        let group = log.group_id();
        let entries: Vec<Vec<u8>> = log.entries_in_order().iter().map(|e| e.encode()).collect();
        let ring = || {
            ring_log(
                &ana.inner,
                group,
                bea.public_key(),
                ana.me(),
                &entries,
                true,
            )
        };
        assert!(ring().is_some());
        ana.inner.lock().joining.insert(group, "Friends".into());
        assert!(ring().is_none());
        let setup = fogata_net::GroupSetup::Member(log);
        ana.inner.node.add_group(setup).await.unwrap();
        let_go(&ana.inner, group).await;
        assert!(
            ana.inner.node.rooms(group).await.is_ok(),
            "the group stopped"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The wait of a ring that ended does not end the next ring of the same call (audit
    /// 21-Dec, CO210).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_ring_s_wait_leaves_the_next_ring_be() {
        let base = std::env::temp_dir().join(format!("fogata-call-waits-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let mut log = GroupLog::create(&bea, "Call", now_ms()).unwrap();
        log.add(&bea, ana.me(), "Ana", now_ms()).unwrap();
        let group = log.group_id();
        let incoming = || CallEntry::new(bea.public_key(), false, CallPhase::Incoming, log.clone());
        let wait = |ms| {
            let weak = Arc::downgrade(&ana.inner);
            expire(weak, group, ms, CallPhase::Incoming, CallEnd::Missed);
        };
        let rings = || ana.inner.lock().calls.contains_key(&group);
        ana.inner.lock().calls.insert(group, incoming());
        wait(300);
        // It ended, and the friend rings again.
        ana.inner.lock().calls.insert(group, incoming());
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(rings(), "the first ring's wait ended the second");
        // Its own does.
        wait(0);
        for _ in 0..100 {
            if !rings() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!rings());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ring that times out as the friend answers is not ended: the call goes on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_ring_answered_as_it_times_out_goes_on() {
        let base = std::env::temp_dir().join(format!("fogata-call-late-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let mut log = GroupLog::create(&ana.inner.identity, "Call", now_ms()).unwrap();
        log.add(&ana.inner.identity, bea.public_key(), "Bea", now_ms())
            .unwrap();
        let group = log.group_id();
        ana.inner.lock().calls.insert(
            group,
            CallEntry::new(bea.public_key(), true, CallPhase::Ringing, log),
        );
        let core = ana.clone();
        let from = bea.public_key();
        let pause: Pause = Box::new(move || {
            Box::pin(async move {
                on_call(&core.inner, from, step(group, CallSignal::Accept)).await;
            })
        });
        PAUSES
            .lock()
            .unwrap()
            .get_or_insert_default()
            .insert(("expiring", group), pause);
        expire(
            Arc::downgrade(&ana.inner),
            group,
            0,
            CallPhase::Ringing,
            CallEnd::NoAnswer,
        );
        // The ring timed out, and was answered meanwhile.
        for _ in 0..100 {
            let taken = !PAUSES
                .lock()
                .unwrap()
                .get_or_insert_default()
                .contains_key(&("expiring", group));
            if taken
                && ana.inner.lock().calls.get(&group).map(|c| c.phase) != Some(CallPhase::Ringing)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            ana.inner.lock().calls.get(&group).map(|c| c.phase),
            Some(CallPhase::Connected),
            "a call answered as its ring timed out was ended"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The last one in a call, waiting, is not left alone in it when someone came back just
    /// as the wait ran out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_someone_came_back_to_as_the_wait_ran_out_goes_on() {
        let base = std::env::temp_dir().join(format!("fogata-call-alone-{}", std::process::id()));
        let (ana, bea) = ana_alone(&base);
        let mut log = GroupLog::create(&bea, "Call", now_ms()).unwrap();
        log.add(&bea, ana.me(), "Ana", now_ms()).unwrap();
        let group = log.group_id();
        let since = now_ms() - ALONE_MS;
        let mut call = CallEntry::new(bea.public_key(), false, CallPhase::Connected, log);
        call.alone_since = Some(since);
        ana.inner.lock().calls.insert(group, call);
        let core = ana.clone();
        let pause: Pause = Box::new(move || {
            Box::pin(async move {
                // Bea is back in the room: this device is no longer alone there.
                if let Some(call) = core.inner.lock().calls.get_mut(&group) {
                    call.alone_since = None;
                }
            })
        });
        PAUSES
            .lock()
            .unwrap()
            .get_or_insert_default()
            .insert(("alone", group), pause);
        alone_over(&ana.inner, group, since).await;
        assert!(
            ana.inner.lock().calls.contains_key(&group),
            "a call someone came back to was ended as alone"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
