use crate::client::{ChainClient, ChainError};
use alloy_primitives::Address;
use alloy_sol_types::{sol, SolCall};
use async_trait::async_trait;
use std::str::FromStr;

sol! {
    interface ISpendLimitVault {
        function remaining(address agent) external view returns (uint256);
    }
}

/// Talks to a deployed `SpendLimitVault` (see `agentguard-contracts`) over
/// plain JSON-RPC `eth_call`.
///
/// This intentionally stays on `alloy-primitives`/`alloy-sol-types` (the
/// same crates `agentguard-contracts` uses, so ABI types match exactly)
/// plus a raw `reqwest` call, rather than pulling in `alloy-provider`'s
/// full provider/network/signer stack for a single read. `remaining` is a
/// view call, so no signer is needed here at all — the backend never holds
/// a key that can move funds. When you need writes (e.g. submitting
/// Merkle roots to `AuditAnchor`), reach for
/// `alloy::providers::ProviderBuilder` instead of extending this by hand.
pub struct RpcChainClient {
    rpc_url: String,
    vault_address: Address,
    http: reqwest::Client,
}

impl RpcChainClient {
    pub fn new(rpc_url: impl Into<String>, vault_address: &str) -> Result<Self, ChainError> {
        let vault_address = Address::from_str(vault_address)
            .map_err(|e| ChainError::Decode(format!("invalid vault address: {e}")))?;
        Ok(Self {
            rpc_url: rpc_url.into(),
            vault_address,
            http: reqwest::Client::new(),
        })
    }

    async fn eth_call(&self, calldata: &[u8]) -> Result<Vec<u8>, ChainError> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_call",
            "params": [
                {
                    "to": self.vault_address.to_string(),
                    "data": format!("0x{}", hex::encode(calldata)),
                },
                "latest",
            ],
        });

        let resp: serde_json::Value = self
            .http
            .post(&self.rpc_url)
            .json(&body)
            .send()
            .await
            .map_err(|e| ChainError::Rpc(e.to_string()))?
            .json()
            .await
            .map_err(|e| ChainError::Rpc(e.to_string()))?;

        if let Some(err) = resp.get("error") {
            return Err(ChainError::Rpc(err.to_string()));
        }

        let result = resp
            .get("result")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ChainError::Rpc("response missing `result`".into()))?;

        hex::decode(result.trim_start_matches("0x"))
            .map_err(|e| ChainError::Decode(e.to_string()))
    }
}

#[async_trait]
impl ChainClient for RpcChainClient {
    async fn check_vault_limit(&self, agent: &str, amount_wei: u128) -> Result<bool, ChainError> {
        let agent = Address::from_str(agent)
            .map_err(|e| ChainError::Decode(format!("invalid agent address: {e}")))?;

        let call = ISpendLimitVault::remainingCall { agent };
        let raw = self.eth_call(&call.abi_encode()).await?;
        let remaining = ISpendLimitVault::remainingCall::abi_decode_returns(&raw)
            .map_err(|e| ChainError::Decode(e.to_string()))?;

        Ok(alloy_primitives::U256::from(amount_wei) <= remaining)
    }
}
