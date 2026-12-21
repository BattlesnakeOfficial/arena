use color_eyre::eyre::Context as _;
use sqlx::PgPool;
use uuid::Uuid;

use super::leaderboard::MIN_GAMES_FOR_RANKING;

#[derive(Debug, Clone)]
pub struct GlobalPlayerScore {
    pub user_id: Uuid,
    pub best_scores: Vec<f64>,
    pub board_names: Vec<String>,
    pub unranked_names: Vec<String>,
    pub total_score: f64,
    pub enabled_leaderboards: i64,
}

impl GlobalPlayerScore {
    pub fn contributing_leaderboards(&self) -> usize {
        self.best_scores.len()
    }

    pub fn display_total(&self) -> String {
        format_score(self.total_score)
    }

    pub fn board_labels(&self) -> impl Iterator<Item = String> + '_ {
        self.board_names
            .iter()
            .zip(&self.best_scores)
            .map(|(name, grade)| format!("{name} {}", format_score(*grade)))
            .chain(
                self.unranked_names
                    .iter()
                    .map(|name| format!("{name} Unranked")),
            )
    }
}

pub(crate) fn format_score(value: f64) -> String {
    let formatted = format!("{value:.1}");
    if formatted == "-0.0" {
        "0.0".to_string()
    } else {
        formatted
    }
}

#[derive(Debug, Clone)]
pub struct GlobalRankingEntry {
    pub score: GlobalPlayerScore,
    pub username: String,
    pub public_name: String,
    pub avatar_url: Option<String>,
    /// ISO-3166-1 alpha-2 country ('' when unset). Display-only.
    pub country: String,
}

struct FlatRankingEntry {
    user_id: Uuid,
    best_scores: Vec<f64>,
    board_names: Vec<String>,
    unranked_names: Vec<String>,
    total_score: f64,
    enabled_leaderboards: i64,
    username: String,
    public_name: String,
    avatar_url: Option<String>,
    country: String,
}

impl From<FlatRankingEntry> for GlobalRankingEntry {
    fn from(row: FlatRankingEntry) -> Self {
        Self {
            score: GlobalPlayerScore {
                user_id: row.user_id,
                best_scores: row.best_scores,
                board_names: row.board_names,
                unranked_names: row.unranked_names,
                total_score: row.total_score,
                enabled_leaderboards: row.enabled_leaderboards,
            },
            username: row.username,
            public_name: row.public_name,
            avatar_url: row.avatar_url,
            country: row.country,
        }
    }
}

pub async fn count_global_players(pool: &PgPool) -> cja::Result<i64> {
    sqlx::query_scalar!(
        "SELECT COUNT(*) AS \"count!\" FROM global_player_scores($1)",
        MIN_GAMES_FOR_RANKING
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count globally ranked players")
}

pub async fn get_global_players_paginated(
    pool: &PgPool,
    page: i64,
    per_page: i64,
) -> cja::Result<Vec<GlobalRankingEntry>> {
    let rows: Vec<FlatRankingEntry> = sqlx::query_as!(
        FlatRankingEntry,
        r#"SELECT g.user_id AS "user_id!", g.best_scores AS "best_scores!", g.total_score AS "total_score!",
                  g.board_names AS "board_names!", g.unranked_names AS "unranked_names!", g.enabled_leaderboards AS "enabled_leaderboards!",
                  u.username, gi.github_avatar_url AS "avatar_url?", u.country,
                  COALESCE(NULLIF(u.display_name, ''), u.username) AS "public_name!"
           FROM global_player_score_details($1) g
           JOIN users u ON u.user_id = g.user_id
           LEFT JOIN github_identities gi ON gi.user_id = u.user_id
           ORDER BY g.total_score DESC,
                    LOWER(COALESCE(NULLIF(u.display_name, ''), u.username)) ASC,
                    LOWER(u.username) ASC, u.user_id ASC
           LIMIT $2 OFFSET $3"#,
        MIN_GAMES_FOR_RANKING,
        per_page,
        page * per_page
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch global rankings")?;
    Ok(rows.into_iter().map(Into::into).collect())
}

pub async fn get_global_player_score(
    pool: &PgPool,
    user_id: Uuid,
) -> cja::Result<Option<GlobalPlayerScore>> {
    sqlx::query_as!(
        GlobalPlayerScore,
        "SELECT g.user_id AS \"user_id!\", g.best_scores AS \"best_scores!\", g.total_score AS \"total_score!\",
                g.board_names AS \"board_names!\", g.unranked_names AS \"unranked_names!\", g.enabled_leaderboards AS \"enabled_leaderboards!\"
         FROM global_player_score_details($1) g WHERE g.user_id = $2",
        MIN_GAMES_FOR_RANKING,
        user_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch global player score")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    async fn user(pool: &PgPool, login: &str) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ($1) RETURNING user_id",
        )
        .bind(login)
        .fetch_one(pool)
        .await?)
    }

    async fn board(pool: &PgPool) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar("SELECT leaderboard_id FROM leaderboards WHERE disabled_at IS NULL ORDER BY name LIMIT 1")
            .fetch_one(pool).await?)
    }

    async fn entry(
        pool: &PgPool,
        user_id: Uuid,
        board_id: Uuid,
        score: f64,
        games: i32,
    ) -> cja::Result<(Uuid, Uuid)> {
        let snake_id = snake_for(pool, user_id).await?;
        let entry_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, display_score, smoothed_score, games_played)
             VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2, $3, $3, $4) RETURNING leaderboard_entry_id",
        )
        .bind(board_id).bind(snake_id).bind(score).bind(games)
        .fetch_one(pool).await?;
        crate::routes::test_support::register_snake_entries(pool, snake_id).await;
        Ok((snake_id, entry_id))
    }

    /// A fresh snake owned by `user_id`, with a unique name.
    async fn snake_for(pool: &PgPool, user_id: Uuid) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
        )
        .bind(user_id)
        .bind(Uuid::new_v4().to_string())
        .fetch_one(pool)
        .await?)
    }

    /// A public league; the insert trigger gives it an open-ended Preseason.
    async fn league(pool: &PgPool, name: &str) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
        )
        .bind(name)
        .fetch_one(pool)
        .await?)
    }

    /// Insert a season for a league and return its id. Bound the auto-created
    /// open-ended Preseason first or the exclusion constraint rejects overlaps.
    async fn season(
        pool: &PgPool,
        leaderboard_id: Uuid,
        name: &str,
        starts_at: &str,
        ends_at: Option<&str>,
    ) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at, ends_at)
             VALUES ($1, $2, $3::timestamptz, $4::timestamptz) RETURNING season_id",
        )
        .bind(leaderboard_id)
        .bind(name)
        .bind(starts_at)
        .bind(ends_at)
        .fetch_one(pool)
        .await?)
    }

    /// The league's auto-created Preseason (filtered by name so leagues with a
    /// second season still resolve to one row).
    async fn preseason(pool: &PgPool, leaderboard_id: Uuid) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1 AND name = 'Preseason'",
        )
        .bind(leaderboard_id)
        .fetch_one(pool)
        .await?)
    }

    /// Registration for (league, snake). Only call when none exists yet:
    /// `entry()` already registers its snake.
    async fn register(
        pool: &PgPool,
        leaderboard_id: Uuid,
        snake_id: Uuid,
        disabled: bool,
    ) -> cja::Result<()> {
        sqlx::query(
            "INSERT INTO leaderboard_registrations (leaderboard_id, battlesnake_id, disabled_at)
             VALUES ($1, $2, CASE WHEN $3 THEN now() ELSE NULL END)",
        )
        .bind(leaderboard_id)
        .bind(snake_id)
        .bind(disabled)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Entry for an existing snake in an explicit season. Does not register.
    async fn entry_in_season(
        pool: &PgPool,
        snake_id: Uuid,
        leaderboard_id: Uuid,
        season_id: Uuid,
        score: f64,
        games: i32,
    ) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, display_score, smoothed_score, games_played)
             VALUES ($1, $2, $3, $4, $4, $5) RETURNING leaderboard_entry_id",
        )
        .bind(leaderboard_id)
        .bind(season_id)
        .bind(snake_id)
        .bind(score)
        .bind(games)
        .fetch_one(pool)
        .await?)
    }

    /// Denominator oracle: non-disabled public leagues with an active season.
    async fn active_public_count(pool: &PgPool) -> cja::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM leaderboards l
             WHERE l.disabled_at IS NULL AND l.visibility = 'public'
               AND EXISTS (SELECT 1 FROM leaderboard_seasons s
                           WHERE s.leaderboard_id = l.leaderboard_id
                             AND s.starts_at <= clock_timestamp()
                             AND (s.ends_at IS NULL OR clock_timestamp() < s.ends_at))",
        )
        .fetch_one(pool)
        .await?)
    }

    async fn public_enabled_count(pool: &PgPool) -> cja::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM leaderboards WHERE disabled_at IS NULL AND visibility = 'public'",
        )
        .fetch_one(pool)
        .await?)
    }

    async fn timestamp_from_now(pool: &PgPool, offset: &str) -> cja::Result<String> {
        Ok(sqlx::query_scalar("SELECT (now() + $1::interval)::text")
            .bind(offset)
            .fetch_one(pool)
            .await?)
    }

    fn sorted(mut scores: Vec<f64>) -> Vec<f64> {
        scores.sort_by(f64::total_cmp);
        scores
    }

    fn score(best_scores: Vec<f64>) -> GlobalPlayerScore {
        GlobalPlayerScore {
            user_id: Uuid::nil(),
            total_score: best_scores.iter().sum(),
            board_names: vec!["Solo".into(); best_scores.len()],
            unranked_names: vec!["Empty".into()],
            best_scores,
            enabled_leaderboards: 4,
        }
    }

    #[test]
    fn rounds_once() {
        assert_eq!(score(vec![10.04, 10.04]).display_total(), "20.1");
        assert_eq!(score(vec![-0.04]).display_total(), "0.0");
        assert_eq!(
            score(vec![110.87, 0.]).board_labels().collect::<Vec<_>>(),
            ["Solo 110.9", "Solo 0.0", "Empty Unranked"]
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn total_is_monotone_in_each_best_score(pool: PgPool) -> cja::Result<()> {
        let owner = user(&pool, "leader").await?;
        let mut boards = [
            league(&pool, "first").await?,
            league(&pool, "second").await?,
            league(&pool, "third").await?,
        ];
        boards.sort_unstable(); // best_scores is ordered by leaderboard UUID.
        for raw in 0..10 {
            let rival = user(&pool, &format!("rival-{raw}")).await?;
            for board_id in boards {
                entry(&pool, rival, board_id, f64::from(raw), 10).await?;
            }
        }
        let mut entries = Vec::new();
        for board_id in boards {
            entries.push(entry(&pool, owner, board_id, 10., 10).await?.1);
        }

        // Only the maximum moves. Median 5 and p90 9 give 10 grade points per unit.
        let read = || async {
            results(&pool, 10)
                .await?
                .into_iter()
                .find(|row| row.0 == owner)
                .ok_or_else(|| color_eyre::eyre::eyre!("leader missing"))
        };
        let (_, mut grades, mut total, _) = read().await?;
        assert_eq!(grades, [100.; 3]);
        for (i, id) in entries.into_iter().enumerate() {
            for increase in [0.25, 2., 17.] {
                sqlx::query("UPDATE leaderboard_entries SET smoothed_score = smoothed_score + $2 WHERE leaderboard_entry_id = $1")
                    .bind(id).bind(increase).execute(&pool).await?;
                let (_, actual, next, _) = read().await?;
                grades[i] += 10. * increase;
                assert_eq!(actual, grades);
                assert_eq!(next, total + 10. * increase);
                total = next;
            }
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn weaker_second_snake_does_not_change_score(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "best").await?;
        let board_id = board(&pool).await?;
        entry(&pool, user_id, board_id, 16.0, 10).await?;
        let before = get_global_player_score(&pool, user_id).await?.unwrap();
        entry(&pool, user_id, board_id, 8.0, 10).await?;
        let after = get_global_player_score(&pool, user_id).await?.unwrap();
        assert_eq!(before.best_scores, after.best_scores);
        assert_eq!(before.total_score, after.total_score);
        assert_eq!(after.contributing_leaderboards(), 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn weaker_second_snake_property_through_production_query(
        pool: PgPool,
    ) -> cja::Result<()> {
        use proptest::strategy::ValueTree as _;
        let boards: Vec<Uuid> = sqlx::query_scalar(
            "SELECT leaderboard_id FROM leaderboards WHERE disabled_at IS NULL ORDER BY leaderboard_id",
        ).fetch_all(&pool).await?;
        let mut runner = proptest::test_runner::TestRunner::default();
        let strategy = (
            1usize..=boards.len(),
            proptest::collection::vec(-80.0f64..80.0, boards.len()),
        );
        for case in 0..24 {
            let (count, scores) = strategy
                .new_tree(&mut runner)
                .map_err(|error| color_eyre::eyre::eyre!("{error}"))?
                .current();
            let user_id = user(&pool, &format!("property-{case}")).await?;
            let weaker = scores[0] - 1.;
            for (board_id, score) in boards.iter().zip(scores).take(count) {
                entry(&pool, user_id, *board_id, score, 10).await?;
            }
            let before = get_global_player_score(&pool, user_id).await?.unwrap();
            entry(&pool, user_id, boards[0], weaker, 10).await?;
            let after = get_global_player_score(&pool, user_id).await?.unwrap();
            assert_eq!(before.best_scores, after.best_scores);
            assert_eq!(before.total_score, after.total_score);
            assert_eq!(
                before.contributing_leaderboards(),
                after.contributing_leaderboards()
            );
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn nine_games_do_not_qualify_ten_do(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "threshold").await?;
        let (_, entry_id) = entry(&pool, user_id, board(&pool).await?, 16.0, 9).await?;
        assert!(get_global_player_score(&pool, user_id).await?.is_none());
        assert_eq!(count_global_players(&pool).await?, 0);
        sqlx::query(
            "UPDATE leaderboard_entries SET games_played = 10 WHERE leaderboard_entry_id = $1",
        )
        .bind(entry_id)
        .execute(&pool)
        .await?;
        assert_eq!(
            get_global_player_score(&pool, user_id)
                .await?
                .unwrap()
                .best_scores,
            vec![50.0]
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn disabled_entry_is_excluded(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "entry-disabled").await?;
        let (_, entry_id) = entry(&pool, user_id, board(&pool).await?, 16.0, 10).await?;
        sqlx::query(
            "UPDATE leaderboard_registrations r SET disabled_at = now() FROM leaderboard_entries le WHERE le.leaderboard_entry_id = $1 AND r.leaderboard_id = le.leaderboard_id AND r.battlesnake_id = le.battlesnake_id",
        )
        .bind(entry_id)
        .execute(&pool)
        .await?;
        assert!(get_global_player_score(&pool, user_id).await?.is_none());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn disabled_board_is_excluded(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "board-disabled").await?;
        let board_id = board(&pool).await?;
        entry(&pool, user_id, board_id, 16.0, 10).await?;
        sqlx::query("UPDATE leaderboards SET disabled_at = now() WHERE leaderboard_id = $1")
            .bind(board_id)
            .execute(&pool)
            .await?;
        assert!(get_global_player_score(&pool, user_id).await?.is_none());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_snake_is_excluded(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "deleted").await?;
        let (snake_id, _) = entry(&pool, user_id, board(&pool).await?, 16.0, 10).await?;
        sqlx::query("UPDATE battlesnakes SET deleted_at = now() WHERE battlesnake_id = $1")
            .bind(snake_id)
            .execute(&pool)
            .await?;
        assert!(get_global_player_score(&pool, user_id).await?.is_none());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn private_snake_counts_and_empty_boards_are_in_denominator(
        pool: PgPool,
    ) -> cja::Result<()> {
        let user_id = user(&pool, "private").await?;
        let (snake_id, _) = entry(&pool, user_id, board(&pool).await?, 16.0, 10).await?;
        sqlx::query("UPDATE battlesnakes SET visibility = 'private' WHERE battlesnake_id = $1")
            .bind(snake_id)
            .execute(&pool)
            .await?;
        let score = get_global_player_score(&pool, user_id).await?.unwrap();
        assert_eq!(score.best_scores, vec![50.0]);
        let enabled: i64 =
            sqlx::query_scalar("SELECT count(*) FROM leaderboards WHERE disabled_at IS NULL")
                .fetch_one(&pool)
                .await?;
        assert_eq!(score.enabled_leaderboards, enabled);
        assert!(enabled > 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn count_page_and_profile_agree(pool: PgPool) -> cja::Result<()> {
        let ranked = user(&pool, "ranked").await?;
        let unranked = user(&pool, "unranked").await?;
        entry(&pool, ranked, board(&pool).await?, 16.0, 10).await?;
        assert_eq!(count_global_players(&pool).await?, 1);
        let page = get_global_players_paginated(&pool, 0, 50).await?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].score.user_id, ranked);
        assert!(get_global_player_score(&pool, unranked).await?.is_none());
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ties_sort_by_public_name_then_username(pool: PgPool) -> cja::Result<()> {
        let board_id = board(&pool).await?;
        let a = user(&pool, "zed").await?;
        let b = user(&pool, "bee").await?;
        let c = user(&pool, "ace").await?;
        let d = user(&pool, "bee-2").await?;
        for user_id in [a, b, c, d] {
            entry(&pool, user_id, board_id, 15.0, 10).await?;
        }
        sqlx::query("UPDATE users SET display_name = 'Same' WHERE user_id = ANY($1)")
            .bind([a, b, d])
            .execute(&pool)
            .await?;
        // Distinct usernames under a shared display name: the
        // LOWER(username) order key breaks the tie deterministically and the
        // uuid tie-break never fires.
        let page = get_global_players_paginated(&pool, 0, 50).await?;
        assert_eq!(
            page.iter().map(|row| row.score.user_id).collect::<Vec<_>>(),
            vec![c, b, d, a]
        );
        assert_eq!(page[1].username, "bee");
        assert_eq!(page[2].username, "bee-2");
        assert_eq!(page[0].public_name, "ace");
        assert!(page.iter().all(|row| row.avatar_url.is_none()));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn committed_rating_changes_are_visible_to_both_players(pool: PgPool) -> cja::Result<()> {
        let board_id = board(&pool).await?;
        let first = user(&pool, "first").await?;
        let second = user(&pool, "second").await?;
        let (_, first_entry) = entry(&pool, first, board_id, 10.0, 10).await?;
        let (_, second_entry) = entry(&pool, second, board_id, 10.0, 10).await?;
        let mut tx = pool.begin().await?;
        super::super::leaderboard::update_rating(
            &mut *tx,
            first_entry,
            30.0,
            5.0,
            15.0,
            true,
            (30., 5.),
        )
        .await?;
        super::super::leaderboard::update_rating(
            &mut *tx,
            second_entry,
            27.0,
            5.0,
            12.0,
            false,
            (27., 5.),
        )
        .await?;
        // The public global score is the smoothed one; the raw write-through
        // alone does not move it, so carry the change on as the pipeline does.
        for (entry_id, score) in [(first_entry, 15.0_f64), (second_entry, 12.0_f64)] {
            sqlx::query(
                "UPDATE leaderboard_entries SET smoothed_score = $2
                 WHERE leaderboard_entry_id = $1",
            )
            .bind(entry_id)
            .bind(score)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        assert!(
            (get_global_player_score(&pool, first)
                .await?
                .unwrap()
                .best_scores[0]
                - 100.0)
                .abs()
                < 1e-9
        );
        assert!(
            (get_global_player_score(&pool, second)
                .await?
                .unwrap()
                .best_scores[0]
                - 0.0)
                .abs()
                < 1e-9
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn active_season_entries_count_like_today(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "active").await?;
        let board_id = board(&pool).await?;
        entry(&pool, user_id, board_id, 20.0, 10).await?;
        entry(&pool, user_id, board_id, 15.0, 10).await?;
        let score = get_global_player_score(&pool, user_id).await?.unwrap();
        assert_eq!(score.best_scores, vec![50.0]);
        assert_eq!(score.total_score, 50.0);
        assert_eq!(
            score.enabled_leaderboards,
            active_public_count(&pool).await?
        );
        assert_eq!(score.contributing_leaderboards(), 1);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn gap_and_future_leagues_contribute_nothing(pool: PgPool) -> cja::Result<()> {
        let baseline = active_public_count(&pool).await?;
        assert_eq!(baseline, 4);
        let user_id = user(&pool, "gap").await?;

        let active = league(&pool, "Active").await?;
        entry(&pool, user_id, active, 20.0, 10).await?;

        let gap = league(&pool, "Gap").await?;
        sqlx::query(
            "UPDATE leaderboard_seasons SET starts_at = '2020-01-01', ends_at = '2021-01-01' WHERE leaderboard_id = $1",
        )
        .bind(gap)
        .execute(&pool)
        .await?;
        let gap_snake = snake_for(&pool, user_id).await?;
        entry_in_season(
            &pool,
            gap_snake,
            gap,
            preseason(&pool, gap).await?,
            30.0,
            10,
        )
        .await?;
        register(&pool, gap, gap_snake, false).await?;

        let future: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name, created_at) VALUES ('Future', '2035-01-01') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await?;
        let future_snake = snake_for(&pool, user_id).await?;
        entry_in_season(
            &pool,
            future_snake,
            future,
            preseason(&pool, future).await?,
            50.0,
            10,
        )
        .await?;
        register(&pool, future, future_snake, false).await?;

        let score = get_global_player_score(&pool, user_id).await?.unwrap();
        assert_eq!(score.best_scores, vec![50.0]);
        assert_eq!(score.total_score, 50.0);
        assert_eq!(
            score.enabled_leaderboards,
            active_public_count(&pool).await?
        );
        assert_eq!(score.enabled_leaderboards, baseline + 1);
        // The gap and future leagues are public and enabled, just not in season.
        assert_eq!(public_enabled_count(&pool).await?, baseline + 3);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn past_season_entries_do_not_count(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "past").await?;
        let lb = league(&pool, "Seasoned").await?;
        let past = preseason(&pool, lb).await?;
        sqlx::query(
            "UPDATE leaderboard_seasons SET starts_at = '2020-01-01', ends_at = '2026-01-01' WHERE season_id = $1",
        )
        .bind(past)
        .execute(&pool)
        .await?;
        let current = season(&pool, lb, "Current", "2026-01-01", None).await?;
        let snake = snake_for(&pool, user_id).await?;
        entry_in_season(&pool, snake, lb, past, 40.0, 10).await?;
        entry_in_season(&pool, snake, lb, current, 20.0, 10).await?;
        register(&pool, lb, snake, false).await?;

        let score = get_global_player_score(&pool, user_id).await?.unwrap();
        assert_eq!(score.best_scores, vec![50.0]);
        assert_eq!(score.total_score, 50.0);
        assert_eq!(
            score.enabled_leaderboards,
            active_public_count(&pool).await?
        );
        assert_eq!(
            score.enabled_leaderboards,
            public_enabled_count(&pool).await?
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn private_and_disabled_leagues_do_not_count(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "private-disabled").await?;
        let public = league(&pool, "Public").await?;
        entry(&pool, user_id, public, 20.0, 10).await?;
        let private: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name, visibility, invite_code) VALUES ('Private', 'private', 'x') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await?;
        entry(&pool, user_id, private, 50.0, 10).await?;
        let disabled = league(&pool, "Disabled").await?;
        entry(&pool, user_id, disabled, 60.0, 10).await?;
        sqlx::query("UPDATE leaderboards SET disabled_at = now() WHERE leaderboard_id = $1")
            .bind(disabled)
            .execute(&pool)
            .await?;

        let score = get_global_player_score(&pool, user_id).await?.unwrap();
        assert_eq!(score.best_scores, vec![50.0]);
        assert_eq!(score.board_names, ["Public"]);
        assert_eq!(score.unranked_names.len(), 4);
        assert_eq!(
            results(&pool, 10).await?[0].3,
            active_public_count(&pool).await?
        );

        // Flipping both leagues back to public and enabled makes them count.
        sqlx::query(
            "UPDATE leaderboards SET visibility = 'public', invite_code = NULL, disabled_at = NULL
             WHERE leaderboard_id = ANY($1)",
        )
        .bind([private, disabled])
        .execute(&pool)
        .await?;
        let score = get_global_player_score(&pool, user_id).await?.unwrap();
        assert_eq!(sorted(score.best_scores), vec![50.0; 3]);
        assert_eq!(
            score.enabled_leaderboards,
            active_public_count(&pool).await?
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn left_registration_entries_do_not_count(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "left").await?;
        let lb = board(&pool).await?;
        let snake = snake_for(&pool, user_id).await?;
        entry_in_season(&pool, snake, lb, preseason(&pool, lb).await?, 70.0, 10).await?;
        register(&pool, lb, snake, true).await?;
        assert!(get_global_player_score(&pool, user_id).await?.is_none());

        sqlx::query(
            "UPDATE leaderboard_registrations SET disabled_at = NULL
             WHERE leaderboard_id = $1 AND battlesnake_id = $2",
        )
        .bind(lb)
        .bind(snake)
        .execute(&pool)
        .await?;
        assert_eq!(
            get_global_player_score(&pool, user_id)
                .await?
                .unwrap()
                .best_scores,
            vec![50.0]
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn rollover_switches_scores_without_a_job(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "rollover").await?;
        let lb = league(&pool, "Rolling").await?;
        let first = preseason(&pool, lb).await?;
        sqlx::query(
            "UPDATE leaderboard_seasons
             SET starts_at = now() - interval '2 days', ends_at = now() + interval '1 day'
             WHERE season_id = $1",
        )
        .bind(first)
        .execute(&pool)
        .await?;
        let s2_start = timestamp_from_now(&pool, "1 day").await?;
        let second = season(&pool, lb, "S2", &s2_start, None).await?;
        let rival = snake_for(&pool, user(&pool, "rival").await?).await?;
        register(&pool, lb, rival, false).await?;
        for id in [first, second] {
            entry_in_season(&pool, rival, lb, id, 15., 10).await?;
        }
        let snake = snake_for(&pool, user_id).await?;
        entry_in_season(&pool, snake, lb, first, 11.0, 10).await?;
        entry_in_season(&pool, snake, lb, second, 22.0, 10).await?;
        register(&pool, lb, snake, false).await?;

        let before = get_global_player_score(&pool, user_id).await?.unwrap();
        assert!((before.best_scores[0] - 0.0).abs() < 1e-9);
        assert_eq!(
            before.enabled_leaderboards,
            active_public_count(&pool).await?
        );

        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE leaderboard_seasons SET ends_at = now() WHERE season_id = $1")
            .bind(first)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE leaderboard_seasons SET starts_at = now() WHERE season_id = $1")
            .bind(second)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        let after = get_global_player_score(&pool, user_id).await?.unwrap();
        assert!((after.best_scores[0] - 100.0).abs() < 1e-9);
        assert_eq!(after.enabled_leaderboards, before.enabled_leaderboards);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn min_games_filters_within_active_season(pool: PgPool) -> cja::Result<()> {
        let user_id = user(&pool, "min-games").await?;
        let lb = board(&pool).await?;
        entry(&pool, user(&pool, "rival").await?, lb, 50., 10).await?;
        entry(&pool, user_id, lb, 99.0, 9).await?;
        entry(&pool, user_id, lb, 20.0, 10).await?;
        assert_eq!(
            get_global_player_score(&pool, user_id)
                .await?
                .unwrap()
                .best_scores,
            vec![0.0]
        );
        let unfiltered: Vec<f64> = sqlx::query_scalar(
            "SELECT best_scores FROM global_player_scores(0) WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_one(&pool)
        .await?;
        assert!((unfiltered[0] - 100.0).abs() < 1e-9);
        Ok(())
    }

    type ScoreRow = (Uuid, Vec<f64>, f64, i64);

    async fn results(pool: &PgPool, min: i32) -> cja::Result<Vec<ScoreRow>> {
        let rows: Vec<ScoreRow> = sqlx::query_as(
            "SELECT user_id, best_scores, total_score, enabled_leaderboards
             FROM global_player_scores($1) ORDER BY user_id",
        )
        .bind(min)
        .fetch_all(pool)
        .await?;
        let details: Vec<ScoreRow> = sqlx::query_as(
            "SELECT user_id, best_scores, total_score, enabled_leaderboards
             FROM global_player_score_details($1) ORDER BY user_id",
        )
        .bind(min)
        .fetch_all(pool)
        .await?;
        assert_eq!(rows, details);
        for (_, points, total, _) in &rows {
            assert!((points.iter().sum::<f64>() - total).abs() < 1e-9);
            if points.len() == 1 {
                assert_eq!(points[0], *total);
            }
        }
        Ok(rows)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn worked_fields(pool: PgPool) -> cja::Result<()> {
        let mut count = 0;
        for (case, (raw, med, p90)) in [
            (vec![10., 20., 30., 40., 100.], 30., 76.),
            (vec![0., 50., 60., 70., 80.], 60., 76.),
            (vec![42.], 42., 42.),
            (vec![5.; 3], 5., 5.),
            (vec![10., 20.], 15., 19.),
            (
                vec![0., 1., 2., 3., 4., 5., 5.000000000000001, 7., 8., 9., 10.],
                5.,
                9.,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let lb = league(&pool, &format!("field-{case}")).await?;
            let mut owners = vec![];
            for (i, &s) in raw.iter().enumerate() {
                let id = user(&pool, &format!("owner-{case}-{i}")).await?;
                entry(&pool, id, lb, s, 10).await?;
                owners.push(id);
            }
            count += owners.len();
            let rows = results(&pool, 10).await?;
            assert_eq!(rows.len(), count);
            for (id, s) in owners.iter().zip(raw) {
                let expected = if med == p90 {
                    50.
                } else {
                    0_f64.max(50. + 40. * (s - med) / (p90 - med))
                };
                let helper: f64 = sqlx::query_scalar("SELECT board_spread_score($1,$2,$3)")
                    .bind(s)
                    .bind(med)
                    .bind(p90)
                    .fetch_one(&pool)
                    .await?;
                let (m, p, pts): (f64, f64, f64) = sqlx::query_as(
                    "SELECT med,p90,pts FROM global_board_field(10) WHERE user_id=$1",
                )
                .bind(id)
                .fetch_one(&pool)
                .await?;
                assert!((m - med).abs() < 1e-9 && (p - p90).abs() < 1e-9);
                assert!((helper - expected).abs() < 1e-9 && (pts - expected).abs() < 1e-9);
                assert_eq!(rows.iter().find(|r| r.0 == *id).unwrap().1, vec![pts]);
            }
            if case == 5 {
                let page = get_global_players_paginated(&pool, 0, 100).await?;
                let position = |i: usize| {
                    page.iter()
                        .position(|r| r.score.user_id == owners[i])
                        .unwrap()
                };
                assert!(position(6) < position(5));
                assert_eq!(page[position(9)].score.total_score, 90.);
            }
        }
        assert_eq!(
            sqlx::query_scalar::<_, f64>("SELECT board_spread_score(76,30,76)")
                .fetch_one(&pool)
                .await?,
            90.
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn same_grades_in_different_board_orders_tie(pool: PgPool) -> cja::Result<()> {
        let a = user(&pool, "alice").await?;
        let b = user(&pool, "bob").await?;
        let c = user(&pool, "charlie").await?;
        for (i, ids) in [[a, b, c], [b, c, a], [c, a, b]].into_iter().enumerate() {
            let board = league(&pool, &format!("permutation-{i}")).await?;
            for (owner, raw) in ids.into_iter().zip([1., 2., 9.]) {
                entry(&pool, owner, board, raw, 10).await?;
            }
        }
        let rows = results(&pool, 10).await?;
        assert_eq!(rows.len(), 3);
        assert_ne!(rows[0].1, rows[1].1);
        assert!(rows.iter().all(|row| row.2 == rows[0].2));
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn board_parity(pool: PgPool) -> cja::Result<()> {
        use crate::models::leaderboard::{LeaderboardSort, get_ranked_entries_paginated};
        let lb = league(&pool, "Spread").await?;
        let season = preseason(&pool, lb).await?;
        let mut owners = vec![];
        for s in [10., 20., 30., 40., 100.] {
            let id = user(&pool, &format!("p{s}")).await?;
            let (snake, _) = entry(&pool, id, lb, s, 10).await?;
            sqlx::query("UPDATE battlesnakes SET visibility='private' WHERE battlesnake_id=$1")
                .bind(snake)
                .execute(&pool)
                .await?;
            owners.push(id);
        }
        sqlx::query("UPDATE leaderboard_entries SET display_score=999 WHERE smoothed_score=10")
            .execute(&pool)
            .await?;
        let before = results(&pool, 10).await?;
        entry(&pool, owners[4], lb, 5., 10).await?;
        entry(&pool, user(&pool, "nine").await?, lb, 500., 9).await?;
        for kind in ["disabled", "deleted", "missing"] {
            let snake = snake_for(&pool, user(&pool, kind).await?).await?;
            entry_in_season(&pool, snake, lb, season, 600., 10).await?;
            if kind != "missing" {
                register(&pool, lb, snake, kind == "disabled").await?;
            }
            if kind == "deleted" {
                sqlx::query("UPDATE battlesnakes SET deleted_at=now() WHERE battlesnake_id=$1")
                    .bind(snake)
                    .execute(&pool)
                    .await?;
            }
        }
        assert_eq!(results(&pool, 10).await?, before);
        assert_eq!(results(&pool, 0).await?.len(), 6);
        let page = get_ranked_entries_paginated(&pool, lb, season, 0, 100, LeaderboardSort::Rating)
            .await?;
        assert!(
            page.iter()
                .all(|r| r.owner_login.as_deref() != Some("disabled"))
        );
        let mut seen = std::collections::HashSet::new();
        let best: Vec<_> = page
            .iter()
            .filter(|r| !r.deleted && seen.insert(r.user_id))
            .collect();
        assert_eq!(
            best.iter().map(|r| r.smoothed_score).collect::<Vec<_>>(),
            [100., 40., 30., 20., 10.]
        );
        let median = best[2].smoothed_score;
        let p90 = best[1].smoothed_score + 0.6 * (best[0].smoothed_score - best[1].smoothed_score);
        for r in best {
            let actual = before.iter().find(|row| row.0 == r.user_id).unwrap().2;
            assert!(
                (actual - (50. + 40. * (r.smoothed_score - median) / (p90 - median))).abs() < 1e-9
            );
        }
        let solo = league(&pool, "Solo").await?;
        entry(&pool, owners[3], solo, 42., 10).await?;
        let page = get_global_players_paginated(&pool, 0, 10).await?;
        assert_eq!(page[0].score.user_id, owners[4]);
        let second = &page[1].score;
        assert_eq!(second.user_id, owners[3]);
        assert_eq!(second.unranked_names.len(), 4);
        assert_eq!(
            second.board_labels().take(2).collect::<Vec<_>>(),
            if lb < solo {
                ["Spread 58.7", "Solo 50.0"]
            } else {
                ["Solo 50.0", "Spread 58.7"]
            }
        );
        assert!((second.total_score - 100. - 400. / 46.).abs() < 1e-9);
        Ok(())
    }
}
