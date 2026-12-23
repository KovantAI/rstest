//! Scheduling and execution: dispatching the suite across worker processes and
//! deciding what runs where. The multi-worker pool (`pool`) and lazy-collection
//! pool (`lazy`), the worker process handle (`worker`) and the
//! orchestrator<->worker wire protocol (`proto`), the duration cache that drives
//! long-pole-first ordering (`durations`), CI sharding (`shard`), and the
//! SIGINT/SIGTERM stop of a parallel run (`interrupt`).

pub mod durations;
pub(crate) mod inflight;
pub(crate) mod interrupt;
pub mod lazy;
pub mod memory;
pub(crate) mod orchestrator;
pub(crate) mod ordering;
pub mod pool;
pub(crate) mod pool_run;
pub(crate) mod regress;
pub(crate) mod reruns;
pub(crate) mod scope_costs;
pub(crate) mod selection;
pub(crate) mod session;
pub mod shard;
pub(crate) mod walls;
pub mod warm;
pub mod worker;
