use async_trait::async_trait;
use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

#[derive(Debug)]
pub enum ChainError {
    Rpc(String),
    Decode(String),
}

impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChainError::Rpc(msg) => write!(f, "chain rpc error: {msg}"),
            ChainError::Decode(msg) => write!(f, "chain decode error: {msg}"),
        }
    }
}

impl std::error::Error for ChainError {}

/// Everything `agentguard-service` needs from the chain, kept to the one
/// call the hot path actually uses. Implemented by [`MockChainClient`] for
/// tests and [`crate::RpcChainClient`] against a real deployment.
#[async_trait]
pub trait ChainClient: Send + Sync {
    /// Returns `true` if `amount_wei` is within `agent`'s remaining
    /// spend headroom, as reported by `SpendLimitVault::remaining`
    /// (see `agentguard-contracts`).
    async fn check_vault_limit(&self, agent: &str, amount_wei: u128) -> Result<bool, ChainError>;
}

/// In-memory stand-in for [`crate::RpcChainClient`], so `agentguard-service`
/// can be tested without a live RPC endpoint or a deployed contract.
///
/// Agents with no configured remaining balance are treated as unlimited —
/// convenient for tests that only care about the off-chain rules engine's
/// behavior, not the on-chain check.
#[derive(Default)]
pub struct MockChainClient {
    remaining: Mutex<HashMap<String, u128>>,
}

impl MockChainClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_remaining(&self, agent: &str, remaining_wei: u128) {
        self.remaining
            .lock()
            .expect("mutex poisoned")
            .insert(agent.to_string(), remaining_wei);
    }
}

#[async_trait]
impl ChainClient for MockChainClient {
    async fn check_vault_limit(&self, agent: &str, amount_wei: u128) -> Result<bool, ChainError> {
        let remaining = self
            .remaining
            .lock()
            .expect("mutex poisoned")
            .get(agent)
            .copied()
            .unwrap_or(u128::MAX);
        Ok(amount_wei <= remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unconfigured_agent_is_treated_as_unlimited() {
        let client = MockChainClient::new();
        assert!(client.check_vault_limit("agent1", 1_000_000).await.unwrap());
    }

    #[tokio::test]
    async fn respects_configured_remaining_balance() {
        let client = MockChainClient::new();
        client.set_remaining("agent1", 100);
        assert!(client.check_vault_limit("agent1", 100).await.unwrap());
        assert!(!client.check_vault_limit("agent1", 101).await.unwrap());
    }
}
