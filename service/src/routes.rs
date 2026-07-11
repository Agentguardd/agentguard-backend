use agentguard_chain::ChainClient;
use agentguard_core::{Decision, RulesEngine, TxRequest};
use axum::{extract::State, http::StatusCode, routing::get, routing::post, Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::storage::{DecisionRecord, DecisionStore};

#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<RulesEngine>,
    pub chain: Arc<dyn ChainClient>,
    pub store: DecisionStore,
}

#[derive(Debug, Deserialize)]
pub struct CheckTxPayload {
    pub agent: String,
    pub to: String,
    pub amount_wei: u128,
}

#[derive(Debug, Serialize)]
pub struct CheckTxResponse {
    pub decision: String,
    pub reason: Option<String>,
}

impl From<Decision> for CheckTxResponse {
    fn from(decision: Decision) -> Self {
        Self {
            decision: decision.label().to_string(),
            reason: decision.reason().map(str::to_string),
        }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/check-transaction", post(check_transaction))
        .route("/v1/decisions", get(list_decisions))
        .with_state(state)
}

/// Backs the frontend's AuditTrail view. Returns the most recent decisions,
/// newest first.
async fn list_decisions(
    State(state): State<AppState>,
) -> Result<Json<Vec<DecisionRecord>>, StatusCode> {
    state
        .store
        .recent(100)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn check_transaction(
    State(state): State<AppState>,
    Json(payload): Json<CheckTxPayload>,
) -> Json<CheckTxResponse> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_secs();

    let req = TxRequest {
        agent: payload.agent,
        to: payload.to,
        amount_wei: payload.amount_wei,
        timestamp,
    };

    // 1. Fast, in-memory rule evaluation.
    let decision = state.engine.evaluate(&req);

    // 2. If the rules engine allowed it, confirm against the on-chain
    //    vault cap too — the engine's velocity/denylist/anomaly checks are
    //    a fast first line of defense, not a substitute for the hard cap
    //    `SpendLimitVault` enforces on-chain.
    let final_decision = match decision {
        Decision::Allow => match state.chain.check_vault_limit(&req.agent, req.amount_wei).await {
            Ok(true) => Decision::Allow,
            Ok(false) => Decision::Block("on-chain spend limit exceeded".to_string()),
            Err(_) => Decision::Flag("on-chain check failed; needs manual review".to_string()),
        },
        other => other,
    };

    let record = DecisionRecord {
        agent: req.agent,
        to: req.to,
        amount_wei: req.amount_wei.to_string(),
        decision: final_decision.label().to_string(),
        reason: final_decision.reason().map(str::to_string),
        timestamp: timestamp as i64,
    };
    if let Err(err) = state.store.insert(&record).await {
        eprintln!("failed to log decision: {err}");
    }

    Json(final_decision.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentguard_chain::MockChainClient;
    use agentguard_core::RulesConfig;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    async fn state_with_engine(engine: RulesEngine) -> AppState {
        AppState {
            engine: Arc::new(engine),
            chain: Arc::new(MockChainClient::new()),
            store: DecisionStore::connect("sqlite::memory:").await.unwrap(),
        }
    }

    async fn post_check_transaction(state: AppState, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/check-transaction")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    #[tokio::test]
    async fn allows_a_clean_transaction() {
        let state = state_with_engine(RulesEngine::new(RulesConfig::default())).await;
        let (status, body) = post_check_transaction(
            state,
            serde_json::json!({ "agent": "0xAgent", "to": "0xGood", "amount_wei": 100 }),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["decision"], "allow");
    }

    #[tokio::test]
    async fn blocks_a_denylisted_destination() {
        let engine = RulesEngine::new(RulesConfig {
            denylist: ["0xBad".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let state = state_with_engine(engine).await;
        let (status, body) = post_check_transaction(
            state,
            serde_json::json!({ "agent": "0xAgent", "to": "0xBad", "amount_wei": 100 }),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["decision"], "block");
        assert!(body["reason"].as_str().unwrap().contains("deny list"));
    }

    #[tokio::test]
    async fn decision_is_persisted_to_the_store() {
        let state = state_with_engine(RulesEngine::new(RulesConfig::default())).await;
        let store = state.store.clone();
        post_check_transaction(
            state,
            serde_json::json!({ "agent": "0xAgent", "to": "0xGood", "amount_wei": 50 }),
        )
        .await;

        let recent = store.recent(10).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].agent, "0xAgent");
        assert_eq!(recent[0].decision, "allow");
    }

    #[tokio::test]
    async fn list_decisions_returns_logged_decisions_newest_first() {
        let state = state_with_engine(RulesEngine::new(RulesConfig::default())).await;
        let app = router(state);

        for to in ["0xFirst", "0xSecond"] {
            let _ = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/check-transaction")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({ "agent": "0xAgent", "to": to, "amount_wei": 1 })
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/decisions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let records: Vec<DecisionRecord> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].to, "0xSecond");
        assert_eq!(records[1].to, "0xFirst");
    }
}
