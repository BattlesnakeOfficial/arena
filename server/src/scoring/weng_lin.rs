use arena::rating_math::tau_for;
pub use arena::rating_math::{DYNAMICS_FACTOR, PUBLIC_DYNAMICS_FACTOR, rate_game, rating_config};
use async_trait::async_trait;
use color_eyre::eyre::Context as _;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use crate::models::leaderboard::{self, LeaderboardEntry};

use super::{EntryScore, GameResultEvent, ScoringAlgorithm};

/// `ScoringAlgorithm::key` of [`WengLinScoring`]: the `scores` map key whose
/// value is the public score.
pub const WENG_LIN_KEY: &str = "weng_lin";

/// Computed rating update for a single snake in a game.
/// Separated from DB logic for testability.
#[derive(Debug)]
pub struct RatingUpdate {
    pub leaderboard_entry_id: Uuid,
    pub battlesnake_id: Uuid,
    pub placement: i32,
    pub old_mu: f64,
    pub old_sigma: f64,
    pub new_mu: f64,
    pub new_sigma: f64,
    pub old_public_mu: f64,
    pub old_public_sigma: f64,
    pub new_public_mu: f64,
    pub new_public_sigma: f64,
    pub public_tau: f64,
    pub public_sequence: i64,
    pub new_display_score: f64,
    pub display_score_change: f64,
    pub is_first_place: bool,
}

/// Pure computation: calculate new ratings from entries and placements.
/// No DB access — fully testable.
pub fn calculate_rating_updates(
    entries_with_placements: &[(LeaderboardEntry, i32)],
    ends: &HashMap<Uuid, i64>,
) -> Vec<RatingUpdate> {
    let live: Vec<_> = entries_with_placements
        .iter()
        .map(|(e, p)| (e.mu, e.sigma, *p, DYNAMICS_FACTOR))
        .collect();
    let public: Vec<_> = entries_with_placements
        .iter()
        .map(|(e, p)| {
            (
                e.public_mu,
                e.public_sigma,
                *p,
                ends.get(&e.leaderboard_entry_id)
                    .map_or(PUBLIC_DYNAMICS_FACTOR, |&end| {
                        tau_for(i64::from(e.games_played) + 1, end)
                    }),
            )
        })
        .collect();
    let new_ratings = rate_game(&live);
    let published = rate_game(&public);
    let winner = crate::placement::outright_winner(entries_with_placements, |(_, placement)| {
        Some(*placement)
    })
    .map(|(entry, _)| entry.leaderboard_entry_id);

    entries_with_placements
        .iter()
        .enumerate()
        .map(|(i, (entry, placement))| {
            let new_rating = &new_ratings[i];
            let new_mu = new_rating.rating;
            let new_sigma = new_rating.uncertainty;
            let new_display_score = new_mu - 3.0 * new_sigma;
            let old_display_score = entry.mu - 3.0 * entry.sigma;

            RatingUpdate {
                leaderboard_entry_id: entry.leaderboard_entry_id,
                battlesnake_id: entry.battlesnake_id,
                placement: *placement,
                old_public_mu: entry.public_mu,
                old_public_sigma: entry.public_sigma,
                new_public_mu: published[i].rating,
                new_public_sigma: published[i].uncertainty,
                public_tau: public[i].3,
                public_sequence: i64::from(entry.games_played) + 1,
                old_mu: entry.mu,
                old_sigma: entry.sigma,
                new_mu,
                new_sigma,
                new_display_score,
                display_score_change: new_display_score - old_display_score,
                is_first_place: winner == Some(entry.leaderboard_entry_id),
            }
        })
        .collect()
}

/// Weng-Lin scoring algorithm implementation.
pub struct WengLinScoring;

#[async_trait]
impl ScoringAlgorithm for WengLinScoring {
    fn key(&self) -> &'static str {
        WENG_LIN_KEY
    }

    fn display_name(&self) -> &'static str {
        "Weng-Lin"
    }

    fn score_column_name(&self) -> &'static str {
        "Rating"
    }

    async fn initialize_entry(&self, pool: &PgPool, leaderboard_entry_id: Uuid) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO weng_lin_ratings (leaderboard_entry_id) \
             VALUES ($1) \
             ON CONFLICT (leaderboard_entry_id) DO NOTHING",
            leaderboard_entry_id,
        )
        .execute(pool)
        .await
        .wrap_err("Failed to initialize weng_lin_ratings entry")?;

        Ok(())
    }

    async fn initialize_entries(&self, pool: &PgPool, entry_ids: &[Uuid]) -> cja::Result<()> {
        sqlx::query!(
            "INSERT INTO weng_lin_ratings (leaderboard_entry_id) \
             SELECT id FROM unnest($1::uuid[]) AS u(id) \
             ON CONFLICT (leaderboard_entry_id) DO NOTHING",
            entry_ids,
        )
        .execute(pool)
        .await
        .wrap_err("Failed to initialize weng_lin_ratings entry")?;

        Ok(())
    }

    async fn process_game_result(
        &self,
        conn: &mut sqlx::PgConnection,
        event: &GameResultEvent,
    ) -> cja::Result<bool> {
        // Lock weng_lin_ratings rows and read current mu/sigma
        let entry_ids: Vec<Uuid> = event
            .results
            .iter()
            .map(|r| r.leaderboard_entry_id)
            .collect();

        // Fetch existing weng_lin_ratings rows with FOR UPDATE
        let wl_rows = sqlx::query!(
            "SELECT leaderboard_entry_id, mu, sigma FROM weng_lin_ratings \
             WHERE leaderboard_entry_id = ANY($1) FOR UPDATE",
            &entry_ids,
        )
        .fetch_all(&mut *conn)
        .await
        .wrap_err("Failed to lock weng_lin_ratings rows")?;

        let wl_map: std::collections::HashMap<Uuid, (f64, f64)> = wl_rows
            .into_iter()
            .map(|r| (r.leaderboard_entry_id, (r.mu, r.sigma)))
            .collect();

        // Build entries_with_placements using weng_lin_ratings mu/sigma,
        // falling back to the mu/sigma from the event (already locked by the orchestrator).
        let mut entries_with_placements: Vec<(LeaderboardEntry, i32)> = Vec::new();
        for result in &event.results {
            let (mu, sigma) = wl_map
                .get(&result.leaderboard_entry_id)
                .copied()
                .unwrap_or((result.mu, result.sigma));

            let entry = LeaderboardEntry {
                leaderboard_entry_id: result.leaderboard_entry_id,
                leaderboard_id: event.leaderboard_id,
                // Not used by calculate_rating_updates (the event carries no season).
                season_id: Uuid::nil(),
                battlesnake_id: result.battlesnake_id,
                disabled_reason: None,
                mu,
                sigma,
                display_score: mu - 3.0 * sigma,
                public_score: result.public_mu - 3.0 * result.public_sigma,
                public_mu: result.public_mu,
                public_sigma: result.public_sigma,
                games_played: result.games_played,
                first_place_finishes: 0,
                non_first_finishes: 0,
                disabled_at: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            };
            entries_with_placements.push((entry, result.placement));
        }

        if entries_with_placements.len() < 2 {
            return Ok(true);
        }

        let ends:HashMap<_,_>=sqlx::query!("SELECT leaderboard_entry_id,boost_until_sequence FROM leaderboard_entries WHERE leaderboard_entry_id=ANY($1)",&entry_ids).fetch_all(&mut *conn).await?.into_iter().map(|e|(e.leaderboard_entry_id,e.boost_until_sequence)).collect();
        color_eyre::eyre::ensure!(
            entry_ids.iter().all(|id| ends.contains_key(id)),
            "missing rating endpoint"
        );
        let updates = calculate_rating_updates(&entries_with_placements, &ends);

        for update in &updates {
            // Upsert weng_lin_ratings
            sqlx::query!(
                "INSERT INTO weng_lin_ratings (leaderboard_entry_id, mu, sigma, display_score) \
                 VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (leaderboard_entry_id) DO UPDATE SET \
                   mu = $2, sigma = $3, display_score = $4, updated_at = NOW()",
                update.leaderboard_entry_id,
                update.new_mu,
                update.new_sigma,
                update.new_display_score,
            )
            .execute(&mut *conn)
            .await
            .wrap_err("Failed to update weng_lin_ratings")?;

            // Write-through to leaderboard_entries (backward compatibility)
            leaderboard::update_rating(
                &mut *conn,
                update.leaderboard_entry_id,
                update.new_mu,
                update.new_sigma,
                update.new_display_score,
                update.is_first_place,
                (update.new_public_mu, update.new_public_sigma),
            )
            .await
            .wrap_err("Failed to write-through to leaderboard_entries")?;

            // Record audit trail
            let result = leaderboard::create_game_result(
                &mut *conn,
                leaderboard::CreateGameResult {
                    public_score_after: update.new_public_mu - 3. * update.new_public_sigma,
                    public_tau: update.public_tau,
                    public_sequence: update.public_sequence,
                    public_mu_before: update.old_public_mu,
                    public_sigma_before: update.old_public_sigma,
                    public_mu_after: update.new_public_mu,
                    public_sigma_after: update.new_public_sigma,
                    leaderboard_game_id: event.leaderboard_game_id,
                    leaderboard_entry_id: update.leaderboard_entry_id,
                    placement: update.placement,
                    mu_before: update.old_mu,
                    mu_after: update.new_mu,
                    sigma_before: update.old_sigma,
                    sigma_after: update.new_sigma,
                    display_score_change: update.display_score_change,
                },
            )
            .await
            .wrap_err("Failed to create game result record")?;

            // A concurrent run already recorded this game's results. Every
            // write this transaction has made so far must be discarded:
            // signal the caller to roll back instead of committing a
            // second application of the counters (DEV-2174).
            if result.is_none() {
                return Ok(false);
            }
        }

        Ok(true)
    }

    async fn get_scores(&self, pool: &PgPool, entry_ids: &[Uuid]) -> cja::Result<Vec<EntryScore>> {
        // The public track is the only displayed Weng-Lin score: rank by
        // `public_score` and show its μ/σ pair. The live matchmaking rating
        // stays internal until DEV-3135 retires it.
        let rows = sqlx::query!(
            "SELECT leaderboard_entry_id, public_mu, public_sigma, public_score \
             FROM leaderboard_entries \
             WHERE leaderboard_entry_id = ANY($1)",
            entry_ids as &[Uuid],
        )
        .fetch_all(pool)
        .await
        .wrap_err("Failed to fetch weng-lin scores")?;

        Ok(rows
            .into_iter()
            .map(|r| {
                public_entry_score(
                    r.leaderboard_entry_id,
                    r.public_score,
                    r.public_mu,
                    r.public_sigma,
                )
            })
            .collect())
    }

    async fn get_entry_score(
        &self,
        pool: &PgPool,
        leaderboard_entry_id: Uuid,
    ) -> cja::Result<Option<EntryScore>> {
        let row = sqlx::query!(
            "SELECT leaderboard_entry_id, public_mu, public_sigma, public_score \
             FROM leaderboard_entries \
             WHERE leaderboard_entry_id = $1",
            leaderboard_entry_id,
        )
        .fetch_optional(pool)
        .await
        .wrap_err("Failed to fetch weng-lin entry score")?;

        Ok(row.map(|r| {
            public_entry_score(
                r.leaderboard_entry_id,
                r.public_score,
                r.public_mu,
                r.public_sigma,
            )
        }))
    }
}

/// The Weng-Lin `EntryScore` for one entry's public track: the score that
/// orders the ladder plus its μ/σ pair as details. Ranked responses build
/// this from the ordering row itself so one response never carries two
/// different public scores.
pub fn public_entry_score(
    leaderboard_entry_id: Uuid,
    score: f64,
    mu: f64,
    sigma: f64,
) -> EntryScore {
    EntryScore {
        leaderboard_entry_id,
        score,
        details: vec![
            ("mu".to_string(), format!("{mu:.2}")),
            ("sigma".to_string(), format!("{sigma:.2}")),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scoring::ScoringAlgorithm;
    use arena::rating_math::inflate;
    use skillratings::{
        MultiTeamOutcome,
        weng_lin::{WengLinConfig, WengLinRating, weng_lin_multi_team},
    };
    use uuid::Uuid;
    #[test]
    fn independent_dynamics_across_games() {
        for ranks in [vec![1, 2], vec![1, 1, 3], vec![1, 2, 2, 4]] {
            let mut entries: Vec<_> = ranks
                .iter()
                .map(|&rank| (make_entry(25., 8.333), rank))
                .collect();
            for round in 0..3 {
                let updates = calculate_rating_updates(&entries, &HashMap::new());
                for (public, tau) in [(false, 0.05_f64), (true, 0.01_f64)] {
                    let teams: Vec<_> = entries
                        .iter()
                        .map(|(e, _)| {
                            let (rating, sigma) = if public {
                                (e.public_mu, e.public_sigma)
                            } else {
                                (e.mu, e.sigma)
                            };
                            [WengLinRating {
                                rating,
                                uncertainty: (sigma * sigma + tau * tau).sqrt(),
                            }]
                        })
                        .collect();
                    let ranked: Vec<_> = teams
                        .iter()
                        .zip(&ranks)
                        .map(|(t, &r)| (t.as_slice(), MultiTeamOutcome::new(r as usize)))
                        .collect();
                    for (u, team) in updates
                        .iter()
                        .zip(weng_lin_multi_team(&ranked, &WengLinConfig::new()))
                    {
                        let (m, s) = if public {
                            (u.new_public_mu, u.new_public_sigma)
                        } else {
                            (u.new_mu, u.new_sigma)
                        };
                        assert!(
                            (m - team[0].rating).abs() < 1e-12
                                && (s - team[0].uncertainty).abs() < 1e-12
                        );
                    }
                }
                if round == 0 {
                    assert!((updates[0].new_sigma - updates[0].new_public_sigma).abs() > 1e-8);
                    if ranks[1] == 1 {
                        assert!(updates.iter().all(|u| !u.is_first_place));
                        assert!(
                            (updates[0].new_public_mu - updates[1].new_public_mu).abs() < 1e-12
                        );
                    } else {
                        assert!(
                            updates[0].new_public_mu > 25.
                                && updates.last().unwrap().new_public_mu < 25.
                        );
                    }
                }
                for ((entry, _), u) in entries.iter_mut().zip(updates) {
                    entry.mu = u.new_mu;
                    entry.sigma = u.new_sigma;
                    entry.public_mu = u.new_public_mu;
                    entry.public_sigma = u.new_public_sigma;
                }
            }
        }
    }

    fn make_entry(mu: f64, sigma: f64) -> LeaderboardEntry {
        LeaderboardEntry {
            leaderboard_entry_id: Uuid::new_v4(),
            leaderboard_id: Uuid::new_v4(),
            season_id: Uuid::new_v4(),
            battlesnake_id: Uuid::new_v4(),
            mu,
            sigma,
            display_score: mu - 3.0 * sigma,
            public_score: mu - 3.0 * sigma,
            public_mu: mu,
            public_sigma: sigma,
            games_played: 5,
            first_place_finishes: 2,
            non_first_finishes: 3,
            disabled_at: None,
            disabled_reason: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn test_weng_lin_key() {
        let algo = WengLinScoring;
        assert_eq!(algo.key(), "weng_lin");
    }

    #[test]
    fn test_weng_lin_display_name() {
        let algo = WengLinScoring;
        assert_eq!(algo.display_name(), "Weng-Lin");
    }

    #[test]
    fn test_weng_lin_score_column_name() {
        let algo = WengLinScoring;
        assert_eq!(algo.score_column_name(), "Rating");
    }

    #[test]
    fn test_weng_lin_display_score_formula() {
        let mu = 30.0_f64;
        let sigma = 6.0_f64;
        let expected_display_score = mu - 3.0 * sigma;

        assert!(
            (expected_display_score - 12.0).abs() < f64::EPSILON,
            "Display score should be mu - 3*sigma = 12.0, got {}",
            expected_display_score
        );
    }

    #[test]
    fn test_weng_lin_default_rating_values() {
        let default_mu = 25.0_f64;
        let default_sigma = 8.333_f64;
        let default_display_score = default_mu - 3.0 * default_sigma;

        assert!(
            default_display_score < 0.01,
            "Default display score should be near 0, got {}",
            default_display_score
        );
        assert!(
            default_display_score > -0.01,
            "Default display score should be near 0, got {}",
            default_display_score
        );
    }

    #[test]
    fn public_entry_score_carries_the_public_pair_only() {
        let id = Uuid::new_v4();
        let score = public_entry_score(id, 12.0, 30.0, 6.0);
        assert_eq!(score.leaderboard_entry_id, id);
        assert_eq!(score.score, 12.0);
        assert_eq!(
            score.details,
            vec![
                ("mu".to_string(), "30.00".to_string()),
                ("sigma".to_string(), "6.00".to_string()),
            ]
        );
    }

    /// The score getters read the entry's public track, never the live
    /// `weng_lin_ratings` row.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn score_getters_read_the_public_track(pool: PgPool) -> cja::Result<()> {
        let user: Uuid =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ('getter') RETURNING user_id")
                .fetch_one(&pool)
                .await?;
        let snake: Uuid = sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, 'getter', 'http://snake')
             RETURNING battlesnake_id",
        )
        .bind(user)
        .fetch_one(&pool)
        .await?;
        let board: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('getter') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await?;
        let entry = leaderboard::get_or_create_entry(&pool, board, snake)
            .await?
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query("UPDATE leaderboard_entries SET public_mu = 40, public_sigma = 5, display_score = 1 WHERE leaderboard_entry_id = $1")
            .bind(entry)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE weng_lin_ratings SET mu = 2, sigma = 3, display_score = 7 WHERE leaderboard_entry_id = $1")
            .bind(entry)
            .execute(&pool)
            .await?;
        let expected = |s: &EntryScore| {
            assert_eq!(s.leaderboard_entry_id, entry);
            assert!((s.score - 25.0).abs() < 1e-9);
            assert_eq!(s.details[0], ("mu".to_string(), "40.00".to_string()));
            assert_eq!(s.details[1], ("sigma".to_string(), "5.00".to_string()));
            assert_eq!(s.details.len(), 2);
        };
        let many = WengLinScoring.get_scores(&pool, &[entry]).await?;
        assert_eq!(many.len(), 1);
        expected(&many[0]);
        expected(
            &WengLinScoring
                .get_entry_score(&pool, entry)
                .await?
                .expect("entry score"),
        );
        Ok(())
    }

    #[test]
    fn test_calculate_rating_updates_returns_correct_count() {
        let entries = vec![
            (make_entry(25.0, 8.333), 1),
            (make_entry(25.0, 8.333), 2),
            (make_entry(25.0, 8.333), 3),
            (make_entry(25.0, 8.333), 4),
        ];

        let updates = calculate_rating_updates(&entries, &HashMap::new());
        assert_eq!(updates.len(), 4);
    }

    #[test]
    fn test_winner_gains_rating() {
        let entries = vec![
            (make_entry(25.0, 8.333), 1),
            (make_entry(25.0, 8.333), 2),
            (make_entry(25.0, 8.333), 3),
            (make_entry(25.0, 8.333), 4),
        ];

        let updates = calculate_rating_updates(&entries, &HashMap::new());

        assert!(
            updates[0].new_mu > updates[0].old_mu,
            "Winner should gain mu: {} -> {}",
            updates[0].old_mu,
            updates[0].new_mu
        );
        assert!(updates[0].is_first_place);
        assert!(!updates[1].is_first_place);
    }

    #[test]
    fn test_last_place_loses_rating() {
        let entries = vec![
            (make_entry(25.0, 8.333), 1),
            (make_entry(25.0, 8.333), 2),
            (make_entry(25.0, 8.333), 3),
            (make_entry(25.0, 8.333), 4),
        ];

        let updates = calculate_rating_updates(&entries, &HashMap::new());

        assert!(
            updates[3].new_mu < updates[3].old_mu,
            "Last place should lose mu: {} -> {}",
            updates[3].old_mu,
            updates[3].new_mu
        );
    }

    #[test]
    fn test_fresh_entry_sigma_decreases_after_game() {
        // At high initial uncertainty, one game's information still outweighs
        // the dynamics bump. A veteran's low sigma can instead increase.
        let entries = vec![
            (make_entry(25.0, 8.333), 1),
            (make_entry(25.0, 8.333), 2),
            (make_entry(25.0, 8.333), 3),
            (make_entry(25.0, 8.333), 4),
        ];

        let updates = calculate_rating_updates(&entries, &HashMap::new());

        for update in &updates {
            assert!(
                update.new_sigma < update.old_sigma,
                "Fresh-entry sigma should decrease: {} -> {}",
                update.old_sigma,
                update.new_sigma
            );
        }
    }

    #[test]
    fn test_dynamics_bump_and_audit_for_every_participant() {
        // Unequal, low stored uncertainties expose missing, doubled, or partial
        // bumps. Cover short-handed games and both shared first/second places.
        for placements in [
            vec![2, 1],
            vec![1, 1],
            vec![3, 1, 2],
            vec![2, 1, 2],
            vec![4, 1, 3, 2],
            vec![2, 1, 2, 4],
        ] {
            let entries: Vec<_> = placements
                .iter()
                .zip([(27.5, 0.25), (22.0, 0.4), (25.0, 0.1), (30.0, 0.3)])
                .map(|(&placement, (mu, sigma))| (make_entry(mu, sigma), placement))
                .collect();
            // Use the chosen numeric tau independently of the production
            // constant, so changing the constant also fails this regression.
            let bumped: Vec<_> = entries
                .iter()
                .map(|(entry, _)| {
                    vec![WengLinRating {
                        rating: entry.mu,
                        uncertainty: (entry.sigma * entry.sigma + 0.05_f64 * 0.05).sqrt(),
                    }]
                })
                .collect();
            let teams: Vec<_> = bumped
                .iter()
                .zip(&placements)
                .map(|(team, &placement)| {
                    (team.as_slice(), MultiTeamOutcome::new(placement as usize))
                })
                .collect();
            let expected = weng_lin_multi_team(&teams, &WengLinConfig::new());
            let updates = calculate_rating_updates(&entries, &HashMap::new());

            assert_eq!(updates.len(), entries.len());
            for ((update, (entry, placement)), expected_team) in
                updates.iter().zip(&entries).zip(&expected)
            {
                assert_eq!(update.leaderboard_entry_id, entry.leaderboard_entry_id);
                assert_eq!(update.battlesnake_id, entry.battlesnake_id);
                assert_eq!(update.placement, *placement);
                assert!((update.new_mu - expected_team[0].rating).abs() < 1e-12);
                assert!((update.new_sigma - expected_team[0].uncertainty).abs() < 1e-12);
                assert!((update.old_mu - entry.mu).abs() < f64::EPSILON);
                assert!((update.old_sigma - entry.sigma).abs() < f64::EPSILON);
                assert!(update.new_sigma > entry.sigma, "veteran sigma should grow");
                let new_display = update.new_mu - 3.0 * update.new_sigma;
                let stored_display = entry.mu - 3.0 * entry.sigma;
                assert!((update.new_display_score - new_display).abs() < 1e-12);
                assert!(
                    (update.display_score_change - (new_display - stored_display)).abs() < 1e-12,
                    "audit delta must use stored sigma, placements: {placements:?}"
                );
            }
        }
    }

    fn tracked_rating(entries: &[(LeaderboardEntry, i32)]) -> WengLinRating {
        let update = &calculate_rating_updates(entries, &HashMap::new())[0];
        WengLinRating {
            rating: update.new_mu,
            uncertainty: update.new_sigma,
        }
    }

    /// Direct-library control for the historical tau=0 behavior, without a
    /// second production implementation or a production configuration switch.
    fn tracked_rating_without_dynamics(entries: &[(LeaderboardEntry, i32)]) -> WengLinRating {
        let ratings: Vec<_> = entries
            .iter()
            .map(|(entry, _)| {
                vec![WengLinRating {
                    rating: entry.mu,
                    uncertainty: entry.sigma,
                }]
            })
            .collect();
        let teams: Vec<_> = ratings
            .iter()
            .zip(entries)
            .map(|(team, (_, placement))| {
                (team.as_slice(), MultiTeamOutcome::new(*placement as usize))
            })
            .collect();
        weng_lin_multi_team(&teams, &WengLinConfig::new())[0][0]
    }

    /// Reset opponents each game and carry forward only the tracked rating.
    fn simulate_games(
        initial: (f64, f64),
        opponent: (f64, f64),
        placements: impl IntoIterator<Item = i32>,
        rate: fn(&[(LeaderboardEntry, i32)]) -> WengLinRating,
    ) -> Vec<WengLinRating> {
        let mut tracked = make_entry(initial.0, initial.1);
        placements
            .into_iter()
            .map(|placement| {
                let mut entries = vec![(tracked.clone(), placement)];
                entries.extend(
                    (1..=4)
                        .filter(|&rank| rank != placement)
                        .map(|rank| (make_entry(opponent.0, opponent.1), rank)),
                );
                let next = rate(&entries);
                tracked.mu = next.rating;
                tracked.sigma = next.uncertainty;
                next
            })
            .collect()
    }

    #[test]
    fn test_dynamics_equilibrium() {
        let ratings = simulate_games(
            (25.0, 8.333),
            (25.0, 2.0),
            (1..=4).cycle().take(1_000),
            tracked_rating,
        );
        let sigma = ratings.last().unwrap().uncertainty;
        println!("equilibrium sigma with dynamics: {sigma:.6}");
        assert!(sigma >= 0.9, "equilibrium sigma: {sigma}");
    }

    #[test]
    fn test_dynamics_responds_to_breakage() {
        let ratings = simulate_games(
            (27.5, 0.25),
            (25.0, 1.0),
            std::iter::repeat_n(4, 200),
            tracked_rating,
        );
        let games = ratings.iter().position(|rating| rating.rating < 20.0);
        println!("breakage games with dynamics: {:?}", games.map(|i| i + 1));
        assert!(games.is_some(), "mu must fall below 20 within 200 games");
    }

    #[test]
    fn test_dynamics_recovers_veteran_uncertainty() {
        let ratings = simulate_games(
            (25.0, 0.4),
            (25.0, 2.0),
            (1..=4).cycle().take(200),
            tracked_rating,
        );
        let sigma = ratings.last().unwrap().uncertainty;
        println!("recovered sigma with dynamics: {sigma:.6}");
        assert!(sigma > 0.7, "recovered sigma: {sigma}");
    }

    #[test]
    fn test_without_dynamics_reference() {
        let equilibrium = simulate_games(
            (25.0, 8.333),
            (25.0, 2.0),
            (1..=4).cycle().take(1_000),
            tracked_rating_without_dynamics,
        );
        let equilibrium_sigma = equilibrium.last().unwrap().uncertainty;
        assert!(equilibrium_sigma < 0.7, "tau=0 sigma: {equilibrium_sigma}");

        let breakage = simulate_games(
            (27.5, 0.25),
            (25.0, 1.0),
            std::iter::repeat_n(4, 1_000),
            tracked_rating_without_dynamics,
        );
        let games = breakage
            .iter()
            .position(|rating| rating.rating < 20.0)
            .expect("tau=0 eventually responds to breakage")
            + 1;
        assert!(games > 400, "tau=0 breakage games: {games}");

        let recovery = simulate_games(
            (25.0, 0.4),
            (25.0, 2.0),
            (1..=4).cycle().take(200),
            tracked_rating_without_dynamics,
        );
        let recovered_sigma = recovery.last().unwrap().uncertainty;
        assert!(recovered_sigma < 0.7, "tau=0 recovery: {recovered_sigma}");
        println!(
            "tau=0 reference: equilibrium sigma {equilibrium_sigma:.6}, \
             breakage {games} games, recovered sigma {recovered_sigma:.6}"
        );
    }

    #[test]
    fn test_display_score_calculation() {
        let entries = vec![(make_entry(25.0, 8.333), 1), (make_entry(25.0, 8.333), 2)];

        let updates = calculate_rating_updates(&entries, &HashMap::new());

        for update in &updates {
            let expected_display = update.new_mu - 3.0 * update.new_sigma;
            assert!(
                (update.new_display_score - expected_display).abs() < f64::EPSILON,
                "Display score should equal mu - 3*sigma"
            );
        }
    }

    #[test]
    fn test_higher_rated_snake_loses_less_when_winning() {
        let strong = make_entry(35.0, 5.0);
        let weak = make_entry(15.0, 5.0);

        let expected_win = vec![(strong.clone(), 1), (weak.clone(), 2)];
        let updates = calculate_rating_updates(&expected_win, &HashMap::new());
        let strong_gain = updates[0].new_mu - updates[0].old_mu;

        let upset_win = vec![(weak, 1), (strong, 2)];
        let upset_updates = calculate_rating_updates(&upset_win, &HashMap::new());
        let weak_upset_gain = upset_updates[0].new_mu - upset_updates[0].old_mu;

        assert!(
            weak_upset_gain > strong_gain,
            "Upset winner should gain more ({:.4}) than expected winner ({:.4})",
            weak_upset_gain,
            strong_gain
        );
    }

    #[test]
    fn test_preserves_entry_ids() {
        let entries = vec![(make_entry(25.0, 8.333), 1), (make_entry(25.0, 8.333), 3)];

        let updates = calculate_rating_updates(&entries, &HashMap::new());

        assert_eq!(
            updates[0].leaderboard_entry_id,
            entries[0].0.leaderboard_entry_id
        );
        assert_eq!(
            updates[1].leaderboard_entry_id,
            entries[1].0.leaderboard_entry_id
        );
        assert_eq!(updates[0].placement, 1);
        assert_eq!(updates[1].placement, 3);
    }

    /// A shared first place is a draw: neither snake won, and two equally
    /// rated snakes come out of it exactly as rated as they went in.
    #[test]
    fn test_shared_first_place_is_a_draw() {
        let entries = vec![(make_entry(25.0, 8.333), 1), (make_entry(25.0, 8.333), 1)];

        let updates = calculate_rating_updates(&entries, &HashMap::new());

        for update in &updates {
            assert!(!update.is_first_place, "a draw is nobody's win");
            assert!(
                (update.new_public_mu - 25.0).abs() < 1e-9,
                "a draw between equals should leave public mu at 25, got {}",
                update.new_public_mu
            );
            assert!(
                (update.new_mu - update.old_mu).abs() < 1e-9,
                "a draw between equals should not move mu: {} -> {}",
                update.old_mu,
                update.new_mu
            );
        }
        assert!((updates[0].new_sigma - updates[1].new_sigma).abs() < 1e-9);
    }

    /// In a draw the lower-rated snake gains and the higher-rated one loses,
    /// no matter which of them is listed first.
    #[test]
    fn test_draw_moves_ratings_toward_each_other() {
        let strong = make_entry(30.0, 4.0);
        let weak = make_entry(20.0, 4.0);

        for entries in [
            vec![(strong.clone(), 1), (weak.clone(), 1)],
            vec![(weak.clone(), 1), (strong.clone(), 1)],
        ] {
            let updates = calculate_rating_updates(&entries, &HashMap::new());
            let mu_change = |id: Uuid| {
                let update = updates
                    .iter()
                    .find(|u| u.leaderboard_entry_id == id)
                    .expect("every entry gets an update");
                update.new_mu - update.old_mu
            };
            assert!(mu_change(weak.leaderboard_entry_id) > 0.0);
            assert!(mu_change(strong.leaderboard_entry_id) < 0.0);
        }
    }

    #[test]
    fn test_shared_second_place_still_has_an_outright_winner() {
        let entries = vec![
            (make_entry(25.0, 8.333), 1),
            (make_entry(25.0, 8.333), 2),
            (make_entry(25.0, 8.333), 2),
            (make_entry(25.0, 8.333), 4),
        ];

        let updates = calculate_rating_updates(&entries, &HashMap::new());

        assert!(updates[0].is_first_place);
        assert!(updates[1..].iter().all(|u| !u.is_first_place));
        assert!((updates[1].new_mu - updates[2].new_mu).abs() < 1e-9);
    }
    #[test]
    fn mixed_draw_preserves_seats() {
        let mut seats: Vec<_> = [1, 1, 3, 4]
            .into_iter()
            .map(|rank| (make_entry(25., 2.), rank))
            .collect();
        let boosted = seats[0].0.leaderboard_entry_id;
        let ends = HashMap::from([(boosted, 6)]);
        let first = calculate_rating_updates(&seats, &ends);
        for _ in 0..2 {
            seats.reverse();
            let teams: Vec<_> = seats
                .iter()
                .map(|(e, _)| {
                    let tau = if e.leaderboard_entry_id == boosted {
                        arena::rating_math::PEAK_TAU
                    } else {
                        0.01
                    };
                    [WengLinRating {
                        rating: e.public_mu,
                        uncertainty: (e.public_sigma.powi(2) + tau.powi(2)).sqrt(),
                    }]
                })
                .collect();
            let ranked: Vec<_> = teams
                .iter()
                .zip(&seats)
                .map(|(t, (_, p))| (t.as_slice(), MultiTeamOutcome::new(*p as usize)))
                .collect();
            for (u, team) in calculate_rating_updates(&seats, &ends)
                .iter()
                .zip(weng_lin_multi_team(&ranked, &rating_config()))
            {
                assert!(!u.is_first_place);
                let prev = first
                    .iter()
                    .find(|v| v.leaderboard_entry_id == u.leaderboard_entry_id)
                    .unwrap();
                assert!((prev.new_public_mu - u.new_public_mu).abs() < 1e-9);
                assert!((prev.new_public_sigma - u.new_public_sigma).abs() < 1e-9);
                assert_eq!(
                    (u.new_public_mu, u.new_public_sigma),
                    (team[0].rating, team[0].uncertainty)
                );
                assert_eq!(u.old_sigma, 2.);
                assert_eq!(
                    inflate(u.old_sigma, arena::rating_math::DYNAMICS_FACTOR),
                    (4. + 0.05_f64.powi(2)).sqrt()
                );
            }
        }
    }

    #[test]
    fn old_public_pair_comes_from_entry() {
        let build = |public: [(f64, f64); 3]| {
            let entries: Vec<_> = [(31., 4.), (27., 6.), (22., 7.5)]
                .into_iter()
                .zip(public)
                .zip([1, 2, 2])
                .map(|(((mu, sigma), (public_mu, public_sigma)), rank)| {
                    let mut entry = make_entry(mu, sigma);
                    entry.public_mu = public_mu;
                    entry.public_sigma = public_sigma;
                    (entry, rank)
                })
                .collect();
            let updates = calculate_rating_updates(&entries, &HashMap::new());
            (entries, updates)
        };
        let (entries, updates) = build([(29., 5.), (20., 7.), (26., 3.)]);
        for ((entry, _), update) in entries.iter().zip(&updates) {
            assert_eq!(update.old_public_mu, entry.public_mu);
            assert_eq!(update.old_public_sigma, entry.public_sigma);
            assert_ne!(update.old_public_mu, entry.mu);
            assert_ne!(update.old_public_sigma, entry.sigma);
        }
        let (_, other) = build([(18., 8.), (33., 2.), (25., 8.333)]);
        for (a, b) in updates.iter().zip(&other) {
            assert_ne!(a.old_public_mu, b.old_public_mu);
            assert_eq!(a.old_mu, b.old_mu);
            assert_eq!(a.old_sigma, b.old_sigma);
            assert_eq!(a.new_mu, b.new_mu);
            assert_eq!(a.new_sigma, b.new_sigma);
            assert_eq!(a.display_score_change, b.display_score_change);
        }
    }
}
