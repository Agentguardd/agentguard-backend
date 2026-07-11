//! Pure, in-memory rules engine for AgentGuard.
//!
//! No I/O lives here on purpose: everything is deterministic given its
//! inputs, which makes it cheap to exercise with property-based tests in
//! addition to example-based unit tests. `agentguard-chain` and
//! `agentguard-service` build I/O (RPC calls, HTTP, storage) around this.

mod engine;

pub use engine::{Decision, RulesConfig, RulesEngine, TxRequest};
