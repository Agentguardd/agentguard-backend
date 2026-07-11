use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::Row;
use std::str::FromStr;

/// A logged allow/block/flag decision, ready to be batched into a Merkle
/// tree and anchored on-chain via `AuditAnchor` (not yet built — see the
/// contracts README).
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
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS decisions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent TEXT NOT NULL,
                destination TEXT NOT NULL,
                amount_wei TEXT NOT NULL,
                decision TEXT NOT NULL,
                reason TEXT,
                timestamp INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await?;

        Ok(Self { pool })
    }

    pub async fn insert(&self, record: &DecisionRecord) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO decisions (agent, destination, amount_wei, decision, reason, timestamp)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.agent)
        .bind(&record.to)
        .bind(&record.amount_wei)
        .bind(&record.decision)
        .bind(&record.reason)
        .bind(record.timestamp)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Most recent decisions, newest first — backs the frontend's
    /// live feed / audit trail views.
    pub async fn recent(&self, limit: i64) -> Result<Vec<DecisionRecord>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT agent, destination, amount_wei, decision, reason, timestamp
             FROM decisions ORDER BY id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| DecisionRecord {
                agent: row.get("agent"),
                to: row.get("destination"),
                amount_wei: row.get("amount_wei"),
                decision: row.get("decision"),
                reason: row.get("reason"),
                timestamp: row.get("timestamp"),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inserts_and_reads_back_recent_decisions() {
        let store = DecisionStore::connect("sqlite::memory:").await.unwrap();

        store
            .insert(&DecisionRecord {
                agent: "0xAgent".into(),
                to: "0xDest".into(),
                amount_wei: "1000".into(),
                decision: "allow".into(),
                reason: None,
                timestamp: 1,
            })
            .await
            .unwrap();

        store
            .insert(&DecisionRecord {
                agent: "0xAgent".into(),
                to: "0xBad".into(),
                amount_wei: "999999".into(),
                decision: "block".into(),
                reason: Some("denylisted".into()),
                timestamp: 2,
            })
            .await
            .unwrap();

        let recent = store.recent(10).await.unwrap();
        assert_eq!(recent.len(), 2);
        // newest first
        assert_eq!(recent[0].decision, "block");
        assert_eq!(recent[0].reason.as_deref(), Some("denylisted"));
        assert_eq!(recent[1].decision, "allow");
    }
}
