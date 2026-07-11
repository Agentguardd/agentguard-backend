use agentguard_chain::MockChainClient;
use agentguard_core::{RulesConfig, RulesEngine};
use agentguard_service::{router, AppState, DecisionStore};
use std::sync::Arc;

#[tokio::main]
async fn main() {
    let database_url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:agentguard.db".to_string());
    let bind_addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());

    let store = DecisionStore::connect(&database_url)
        .await
        .expect("failed to connect to decision store");

    // Swap MockChainClient for agentguard_chain::RpcChainClient once a
    // SpendLimitVault is deployed (see ../agentguard-contracts).
    let state = AppState {
        engine: Arc::new(RulesEngine::new(RulesConfig::default())),
        chain: Arc::new(MockChainClient::new()),
        store,
    };

    let app = router(state);
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {bind_addr}: {e}"));

    println!("agentguard-service listening on {bind_addr}");
    axum::serve(listener, app)
        .await
        .expect("server error");
}
