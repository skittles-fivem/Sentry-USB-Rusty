//! The Pi's implementation of the Sentry Mate car-control contract
//! (`docs/spec/car-control.md` v1.3.6; shared vectors from the Sentry Mate
//! commit in `vectors/SOURCE`), and the uploads of the Sentry USB's logs
//! (`docs/sentry-usb-logs.md` v1.0, module [`files`]).
//!
//! A pure library plus persisted state: it never opens a socket, never talks to
//! the car and never reads the clock (time is always passed in). Provisional
//! readings of the spec carry `// SPEC-Q<n>` (see `docs/car-control-questions.md`).

pub mod caps;
pub mod carcode;
pub mod check;
pub mod encoding;
pub mod envelope;
pub mod files;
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
