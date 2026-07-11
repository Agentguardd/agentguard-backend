//! Talks to `agentguard-contracts`. [`ChainClient`] is the seam:
//! `agentguard-service` codes against the trait, tests use
//! [`MockChainClient`], and real deployments use [`RpcChainClient`].

mod client;
mod rpc;

pub use client::{ChainClient, ChainError, MockChainClient};
pub use rpc::RpcChainClient;
