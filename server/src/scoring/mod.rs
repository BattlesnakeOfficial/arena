use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::game::GameType;

/// Event representing the results of a completed leaderboard game.
/// Passed to each scoring algorithm to update its internal state.
pub struct GameResultEvent {
    pub leaderboard_game_id: Uuid,
    pub leaderboard_id: Uuid,
    pub game_id: Uuid,
    /// (leaderboard_entry_id, battlesnake_id, placement). Placement is 1-indexed;
    /// snakes eliminated on the same turn share one.
    pub results: Vec<GameResultEntry>,
}

impl GameResultEvent {
    /// The entry that won the game. `None` when first place was shared (a draw).
    pub fn outright_winner(&self) -> Option<&GameResultEntry> {
        crate::placement::outright_winner(&self.results, |result| Some(result.placement))
    }
}

pub struct GameResultEntry {
    pub public_mu: f64,
    pub public_sigma: f64,
    pub games_played: i32,
    pub leaderboard_entry_id: Uuid,
    pub battlesnake_id: Uuid,
    pub placement: i32,
    /// Current mu from the locked leaderboard_entries row.
    /// Algorithms can use this as a fallback instead of re-querying.
    pub mu: f64,
    /// Current sigma from the locked leaderboard_entries row.
    pub sigma: f64,
    /// The game_battlesnake_id for this entry's participation in the game.
    /// Matches the "ID" field in frame data (as a UUID string).
    pub game_battlesnake_id: Uuid,
}

/// A score for a single leaderboard entry, as computed by a scoring algorithm.
pub struct EntryScore {
    pub leaderboard_entry_id: Uuid,
    pub score: f64,
    /// Extra display columns, e.g. ("mu", "25.0"), ("wins", "3")
    pub details: Vec<(String, String)>,
}

/// Trait for pluggable scoring algorithms.
/// Each algorithm independently computes scores for leaderboard entries.
#[async_trait]
pub trait ScoringAlgorithm: Send + Sync {
    /// Unique stable key identifying this algorithm (e.g. "elo", "win_rate", "weng_lin").
    fn key(&self) -> &'static str;

    /// Human-readable display name (e.g. "Weng-Lin", "Win Rate").
    fn display_name(&self) -> &'static str;

    /// Column header for the score in rankings tables (e.g. "Rating", "Win %").
    fn score_column_name(&self) -> &'static str;

    /// Whether this score means anything in the given game mode. Scores that
    /// don't apply are left off that mode's leaderboard pages.
    fn applies_to(&self, _game_type: &GameType) -> bool {
        true
    }

    /// Initialize state for a new leaderboard entry.
    /// Must use INSERT ... ON CONFLICT DO NOTHING for idempotency.
    async fn initialize_entry(&self, pool: &PgPool, leaderboard_entry_id: Uuid) -> cja::Result<()>;

    /// Initialize missing scores without changing existing ones, even on retries.
    /// Prefer a single set-based INSERT ... ON CONFLICT DO NOTHING in overrides.
    async fn initialize_entries(&self, pool: &PgPool, entry_ids: &[Uuid]) -> cja::Result<()> {
        for &id in entry_ids {
            self.initialize_entry(pool, id).await?;
        }
        Ok(())
    }

    /// Process a completed game. Called within a transaction.
    /// Returns `true` when the game was applied (or there was nothing to
    /// apply), `false` when it was already applied by a concurrent run —
    /// the caller must roll back the transaction (not commit) when any
    /// algorithm returns `false`.
    async fn process_game_result(
        &self,
        conn: &mut sqlx::PgConnection,
        event: &GameResultEvent,
    ) -> cja::Result<bool>;

    /// Batch fetch scores for the given entry IDs.
    /// Callers are responsible for pagination/filtering — this just looks up scores
    /// for the provided IDs. Returns results in no guaranteed order.
    async fn get_scores(&self, pool: &PgPool, entry_ids: &[Uuid]) -> cja::Result<Vec<EntryScore>>;

    /// Fetch score for a single entry.
    async fn get_entry_score(
        &self,
        pool: &PgPool,
        leaderboard_entry_id: Uuid,
    ) -> cja::Result<Option<EntryScore>>;
}

/// Registry of scoring algorithms. All leaderboards use all registered algorithms.
pub struct ScoringRegistry {
    algorithms: Vec<Box<dyn ScoringAlgorithm>>,
}

impl ScoringRegistry {
    pub fn new() -> Self {
        Self { algorithms: vec![] }
    }

    pub fn register(&mut self, algo: Box<dyn ScoringAlgorithm>) {
        self.algorithms.push(algo);
    }

    pub fn algorithms(&self) -> &[Box<dyn ScoringAlgorithm>] {
        &self.algorithms
    }

    pub fn get(&self, key: &str) -> Option<&dyn ScoringAlgorithm> {
        self.algorithms
            .iter()
            .find(|a| a.key() == key)
            .map(|a| a.as_ref())
    }
}

/// The production registry: every algorithm a leaderboard entry is scored by.
pub fn default_registry() -> ScoringRegistry {
    let mut registry = ScoringRegistry::new();
    registry.register(Box::new(weng_lin::WengLinScoring));
    registry.register(Box::new(win_rate::WinRateScoring));
    registry.register(Box::new(food_eaten::FoodEatenScoring));
    registry
}

pub mod food_eaten;
pub mod weng_lin;
pub mod win_rate;

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal mock scoring algorithm for testing the registry.
    struct MockAlgorithm {
        key: &'static str,
        display_name: &'static str,
    }

    #[async_trait]
    impl ScoringAlgorithm for MockAlgorithm {
        fn key(&self) -> &'static str {
            self.key
        }

        fn display_name(&self) -> &'static str {
            self.display_name
        }

        fn score_column_name(&self) -> &'static str {
            "Score"
        }

        async fn initialize_entry(
            &self,
            _pool: &PgPool,
            _leaderboard_entry_id: Uuid,
        ) -> cja::Result<()> {
            Ok(())
        }

        async fn process_game_result(
            &self,
            _conn: &mut sqlx::PgConnection,
            _event: &GameResultEvent,
        ) -> cja::Result<bool> {
            Ok(true)
        }

        async fn get_scores(
            &self,
            _pool: &PgPool,
            _entry_ids: &[Uuid],
        ) -> cja::Result<Vec<EntryScore>> {
            Ok(vec![])
        }

        async fn get_entry_score(
            &self,
            _pool: &PgPool,
            _leaderboard_entry_id: Uuid,
        ) -> cja::Result<Option<EntryScore>> {
            Ok(None)
        }
    }

    #[test]
    fn test_registry_new_is_empty() {
        let registry = ScoringRegistry::new();
        assert!(
            registry.algorithms().is_empty(),
            "New registry should have no algorithms"
        );
    }

    #[test]
    fn test_registry_register_and_get() {
        let mut registry = ScoringRegistry::new();
        registry.register(Box::new(MockAlgorithm {
            key: "mock_a",
            display_name: "Mock A",
        }));
        registry.register(Box::new(MockAlgorithm {
            key: "mock_b",
            display_name: "Mock B",
        }));

        assert_eq!(
            registry.algorithms().len(),
            2,
            "Registry should have 2 algorithms after registering 2"
        );

        let algo_a = registry
            .get("mock_a")
            .expect("Should find algorithm with key 'mock_a'");
        assert_eq!(algo_a.key(), "mock_a");
        assert_eq!(algo_a.display_name(), "Mock A");

        let algo_b = registry
            .get("mock_b")
            .expect("Should find algorithm with key 'mock_b'");
        assert_eq!(algo_b.key(), "mock_b");
        assert_eq!(algo_b.display_name(), "Mock B");
    }

    #[test]
    fn test_registry_get_nonexistent_returns_none() {
        let registry = ScoringRegistry::new();
        assert!(
            registry.get("nonexistent").is_none(),
            "Looking up a nonexistent key should return None"
        );
    }

    #[test]
    fn test_registry_get_with_registered_algorithms_nonexistent_still_none() {
        let mut registry = ScoringRegistry::new();
        registry.register(Box::new(MockAlgorithm {
            key: "elo",
            display_name: "ELO",
        }));

        assert!(
            registry.get("win_rate").is_none(),
            "Looking up an unregistered key should return None even when other keys exist"
        );
    }

    #[test]
    fn test_registry_with_real_algorithms() {
        let mut registry = ScoringRegistry::new();
        registry.register(Box::new(weng_lin::WengLinScoring));
        registry.register(Box::new(win_rate::WinRateScoring));
        assert_eq!(registry.algorithms().len(), 2);
        assert_eq!(registry.get("weng_lin").unwrap().key(), "weng_lin");
        assert_eq!(registry.get("weng_lin").unwrap().display_name(), "Weng-Lin");
        assert_eq!(
            registry.get("weng_lin").unwrap().score_column_name(),
            "Rating"
        );
        assert_eq!(registry.get("win_rate").unwrap().key(), "win_rate");
        assert_eq!(registry.get("win_rate").unwrap().display_name(), "Win Rate");
        assert_eq!(
            registry.get("win_rate").unwrap().score_column_name(),
            "Win %"
        );
    }

    #[test]
    fn test_game_result_event_construction() {
        let event = GameResultEvent {
            leaderboard_game_id: Uuid::new_v4(),
            leaderboard_id: Uuid::new_v4(),
            game_id: Uuid::new_v4(),
            results: vec![
                GameResultEntry {
                    public_mu: 25.,
                    public_sigma: 8.333,
                    games_played: 0,
                    leaderboard_entry_id: Uuid::new_v4(),
                    battlesnake_id: Uuid::new_v4(),
                    placement: 1,
                    mu: 25.0,
                    sigma: 8.333,
                    game_battlesnake_id: Uuid::new_v4(),
                },
                GameResultEntry {
                    public_mu: 25.,
                    public_sigma: 8.333,
                    games_played: 0,
                    leaderboard_entry_id: Uuid::new_v4(),
                    battlesnake_id: Uuid::new_v4(),
                    placement: 2,
                    mu: 25.0,
                    sigma: 8.333,
                    game_battlesnake_id: Uuid::new_v4(),
                },
            ],
        };

        assert_eq!(event.results.len(), 2);
        assert_eq!(
            event.results[0].placement, 1,
            "First entry should be winner"
        );
        assert_eq!(
            event.results[1].placement, 2,
            "Second entry should be runner-up"
        );
    }

    #[test]
    fn test_entry_score_details() {
        let score = EntryScore {
            leaderboard_entry_id: Uuid::new_v4(),
            score: 42.5,
            details: vec![
                ("mu".to_string(), "25.0".to_string()),
                ("sigma".to_string(), "5.0".to_string()),
            ],
        };

        assert_eq!(score.score, 42.5);
        assert_eq!(score.details.len(), 2);
        assert_eq!(score.details[0].0, "mu");
        assert_eq!(score.details[0].1, "25.0");
    }
}

#[cfg(test)]
pub(crate) mod batch_tests {
    use super::*;

    // Only these literal identifiers are interpolated into the fixture SQL.
    const TABLES: [&str; 3] = ["weng_lin_ratings", "win_rate_stats", "food_eaten_stats"];

    pub(crate) async fn fixture(pool: &PgPool) -> cja::Result<(Uuid, Vec<Uuid>)> {
        let lb: Uuid =
            sqlx::query_scalar("SELECT leaderboard_id FROM leaderboards WHERE name='Duels 11x11'")
                .fetch_one(pool)
                .await?;
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO users(username) VALUES ('batch-owner') RETURNING user_id",
        )
        .fetch_one(pool)
        .await?;
        let mut ids = Vec::new();
        for name in ["alpha", "beta", "gamma"] {
            let snake: Uuid = sqlx::query_scalar(
                "INSERT INTO battlesnakes (user_id, name, url)
                 VALUES ($1, $2, 'http://example.com') RETURNING battlesnake_id",
            )
            .bind(owner)
            .bind(name)
            .fetch_one(pool)
            .await?;
            let entry = crate::models::leaderboard::get_or_create_entry(pool, lb, snake)
                .await?
                .unwrap();
            ids.push(entry.leaderboard_entry_id);
        }
        ids.sort_unstable();
        // Joining initializes scores. Start both tests with the rows missing.
        for table in TABLES {
            let deleted = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE leaderboard_entry_id = ANY($1)"
            )))
            .bind(&ids)
            .execute(pool)
            .await?;
            assert_eq!(deleted.rows_affected(), 3);
        }
        Ok((lb, ids))
    }

    pub(crate) async fn assert_scores(pool: &PgPool, ids: &[Uuid]) -> cja::Result<()> {
        for table in TABLES {
            let actual: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT leaderboard_entry_id FROM {table} ORDER BY leaderboard_entry_id"
            )))
            .fetch_all(pool)
            .await?;
            assert_eq!(actual, ids, "{table}");
        }
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn initializes_full_slice(pool: PgPool) -> cja::Result<()> {
        let (_, ids) = fixture(&pool).await?;
        for algo in default_registry().algorithms() {
            algo.initialize_entries(&pool, &ids).await?;
        }
        assert_scores(&pool, &ids).await
    }
}
