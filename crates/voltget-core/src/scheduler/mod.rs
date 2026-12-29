// SPDX-License-Identifier: AGPL-3.0-only
//! Segment scheduling: what to download next, on which link, and how big.
//!
//! Split deliberately into three layers so each is testable without the others:
//!
//! * [`rangeset`] — pure interval arithmetic, no notion of downloads.
//! * [`ledger`] — ownership and commit rules, no notion of speed or transport.
//! * `policy` (in this module) — sizing and link weighting, no notion of I/O.

pub mod boost;
pub mod coordinator;
pub mod ledger;
pub mod policy;
pub mod rangeset;

pub use policy::{chunk_size_for, target_connections, ChunkPolicy, LinkHealth, LinkState, ThroughputEstimator};
pub use ledger::{
    ChunkLedger, CommitOutcome, CommitRejection, Generation, JobId, Lease, LeaseId, NoWork,
    Placement, Released, SplitTerms, StealSource, WorkerId,
};
pub use rangeset::{ByteRange, RangeSet};
