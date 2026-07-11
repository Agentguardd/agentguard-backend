//! Exposes `agentguard-core`'s rules engine as an MCP tool, so any MCP
//! client (Claude, LangChain, a custom agent runtime) can call
//! `check_transaction` directly as a step before executing a payment.
//!
//! This wraps the same [`agentguard_core::RulesEngine`] that
//! `agentguard-service`'s REST endpoint uses — it does *not* also confirm
//! against the on-chain vault the way the REST path does (see
//! `agentguard-chain`); that's a natural next step once an agent's own
//! transaction flow needs it.

use agentguard_core::{RulesConfig, RulesEngine, TxRequest};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, ServerHandler,
};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CheckTransactionRequest {
    #[schemars(description = "the agent wallet address proposing the payment")]
    pub agent: String,
    #[schemars(description = "the destination address")]
    pub to: String,
    #[schemars(description = "amount to send, in wei")]
    pub amount_wei: u128,
}

#[derive(Clone)]
pub struct AgentGuardMcp {
    engine: Arc<RulesEngine>,
    #[allow(dead_code)] // accessed by the #[tool_handler] macro below
    tool_router: ToolRouter<Self>,
}

impl AgentGuardMcp {
    pub fn new(engine: Arc<RulesEngine>) -> Self {
        Self {
            engine,
            tool_router: Self::tool_router(),
        }
    }
}

impl Default for AgentGuardMcp {
    fn default() -> Self {
        Self::new(Arc::new(RulesEngine::new(RulesConfig::default())))
    }
}

#[tool_router]
impl AgentGuardMcp {
    #[tool(
        description = "Check whether a proposed AI-agent payment should be allowed, blocked, or flagged, before it is submitted on-chain."
    )]
    async fn check_transaction(
        &self,
        Parameters(CheckTransactionRequest {
            agent,
            to,
            amount_wei,
        }): Parameters<CheckTransactionRequest>,
    ) -> String {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_secs();

        let decision = self.engine.evaluate(&TxRequest {
            agent,
            to,
            amount_wei,
            timestamp,
        });

        serde_json::json!({
            "decision": decision.label(),
            "reason": decision.reason(),
        })
        .to_string()
    }
}

#[tool_handler]
impl ServerHandler for AgentGuardMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentguard_core::RulesConfig;

    #[tokio::test]
    async fn check_transaction_blocks_denylisted_destination() {
        let engine = RulesEngine::new(RulesConfig {
            denylist: ["0xBad".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let server = AgentGuardMcp::new(Arc::new(engine));

        let result = server
            .check_transaction(Parameters(CheckTransactionRequest {
                agent: "0xAgent".to_string(),
                to: "0xBad".to_string(),
                amount_wei: 100,
            }))
            .await;

        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["decision"], "block");
    }
}
