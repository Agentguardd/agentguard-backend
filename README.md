# agentguard-backend

The brain of [AgentGuard](https://github.com/) — a real-time transaction
firewall for AI payment agents. This repo receives a proposed payment
(over REST, or as an MCP tool call from an agent framework like Claude),
runs it through a rules engine, and returns `allow` / `block` / `flag`.
The hot path is pure in-memory logic with no chain call unless a decision
needs on-chain confirmation, so it runs in single-digit milliseconds.

## Why four crates, not one

Each crate has a different reason to change and a different testing
story, so splitting them keeps the dependency graph — and the blast
radius of any one change — small:

- **`core`** never changes because of a new transport (REST vs. MCP) or a
  new chain integration. It changes when the *rules* change. Keeping it
  free of `axum`, `sqlx`, `rmcp`, and `alloy` means its tests run in
  milliseconds and its logic can be fuzzed with `proptest`.
- **`chain`** never changes because a rule changed. It changes when the
  on-chain contract interface changes, or when swapping from a read-only
  check to something that needs a signer. Isolating it behind a trait
  (`ChainClient`) means `service`'s tests never need a live RPC endpoint.
- **`service`** and **`mcp`** are two different transports over the same
  brain — they both depend on `core` (and `service` also depends on
  `chain`), but neither depends on the other. An agent framework calling
  the MCP tool shouldn't need axum in its dependency tree, and a REST
  client shouldn't need `rmcp`.

```
agentguard-backend/
├── Cargo.toml       workspace root — shared deps, shared versions
├── core/             pure rules engine
├── chain/            ChainClient trait + mock + real implementation
├── service/          axum REST surface + SQLite decision log
└── mcp/               MCP tool server via rmcp
```

## Architecture

```
AI agent / Claude ──MCP: check_transaction──▶  mcp/  ─┐
                                                        │
Frontend / curl ──POST /v1/check-transaction──▶ service/│──▶ core/ (RulesEngine)
                  GET  /v1/decisions          │        │      denylist → velocity → anomaly
                                                        │            │
                                               chain/ ◀──eth_call────┘ (if Allow)
                                                 │  ChainClient trait
                                                 │  ├─ MockChainClient  (tests, and today's default in main.rs)
                                                 │  └─ RpcChainClient   (real vault.remaining() via raw eth_call)
                                                 ▼
                                     SpendLimitVault (agentguard-contracts)

                     service/storage.rs ──▶ SQLite decision log ──▶ GET /v1/decisions
                                              (sqlx, swappable to Postgres)
```

---

## `core/` — the rules engine

`core` is deliberately I/O-free. Everything is a deterministic function of
its inputs, which is what makes property-based testing cheap here in a way
it wouldn't be if the engine also touched a database or the network.

### `core/src/lib.rs`

```rust
//! Pure, in-memory rules engine for AgentGuard.
//!
//! No I/O lives here on purpose: everything is deterministic given its
//! inputs, which makes it cheap to exercise with property-based tests in
//! addition to example-based unit tests. `agentguard-chain` and
//! `agentguard-service` build I/O (RPC calls, HTTP, storage) around this.

mod engine;

pub use engine::{Decision, RulesConfig, RulesEngine, TxRequest};
```

### `core/src/engine.rs` — the types

```rust
/// A proposed payment an AI agent wants to make, about to be checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxRequest {
    pub agent: String,
    pub to: String,
    pub amount_wei: u128,
    pub timestamp: u64,
}

/// The engine's verdict on a [`TxRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", content = "reason", rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Block(String),
    Flag(String),
}

/// Tunables for [`RulesEngine`]. Cloned cheaply; construct once per
/// deployment (or per agent, if limits should vary by agent).
#[derive(Debug, Clone)]
pub struct RulesConfig {
    pub denylist: HashSet<String>,
    pub velocity_window_secs: u64,
    pub max_txs_per_window: u32,
    /// A tx is flagged as anomalous if its amount exceeds this multiple of
    /// the agent's historical average amount.
    pub anomaly_multiplier: u128,
}

impl Default for RulesConfig {
    fn default() -> Self {
        Self {
            denylist: HashSet::new(),
            velocity_window_secs: 60,
            max_txs_per_window: 5,
            anomaly_multiplier: 5,
        }
    }
}
```

### `core/src/engine.rs` — the decision

`RulesEngine` holds its config plus a `Mutex<HashMap<String, AgentHistory>>`
tracking, per agent, recent transaction timestamps and a running
total/count for computing an average amount:

```rust
pub fn evaluate(&self, req: &TxRequest) -> Decision {
    if is_denylisted(&req.to, &self.config.denylist) {
        return Decision::Block(format!("{} is on the deny list", req.to));
    }

    let mut history = self.history.lock().expect("history mutex poisoned");
    let entry = history.entry(req.agent.clone()).or_default();
    let recent_count = count_recent(&entry.recent_timestamps, req.timestamp, self.config.velocity_window_secs);

    if exceeds_velocity(recent_count, self.config.max_txs_per_window) {
        entry.recent_timestamps.push(req.timestamp);
        return Decision::Block(format!(
            "velocity limit exceeded: more than {} txs within {}s",
            self.config.max_txs_per_window, self.config.velocity_window_secs
        ));
    }

    let avg = average_amount(entry.total_amount, entry.count);
    let anomalous = is_anomalous(req.amount_wei, avg, self.config.anomaly_multiplier);
    entry.recent_timestamps.push(req.timestamp);
    entry.total_amount += req.amount_wei;
    entry.count += 1;

    if anomalous {
        return Decision::Flag(format!(
            "amount {} wei deviates from agent's historical average ({:?} wei)",
            req.amount_wei, avg
        ));
    }
    Decision::Allow
}
```

Every branch delegates to a small pure function:

```rust
fn is_denylisted(to: &str, denylist: &HashSet<String>) -> bool {
    denylist.contains(to)
}

fn count_recent(timestamps: &[u64], now: u64, window_secs: u64) -> u32 {
    timestamps.iter().filter(|&&t| now.saturating_sub(t) < window_secs).count() as u32
}

fn exceeds_velocity(recent_count: u32, max_txs_per_window: u32) -> bool {
    recent_count >= max_txs_per_window
}

fn average_amount(total: u128, count: u128) -> Option<u128> {
    if count == 0 { None } else { Some(total / count) }
}

fn is_anomalous(amount: u128, avg: Option<u128>, multiplier: u128) -> bool {
    match avg {
        None => false,
        Some(0) => false,
        Some(avg) => amount > avg.saturating_mul(multiplier),
    }
}
```

**Design note:** hard spend caps are *not* enforced by `RulesEngine` —
that's `SpendLimitVault`'s job on-chain (see `agentguard-contracts`),
which remains authoritative even if this whole crate is compromised.
`core` is the fast, off-chain first line of defense; `chain` (below) is
the second, independent check against the real on-chain cap.

### `core` tests

7 tests total — 5 example-based, 2 property-based:

```rust
#[test]
fn denylisted_destination_is_blocked() { /* ... */ }
#[test]
fn velocity_limit_blocks_after_max_txs() { /* ... */ }
#[test]
fn old_transactions_fall_outside_velocity_window() { /* ... */ }
#[test]
fn amount_far_above_average_is_flagged() { /* ... */ }
#[test]
fn different_agents_have_independent_history() { /* ... */ }

proptest! {
    #[test]
    fn decision_is_never_allow_if_denylisted(
        to in "0x[a-fA-F0-9]{4,40}",
        amount in 0u128..1_000_000,
        ts in 0u64..1_000_000,
    ) {
        let engine = RulesEngine::new(RulesConfig {
            denylist: [to.clone()].into_iter().collect(),
            ..Default::default()
        });
        let decision = engine.evaluate(&req("agent", &to, amount, ts));
        prop_assert!(matches!(decision, Decision::Block(_)));
    }

    #[test]
    fn velocity_limit_is_always_enforced_regardless_of_amount(
        max_txs in 1u32..10,
        amounts in proptest::collection::vec(0u128..1_000_000, 1..20),
    ) {
        // for ANY sequence of amounts, the (max_txs + 1)-th tx in a window
        // is always blocked, regardless of what the amounts were
    }
}
```

The two proptest properties matter more than they might look: they check
an invariant across hundreds of randomly generated inputs rather than a
handful of hand-picked examples, which is exactly the kind of bug class
("works for the amounts I thought to test, breaks on some amount I
didn't") that example-based tests systematically miss.

```
$ cargo test -p agentguard-core
running 7 tests
test engine::tests::amount_far_above_average_is_flagged ... ok
test engine::tests::denylisted_destination_is_blocked ... ok
test engine::tests::different_agents_have_independent_history ... ok
test engine::tests::old_transactions_fall_outside_velocity_window ... ok
test engine::tests::velocity_limit_blocks_after_max_txs ... ok
test engine::tests::velocity_limit_is_always_enforced_regardless_of_amount ... ok
test engine::tests::decision_is_never_allow_if_denylisted ... ok

test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

---

## `chain/` — the on-chain seam

### `chain/src/lib.rs`

```rust
//! Talks to `agentguard-contracts`. [`ChainClient`] is the seam:
//! `agentguard-service` codes against the trait, tests use
//! [`MockChainClient`], and real deployments use [`RpcChainClient`].

mod client;
mod rpc;

pub use client::{ChainClient, ChainError, MockChainClient};
pub use rpc::RpcChainClient;
```

### `chain/src/client.rs` — the trait and its test double

```rust
/// Everything `agentguard-service` needs from the chain, kept to the one
/// call the hot path actually uses.
#[async_trait]
pub trait ChainClient: Send + Sync {
    /// Returns `true` if `amount_wei` is within `agent`'s remaining
    /// spend headroom, as reported by `SpendLimitVault::remaining`.
    async fn check_vault_limit(&self, agent: &str, amount_wei: u128) -> Result<bool, ChainError>;
}

/// In-memory stand-in for [`RpcChainClient`], so `agentguard-service`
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
    pub fn set_remaining(&self, agent: &str, remaining_wei: u128) {
        self.remaining.lock().expect("mutex poisoned").insert(agent.to_string(), remaining_wei);
    }
}

#[async_trait]
impl ChainClient for MockChainClient {
    async fn check_vault_limit(&self, agent: &str, amount_wei: u128) -> Result<bool, ChainError> {
        let remaining = self.remaining.lock().expect("mutex poisoned")
            .get(agent).copied().unwrap_or(u128::MAX);
        Ok(amount_wei <= remaining)
    }
}
```

### `chain/src/rpc.rs` — the real implementation

This is where the ABI encoding actually happens, using `alloy-sol-types`'
`sol!` macro to generate a typed interface matching the vault's Rust
source exactly. It deliberately does **not** depend on `alloy-provider`'s
full provider/network/signer stack — `remaining` is a read-only view call,
so a plain `reqwest` POST plus manual hex encode/decode is all that's
needed, and it means this backend never holds a private key that could
move funds:

```rust
sol! {
    interface ISpendLimitVault {
        function remaining(address agent) external view returns (uint256);
    }
}

/// Talks to a deployed `SpendLimitVault` over plain JSON-RPC `eth_call`.
///
/// This intentionally stays on `alloy-primitives`/`alloy-sol-types` (the
/// same crates `agentguard-contracts` uses, so ABI types match exactly)
/// plus a raw `reqwest` call. When you need writes (e.g. submitting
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
        Ok(Self { rpc_url: rpc_url.into(), vault_address, http: reqwest::Client::new() })
    }

    async fn eth_call(&self, calldata: &[u8]) -> Result<Vec<u8>, ChainError> {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_call",
            "params": [
                { "to": self.vault_address.to_string(), "data": format!("0x{}", hex::encode(calldata)) },
                "latest",
            ],
        });
        let resp: serde_json::Value = self.http.post(&self.rpc_url).json(&body)
            .send().await.map_err(|e| ChainError::Rpc(e.to_string()))?
            .json().await.map_err(|e| ChainError::Rpc(e.to_string()))?;

        if let Some(err) = resp.get("error") {
            return Err(ChainError::Rpc(err.to_string()));
        }
        let result = resp.get("result").and_then(|v| v.as_str())
            .ok_or_else(|| ChainError::Rpc("response missing `result`".into()))?;
        hex::decode(result.trim_start_matches("0x")).map_err(|e| ChainError::Decode(e.to_string()))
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
```

### `chain` tests

```
$ cargo test -p agentguard-chain
running 2 tests
test client::tests::unconfigured_agent_is_treated_as_unlimited ... ok
test client::tests::respects_configured_remaining_balance ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

`RpcChainClient` compiles (including the full `alloy-primitives` +
`alloy-sol-types` dependency chain) but has **no tests against a live RPC
endpoint** — there's nothing deployed to `agentguard-contracts` yet to
test against.

---

## `service/` — the REST surface

### `service/src/lib.rs`

```rust
//! The network surface: an axum REST endpoint that wires
//! `agentguard-core`'s rules engine to `agentguard-chain`'s on-chain check
//! and a SQLite-backed decision log.

mod routes;
mod storage;

pub use routes::{router, AppState, CheckTxPayload, CheckTxResponse};
pub use storage::{DecisionRecord, DecisionStore};
```

### API reference

| Method | Path | Request body | Response |
|---|---|---|---|
| `POST` | `/v1/check-transaction` | `{"agent": string, "to": string, "amount_wei": number}` | `{"decision": "allow"\|"block"\|"flag", "reason": string\|null}` |
| `GET` | `/v1/decisions` | — | `[{"agent", "to", "amount_wei", "decision", "reason", "timestamp"}, ...]`, newest first, capped at 100 |

### `service/src/routes.rs` — the handler

```rust
async fn check_transaction(
    State(state): State<AppState>,
    Json(payload): Json<CheckTxPayload>,
) -> Json<CheckTxResponse> {
    let req = TxRequest { agent: payload.agent, to: payload.to, amount_wei: payload.amount_wei, timestamp };

    // 1. Fast, in-memory rule evaluation.
    let decision = state.engine.evaluate(&req);

    // 2. If the rules engine allowed it, confirm against the on-chain
    //    vault cap too — the engine's checks are a fast first line of
    //    defense, not a substitute for the hard cap SpendLimitVault
    //    enforces on-chain.
    let final_decision = match decision {
        Decision::Allow => match state.chain.check_vault_limit(&req.agent, req.amount_wei).await {
            Ok(true) => Decision::Allow,
            Ok(false) => Decision::Block("on-chain spend limit exceeded".to_string()),
            Err(_) => Decision::Flag("on-chain check failed; needs manual review".to_string()),
        },
        other => other,
    };

    // 3. Log it, regardless of outcome.
    let record = DecisionRecord { agent: req.agent, to: req.to, amount_wei: req.amount_wei.to_string(),
        decision: final_decision.label().to_string(), reason: final_decision.reason().map(str::to_string),
        timestamp: timestamp as i64 };
    if let Err(err) = state.store.insert(&record).await {
        eprintln!("failed to log decision: {err}");
    }

    Json(final_decision.into())
}

async fn list_decisions(State(state): State<AppState>) -> Result<Json<Vec<DecisionRecord>>, StatusCode> {
    state.store.recent(100).await.map(Json).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/check-transaction", post(check_transaction))
        .route("/v1/decisions", get(list_decisions))
        .with_state(state)
}
```

Note that a failed decision-log write doesn't fail the request — logging
is best-effort, so a SQLite hiccup shouldn't be able to block an agent's
payment decision from coming back.

### `service/src/storage.rs` — the SQLite decision log

Amounts are stored as decimal strings, not SQLite's native 64-bit
integers — `amount_wei` is `u128`, which SQLite's integer type would
silently truncate:

```rust
/// A logged allow/block/flag decision, ready to be batched into a Merkle
/// tree and anchored on-chain via `AuditAnchor` (not yet built).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub agent: String,
    pub to: String,
    /// Kept as a decimal string: SQLite integers are 64-bit and amounts are
    /// `u128`, so this avoids silent truncation.
    pub amount_wei: String,
    pub decision: String,
    pub reason: Option<String>,
    pub timestamp: i64,
}

/// SQLite-backed decision log. Swapping to Postgres later is a
/// connection-string + driver change — the query shapes here are plain
/// SQL, not SQLite-specific.
#[derive(Clone)]
pub struct DecisionStore {
    pool: SqlitePool,
}

impl DecisionStore {
    pub async fn connect(url: &str) -> Result<Self, sqlx::Error> {
        let options = SqliteConnectOptions::from_str(url)?.create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(5).connect_with(options).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS decisions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent TEXT NOT NULL, destination TEXT NOT NULL, amount_wei TEXT NOT NULL,
                decision TEXT NOT NULL, reason TEXT, timestamp INTEGER NOT NULL
            )",
        ).execute(&pool).await?;
        Ok(Self { pool })
    }

    pub async fn insert(&self, record: &DecisionRecord) -> Result<(), sqlx::Error> { /* INSERT ... */ }

    /// Most recent decisions, newest first — backs the frontend's
    /// live feed / audit trail views.
    pub async fn recent(&self, limit: i64) -> Result<Vec<DecisionRecord>, sqlx::Error> {
        /* SELECT ... ORDER BY id DESC LIMIT ? */
    }
}
```

`sqlx` is used with **runtime, non-macro queries** (`sqlx::query(...)`
rather than `sqlx::query!(...)`) specifically so the crate compiles
without needing a live database connection or `DATABASE_URL` set at build
time — the SQL is checked at runtime, on first execution, not at compile
time. That's a deliberate tradeoff: it gives up compile-time query
verification in exchange for the crate being buildable in any environment
(including CI) with zero setup.

### `service/src/main.rs` — the binary

```rust
#[tokio::main]
async fn main() {
    let database_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:agentguard.db".to_string());
    let bind_addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());

    let store = DecisionStore::connect(&database_url).await.expect("failed to connect to decision store");

    // Swap MockChainClient for agentguard_chain::RpcChainClient once a
    // SpendLimitVault is deployed (see ../agentguard-contracts).
    let state = AppState {
        engine: Arc::new(RulesEngine::new(RulesConfig::default())),
        chain: Arc::new(MockChainClient::new()),
        store,
    };

    let app = router(state);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await
        .unwrap_or_else(|e| panic!("failed to bind {bind_addr}: {e}"));
    println!("agentguard-service listening on {bind_addr}");
    axum::serve(listener, app).await.expect("server error");
}
```

### `service` tests

Integration tests drive the real axum `Router` in-process via
`tower::ServiceExt::oneshot` — no actual TCP socket, no separate process,
against an in-memory SQLite database (`sqlite::memory:`):

```
$ cargo test -p agentguard-service
running 5 tests
test routes::tests::blocks_a_denylisted_destination ... ok
test routes::tests::allows_a_clean_transaction ... ok
test routes::tests::decision_is_persisted_to_the_store ... ok
test storage::tests::inserts_and_reads_back_recent_decisions ... ok
test routes::tests::list_decisions_returns_logged_decisions_newest_first ... ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

The server was also smoke-tested live, not just via the test suite:

```bash
$ cargo run -p agentguard-service --bin agentguard-service &
$ curl -X POST localhost:8080/v1/check-transaction \
    -H 'content-type: application/json' \
    -d '{"agent":"0xAgent","to":"0xGood","amount_wei":100}'
{"decision":"allow","reason":null}

$ curl localhost:8080/v1/decisions
[{"agent":"0xAgent","to":"0xGood","amount_wei":"100","decision":"allow","reason":null,"timestamp":1752...}]
```

---

## `mcp/` — the MCP tool server

Wraps `core::RulesEngine::evaluate` as an MCP tool via
[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk), the official
Rust MCP SDK, so Claude, LangChain, or any other MCP-speaking agent
framework can call `check_transaction` directly as a step before executing
a payment.

### `mcp/src/lib.rs`

```rust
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

#[tool_router]
impl AgentGuardMcp {
    #[tool(description = "Check whether a proposed AI-agent payment should be allowed, blocked, or flagged, before it is submitted on-chain.")]
    async fn check_transaction(
        &self,
        Parameters(CheckTransactionRequest { agent, to, amount_wei }): Parameters<CheckTransactionRequest>,
    ) -> String {
        let decision = self.engine.evaluate(&TxRequest { agent, to, amount_wei, timestamp });
        serde_json::json!({ "decision": decision.label(), "reason": decision.reason() }).to_string()
    }
}

#[tool_handler]
impl ServerHandler for AgentGuardMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }
}
```

### `mcp/src/main.rs` — serves over stdio

```rust
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = AgentGuardMcp::default().serve(rmcp::transport::stdio()).await?;
    server.waiting().await?;
    Ok(())
}
```

**Design note:** this only runs `core`'s off-chain engine — unlike
`service`'s REST route, it does *not* also confirm against the on-chain
vault via `chain::ChainClient`. That's a natural follow-up once an agent's
own transaction flow actually needs the on-chain guarantee from an MCP
call, not just the fast off-chain heuristics.

### `mcp` tests

```
$ cargo test -p agentguard-mcp
running 1 test
test tests::check_transaction_blocks_denylisted_destination ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

---

## Full workspace test summary

```
core     → 7 passed   (5 example-based + 2 proptest properties)
chain    → 2 passed
service  → 5 passed
mcp      → 1 passed
                        ─────────────
                        15 passed, 0 failed
```

## Run it

```bash
cargo build --workspace
cargo test --workspace

# REST service
cargo run -p agentguard-service --bin agentguard-service
# env: DATABASE_URL (default sqlite:agentguard.db), BIND_ADDR (default 0.0.0.0:8080)

# MCP server (serves over stdio — point an MCP client at this binary)
cargo run -p agentguard-mcp --bin agentguard-mcp
```

The service ships wired to `MockChainClient` by default (see
`service/src/main.rs`) so it runs with zero external dependencies out of
the box. Swap in `agentguard_chain::RpcChainClient` once a
`SpendLimitVault` is actually deployed (see `../agentguard-contracts`).

## Dependency versions

Pinned via checking the actual published crates rather than assumed from
memory:

- `axum = "0.8.9"`, `tokio` (full features)
- `sqlx = "0.9.0"` with `["sqlite", "runtime-tokio", "tls-none"]` — no TLS
  needed for a local SQLite file
- `alloy-primitives = "1.6.0"`, `alloy-sol-types = "1.6.0"` — same
  versions `agentguard-contracts` uses
- `reqwest = "0.12"` with `["json", "rustls-tls"]`
- `rmcp = "2.2.0"` with `["server", "transport-io"]`, `schemars = "1"`
- `proptest = "1.11"` (dev-dependency, `core` only)

## Not done in this scaffold

- `RpcChainClient` is implemented and compiles but is **untested against a
  live RPC endpoint** — there's nothing deployed yet (see
  `agentguard-contracts`'s README).
- The MCP tool only runs the off-chain `core` engine, not the on-chain
  vault check `service`'s REST route does.
- `POST /v1/rules` for live rule configuration doesn't exist — today
  `RulesConfig` is fixed at startup via `RulesConfig::default()` in
  `main.rs`. `agentguard-frontend`'s `RuleBuilder` is already built
  against this endpoint and will show a clear error until it exists.
- No websocket endpoint for streaming decisions in real time —
  `agentguard-frontend`'s `LiveFeed` is built against one and shows a
  placeholder until it exists.
- Merkle-batching decisions and submitting roots to `AuditAnchor` — per
  the agreed build order, this is last, since the contract itself isn't
  built yet either.
