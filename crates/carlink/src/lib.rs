//! The Pi's implementation of the Sentry Mate car-control contract
//! (`docs/spec/car-control.md` v1.2; shared vectors from Sentry Mate commit
//! `f2ad7d8`, see `vectors/SOURCE`).
//!
//! A pure library plus persisted state: it never opens a socket, never talks to
//! the car and never reads the clock (time is always passed in). Provisional
//! readings of the spec carry `// SPEC-Q<n>` (see `docs/car-control-questions.md`).

pub mod caps;
pub mod carcode;
pub mod check;
pub mod encoding;
pub mod envelope;
pub mod fsutil;
pub mod json;
pub mod keys;
pub mod log;
pub mod park;
pub mod payload;
pub mod registry;
pub mod sched;
pub mod schema;
pub mod state;
