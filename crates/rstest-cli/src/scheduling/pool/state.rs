//! What only the eager pool tracks per worker, beside the shared
//! [`InFlight`] bookkeeping: collection and seeding state, the unsent
//! backlog, and the crash-time workerinput snapshot.

use std::collections::VecDeque;

use crate::scheduling::inflight::InFlight;

pub(super) type WorkerState = InFlight<u64, Eager>;

#[derive(Default)]
pub(crate) struct Eager {
    pub(super) collected: bool,
    pub(super) seeded: bool,
    /// Seeded with one item during the initial seeding round; its second
    /// (lookahead) dispatch waits until every worker has its first.
    pub(super) awaiting_lookahead: bool,
    /// Its session-local `-x` tripped (Stopped): the worker left its run loop,
    /// so it must not be handed reclaimed items.
    pub(super) stopped: bool,
    /// The tail of `outstanding` not yet written to the worker (`--dist each`
    /// and replay seed a whole list at once). Fed a chunk at a time by
    /// [`super::io::feed`], so a worker that stops reading while it runs can
    /// never block the event loop on a full pipe.
    pub(super) backlog: VecDeque<u64>,
    /// Release the worker (NoMoreItems) once `backlog` is fed.
    pub(super) release_after_backlog: bool,
    /// workerinput snapshot (NodeInput) for crash-time testnodedown.
    pub(super) node_input: Option<serde_json::Value>,
}
