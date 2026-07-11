//! The network surface: an axum REST endpoint that wires
//! `agentguard-core`'s rules engine to `agentguard-chain`'s on-chain check
//! and a SQLite-backed decision log.

mod routes;
mod storage;

pub use routes::{router, AppState, CheckTxPayload, CheckTxResponse};
pub use storage::{DecisionRecord, DecisionStore};
