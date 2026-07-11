use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// A proposed payment an AI agent wants to make, about to be checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxRequest {
    pub agent: String,
    pub to: String,
    pub amount_wei: u128,
    /// Unix timestamp (seconds) the request is evaluated at. Callers pass
    /// the current time; tests pass arbitrary values to exercise the
    /// velocity window deterministically.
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

impl Decision {
    pub fn label(&self) -> &'static str {
        match self {
            Decision::Allow => "allow",
            Decision::Block(_) => "block",
            Decision::Flag(_) => "flag",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Decision::Allow => None,
            Decision::Block(r) | Decision::Flag(r) => Some(r),
        }
    }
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

#[derive(Debug, Default)]
struct AgentHistory {
    recent_timestamps: Vec<u64>,
    total_amount: u128,
    count: u128,
}

/// In-memory rules engine: spend velocity, destination denylist, and basic
/// amount-anomaly scoring against an agent's own history.
///
/// Hard spend caps are deliberately *not* enforced here — that's
/// `SpendLimitVault`'s job on-chain (see `agentguard-contracts`), which
/// remains authoritative even if this engine is bypassed. This engine is
/// the fast, off-chain first line of defense.
pub struct RulesEngine {
    config: RulesConfig,
    history: Mutex<HashMap<String, AgentHistory>>,
}

impl RulesEngine {
    pub fn new(config: RulesConfig) -> Self {
        Self {
            config,
            history: Mutex::new(HashMap::new()),
        }
    }

    pub fn evaluate(&self, req: &TxRequest) -> Decision {
        if is_denylisted(&req.to, &self.config.denylist) {
            return Decision::Block(format!("{} is on the deny list", req.to));
        }

        let mut history = self.history.lock().expect("history mutex poisoned");
        let entry = history.entry(req.agent.clone()).or_default();

        let recent_count = count_recent(
            &entry.recent_timestamps,
            req.timestamp,
            self.config.velocity_window_secs,
        );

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
}

// --- pure, independently-testable helpers -----------------------------

fn is_denylisted(to: &str, denylist: &HashSet<String>) -> bool {
    denylist.contains(to)
}

fn count_recent(timestamps: &[u64], now: u64, window_secs: u64) -> u32 {
    timestamps
        .iter()
        .filter(|&&t| now.saturating_sub(t) < window_secs)
        .count() as u32
}

fn exceeds_velocity(recent_count: u32, max_txs_per_window: u32) -> bool {
    recent_count >= max_txs_per_window
}

fn average_amount(total: u128, count: u128) -> Option<u128> {
    if count == 0 {
        None
    } else {
        Some(total / count)
    }
}

fn is_anomalous(amount: u128, avg: Option<u128>, multiplier: u128) -> bool {
    match avg {
        None => false,
        Some(0) => false,
        Some(avg) => amount > avg.saturating_mul(multiplier),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn req(agent: &str, to: &str, amount_wei: u128, timestamp: u64) -> TxRequest {
        TxRequest {
            agent: agent.to_string(),
            to: to.to_string(),
            amount_wei,
            timestamp,
        }
    }

    #[test]
    fn denylisted_destination_is_blocked() {
        let engine = RulesEngine::new(RulesConfig {
            denylist: ["0xBAD".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let decision = engine.evaluate(&req("agent1", "0xBAD", 1, 0));
        assert!(matches!(decision, Decision::Block(_)));
    }

    #[test]
    fn velocity_limit_blocks_after_max_txs() {
        let engine = RulesEngine::new(RulesConfig {
            max_txs_per_window: 2,
            velocity_window_secs: 60,
            ..Default::default()
        });
        assert_eq!(engine.evaluate(&req("a", "0xGOOD", 1, 0)), Decision::Allow);
        assert_eq!(engine.evaluate(&req("a", "0xGOOD", 1, 1)), Decision::Allow);
        assert!(matches!(
            engine.evaluate(&req("a", "0xGOOD", 1, 2)),
            Decision::Block(_)
        ));
    }

    #[test]
    fn old_transactions_fall_outside_velocity_window() {
        let engine = RulesEngine::new(RulesConfig {
            max_txs_per_window: 2,
            velocity_window_secs: 10,
            ..Default::default()
        });
        assert_eq!(engine.evaluate(&req("a", "0xGOOD", 1, 0)), Decision::Allow);
        assert_eq!(engine.evaluate(&req("a", "0xGOOD", 1, 1)), Decision::Allow);
        // Well outside the 10s window: shouldn't count toward velocity.
        assert_eq!(engine.evaluate(&req("a", "0xGOOD", 1, 100)), Decision::Allow);
    }

    #[test]
    fn amount_far_above_average_is_flagged() {
        let engine = RulesEngine::new(RulesConfig {
            anomaly_multiplier: 3,
            max_txs_per_window: 100,
            ..Default::default()
        });
        assert_eq!(
            engine.evaluate(&req("a", "0xGOOD", 100, 0)),
            Decision::Allow
        );
        assert_eq!(
            engine.evaluate(&req("a", "0xGOOD", 100, 1)),
            Decision::Allow
        );
        assert!(matches!(
            engine.evaluate(&req("a", "0xGOOD", 10_000, 2)),
            Decision::Flag(_)
        ));
    }

    #[test]
    fn different_agents_have_independent_history() {
        let engine = RulesEngine::new(RulesConfig {
            max_txs_per_window: 1,
            velocity_window_secs: 60,
            ..Default::default()
        });
        assert_eq!(
            engine.evaluate(&req("agent-a", "0xGOOD", 1, 0)),
            Decision::Allow
        );
        // agent-b's first tx should not be blocked by agent-a's velocity count.
        assert_eq!(
            engine.evaluate(&req("agent-b", "0xGOOD", 1, 0)),
            Decision::Allow
        );
    }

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
            let engine = RulesEngine::new(RulesConfig {
                max_txs_per_window: max_txs,
                velocity_window_secs: 1_000_000, // one big window for this property
                anomaly_multiplier: u128::MAX,   // disable anomaly flagging here
                ..Default::default()
            });
            for (i, amount) in amounts.into_iter().enumerate() {
                let decision = engine.evaluate(&req("agent", "0xGOOD", amount, i as u64));
                if (i as u32) < max_txs {
                    prop_assert!(
                        !matches!(decision, Decision::Block(_)),
                        "tx {i} should not be velocity-blocked yet"
                    );
                } else {
                    prop_assert!(
                        matches!(decision, Decision::Block(_)),
                        "tx {i} should be velocity-blocked"
                    );
                }
            }
        }
    }
}
