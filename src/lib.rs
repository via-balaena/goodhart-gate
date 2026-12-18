//! goodhart-gate: a gate between an optimizer and its held-out evaluations. The contract is
//! `SPEC.md` in this crate's directory; rule IDs (`gate.*`) in comments refer to it.

pub mod chain;
pub mod clock;
pub mod decide;
pub mod decimal;
pub mod http;
pub mod json;
pub mod mcp;
pub mod ops;
pub mod policy;
pub mod record;
pub mod release;
pub mod runner;
pub mod server;
pub mod store;
pub mod syntax;
pub mod tally;
pub mod tools;
