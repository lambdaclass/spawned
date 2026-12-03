//! Listings and snapshots (docs/design/introspection.md, "Listing and
//! snapshots"): OTP's `erlang:processes/0`, `erlang:process_info/1` by pid,
//! and an `erlang:system_info`-like dump of every system, group and
//! supervision tree.
//!
//! `ActorSystem::actors`/`snapshot` and `ExecutionGroup::actors`/`snapshot`
//! are tier 0: they read the groups' scopes. The process-wide calls here
//! ([`processes`], [`info`], [`actors_page`], [`snapshot`]) read the actor and
//! system tables of the `console` feature (in `default`), so they also cover
//! bare actors (`spawn()` outside any system).
//!
//! Every listing is in `ActorId` order. An actor that is not past its death
//! point for the whole call appears exactly once; one that starts or ends
//! during it may or may not appear; one between its death point and
//! publication appears as `Dead { published: false }`; no id appears twice
//! (I6). Rows are read out of band (I1), one at a time: each row is
//! consistent with itself, the listing as a whole is not one instant.

use super::ActorInfo;
#[cfg(feature = "async")]
use super::{Field, SystemId};
#[cfg(any(feature = "console", feature = "introspection"))]
use crate::child_handle::ActorId;
#[cfg(feature = "async")]
use std::time::Duration;

/// A system as it is now: its groups and root supervisors. Rows are sampled
/// one at a time; the snapshot is not one instant.
#[cfg(feature = "async")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SystemSnapshot {
    pub id: SystemId,
    /// In creation order.
    pub groups: Vec<GroupSnapshot>,
    /// The root supervisors still running, each expanded with
    /// `Supervisor::tree`, in start order.
    pub supervisors: Vec<crate::supervision::SupervisorTree>,
}

/// An execution group as it is now.
#[cfg(feature = "async")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GroupSnapshot {
    pub name: String,
    pub profile: crate::system::ExecutionProfile,
    pub worker_budget: usize,
    /// Admission closed (the system is shutting down).
    pub closing: bool,
    /// The group's attached actors not yet published, in id order.
    pub actors: Vec<ActorInfo>,
    /// Tier 1 (`introspection` feature, with the watchdog).
    pub busy_workers: Field<usize>,
    /// Tier 1 (`introspection` feature, with the watchdog).
    pub scheduling_delay: Field<Duration>,
    /// Scopes whose actor is already published while owned helpers or jobs
    /// still keep the scope alive.
    pub helpers_draining: usize,
}

/// Version of the [`Snapshot`] layout and of its JSON form. New fields may
/// appear within one version; removing or renaming one is a new version.
#[cfg(any(feature = "console", feature = "introspection"))]
pub const SCHEMA: u32 = 1;

/// The most actors one [`actors_page`] returns.
#[cfg(any(feature = "console", feature = "introspection"))]
pub const MAX_PAGE: usize = 1000;

/// One page of the process-wide listing ([`actors_page`]).
#[cfg(any(feature = "console", feature = "introspection"))]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ActorPage {
    /// In id order.
    pub actors: Vec<ActorInfo>,
    /// The last id of this page when more actors follow it: pass it as
    /// `after` for the next page. `None` at the end of the listing.
    pub next: Option<ActorId>,
}

/// Every system and every bare actor of the process ([`snapshot`]).
#[cfg(any(feature = "console", feature = "introspection"))]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Snapshot {
    /// [`SCHEMA`].
    pub schema: u32,
    /// When the snapshot began (virtual time under the simulator).
    pub taken_at: crate::Instant,
    /// Wall-clock time when it began. Under `--cfg spawned_sim` the Unix
    /// epoch plus the virtual time since the simulation started, so a seed's
    /// snapshots stay deterministic.
    pub wall_clock: std::time::SystemTime,
    /// Live systems, in id order.
    #[cfg(feature = "async")]
    pub systems: Vec<SystemSnapshot>,
    /// Actors outside any live system, in id order: bare `spawn()`s, and
    /// managed actors still running after their system's state is gone (so
    /// every listed actor appears somewhere).
    pub unmanaged: Vec<ActorInfo>,
}

/// Every listed actor of the process, managed or bare, in id order (OTP
/// `erlang:processes/0`): from its start's commit until just before its
/// publication, so an actor is gone from here once `wait_exit()` has
/// returned. (The tier 0 `ExecutionGroup::actors` drops it at publication
/// itself, a moment later.) One shard read lock at a time; no actor is
/// read. The authoritative set: [`snapshot`] places each of these actors
/// under its system or in `unmanaged`.
#[cfg(any(feature = "console", feature = "introspection"))]
pub fn processes() -> Vec<ActorId> {
    super::table::ids()
}

/// The actor `id` as it is now, `None` once it is published (OTP
/// `process_info/1` on a dead pid: `undefined`). Out of band, as
/// `ChildHandle::info`.
#[cfg(any(feature = "console", feature = "introspection"))]
pub fn info(id: ActorId) -> Option<ActorInfo> {
    super::table::get(id).map(|handle| handle.info())
}

/// Up to `limit` actors (at most [`MAX_PAGE`]; `0` reads as 1) with an id
/// above `after`, in id order: keyset pagination, so nothing is kept between
/// pages and an actor alive across two pages appears exactly once. Pass the
/// page's `next` as the following call's `after`.
#[cfg(any(feature = "console", feature = "introspection"))]
pub fn actors_page(after: Option<ActorId>, limit: usize) -> ActorPage {
    let (handles, more) = super::table::page(after, limit.clamp(1, MAX_PAGE));
    let next = more
        .then(|| handles.last().map(crate::ChildHandle::id))
        .flatten();
    ActorPage {
        actors: handles.iter().map(crate::ChildHandle::info).collect(),
        next,
    }
}

/// Every live system (its groups, their actors and its root supervision
/// trees) and every bare actor, read out of band (I1). Not one instant: each
/// row is read once, systems and groups one after the other.
#[cfg(any(feature = "console", feature = "introspection"))]
pub fn snapshot() -> Snapshot {
    let taken_at = crate::Instant::now();
    #[cfg(not(spawned_sim))]
    let wall_clock = std::time::SystemTime::now();
    // No wall-clock read under the simulator (strict mode rejects it).
    #[cfg(spawned_sim)]
    let wall_clock = std::time::UNIX_EPOCH
        + std::time::Duration::from_nanos(spawned_rt::time::to_ticks(taken_at));
    #[cfg(feature = "async")]
    let live = super::table::systems::live();
    #[cfg(feature = "async")]
    let systems: Vec<SystemSnapshot> = live.iter().map(|system| system.snapshot()).collect();
    let unmanaged = super::table::all()
        .iter()
        .filter(|handle| {
            let meta = &handle.signal_target().meta;
            if meta.host != super::Host::Managed {
                return true;
            }
            // A managed actor is under its system, if that system is live.
            #[cfg(feature = "async")]
            {
                let system = meta.scope().and_then(|scope| scope.system_id());
                !system.is_some_and(|id| live.iter().any(|s| s.id() == id))
            }
            #[cfg(not(feature = "async"))]
            true
        })
        .map(crate::ChildHandle::info)
        .collect();
    Snapshot {
        schema: SCHEMA,
        taken_at,
        wall_clock,
        #[cfg(feature = "async")]
        systems,
        unmanaged,
    }
}

/// What [`Snapshot::top`] and [`Snapshot::window`] rank actors by (OTP
/// `recon:proc_count`/`proc_window` attributes). Every rank is a tier 1
/// value (`introspection` feature); an actor whose value is unavailable is
/// left out, so without the feature both calls return nothing.
#[cfg(any(feature = "console", feature = "introspection"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rank {
    /// Queued envelopes (`MailboxCounts::len`).
    MailboxLen,
    /// Age of the open activity, in milliseconds (idle and dead actors are
    /// left out).
    TurnAge,
    /// Age of the poll an async activity is inside, in milliseconds.
    PollAge,
    /// Envelopes ever accepted by the mailbox.
    Accepted,
    /// Envelopes ever taken for dispatch.
    Dequeued,
    /// Activities begun (the current or last turn id).
    Turns,
}

#[cfg(any(feature = "console", feature = "introspection"))]
impl Rank {
    fn of(self, info: &ActorInfo) -> Option<u64> {
        use super::{ActivityKind, PollState};
        let millis = |d: std::time::Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let activity = info.activity.value();
        let mailbox = info.mailbox.value();
        match self {
            Rank::MailboxLen => mailbox.map(|m| m.len),
            Rank::Accepted => mailbox.map(|m| m.accepted),
            Rank::Dequeued => mailbox.map(|m| m.dequeued),
            Rank::Turns => activity.map(|a| a.turn.0),
            Rank::TurnAge => activity
                .filter(|a| a.kind != ActivityKind::Idle)
                .and_then(|a| a.age.value().copied())
                .map(millis),
            Rank::PollAge => match activity.and_then(|a| a.poll) {
                Some(PollState::InPoll { age }) => Some(millis(age)),
                _ => None,
            },
        }
    }
}

#[cfg(any(feature = "console", feature = "introspection"))]
impl Snapshot {
    /// Every actor of the snapshot: each system's groups in order, then
    /// `unmanaged`.
    pub fn actors(&self) -> impl Iterator<Item = &ActorInfo> {
        #[cfg(feature = "async")]
        let managed = self
            .systems
            .iter()
            .flat_map(|system| system.groups.iter())
            .flat_map(|group| group.actors.iter());
        #[cfg(not(feature = "async"))]
        let managed = std::iter::empty();
        managed.chain(self.unmanaged.iter())
    }

    /// The `n` actors with the largest `by` (recon `proc_count`), largest
    /// first, ties in id order. Actors without the value are left out.
    pub fn top(&self, by: Rank, n: usize) -> Vec<&ActorInfo> {
        let mut ranked: Vec<(u64, &ActorInfo)> = self
            .actors()
            .filter_map(|info| by.of(info).map(|value| (value, info)))
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
        ranked.into_iter().take(n).map(|(_, info)| info).collect()
    }

    /// The `n` actors whose `by` grew most since `earlier` (recon
    /// `proc_window`): `(id, growth)`, largest first, ties in id order.
    /// Only actors in both snapshots with the value in both count; growth
    /// saturates at 0 (a gauge that fell grew 0).
    pub fn window(&self, earlier: &Snapshot, by: Rank, n: usize) -> Vec<(ActorId, u64)> {
        let before: std::collections::BTreeMap<ActorId, u64> = earlier
            .actors()
            .filter_map(|info| by.of(info).map(|value| (info.id, value)))
            .collect();
        let mut grown: Vec<(ActorId, u64)> = self
            .actors()
            .filter_map(|info| {
                let was = before.get(&info.id)?;
                Some((info.id, by.of(info)?.saturating_sub(*was)))
            })
            .collect();
        grown.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        grown.truncate(n);
        grown
    }
}
