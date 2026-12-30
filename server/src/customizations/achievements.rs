//! Code-defined achievements and permanent cosmetic awards.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use arena::design_kit::AssetKind;
use color_eyre::eyre::{Context as _, eyre};
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use sqlx::pool::PoolConnection;
use sqlx::{Connection as _, PgConnection, PgPool, Postgres};
use tokio::sync::Mutex;
use tokio::time::Instant;
use uuid::Uuid;

use super::{Head, Tail};
use crate::customizations::release::Release;
use crate::email::messages::{self, AchievementUnlock, UnlockedItem};
use crate::models::game::GameType;
use crate::notifications::{self, EmailRecipient, NewEmail, NewNotification, NotificationKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Achievement {
    FirstWin,
    SlowAndSteady,
    ConstrictorChamp,
    CrowdPleaser,
    LadderRegular,
}

/// What a count-based achievement counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountSource {
    FinishedLadderGames,
    FinishedLadderWins,
}

impl CountSource {
    /// The `ladder_wins` argument of [`distinct_finished_count`].
    const fn ladder_wins(self) -> bool {
        match self {
            Self::FinishedLadderGames => false,
            Self::FinishedLadderWins => true,
        }
    }
}

/// "This achievement is earned by reaching `target` of something."
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountRule {
    pub target: i64,
    /// Plural label shown after the numbers, e.g. "ladder games".
    pub unit: &'static str,
    pub source: CountSource,
}

#[derive(Debug, Clone)]
pub struct AchievementDef {
    pub name: &'static str,
    pub description: &'static str,
    pub head: Head,
    pub tail: Option<Tail>,
    /// DEV-2119: when this achievement becomes public. `Release::LIVE`
    /// for the original five (all live now); `PRODUCTION` stays live-only
    /// until DEV-2742 ships Season 1 definitions.
    pub release: Release,
    /// The count this achievement is earned by, if any. Drives both the
    /// award check and the progress shown on a locked card.
    pub count: Option<CountRule>,
}

impl Achievement {
    pub const GETTING_STARTED: [Self; 5] = [
        Self::FirstWin,
        Self::CrowdPleaser,
        Self::ConstrictorChamp,
        Self::SlowAndSteady,
        Self::LadderRegular,
    ];

    pub const ALL: [Self; 5] = [
        Self::FirstWin,
        Self::SlowAndSteady,
        Self::ConstrictorChamp,
        Self::CrowdPleaser,
        Self::LadderRegular,
    ];

    /// Stable machine identifier: `achievement_earns.achievement` value and
    /// the `achievement_earned` event's `slug` field. Never rename — it is
    /// the analytics contract.
    pub const fn slug(self) -> &'static str {
        match self {
            Self::FirstWin => "first_win",
            Self::SlowAndSteady => "slow_and_steady",
            Self::ConstrictorChamp => "constrictor_champ",
            Self::CrowdPleaser => "crowd_pleaser",
            Self::LadderRegular => "ladder_regular",
        }
    }

    /// Resolve the achievement a share URL names, or `None` for an
    /// unknown slug.
    pub fn from_slug(slug: &str) -> Option<Self> {
        Achievement::ALL.into_iter().find(|a| a.slug() == slug)
    }

    /// Achievement family for analytics. All current achievements are
    /// Getting Started.
    pub const fn kind(self) -> &'static str {
        match self {
            Self::FirstWin
            | Self::SlowAndSteady
            | Self::ConstrictorChamp
            | Self::CrowdPleaser
            | Self::LadderRegular => "getting_started",
        }
    }

    pub const fn def(self) -> AchievementDef {
        match self {
            Self::FirstWin => AchievementDef {
                name: "First Win",
                description: "Win a finished game with at least 2 snakes.",
                head: Head::Frog,
                tail: None,
                release: Release::LIVE,
                count: None,
            },
            Self::SlowAndSteady => AchievementDef {
                name: "Slow and Steady",
                description: "Play 3,000 ladder games across your snakes (about a week with a snake on every ladder).",
                head: Head::Turtle,
                tail: Some(Tail::Turtle),
                release: Release::LIVE,
                count: Some(CountRule {
                    target: 3_000,
                    unit: "ladder games",
                    source: CountSource::FinishedLadderGames,
                }),
            },
            Self::ConstrictorChamp => AchievementDef {
                name: "Constrictor Champ",
                description: "Win a finished Constrictor game with at least 2 snakes.",
                head: Head::Subway,
                tail: Some(Tail::Subway),
                release: Release::LIVE,
                count: None,
            },
            Self::CrowdPleaser => AchievementDef {
                name: "Crowd Pleaser",
                description: "Win a finished game with at least 4 snakes.",
                head: Head::Monkey,
                tail: Some(Tail::Monkey),
                release: Release::LIVE,
                count: None,
            },
            Self::LadderRegular => AchievementDef {
                name: "Ladder Regular",
                description: "Win 1,000 ladder games across your snakes (about a week for a snake that wins a third of its games).",
                head: Head::Judge,
                tail: Some(Tail::Judge),
                release: Release::LIVE,
                count: Some(CountRule {
                    target: 1_000,
                    unit: "ladder wins",
                    source: CountSource::FinishedLadderWins,
                }),
            },
        }
    }
}

pub fn for_item(kind: &str, slug: &str) -> Option<AchievementDef> {
    Achievement::ALL
        .into_iter()
        .map(Achievement::def)
        .find(|def| {
            (kind == Head::KIND && slug == def.head.slug())
                || (kind == Tail::KIND && def.tail.is_some_and(|tail| slug == tail.slug()))
        })
}

/// The first LIVE achievement rewarding this item — [`for_item`], filtered
/// by release (DEV-2119): a card for a visible item must never print an
/// unreleased achievement's name or rule.
pub fn for_item_live(
    kind: &str,
    slug: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<AchievementDef> {
    Achievement::ALL
        .into_iter()
        .map(Achievement::def)
        .filter(|def| def.release.live(now))
        .find(|def| {
            (kind == Head::KIND && slug == def.head.slug())
                || (kind == Tail::KIND && def.tail.is_some_and(|tail| slug == tail.slug()))
        })
}

/// The achievements this user has earn rows for. Share links key off these,
/// not customization grants: a token or code holder can own the items
/// without ever earning them.
pub async fn earned_slugs(pool: &PgPool, user_id: Uuid) -> cja::Result<HashSet<String>> {
    let rows = sqlx::query!(
        "SELECT achievement FROM achievement_earns WHERE user_id = $1",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to read earned achievements")?;
    Ok(rows.into_iter().map(|row| row.achievement).collect())
}

/// The user's earned achievements for their public profile: newest first,
/// with a stable slug tie-break because grant-dated rows can share an
/// earned_at. Rows whose slug no longer resolves to a defined achievement
/// are skipped, so an unknown value can never break a public page. This is
/// the section's only query — names, art, and descriptions come from the
/// in-process Achievement definitions.
pub async fn earned_for_profile(
    pool: &PgPool,
    user_id: Uuid,
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Vec<(Achievement, chrono::DateTime<chrono::Utc>)>> {
    let rows = sqlx::query!(
        "SELECT achievement, earned_at FROM achievement_earns
         WHERE user_id = $1
         ORDER BY earned_at DESC, achievement",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to read earned achievements")?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            Achievement::from_slug(&row.achievement).map(|achievement| (achievement, row.earned_at))
        })
        // DEV-2119: unreleased achievements have no earns through code
        // paths; this filter is the profile page's share of the gate.
        .filter(|(achievement, _)| achievement.def().release.live(now))
        .collect())
}

/// The game and snake that produced a rule fire, recorded on live earns.
/// `battlesnake_id` is the winning/linked snake's id; the participants
/// query inner-joins `battlesnakes` on the coalesced id, so it is never
/// NULL at runtime. `started_at` is the game's `created_at` — load-bearing
/// for DEV-2119's release gate: a game that started before an item's
/// release never earns it, even if it finishes after.
#[derive(Debug, Clone)]
struct Provenance {
    game_id: Uuid,
    battlesnake_id: Uuid,
    snake_name: String,
    started_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Default, Clone)]
struct WinFlags {
    first: bool,
    constrictor: bool,
    crowd: bool,
    ladder: bool,
    ladder_win: bool,
    /// Filled by the first outright-winning row (the row that flips `first`).
    first_win_provenance: Option<Provenance>,
    /// Filled by the first winning Constrictor row.
    constrictor_provenance: Option<Provenance>,
    /// Filled by the first winning row with >= 4 participants.
    crowd_provenance: Option<Provenance>,
    /// Filled by the first winning row that is ladder-linked.
    ladder_win_provenance: Option<Provenance>,
    /// Filled by the first ladder-linked row, win or loss.
    ladder_provenance: Option<Provenance>,
}

impl WinFlags {
    fn include(
        &mut self,
        placement: Option<i32>,
        first_places: i64,
        participants: i64,
        game_type: &str,
        ladder: bool,
        provenance: Provenance,
    ) {
        self.ladder |= ladder;
        if ladder && self.ladder_provenance.is_none() {
            self.ladder_provenance = Some(provenance.clone());
        }
        // A shared first place is a draw, not a win.
        if placement == Some(1) && first_places == 1 && participants >= 2 {
            if self.first_win_provenance.is_none() {
                self.first_win_provenance = Some(provenance.clone());
            }
            if game_type == GameType::Constrictor.as_str() {
                self.constrictor = true;
                if self.constrictor_provenance.is_none() {
                    self.constrictor_provenance = Some(provenance.clone());
                }
            }
            if participants >= 4 {
                self.crowd = true;
                if self.crowd_provenance.is_none() {
                    self.crowd_provenance = Some(provenance.clone());
                }
            }
            if ladder {
                self.ladder_win = true;
                if self.ladder_win_provenance.is_none() {
                    self.ladder_win_provenance = Some(provenance);
                }
            }
            self.first = true;
        }
    }

    /// Which game/snake earned a given achievement, for live earn records.
    /// A slot is Some exactly when the matching flag is true. For the
    /// count-based rules the attribution is the gate row: the ladder-linked
    /// (or ladder-winning) row, earliest-first under the reconcile ORDER BY.
    fn provenance_for(&self, achievement: Achievement) -> Option<Provenance> {
        match achievement {
            Achievement::FirstWin => self.first_win_provenance.clone(),
            Achievement::ConstrictorChamp => self.constrictor_provenance.clone(),
            Achievement::CrowdPleaser => self.crowd_provenance.clone(),
            Achievement::SlowAndSteady => self.ladder_provenance.clone(),
            Achievement::LadderRegular => self.ladder_win_provenance.clone(),
        }
    }
}

#[derive(Default)]
struct AwardResult {
    inserted: u64,
    newly_earned: Vec<EarnedAchievement>,
    /// Live earns recorded in this call, for post-commit Eyes events.
    /// Stays empty when earn recording failed (the failure was logged;
    /// the grants stand).
    earned_events: Vec<EarnedEvent>,
    /// Whether this call's earn rows were committed. False only when the
    /// earn savepoint rolled back: the grants stand, but no share page
    /// exists for the unlocks, so the notification must not link one
    /// (DEV-2869 — it falls back to the achievements page instead).
    earns_recorded: bool,
}

/// A live earn recorded with provenance; drives the Eyes event.
#[derive(Debug, Clone)]
struct EarnedEvent {
    achievement: Achievement,
    first: bool,
    provenance: Provenance,
}

struct EarnedAchievement {
    achievement: Achievement,
    head_granted: bool,
    tail_granted: bool,
}

pub(crate) fn achievement_unlock(
    achievement: Achievement,
    head_granted: bool,
    tail_granted: bool,
) -> cja::Result<AchievementUnlock> {
    let def = achievement.def();
    let head = if head_granted {
        let slug = def.head.slug();
        Some(UnlockedItem {
            display_name: def.head.def().display_name.to_string(),
            slug: slug.to_string(),
            png_url: crate::routes::og::customization_png_url(AssetKind::Head, slug)
                .ok_or_else(|| eyre!("Missing head PNG for {}: {slug}", def.name))
                .wrap_err_with(|| format!("Failed to render {} head", def.name))?,
        })
    } else {
        None
    };
    let tail = if tail_granted {
        let item = def
            .tail
            .ok_or_else(|| eyre!("Missing tail for {}", def.name))?;
        let slug = item.slug();
        Some(UnlockedItem {
            display_name: item.def().display_name.to_string(),
            slug: slug.to_string(),
            png_url: crate::routes::og::customization_png_url(AssetKind::Tail, slug)
                .ok_or_else(|| eyre!("Missing tail PNG for {}: {slug}", def.name))
                .wrap_err_with(|| format!("Failed to render {} tail", def.name))?,
        })
    } else {
        None
    };
    Ok(AchievementUnlock {
        name: def.name.to_string(),
        head,
        tail,
    })
}

async fn historical_win(
    conn: &mut PgConnection,
    user_id: Uuid,
    min_participants: i64,
    constrictor: bool,
) -> cja::Result<bool> {
    let value = sqlx::query_scalar!(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM (
                SELECT gb.game_id FROM battlesnakes bs
                JOIN game_battlesnakes gb ON gb.battlesnake_id = bs.battlesnake_id
                WHERE bs.user_id = $1 AND gb.placement = 1
                UNION ALL
                SELECT gb.game_id FROM battlesnakes bs
                JOIN leaderboard_entries le ON le.battlesnake_id = bs.battlesnake_id
                JOIN game_battlesnakes gb ON gb.leaderboard_entry_id = le.leaderboard_entry_id
                WHERE bs.user_id = $1 AND gb.battlesnake_id IS NULL AND gb.placement = 1
            ) owned
            JOIN games g ON g.game_id = owned.game_id
            WHERE g.status = 'finished'
              AND (NOT $3::bool OR g.game_type = $4)
              -- A shared first place is a draw, not a win.
              AND (SELECT COUNT(*) >= $2 AND COUNT(*) FILTER (WHERE peer.placement = 1) = 1
                   FROM game_battlesnakes peer WHERE peer.game_id = owned.game_id)
            LIMIT 1
        ) AS "exists!"
        "#,
        user_id,
        min_participants,
        constrictor,
        GameType::Constrictor.as_str(),
    )
    .fetch_one(conn)
    .await
    .wrap_err("Failed to check historical achievement win")?;
    Ok(value)
}

async fn distinct_candidate_count(
    conn: &mut PgConnection,
    user_id: Uuid,
    cap: i64,
    ladder_wins: bool,
) -> cja::Result<i64> {
    let count = sqlx::query_scalar!(
        r#"
        SELECT COUNT(*)::bigint AS "count!" FROM (
            SELECT game_id FROM (
                SELECT DISTINCT owned.game_id FROM (
                    SELECT gb.game_id FROM battlesnakes bs
                    JOIN game_battlesnakes gb ON gb.battlesnake_id = bs.battlesnake_id
                    WHERE bs.user_id = $1 AND gb.leaderboard_entry_id IS NOT NULL
                      AND (NOT $3::bool OR gb.placement = 1)
                    UNION ALL
                    SELECT gb.game_id FROM battlesnakes bs
                    JOIN leaderboard_entries le ON le.battlesnake_id = bs.battlesnake_id
                    JOIN game_battlesnakes gb ON gb.leaderboard_entry_id = le.leaderboard_entry_id
                    WHERE bs.user_id = $1 AND gb.battlesnake_id IS NULL
                      AND (NOT $3::bool OR gb.placement = 1)
                ) owned
            ) distinct_games
            LIMIT $2
        ) candidates
        "#,
        user_id,
        cap,
        ladder_wins,
    )
    .fetch_one(conn)
    .await
    .wrap_err("Failed to count achievement ladder candidates")?;
    Ok(count)
}

async fn distinct_finished_count(
    conn: &mut PgConnection,
    user_id: Uuid,
    cap: i64,
    ladder_wins: bool,
) -> cja::Result<i64> {
    // Deduplicate via the per-snake/per-entry indexes. The indexed set of
    // non-finished games is small; subtracting it avoids thousands of cold
    // games_pkey lookups for an owner near the threshold. Both achievements
    // require the owner's own ladder participant row.
    let count = sqlx::query_scalar!(
        r#"
        WITH distinct_games AS MATERIALIZED (
            SELECT DISTINCT owned.game_id FROM (
                -- ANY(ARRAY(...)) probes the per-snake index; a plain join
                -- can make the planner walk that whole index instead.
                SELECT gb.game_id FROM game_battlesnakes gb
                WHERE gb.battlesnake_id = ANY(ARRAY(
                        SELECT battlesnake_id FROM battlesnakes WHERE user_id = $1))
                  AND gb.leaderboard_entry_id IS NOT NULL
                  AND (NOT $3::bool OR gb.placement = 1)
                UNION ALL
                SELECT gb.game_id FROM battlesnakes bs
                JOIN leaderboard_entries le ON le.battlesnake_id = bs.battlesnake_id
                JOIN game_battlesnakes gb ON gb.leaderboard_entry_id = le.leaderboard_entry_id
                WHERE bs.user_id = $1 AND gb.battlesnake_id IS NULL
                  AND (NOT $3::bool OR gb.placement = 1)
            ) owned
        ), nonfinished AS MATERIALIZED (
            -- status is NOT NULL; two ranges use games_status_idx instead of
            -- scanning the 5M-row games table for status <> 'finished'.
            SELECT game_id FROM games
            WHERE status < 'finished' OR status > 'finished'
        ), finished_games AS MATERIALIZED (
            SELECT d.game_id, row_number() OVER () AS n FROM distinct_games d
            LEFT JOIN nonfinished nf ON nf.game_id = d.game_id
            WHERE nf.game_id IS NULL
        )
        SELECT COUNT(*)::bigint AS "count!" FROM (
            SELECT fg.game_id FROM finished_games fg WHERE NOT $3::bool
            UNION ALL
            -- Batched peer lookups, after the status check, let Postgres
            -- prefetch pages. A shared first place is a draw, not a win.
            -- The second batch runs only if the first falls short of the
            -- cap, so a huge winner's peers are not all read.
            (SELECT peer.game_id FROM game_battlesnakes peer
             WHERE $3::bool
               AND peer.game_id = ANY(ARRAY(
                       SELECT game_id FROM finished_games WHERE n <= 2 * $2::bigint))
             GROUP BY peer.game_id
             HAVING COUNT(*) >= 2 AND COUNT(*) FILTER (WHERE peer.placement = 1) = 1)
            UNION ALL
            (SELECT peer.game_id FROM game_battlesnakes peer
             WHERE $3::bool
               AND peer.game_id = ANY(ARRAY(
                       SELECT game_id FROM finished_games WHERE n > 2 * $2::bigint))
             GROUP BY peer.game_id
             HAVING COUNT(*) >= 2 AND COUNT(*) FILTER (WHERE peer.placement = 1) = 1)
            LIMIT $2
        ) qualifying
        "#,
        user_id,
        cap,
        ladder_wins,
    )
    .fetch_one(conn)
    .await
    .wrap_err("Failed to count finished achievement games")?;
    Ok(count)
}

/// One row of the pre-call grant snapshot: what the user already owns,
/// how each item was obtained, and when.
struct ExistingGrant {
    customization_type: String,
    slug: String,
    source: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

/// Insert a live earn record with game/snake/turn provenance. `earned_at`
/// is the game's finished_at (COALESCE covers fixtures with NULL
/// finished_at). Returns `(achievement_earn_id, first)` when this call
/// created the row.
async fn record_live_earn(
    conn: &mut PgConnection,
    user_id: Uuid,
    achievement: Achievement,
    provenance: Provenance,
) -> cja::Result<Option<(Uuid, bool)>> {
    let earn_id = sqlx::query!(
        r#"INSERT INTO achievement_earns
               (user_id, achievement, battlesnake_id, game_id, turn_number, live, earned_at)
           VALUES ($1, $2, $3, $4,
                   (SELECT MAX(turn_number) FROM turns WHERE game_id = $4),
                   TRUE,
                   COALESCE((SELECT finished_at FROM games WHERE game_id = $4), NOW()))
           ON CONFLICT (user_id, achievement) DO NOTHING
           RETURNING achievement_earn_id"#,
        user_id,
        achievement.slug(),
        provenance.battlesnake_id,
        provenance.game_id,
    )
    .fetch_optional(&mut *conn)
    .await
    .wrap_err("Failed to insert live achievement earn")?
    .map(|row| row.achievement_earn_id);
    let Some(earn_id) = earn_id else {
        return Ok(None);
    };
    let first = sqlx::query_scalar!(
        r#"SELECT NOT EXISTS (
               SELECT 1 FROM achievement_earns
               WHERE achievement = $1 AND achievement_earn_id <> $2
           ) AS "first!""#,
        achievement.slug(),
        earn_id,
    )
    .fetch_one(&mut *conn)
    .await
    .wrap_err("Failed to check first achievement earner")?;
    Ok(Some((earn_id, first)))
}

/// Insert a non-live earn record dated from a grant (or from now for a
/// fresh historical award). Never emits an event.
async fn record_grant_earn(
    conn: &mut PgConnection,
    user_id: Uuid,
    achievement: Achievement,
    earned_at: chrono::DateTime<chrono::Utc>,
) -> cja::Result<()> {
    sqlx::query!(
        r#"INSERT INTO achievement_earns (user_id, achievement, earned_at, live)
           VALUES ($1, $2, $3, FALSE)
           ON CONFLICT (user_id, achievement) DO NOTHING"#,
        user_id,
        achievement.slug(),
        earned_at,
    )
    .execute(&mut *conn)
    .await
    .wrap_err("Failed to insert grant-dated achievement earn")?;
    Ok(())
}

/// The distinct-game thresholds for the two count-based rules, shared by
/// the normal evaluation and the live re-verification for both-item owners.
async fn count_rule_satisfied(
    conn: &mut PgConnection,
    user_id: Uuid,
    achievement: Achievement,
) -> cja::Result<bool> {
    // DEV-2119: fail closed. The shared count machinery counts unfiltered
    // history; a scheduled count rule must ship its own release-filtered
    // query (DEV-2742 handoff). Until then it simply never fires.
    if achievement.def().release.is_scheduled() {
        return Ok(false);
    }
    let Some(rule) = achievement.def().count else {
        return Ok(false);
    };
    let (cap, wins) = (rule.target, rule.source.ladder_wins());
    Ok(
        distinct_candidate_count(&mut *conn, user_id, cap, wins).await? >= cap
            && distinct_finished_count(&mut *conn, user_id, cap, wins).await? >= cap,
    )
}

/// Total database time the achievements page may spend on progress counts.
pub const PROGRESS_DB_BUDGET: Duration = Duration::from_millis(250);

/// `statement_timeout` has millisecond precision and reads 0 as "no limit",
/// so a count with less time than this left is not started.
const MIN_COUNT_TIME: Duration = Duration::from_millis(1);

/// The player's current count for each locked, count-based achievement.
/// Production passes [`ProgressCounter::count`] as `count`.
///
/// Returns a map rather than a `Result`: a count that fails or runs out of
/// time is logged and left out, and can never fail the page.
///
/// Guests, unlocked achievements, achievements without a count rule and
/// scheduled achievements never reach `count`. Scheduled ones stay out even
/// after release, because the shared count includes games from before it
/// (see [`count_rule_satisfied`]).
///
/// Each count gets an equal share of the time left, passed to `count` as a
/// deadline, and the next count starts when it finishes or its share ends.
/// So unused time rolls forward, and a slow count can't use up the time of
/// the next one. A late result is still shown if it arrives within `budget`.
pub(crate) async fn collect_progress_counts<Fut>(
    user_id: Option<Uuid>,
    unlocked: impl Fn(Achievement) -> bool,
    // Production passes `def_release`: `achievement.def().release`, which `achievement_progress` also checks.
    releases: impl Fn(Achievement) -> Release,
    budget: Duration,
    count: impl Fn(Uuid, CountRule, Instant) -> Fut,
) -> HashMap<Achievement, i64>
where
    Fut: Future<Output = cja::Result<i64>>,
{
    let mut counts = HashMap::new();
    let Some(user_id) = user_id else {
        return counts;
    };
    let due: Vec<(Achievement, CountRule)> = Achievement::ALL
        .into_iter()
        .filter(|achievement| !unlocked(*achievement) && !releases(*achievement).is_scheduled())
        .filter_map(|achievement| Some((achievement, achievement.def().count?)))
        .collect();
    let page_deadline = Instant::now() + budget;
    let mut still_to_run = u32::try_from(due.len()).unwrap_or(u32::MAX);
    let mut running = FuturesUnordered::new();
    let mut unanswered: Vec<Achievement> = Vec::new();
    for (achievement, rule) in due {
        let now = Instant::now();
        let time_left = page_deadline.saturating_duration_since(now);
        let share = time_left / still_to_run;
        still_to_run -= 1;
        if time_left < MIN_COUNT_TIME {
            tracing::warn!(
                achievement = achievement.slug(),
                "Skipped achievement progress count: page budget spent"
            );
            continue;
        }
        let deadline = now + share;
        let result = count(user_id, rule, deadline);
        running.push(async move { (achievement, result.await) });
        unanswered.push(achievement);
        // The last count's share ends at `page_deadline`, so its turn also
        // waits for any earlier count that is still running.
        while let Ok(Some((finished, result))) =
            tokio::time::timeout_at(deadline, running.next()).await
        {
            unanswered.retain(|achievement| *achievement != finished);
            match result {
                Ok(current) => {
                    counts.insert(finished, current);
                }
                Err(error) => {
                    tracing::error!(
                        ?error,
                        achievement = finished.slug(),
                        "Failed to count achievement progress"
                    );
                }
            }
        }
    }
    for achievement in unanswered {
        tracing::error!(
            achievement = achievement.slug(),
            "Failed to count achievement progress: page budget spent before it answered"
        );
    }
    counts
}

/// Runs a page's progress counts against the database.
///
/// Every round trip from the app to the database costs far more than a
/// typical count, so the counts share one connection and send as few
/// messages as they can.
pub(crate) struct ProgressCounter<'p> {
    pool: &'p PgPool,
    /// The connection of a count that succeeded, kept for the next one.
    idle: Mutex<Option<PoolConnection<Postgres>>>,
}

impl<'p> ProgressCounter<'p> {
    pub(crate) fn new(pool: &'p PgPool) -> Self {
        Self {
            pool,
            idle: Mutex::new(None),
        }
    }

    /// One count in its own transaction, so a failure can't poison the next
    /// count.
    ///
    /// `deadline` limits the count's time on the server. It can't limit how
    /// long the caller waits: `statement_timeout` starts when a statement
    /// reaches the server, and again for each statement, so its error can
    /// arrive several round trips late. [`collect_progress_counts`] limits
    /// the wait. If it drops this future, the pool finishes with the
    /// connection in the background, and the server still stops the query.
    pub(crate) async fn count(
        &self,
        user_id: Uuid,
        rule: CountRule,
        deadline: Instant,
    ) -> cja::Result<i64> {
        // Taken in its own statement: holding the lock through the count
        // would make the next count wait for this one.
        let kept = self.idle.lock().await.take();
        // `try_acquire` skips the round trip `acquire` spends checking the
        // connection. A dead one fails this count, like any other error.
        let mut conn = match kept.or_else(|| self.pool.try_acquire()) {
            Some(conn) => conn,
            None => self
                .pool
                .acquire()
                .await
                .wrap_err("Failed to acquire a progress count connection")?,
        };
        // Measured after `acquire`, which may have used most of the time.
        let time_left = deadline.saturating_duration_since(Instant::now());
        if time_left < MIN_COUNT_TIME {
            return Err(eyre!("No time left to run the progress count"));
        }
        // One message, so the timeout costs no round trip of its own.
        let begin = format!(
            "BEGIN; SET LOCAL statement_timeout = '{}ms'",
            time_left.as_millis()
        );
        let mut tx = conn
            .begin_with(sqlx::AssertSqlSafe(begin))
            .await
            .wrap_err("Failed to begin the progress count transaction")?;
        let current =
            distinct_finished_count(&mut tx, user_id, rule.target, rule.source.ladder_wins())
                .await
                .wrap_err("Failed to run the progress count")?;
        // Dropping queues the rollback. It goes out with the next count or
        // when the connection returns to the pool, so the page never waits.
        drop(tx);
        // Kept only on success: a failed count's connection may be broken.
        *self.idle.lock().await = Some(conn);
        Ok(current)
    }
}

/// What a live call can verify for a user who already owns both items and
/// has no achievement-source grant. Win-family rules are proven by the
/// provenance slots themselves (each slot fills exactly when its flag
/// flips true). Count-based rules re-run the distinct-count queries under
/// the same flag gates the normal evaluation uses. Backfill callers
/// (live = None) verify nothing: a fully-held other-source set records
/// nothing from backfill.
async fn verified_live_provenance(
    conn: &mut PgConnection,
    user_id: Uuid,
    achievement: Achievement,
    live: Option<&WinFlags>,
) -> cja::Result<Option<Provenance>> {
    let Some(flags) = live else {
        return Ok(None);
    };
    match achievement {
        Achievement::FirstWin | Achievement::ConstrictorChamp | Achievement::CrowdPleaser => {
            Ok(flags.provenance_for(achievement))
        }
        Achievement::SlowAndSteady => Ok(if !flags.ladder {
            None
        } else {
            count_rule_satisfied(&mut *conn, user_id, achievement)
                .await?
                .then(|| flags.ladder_provenance.clone())
                .flatten()
        }),
        Achievement::LadderRegular => Ok(if !flags.ladder_win {
            None
        } else {
            count_rule_satisfied(&mut *conn, user_id, achievement)
                .await?
                .then(|| flags.ladder_win_provenance.clone())
                .flatten()
        }),
    }
}

/// The production release lookup: each achievement's code-defined
/// schedule. A parameter so tests can schedule a live-enum achievement
/// (e.g. CrowdPleaser) without `#[cfg(test)]` variants.
pub fn def_release(achievement: Achievement) -> Release {
    achievement.def().release
}

/// DEV-2119's generic release gate, shared by [`award_owner`] and
/// [`record_earns`]: whether this call may award or record `achievement`.
/// Backfill (`live == None`) never touches scheduled achievements —
/// "new achievements get no historical backfill" holds by construction.
/// Live calls require the achievement's provenance game to have STARTED
/// at/after release; an EMPTY provenance slot fails closed for scheduled
/// achievements. [`WinFlags::provenance_for`] slots are `Some` exactly
/// when the rule's flag gate passed, so this covers win- and count-family
/// fires and the both-items-held verification path alike.
fn released_for_call(
    releases: &impl Fn(Achievement) -> Release,
    live: Option<&WinFlags>,
    achievement: Achievement,
) -> bool {
    let release = releases(achievement);
    match live {
        None => !release.is_scheduled(),
        Some(flags) => match flags.provenance_for(achievement) {
            Some(provenance) => release.earnable_by(provenance.started_at),
            None => !release.is_scheduled(),
        },
    }
}

async fn award_owner<F: Fn(Achievement) -> Release>(
    conn: &mut PgConnection,
    user_id: Uuid,
    live: Option<WinFlags>,
    releases: F,
) -> cja::Result<AwardResult> {
    let existing = sqlx::query_as!(
        ExistingGrant,
        "SELECT customization_type, slug, source, created_at FROM customization_grants WHERE user_id = $1",
        user_id,
    )
    .fetch_all(&mut *conn)
    .await
    .wrap_err("Failed to read achievement ownership")?;
    let owned: HashSet<(String, String)> = existing
        .iter()
        .map(|grant| (grant.customization_type.clone(), grant.slug.clone()))
        .collect();
    let mut result = AwardResult::default();
    let mut fired: Vec<Achievement> = Vec::new();
    for achievement in Achievement::ALL {
        let def = achievement.def();
        // DEV-2119: the generic release gate — ahead of the rule match so
        // every current and future variant inherits it (see
        // [`released_for_call`]).
        if !released_for_call(&releases, live.as_ref(), achievement) {
            continue;
        }
        let head_owned = owned.contains(&(Head::KIND.to_string(), def.head.slug().to_string()));
        let tail_owned = def
            .tail
            .is_none_or(|tail| owned.contains(&(Tail::KIND.to_string(), tail.slug().to_string())));
        if head_owned && tail_owned {
            continue;
        }
        let earned = match achievement {
            Achievement::FirstWin => match live.as_ref() {
                Some(flags) => flags.first,
                None => historical_win(&mut *conn, user_id, 2, false).await?,
            },
            Achievement::ConstrictorChamp => match live.as_ref() {
                Some(flags) => flags.constrictor,
                None => historical_win(&mut *conn, user_id, 2, true).await?,
            },
            Achievement::CrowdPleaser => match live.as_ref() {
                Some(flags) => flags.crowd,
                None => historical_win(&mut *conn, user_id, 4, false).await?,
            },
            Achievement::SlowAndSteady => {
                if !live.as_ref().is_none_or(|flags| flags.ladder) {
                    false
                } else {
                    count_rule_satisfied(&mut *conn, user_id, achievement).await?
                }
            }
            Achievement::LadderRegular => {
                if !live.as_ref().is_none_or(|flags| flags.ladder_win) {
                    false
                } else {
                    count_rule_satisfied(&mut *conn, user_id, achievement).await?
                }
            }
        };
        if !earned {
            continue;
        }
        fired.push(achievement);
        let mut head_granted = false;
        let mut tail_granted = false;
        for (kind, slug, held) in [
            (Head::KIND, def.head.slug(), head_owned),
            (Tail::KIND, def.tail.map_or("", Tail::slug), tail_owned),
        ] {
            if held || slug.is_empty() {
                continue;
            }
            let rows = sqlx::query!(
                "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'achievement') ON CONFLICT (user_id, customization_type, slug) DO NOTHING",
                user_id, kind, slug,
            ).execute(&mut *conn).await.wrap_err("Failed to insert achievement grant")?.rows_affected();
            result.inserted += rows;
            if rows > 0 {
                if kind == Head::KIND {
                    head_granted = true;
                } else {
                    tail_granted = true;
                }
            }
        }
        if head_granted || tail_granted {
            result.newly_earned.push(EarnedAchievement {
                achievement,
                head_granted,
                tail_granted,
            });
        }
    }
    // Recording must never cost a grant: a failed statement would abort the
    // shared award transaction, so all earn work runs in its own savepoint.
    // sqlx::Connection::begin on a connection already inside a transaction
    // issues SAVEPOINT; commit releases it, rollback restores it.
    let mut savepoint = conn
        .begin()
        .await
        .wrap_err("Failed to open earn savepoint")?;
    match record_earns(
        &mut savepoint,
        user_id,
        &existing,
        live.as_ref(),
        &fired,
        &releases,
    )
    .await
    {
        Ok(events) => {
            savepoint
                .commit()
                .await
                .wrap_err("Failed to release earn savepoint")?;
            result.earned_events = events;
            result.earns_recorded = true;
        }
        Err(error) => {
            savepoint
                .rollback()
                .await
                .wrap_err("Failed to roll back earn savepoint")?;
            tracing::error!(
                user_id = %user_id,
                error = %format!("{error:#}"),
                "Failed to record achievement earns"
            );
        }
    }
    Ok(result)
}

/// Record earns for one owner inside the caller's savepoint. Exactly two
/// facts create a row: a pre-call achievement-source grant (grant-dated,
/// non-live) or a rule fire in this call (live with provenance on a live
/// call, now-dated non-live on the backfill path). A both-items owner
/// with no achievement-source grant gets a row only when a live call can
/// verify the rule right now. Returns the live earns for post-commit
/// events.
async fn record_earns<F: Fn(Achievement) -> Release>(
    conn: &mut PgConnection,
    user_id: Uuid,
    existing: &[ExistingGrant],
    live: Option<&WinFlags>,
    fired: &[Achievement],
    releases: &F,
) -> cja::Result<Vec<EarnedEvent>> {
    let mut events = Vec::new();
    let already_earned: HashSet<String> = sqlx::query!(
        "SELECT achievement FROM achievement_earns WHERE user_id = $1",
        user_id,
    )
    .fetch_all(&mut *conn)
    .await
    .wrap_err("Failed to read earned achievements")?
    .into_iter()
    .map(|row| row.achievement)
    .collect();
    for achievement in Achievement::ALL {
        if already_earned.contains(achievement.slug()) {
            continue;
        }
        // DEV-2119: same gate as [`award_owner`] — covers the both-items-held
        // verification branch ([`verified_live_provenance`]) that the fire
        // gate never sees; achievement-source grants cannot exist for
        // unreleased defs.
        if !released_for_call(releases, live, achievement) {
            continue;
        }
        let def = achievement.def();
        // An achievement-source grant proves a past rule fire — for
        // partial holders (head-only) as well as full ones. Date the
        // record from the earliest such grant without re-running the rule.
        let ach_source_earned_at = existing
            .iter()
            .filter(|grant| {
                grant.source == "achievement"
                    && ((grant.customization_type == Head::KIND && grant.slug == def.head.slug())
                        || def.tail.is_some_and(|tail| {
                            grant.customization_type == Tail::KIND && grant.slug == tail.slug()
                        }))
            })
            .map(|grant| grant.created_at)
            .min();
        if let Some(earned_at) = ach_source_earned_at {
            record_grant_earn(&mut *conn, user_id, achievement, earned_at).await?;
            continue;
        }
        if fired.contains(&achievement) {
            match live.and_then(|flags| flags.provenance_for(achievement)) {
                Some(provenance) => {
                    if let Some((_earn_id, first)) =
                        record_live_earn(&mut *conn, user_id, achievement, provenance.clone())
                            .await?
                    {
                        events.push(EarnedEvent {
                            achievement,
                            first,
                            provenance,
                        });
                    }
                }
                None => {
                    // Fresh historical award (backfill path; a live fire
                    // always has provenance). The grants were created in
                    // this transaction, so NOW() is their created_at —
                    // including a partial other-source holder whose rule
                    // fired over history: the fresh achievement-source
                    // grant is the earn proof, and the job-top statement
                    // would write this same row on the next tick anyway.
                    record_grant_earn(&mut *conn, user_id, achievement, chrono::Utc::now()).await?;
                }
            }
            continue;
        }
        // Both items held from other sources: ownership alone must not
        // create a record, but a live call may verify the rule right now.
        // Backfill verifies nothing here.
        let head_owned = existing
            .iter()
            .any(|grant| grant.customization_type == Head::KIND && grant.slug == def.head.slug());
        let tail_owned = def.tail.is_none_or(|tail| {
            existing
                .iter()
                .any(|grant| grant.customization_type == Tail::KIND && grant.slug == tail.slug())
        });
        if head_owned
            && tail_owned
            && let Some(provenance) =
                verified_live_provenance(&mut *conn, user_id, achievement, live).await?
            && let Some((_earn_id, first)) =
                record_live_earn(&mut *conn, user_id, achievement, provenance.clone()).await?
        {
            events.push(EarnedEvent {
                achievement,
                first,
                provenance,
            });
        }
    }
    Ok(events)
}

/// Emit the product event for a live earn. Called only after the award
/// transaction commits, so a rolled-back award never emits. Non-live
/// (backfill/grant-dated) records never emit.
fn emit_earned_event(user_id: Uuid, event: &EarnedEvent) {
    cja::product_event!(
        name: "achievement_earned",
        user_id: Some(&user_id),
        message: "Achievement earned",
        properties: {
            slug = event.achievement.slug(),
            kind = event.achievement.kind(),
            live = true,
            first = event.first,
            game_id = %event.provenance.game_id,
            battlesnake_id = %event.provenance.battlesnake_id,
            snake_name = %event.provenance.snake_name,
        }
    );
}

pub async fn award_for_game<F: Fn(Achievement) -> Release>(
    pool: &PgPool,
    game_id: Uuid,
    base_url: &str,
    releases: F,
) -> cja::Result<u64> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin achievement award")?;
    let game = sqlx::query!(
        r#"SELECT status, game_type, created_at AS "started_at!" FROM games WHERE game_id = $1"#,
        game_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to read achievement game")?;
    let Some(game) = game.filter(|game| game.status == "finished") else {
        return Ok(0);
    };
    let rows = sqlx::query!(
        r#"SELECT bs.user_id, bs.name AS snake_name, gb.placement, gb.leaderboard_entry_id,
                  COALESCE(gb.battlesnake_id, le.battlesnake_id) AS "snake_id!"
           FROM game_battlesnakes gb
           LEFT JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
           JOIN battlesnakes bs ON bs.battlesnake_id = COALESCE(gb.battlesnake_id, le.battlesnake_id)
           WHERE gb.game_id = $1"#,
        game_id,
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to read achievement participants")?;
    let participants = rows.len() as i64;
    let first_places = rows.iter().filter(|row| row.placement == Some(1)).count() as i64;
    let mut owners = BTreeMap::<Uuid, WinFlags>::new();
    for row in rows {
        owners.entry(row.user_id).or_default().include(
            row.placement,
            first_places,
            participants,
            &game.game_type,
            row.leaderboard_entry_id.is_some(),
            Provenance {
                game_id,
                battlesnake_id: row.snake_id,
                snake_name: row.snake_name,
                started_at: game.started_at,
            },
        );
    }
    let mut inserted = 0;
    let mut receipts = Vec::new();
    let mut earned_events: Vec<(Uuid, EarnedEvent)> = Vec::new();
    for (owner, flags) in owners {
        let awarded = award_owner(&mut tx, owner, Some(flags), &releases).await?;
        inserted += awarded.inserted;
        earned_events.extend(
            awarded
                .earned_events
                .into_iter()
                .map(|event| (owner, event)),
        );
        if awarded.newly_earned.is_empty() {
            continue;
        }
        let unlocks = awarded
            .newly_earned
            .iter()
            .map(|item| achievement_unlock(item.achievement, item.head_granted, item.tail_granted))
            .collect::<cja::Result<Vec<_>>>()?;
        let body = unlocks
            .iter()
            .map(|unlock| {
                let items = [("head", &unlock.head), ("tail", &unlock.tail)]
                    .into_iter()
                    .filter_map(|(kind, item)| {
                        item.as_ref().map(|item| format!("{kind} {}", item.slug))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}: {items}", unlock.name)
            })
            .collect::<Vec<_>>()
            .join("\n");
        let achievements_url = format!(
            "{}/customizations/achievements",
            base_url.trim_end_matches('/')
        );
        // DEV-2869: link the notification to the share page of its FIRST
        // unlock (the body's first line); the email's Share-it button
        // carries the same page as an absolute URL. Option-shaped so no
        // indexing can panic even if the empty-guard above ever moves.
        // Review r2: only when this call's earn rows committed — a
        // recording failure keeps the grant and this notification but
        // leaves the share page 404, so those rows keep the achievements
        // page every pre-DEV-2869 reward notification linked (and the
        // email keeps its pre-DEV-2869 shape: no Share-it action).
        let share_path = if awarded.earns_recorded {
            awarded.newly_earned.first().map(|unlock| {
                crate::routes::achievements::achievement_share_page_path(
                    unlock.achievement.slug(),
                    owner,
                )
            })
        } else {
            None
        };
        let share_url = share_path
            .as_deref()
            .map(|path| format!("{}{}", base_url.trim_end_matches('/'), path));
        let content =
            messages::achievement_earned(&unlocks, &achievements_url, share_url.as_deref());
        receipts.push(
            notifications::record_in_tx(
                &mut tx,
                NewNotification {
                    user_id: owner,
                    kind: NotificationKind::AchievementEarned,
                    title: content.subject.clone(),
                    body,
                    link: Some(
                        share_path
                            .unwrap_or_else(|| notifications::LEGACY_ACHIEVEMENT_LINK.to_string()),
                    ),
                    email: Some(NewEmail {
                        subject: Some(content.subject),
                        text: Some(content.text),
                        html_body: Some(content.html_body),
                        recipient: EmailRecipient::User,
                        claim_imported_account_id: None,
                        notification_email_request_id: None,
                        recovery_user_id: None,
                    }),
                },
            )
            .await?,
        );
    }
    tx.commit()
        .await
        .wrap_err("Failed to commit achievement award")?;
    for receipt in receipts {
        receipt.log_enqueued();
    }
    for (owner, event) in earned_events {
        emit_earned_event(owner, &event);
    }
    Ok(inserted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillPage {
    pub inserted: u64,
    pub processed: usize,
    pub complete: bool,
}

pub async fn backfill_achievement_page<F: Fn(Achievement) -> Release>(
    pool: &PgPool,
    releases: F,
) -> cja::Result<BackfillPage> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin achievement backfill")?;
    sqlx::query!("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to set achievement backfill lock timeout")?;
    sqlx::query!("SET LOCAL statement_timeout = '60s'")
        .execute(&mut *tx)
        .await
        .wrap_err("Failed to set achievement backfill statement timeout")?;
    let cursor = sqlx::query!(
        "SELECT after_user_id, completed_at FROM achievement_backfill_cursor WHERE singleton = TRUE FOR UPDATE SKIP LOCKED"
    ).fetch_optional(&mut *tx).await.wrap_err("Failed to lock achievement cursor")?;
    let Some(cursor) = cursor else {
        let exists = sqlx::query_scalar!("SELECT EXISTS(SELECT 1 FROM achievement_backfill_cursor WHERE singleton = TRUE) AS \"exists!\"")
            .fetch_one(&mut *tx).await.wrap_err("Failed to check achievement cursor existence")?;
        if !exists {
            color_eyre::eyre::bail!("Achievement backfill cursor is missing");
        }
        return Ok(BackfillPage {
            inserted: 0,
            processed: 0,
            complete: false,
        });
    };
    if cursor.completed_at.is_some() {
        tx.commit()
            .await
            .wrap_err("Failed to commit completed achievement backfill")?;
        return Ok(BackfillPage {
            inserted: 0,
            processed: 0,
            complete: true,
        });
    }
    let users = sqlx::query!(
        "SELECT user_id FROM users WHERE ($1::uuid IS NULL OR user_id > $1) ORDER BY user_id LIMIT 26",
        cursor.after_user_id,
    ).fetch_all(&mut *tx).await.wrap_err("Failed to page achievement users")?;
    let complete = users.len() <= 25;
    let processed = users.len().min(25);
    let mut inserted = 0;
    for user in users.iter().take(25) {
        inserted += award_owner(&mut tx, user.user_id, None, &releases)
            .await?
            .inserted;
    }
    let last = users
        .get(processed.saturating_sub(1))
        .map(|user| user.user_id)
        .or(cursor.after_user_id);
    sqlx::query!(
        "UPDATE achievement_backfill_cursor SET after_user_id = $1, completed_at = CASE WHEN $2 THEN NOW() ELSE NULL END WHERE singleton = TRUE",
        last, complete,
    ).execute(&mut *tx).await.wrap_err("Failed to advance achievement cursor")?;
    tx.commit()
        .await
        .wrap_err("Failed to commit achievement backfill page")?;
    Ok(BackfillPage {
        inserted,
        processed,
        complete,
    })
}

/// Grant-dated earn records for every user holding an achievement-source
/// grant — full or partial holders alike, whenever and however that grant
/// was created (including ones the backfill page path granted earlier in
/// the same job to a partial other-source holder). Runs at the top of
/// BackfillAchievementsJob every tick: idempotent (NOT EXISTS + unique
/// conflict), silent (never notifies, never emits), and near-free once
/// every holder has a row.
pub async fn backfill_earns_from_grants<F: Fn(Achievement) -> Release>(
    pool: &PgPool,
    releases: F,
) -> cja::Result<u64> {
    let mut kinds = Vec::with_capacity(9);
    let mut slugs = Vec::with_capacity(9);
    let mut achievements = Vec::with_capacity(9);
    for achievement in Achievement::ALL {
        // Scheduled achievements get no historical backfill; their earns
        // are written by the live path only (DEV-2119).
        if releases(achievement).is_scheduled() {
            continue;
        }
        let def = achievement.def();
        kinds.push(Head::KIND.to_string());
        slugs.push(def.head.slug().to_string());
        achievements.push(achievement.slug().to_string());
        if let Some(tail) = def.tail {
            kinds.push(Tail::KIND.to_string());
            slugs.push(tail.slug().to_string());
            achievements.push(achievement.slug().to_string());
        }
    }
    let inserted = sqlx::query!(
        r#"INSERT INTO achievement_earns (user_id, achievement, earned_at, live)
           SELECT g.user_id, m.achievement, MIN(g.created_at), FALSE
           FROM customization_grants g
           JOIN UNNEST($1::text[], $2::text[], $3::text[])
                AS m(customization_type, slug, achievement)
             ON m.customization_type = g.customization_type AND m.slug = g.slug
           WHERE g.source = 'achievement'
             AND NOT EXISTS (
                 SELECT 1 FROM achievement_earns ae
                 WHERE ae.user_id = g.user_id AND ae.achievement = m.achievement
             )
           GROUP BY g.user_id, m.achievement
           ON CONFLICT (user_id, achievement) DO NOTHING"#,
        &kinds,
        &slugs,
        &achievements,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to backfill achievement earns from grants")?
    .rows_affected();
    Ok(inserted)
}

pub async fn reconcile_recent_achievements<F: Fn(Achievement) -> Release>(
    pool: &PgPool,
    releases: F,
) -> cja::Result<u64> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin achievement reconciliation")?;
    let rows = sqlx::query!(
        r#"SELECT g.game_id, g.game_type, g.created_at AS "started_at!", bs.user_id, bs.name AS snake_name, gb.placement, gb.leaderboard_entry_id,
            COALESCE(gb.battlesnake_id, le.battlesnake_id) AS "snake_id!",
            (SELECT COUNT(*) FROM game_battlesnakes peer WHERE peer.game_id = g.game_id) AS "participants!",
            (SELECT COUNT(*) FROM game_battlesnakes peer WHERE peer.game_id = g.game_id AND peer.placement = 1) AS "first_places!"
        FROM games g
        JOIN game_battlesnakes gb ON gb.game_id = g.game_id
        LEFT JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
        JOIN battlesnakes bs ON bs.battlesnake_id = COALESCE(gb.battlesnake_id, le.battlesnake_id)
        WHERE g.status = 'finished' AND g.finished_at IS NOT NULL
          AND g.finished_at > NOW() - INTERVAL '2 hours'
        ORDER BY g.finished_at, g.game_id"#,
    ).fetch_all(&mut *tx).await.wrap_err("Failed to read recent achievement games")?;
    let candidate_games: HashSet<_> = rows.iter().map(|row| row.game_id).collect();
    let mut owners = BTreeMap::<Uuid, WinFlags>::new();
    // Attribution under the window's ORDER BY: each earn records the
    // earliest row in the window satisfying its rule gate (win slots: the
    // earliest outright win of that rule's shape; ladder/ladder_win
    // slots: the earliest ladder-linked or ladder-winning row).
    // Count-based attribution here is approximate by construction, because
    // a threshold-crossing game can't be identified cheaply in an
    // aggregate window. The exact game is recorded when the earn flows
    // through `award_for_game` (the normal path); reconcile is an hourly
    // repair path.
    for row in rows {
        owners.entry(row.user_id).or_default().include(
            row.placement,
            row.first_places,
            row.participants,
            &row.game_type,
            row.leaderboard_entry_id.is_some(),
            Provenance {
                game_id: row.game_id,
                battlesnake_id: row.snake_id,
                snake_name: row.snake_name,
                started_at: row.started_at,
            },
        );
    }
    let owner_count = owners.len();
    let mut inserted = 0;
    let mut earned_events: Vec<(Uuid, EarnedEvent)> = Vec::new();
    for (owner, flags) in owners {
        let awarded = award_owner(&mut tx, owner, Some(flags), &releases).await?;
        inserted += awarded.inserted;
        earned_events.extend(
            awarded
                .earned_events
                .into_iter()
                .map(|event| (owner, event)),
        );
    }
    tx.commit()
        .await
        .wrap_err("Failed to commit achievement reconciliation")?;
    for (owner, event) in earned_events {
        emit_earned_event(owner, &event);
    }
    tracing::info!(
        candidate_games = candidate_games.len(),
        owners = owner_count,
        inserted,
        "Reconciled recent achievements"
    );
    Ok(inserted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn user(pool: &PgPool, number: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("achievement-{number}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn snake(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
        ).bind(owner).bind(name).fetch_one(pool).await.unwrap()
    }

    async fn game(pool: &PgPool, kind: &str, status: &str, age_hours: Option<i32>) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', $1, $2, CASE WHEN $3::int IS NULL THEN NULL ELSE NOW() - $3 * INTERVAL '1 hour' END) RETURNING game_id",
        ).bind(kind).bind(status).bind(age_hours).fetch_one(pool).await.unwrap()
    }

    async fn participant(
        pool: &PgPool,
        game_id: Uuid,
        snake_id: Uuid,
        placement: i32,
        entry: Option<Uuid>,
    ) {
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement, leaderboard_entry_id) VALUES ($1, $2, $3, $4)",
        ).bind(game_id).bind(snake_id).bind(placement).bind(entry).execute(pool).await.unwrap();
    }

    /// GET one URI through the real router with a browser UA — the
    /// follow-the-link check for award-path notification links.
    async fn award_get(state: &crate::state::AppState, uri: &str) -> axum::http::StatusCode {
        use tower::ServiceExt as _;
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(uri)
            .header(
                axum::http::header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36",
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let response = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(request)
            .await
            .unwrap();
        response.status()
    }

    async fn entry(pool: &PgPool, snake_id: Uuid) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id) SELECT leaderboard_id, (SELECT season_id FROM leaderboard_seasons s WHERE s.leaderboard_id = leaderboards.leaderboard_id), $1 FROM leaderboards LIMIT 1 RETURNING leaderboard_entry_id",
        ).bind(snake_id).fetch_one(pool).await.unwrap()
    }

    async fn seed_games(
        pool: &PgPool,
        snake_id: Uuid,
        ladder_entry: Option<Uuid>,
        opponent: Option<Uuid>,
        count: i32,
        placement: i32,
        status: &str,
    ) {
        let inserted: i64 = sqlx::query_scalar(
            "WITH inserted_games AS (\
                INSERT INTO games (board_size, game_type, status, finished_at) \
                SELECT '11x11', 'Standard', $1, NOW() - INTERVAL '3 hours' \
                FROM generate_series(1, $2) RETURNING game_id\
            ), owned AS (\
                INSERT INTO game_battlesnakes (game_id, battlesnake_id, leaderboard_entry_id, placement) \
                SELECT game_id, $3, $4, $5 FROM inserted_games RETURNING game_id\
            ), peer AS (\
                INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) \
                SELECT game_id, $6, CASE WHEN $5 = 1 THEN 2 ELSE 1 END \
                FROM inserted_games WHERE $6::uuid IS NOT NULL RETURNING game_id\
            ) SELECT COUNT(*) FROM owned",
        )
        .bind(status)
        .bind(count)
        .bind(snake_id)
        .bind(ladder_entry)
        .bind(placement)
        .bind(opponent)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(inserted, i64::from(count));
    }

    async fn grants(pool: &PgPool, owner: Uuid) -> HashSet<(String, String, String)> {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT customization_type, slug, source FROM customization_grants WHERE user_id = $1",
        )
        .bind(owner)
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .collect()
    }

    fn has(grants: &HashSet<(String, String, String)>, kind: &str, slug: &str) -> bool {
        grants.iter().any(|(k, s, _)| k == kind && s == slug)
    }

    #[test]
    fn every_getting_started_item_has_exactly_one_rule() {
        for head in Head::ALL
            .iter()
            .filter(|head| head.def().group == super::super::Group::GettingStarted)
        {
            assert_eq!(
                Achievement::ALL
                    .iter()
                    .filter(|rule| rule.def().head == *head)
                    .count(),
                1
            );
            assert!(for_item(Head::KIND, head.slug()).is_some());
        }
        for tail in Tail::ALL
            .iter()
            .filter(|tail| tail.def().group == super::super::Group::GettingStarted)
        {
            assert_eq!(
                Achievement::ALL
                    .iter()
                    .filter(|rule| rule.def().tail == Some(*tail))
                    .count(),
                1
            );
            assert!(for_item(Tail::KIND, tail.slug()).is_some());
        }
        assert!(for_item(Head::KIND, "alligator").is_none());
        assert!(for_item(Tail::KIND, "alligator").is_none());
    }

    #[test]
    fn week_scale_achievement_copy() {
        assert_eq!(
            Achievement::SlowAndSteady.def().description,
            "Play 3,000 ladder games across your snakes (about a week with a snake on every ladder)."
        );
        assert_eq!(
            Achievement::LadderRegular.def().description,
            "Win 1,000 ladder games across your snakes (about a week for a snake that wins a third of its games)."
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn live_awards_group_new_unlocks_into_one_notification(pool: PgPool) {
        let owner = user(&pool, 1669001).await;
        let rival = user(&pool, 1669002).await;
        let winner = snake(&pool, owner, "winner").await;
        let opponents = [
            snake(&pool, rival, "one").await,
            snake(&pool, rival, "two").await,
            snake(&pool, rival, "three").await,
        ];
        let first = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, first, winner, 1, None).await;
        participant(&pool, first, opponents[0], 2, None).await;
        assert_eq!(
            award_for_game(&pool, first, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            award_for_game(&pool, first, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let row = sqlx::query!(
            "SELECT n.title, n.body, n.link, e.recipient_user, e.recipient_override, e.battlesnake_id, e.text, e.html_body FROM notifications n JOIN notification_emails e USING (notification_id) WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
            owner,
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(row.title, "Achievement unlocked: First Win");
        assert_eq!(row.body, "First Win: head frog");
        assert_eq!(row.link, Some(format!("/achievements/first_win/{owner}")));
        assert!(row.recipient_user);
        assert!(row.recipient_override.is_none() && row.battlesnake_id.is_none());
        let text = row.text.unwrap();
        let html_body = row.html_body.unwrap();
        assert!(text.contains("set head to \"frog\""));
        assert!(html_body.contains("frog.png"));
        // DEV-2869: the email carries the share page as a Share-it
        // action, in both bodies.
        let share_url = format!("https://arena.example/achievements/first_win/{owner}");
        assert!(text.contains(&format!("Share it: {share_url}")), "{text}");
        assert!(html_body.contains(&share_url), "{html_body}");
        assert!(html_body.contains(">Share it<"), "{html_body}");
        // Following the notification link as the owner returns 200: the
        // earn row exists (a share page without one 404s — that is the
        // check's teeth).
        let state = crate::state::AppState::test_from_pool(pool.clone());
        assert_eq!(
            award_get(&state, &format!("/achievements/first_win/{owner}")).await,
            axum::http::StatusCode::OK
        );

        let next_owner = user(&pool, 1669003).await;
        let next_winner = snake(&pool, next_owner, "next winner").await;
        let four = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, four, next_winner, 1, None).await;
        for (index, opponent) in opponents.into_iter().enumerate() {
            participant(&pool, four, opponent, index as i32 + 2, None).await;
        }
        assert_eq!(
            award_for_game(&pool, four, "https://arena.example", def_release)
                .await
                .unwrap(),
            3
        );
        let row = sqlx::query!(
            "SELECT title, body FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
            next_owner,
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(row.title, "2 achievements unlocked");
        assert_eq!(
            row.body,
            "First Win: head frog\nCrowd Pleaser: head monkey, tail monkey"
        );
        // DEV-2869: the multi-unlock notification links the FIRST body
        // line's share page (First Win — the first line).
        let next_link: Option<String> = sqlx::query_scalar(
            "SELECT link FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(next_owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            next_link,
            Some(format!("/achievements/first_win/{next_owner}"))
        );
        let count = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM jobs WHERE name = 'SendNotificationEmailJob'"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 2);
        let delayed = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM jobs WHERE name = 'SendNotificationEmailJob' AND run_at > now()"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(delayed, 0);
        assert_eq!(
            award_for_game(&pool, four, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let count_after = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM jobs WHERE name = 'SendNotificationEmailJob'"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count_after, count);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn preowned_head_only_notifies_for_new_tail(pool: PgPool) {
        let owner = user(&pool, 1669004).await;
        let rival = user(&pool, 1669005).await;
        let winner = snake(&pool, owner, "winner").await;
        let game_id = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, game_id, winner, 1, None).await;
        for index in 0..3 {
            let opponent = snake(&pool, rival, &format!("rival {index}")).await;
            participant(&pool, game_id, opponent, index + 2, None).await;
        }
        sqlx::query!(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'monkey', 'achievement')",
            owner,
        ).execute(&pool).await.unwrap();
        assert_eq!(
            award_for_game(&pool, game_id, "https://arena.example", def_release)
                .await
                .unwrap(),
            2
        );
        let row = sqlx::query!(
            "SELECT body FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.body, "First Win: head frog\nCrowd Pleaser: tail monkey");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievement_visibility_follows_in_app_preference(pool: PgPool) {
        use crate::models::notification;
        use crate::notifications::NotificationChannel;
        let owner = user(&pool, 1669006).await;
        let rival = user(&pool, 1669007).await;
        notification::set_preference(
            &mut pool.acquire().await.unwrap(),
            owner,
            NotificationKind::AchievementEarned,
            NotificationChannel::InApp,
            false,
        )
        .await
        .unwrap();
        let winner = snake(&pool, owner, "winner").await;
        let opponent = snake(&pool, rival, "opponent").await;
        let game_id = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, game_id, winner, 1, None).await;
        participant(&pool, game_id, opponent, 2, None).await;
        assert_eq!(
            award_for_game(&pool, game_id, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        let visible = sqlx::query_scalar!(
            "SELECT in_app_visible FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'", owner,
        ).fetch_one(&pool).await.unwrap();
        assert!(!visible);
        assert!(
            notification::list_visible(&pool, owner, None)
                .await
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(
            notification::unread_badge_count(&pool, owner)
                .await
                .unwrap(),
            0
        );
        notification::set_preference(
            &mut pool.acquire().await.unwrap(),
            owner,
            NotificationKind::AchievementEarned,
            NotificationChannel::Email,
            false,
        )
        .await
        .unwrap();
        assert!(
            !notification::effective_enabled(
                &mut pool.acquire().await.unwrap(),
                owner,
                NotificationKind::AchievementEarned,
                NotificationChannel::Email,
            )
            .await
            .unwrap()
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn concurrent_evaluations_do_not_double_notify(pool: PgPool) {
        let owner = user(&pool, 1669009).await;
        let rival = user(&pool, 1669010).await;
        let winner = snake(&pool, owner, "winner").await;
        let opponent = snake(&pool, rival, "opponent").await;
        let game_id = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, game_id, winner, 1, None).await;
        participant(&pool, game_id, opponent, 2, None).await;
        let (one, two) = tokio::join!(
            award_for_game(&pool, game_id, "https://arena.example", def_release),
            award_for_game(&pool, game_id, "https://arena.example", def_release),
        );
        assert_eq!(one.unwrap() + two.unwrap(), 1);
        let count = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM notifications WHERE kind = 'achievement_earned'"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn live_win_boundaries_and_provenance(pool: PgPool) {
        let owner = user(&pool, 1644001).await;
        sqlx::query("INSERT INTO customization_active_weeks (user_id, week_start) VALUES ($1, '2026-10-05')")
            .bind(owner).execute(&pool).await.unwrap();
        let rival = user(&pool, 1644002).await;
        let winner = snake(&pool, owner, "winner").await;
        let second = snake(&pool, owner, "second").await;
        let rival_snake = snake(&pool, rival, "rival").await;
        let fourth = snake(&pool, rival, "fourth").await;
        let solo = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, solo, winner, 1, None).await;
        assert_eq!(
            award_for_game(&pool, solo, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let waiting = game(&pool, "Standard", "waiting", None).await;
        participant(&pool, waiting, winner, 1, None).await;
        participant(&pool, waiting, rival_snake, 2, None).await;
        assert_eq!(
            award_for_game(&pool, waiting, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let failed = game(&pool, "Standard", "failed", None).await;
        participant(&pool, failed, winner, 1, None).await;
        participant(&pool, failed, rival_snake, 2, None).await;
        assert_eq!(
            award_for_game(&pool, failed, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let two = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, two, winner, 1, None).await;
        participant(&pool, two, rival_snake, 2, None).await;
        assert_eq!(
            award_for_game(&pool, two, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            award_for_game(&pool, two, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let lower = game(&pool, "constrictor", "finished", Some(0)).await;
        participant(&pool, lower, winner, 1, None).await;
        participant(&pool, lower, second, 2, None).await;
        assert_eq!(
            award_for_game(&pool, lower, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let three = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, three, winner, 1, None).await;
        participant(&pool, three, second, 2, None).await;
        participant(&pool, three, rival_snake, 3, None).await;
        assert_eq!(
            award_for_game(&pool, three, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let four = game(&pool, GameType::Constrictor.as_str(), "finished", Some(0)).await;
        participant(&pool, four, winner, 1, None).await;
        participant(&pool, four, second, 2, None).await;
        participant(&pool, four, rival_snake, 3, None).await;
        participant(&pool, four, fourth, 4, None).await;
        assert_eq!(
            award_for_game(&pool, four, "https://arena.example", def_release)
                .await
                .unwrap(),
            4
        );
        let owned = grants(&pool, owner).await;
        assert!(has(&owned, Head::KIND, "frog"));
        assert!(has(&owned, Head::KIND, "subway"));
        assert!(has(&owned, Tail::KIND, "subway"));
        assert!(has(&owned, Head::KIND, "monkey"));
        assert!(has(&owned, Tail::KIND, "monkey"));
        assert_eq!(super::super::token_balance(&pool, owner).await.unwrap(), 1);
        sqlx::query("DELETE FROM games WHERE game_id IN ($1, $2, $3, $4)")
            .bind(two)
            .bind(lower)
            .bind(three)
            .bind(four)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE battlesnakes SET deleted_at = NOW() WHERE battlesnake_id = $1")
            .bind(winner)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(grants(&pool, owner).await, owned);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn distinct_thresholds_fallback_soft_delete_and_partial_grant(pool: PgPool) {
        let owner = user(&pool, 1644011).await;
        let first = snake(&pool, owner, "first").await;
        let second = snake(&pool, owner, "second").await;
        let first_entry = entry(&pool, first).await;
        let second_entry = entry(&pool, second).await;
        sqlx::query("UPDATE battlesnakes SET deleted_at = NOW() WHERE battlesnake_id = $1")
            .bind(first)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'turtle', 'admin'), ($1, 'head', 'judge', 'play_import')")
            .bind(owner).execute(&pool).await.unwrap();
        let rival_owner = user(&pool, 1644013).await;
        let rival = snake(&pool, rival_owner, "rival").await;
        seed_games(
            &pool,
            first,
            Some(first_entry),
            Some(rival),
            998,
            1,
            "finished",
        )
        .await;
        let fallback_win = game(&pool, "Standard", "finished", Some(3)).await;
        sqlx::query("INSERT INTO game_battlesnakes (game_id, battlesnake_id, leaderboard_entry_id, placement) VALUES ($1, NULL, $2, 1)")
            .bind(fallback_win).bind(first_entry).execute(&pool).await.unwrap();
        participant(&pool, fallback_win, rival, 2, None).await;
        let almost_judge = game(&pool, "Standard", "finished", None).await;
        participant(&pool, almost_judge, first, 2, Some(first_entry)).await;
        participant(&pool, almost_judge, second, 2, Some(second_entry)).await;
        assert_eq!(
            award_for_game(&pool, almost_judge, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        assert!(!has(&grants(&pool, owner).await, Tail::KIND, "judge"));
        let thousandth_win = game(&pool, "Standard", "finished", None).await;
        participant(&pool, thousandth_win, first, 1, Some(first_entry)).await;
        participant(&pool, thousandth_win, rival, 2, None).await;
        assert_eq!(
            award_for_game(&pool, thousandth_win, "https://arena.example", def_release)
                .await
                .unwrap(),
            2
        );
        seed_games(
            &pool,
            second,
            Some(second_entry),
            Some(rival),
            1998,
            2,
            "finished",
        )
        .await;
        // Two owned rows in almost_judge count as one distinct game.
        assert_eq!(
            distinct_finished_count(&mut pool.acquire().await.unwrap(), owner, 3_000, false)
                .await
                .unwrap(),
            2_999
        );
        assert!(!has(&grants(&pool, owner).await, Tail::KIND, "turtle"));
        let last = game(&pool, "Standard", "finished", None).await;
        participant(&pool, last, first, 2, Some(first_entry)).await;
        participant(&pool, last, second, 1, Some(second_entry)).await;
        assert_eq!(
            award_for_game(&pool, last, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        let owned = grants(&pool, owner).await;
        assert!(owned.contains(&(
            Head::KIND.to_string(),
            "turtle".to_string(),
            "admin".to_string()
        )));
        assert!(owned.contains(&(
            Head::KIND.to_string(),
            "judge".to_string(),
            "play_import".to_string()
        )));
        assert!(owned.contains(&(
            Tail::KIND.to_string(),
            "turtle".to_string(),
            "achievement".to_string()
        )));
        assert!(owned.contains(&(
            Tail::KIND.to_string(),
            "judge".to_string(),
            "achievement".to_string()
        )));
        assert_eq!(
            award_for_game(&pool, last, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        assert_eq!(super::super::token_balance(&pool, owner).await.unwrap(), 0);
        // The fallback owner link is still usable when the direct snake ID is null.
        let fallback = game(&pool, "Standard", "finished", Some(0)).await;
        sqlx::query("INSERT INTO game_battlesnakes (game_id, battlesnake_id, leaderboard_entry_id, placement) VALUES ($1, NULL, $2, 1)")
            .bind(fallback).bind(first_entry).execute(&pool).await.unwrap();
        assert_eq!(
            award_for_game(&pool, fallback, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let fallback_owner = user(&pool, 1644012).await;
        let fallback_snake = snake(&pool, fallback_owner, "fallback").await;
        let fallback_entry = entry(&pool, fallback_snake).await;
        let fallback_game = game(&pool, "Standard", "finished", Some(0)).await;
        sqlx::query("INSERT INTO game_battlesnakes (game_id, battlesnake_id, leaderboard_entry_id, placement) VALUES ($1, NULL, $2, 1)")
            .bind(fallback_game).bind(fallback_entry).execute(&pool).await.unwrap();
        participant(&pool, fallback_game, first, 2, None).await;
        assert_eq!(
            award_for_game(&pool, fallback_game, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        assert!(has(
            &grants(&pool, fallback_owner).await,
            Head::KIND,
            "frog"
        ));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ladder_counts_exclude_non_ladder_and_unfinished_candidates(pool: PgPool) {
        let owner = user(&pool, 1663001).await;
        let opponent = user(&pool, 1663002).await;
        let a = snake(&pool, owner, "counted").await;
        let b = snake(&pool, opponent, "opponent").await;
        let a_entry = entry(&pool, a).await;
        seed_games(&pool, a, Some(a_entry), Some(b), 2_999, 2, "finished").await;
        seed_games(&pool, a, None, Some(b), 10, 2, "finished").await;
        let non_ladder = game(&pool, "Standard", "finished", None).await;
        participant(&pool, non_ladder, a, 2, None).await;
        participant(&pool, non_ladder, b, 1, None).await;
        assert_eq!(
            award_for_game(&pool, non_ladder, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "turtle"));
        let unfinished = game(&pool, "Standard", "waiting", None).await;
        participant(&pool, unfinished, a, 2, Some(a_entry)).await;
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            distinct_candidate_count(&mut conn, owner, 3_000, false)
                .await
                .unwrap(),
            3_000
        );
        assert_eq!(
            distinct_finished_count(&mut conn, owner, 3_000, false)
                .await
                .unwrap(),
            2_999
        );
        assert_eq!(
            award_owner(&mut conn, owner, None, def_release)
                .await
                .unwrap()
                .inserted,
            0
        );
        drop(conn);
        let ladder = game(&pool, "Standard", "finished", None).await;
        participant(&pool, ladder, a, 2, Some(a_entry)).await;
        participant(&pool, ladder, b, 1, None).await;
        assert_eq!(
            award_for_game(&pool, ladder, "https://arena.example", def_release)
                .await
                .unwrap(),
            2
        );
        assert!(has(&grants(&pool, owner).await, Head::KIND, "turtle"));
        assert!(has(&grants(&pool, owner).await, Tail::KIND, "turtle"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn draws_never_count_as_wins(pool: PgPool) {
        let owner = user(&pool, 2035011).await;
        let opponent = user(&pool, 2035012).await;
        let a = snake(&pool, owner, "drawer").await;
        let b = snake(&pool, opponent, "opponent").await;

        let draw = game(&pool, "Constrictor", "finished", Some(0)).await;
        participant(&pool, draw, a, 1, None).await;
        participant(&pool, draw, b, 1, None).await;

        // Live award and the reconciler both read the recent draw.
        assert_eq!(
            award_for_game(&pool, draw, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        reconcile_recent_achievements(&pool, def_release)
            .await
            .unwrap();
        assert!(grants(&pool, owner).await.is_empty());

        // Backfill reads history, including the ladder-win count.
        let mut conn = pool.acquire().await.unwrap();
        assert!(!historical_win(&mut conn, owner, 2, false).await.unwrap());
        assert!(!historical_win(&mut conn, owner, 2, true).await.unwrap());
        let a_entry = entry(&pool, a).await;
        let ladder_draw = game(&pool, "Standard", "finished", None).await;
        participant(&pool, ladder_draw, a, 1, Some(a_entry)).await;
        participant(&pool, ladder_draw, b, 1, None).await;
        assert_eq!(
            distinct_finished_count(&mut conn, owner, 10, true)
                .await
                .unwrap(),
            0
        );

        // An outright win still counts everywhere.
        let win = game(&pool, "Constrictor", "finished", None).await;
        participant(&pool, win, a, 1, Some(a_entry)).await;
        participant(&pool, win, b, 2, None).await;
        assert!(historical_win(&mut conn, owner, 2, true).await.unwrap());
        assert_eq!(
            distinct_finished_count(&mut conn, owner, 10, true)
                .await
                .unwrap(),
            1
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ladder_wins_require_owned_winning_row_and_peers(pool: PgPool) {
        let owner = user(&pool, 1663011).await;
        let opponent = user(&pool, 1663012).await;
        let a = snake(&pool, owner, "winner").await;
        let b = snake(&pool, opponent, "opponent").await;
        let a_entry = entry(&pool, a).await;
        seed_games(&pool, a, Some(a_entry), Some(b), 998, 1, "finished").await;
        let win_999 = game(&pool, "Standard", "finished", None).await;
        participant(&pool, win_999, a, 1, Some(a_entry)).await;
        participant(&pool, win_999, b, 2, None).await;
        assert_eq!(
            award_for_game(&pool, win_999, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "judge"));
        assert!(!has(&grants(&pool, owner).await, Tail::KIND, "judge"));
        seed_games(&pool, a, Some(a_entry), None, 1, 1, "finished").await;
        seed_games(&pool, a, None, Some(b), 1, 1, "finished").await;
        let dirty = game(&pool, "Standard", "waiting", None).await;
        participant(&pool, dirty, a, 1, Some(a_entry)).await;
        participant(&pool, dirty, b, 2, None).await;
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            distinct_candidate_count(&mut conn, owner, 1_000, true)
                .await
                .unwrap(),
            1_000
        );
        assert_eq!(
            distinct_finished_count(&mut conn, owner, 1_000, true)
                .await
                .unwrap(),
            999
        );
        drop(conn);
        let mixed = game(&pool, "Standard", "finished", None).await;
        participant(&pool, mixed, a, 1, None).await;
        let other_owned = snake(&pool, owner, "ladder loss").await;
        let other_entry = entry(&pool, other_owned).await;
        participant(&pool, mixed, other_owned, 2, Some(other_entry)).await;
        assert_eq!(
            award_for_game(&pool, mixed, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "judge"));
        let win = game(&pool, "Standard", "finished", None).await;
        participant(&pool, win, a, 1, Some(a_entry)).await;
        participant(&pool, win, b, 2, None).await;
        assert_eq!(
            award_for_game(&pool, win, "https://arena.example", def_release)
                .await
                .unwrap(),
            2
        );
        assert!(has(&grants(&pool, owner).await, Head::KIND, "judge"));
        assert!(has(&grants(&pool, owner).await, Tail::KIND, "judge"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn recent_reconciliation_ors_qualifying_rows_but_live_gate_stays_local(pool: PgPool) {
        let owner = user(&pool, 1663031).await;
        let opponent = user(&pool, 1663032).await;
        let a = snake(&pool, owner, "reconcile").await;
        let b = snake(&pool, opponent, "peer").await;
        let a_entry = entry(&pool, a).await;
        seed_games(&pool, a, Some(a_entry), Some(b), 999, 1, "finished").await;
        seed_games(&pool, a, Some(a_entry), Some(b), 2_000, 2, "finished").await;
        let missed = game(&pool, "Standard", "finished", Some(1)).await;
        participant(&pool, missed, a, 1, Some(a_entry)).await;
        participant(&pool, missed, b, 2, None).await;
        let nonqualifying = game(&pool, "Standard", "finished", Some(1)).await;
        participant(&pool, nonqualifying, a, 2, None).await;
        participant(&pool, nonqualifying, b, 1, None).await;
        assert_eq!(
            award_for_game(&pool, nonqualifying, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        let before = grants(&pool, owner).await;
        assert!(!has(&before, Head::KIND, "turtle"));
        assert!(!has(&before, Head::KIND, "judge"));
        // The live evaluation above may notify the opponent. Reconciliation must
        // add no notifications, email outbox rows, or send jobs for either owner.
        let side_effects_before: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications), \
                    (SELECT COUNT(*) FROM notification_emails), \
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            reconcile_recent_achievements(&pool, def_release)
                .await
                .unwrap(),
            5
        );
        let after = grants(&pool, owner).await;
        assert!(has(&after, Head::KIND, "turtle"));
        assert!(has(&after, Tail::KIND, "turtle"));
        assert!(has(&after, Head::KIND, "judge"));
        assert!(has(&after, Tail::KIND, "judge"));
        let side_effects_after: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications), \
                    (SELECT COUNT(*) FROM notification_emails), \
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(side_effects_after, side_effects_before);
        let owner_notifications: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(owner_notifications, 0);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn existing_achievement_grants_survive_live_and_backfill(pool: PgPool) {
        let full = user(&pool, 1663021).await;
        let partial = user(&pool, 1663022).await;
        let full_snake = snake(&pool, full, "full").await;
        let partial_snake = snake(&pool, partial, "partial").await;
        let full_entry = entry(&pool, full_snake).await;
        let partial_entry = entry(&pool, partial_snake).await;
        sqlx::query("INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'turtle', 'achievement'), ($1, 'tail', 'turtle', 'achievement'), ($1, 'head', 'judge', 'achievement'), ($1, 'tail', 'judge', 'achievement')")
            .bind(full).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'turtle', 'achievement'), ($1, 'head', 'judge', 'achievement')")
            .bind(partial).execute(&pool).await.unwrap();
        let before: Vec<(Uuid, Uuid, String, String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "SELECT customization_grant_id, user_id, customization_type, slug, source, created_at FROM customization_grants WHERE user_id IN ($1, $2) ORDER BY user_id, customization_type, slug"
        ).bind(full).bind(partial).fetch_all(&pool).await.unwrap();
        let full_win = game(&pool, "Standard", "finished", Some(3)).await;
        participant(&pool, full_win, full_snake, 1, Some(full_entry)).await;
        participant(&pool, full_win, partial_snake, 2, Some(partial_entry)).await;
        let partial_win = game(&pool, "Standard", "finished", Some(3)).await;
        participant(&pool, partial_win, partial_snake, 1, Some(partial_entry)).await;
        participant(&pool, partial_win, full_snake, 2, Some(full_entry)).await;
        let mut inserted = 0;
        for id in [full_win, partial_win] {
            inserted += award_for_game(&pool, id, "https://arena.example", def_release)
                .await
                .unwrap();
        }
        assert_eq!(inserted, 2);
        let after_live: Vec<(Uuid, Uuid, String, String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "SELECT customization_grant_id, user_id, customization_type, slug, source, created_at FROM customization_grants WHERE user_id IN ($1, $2) AND slug IN ('turtle', 'judge') ORDER BY user_id, customization_type, slug"
        ).bind(full).bind(partial).fetch_all(&pool).await.unwrap();
        assert_eq!(after_live, before);
        assert!(!has(&grants(&pool, partial).await, Tail::KIND, "turtle"));
        assert!(!has(&grants(&pool, partial).await, Tail::KIND, "judge"));
        sqlx::query("UPDATE achievement_backfill_cursor SET after_user_id = NULL, completed_at = NULL WHERE singleton = TRUE")
            .execute(&pool).await.unwrap();
        assert!(
            backfill_achievement_page(&pool, def_release)
                .await
                .unwrap()
                .complete
        );
        let after_backfill: Vec<(Uuid, Uuid, String, String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "SELECT customization_grant_id, user_id, customization_type, slug, source, created_at FROM customization_grants WHERE user_id IN ($1, $2) AND slug IN ('turtle', 'judge') ORDER BY user_id, customization_type, slug"
        ).bind(full).bind(partial).fetch_all(&pool).await.unwrap();
        assert_eq!(after_backfill, before);
        assert!(!has(&grants(&pool, partial).await, Tail::KIND, "turtle"));
        assert!(!has(&grants(&pool, partial).await, Tail::KIND, "judge"));
    }

    #[tokio::test]
    #[ignore = "requires a disposable 5.16M-game database and ARENA_ACHIEVEMENT_PERF_DATABASE_URL"]
    async fn benchmark_achievement_counts_on_large_games_table() {
        use std::time::{Duration, Instant};

        let url = std::env::var("ARENA_ACHIEVEMENT_PERF_DATABASE_URL").unwrap();
        let pool = PgPool::connect(&url).await.unwrap();
        let background: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM games")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(background >= 5_160_000, "large-table fixture is incomplete");
        let rival_owner = user(&pool, 1663900).await;
        let rival = snake(&pool, rival_owner, "benchmark peer").await;
        let mut cases = Vec::new();
        for (index, name) in [
            "turtle-2999",
            "judge-999",
            "zero",
            "turtle-dirty",
            "judge-dirty",
        ]
        .iter()
        .enumerate()
        {
            let owner = user(&pool, 1663901 + index as i64).await;
            let snake_id = snake(&pool, owner, name).await;
            let ladder_entry = entry(&pool, snake_id).await;
            match *name {
                "turtle-2999" | "turtle-dirty" => {
                    seed_games(
                        &pool,
                        snake_id,
                        Some(ladder_entry),
                        Some(rival),
                        2_999,
                        2,
                        "finished",
                    )
                    .await;
                }
                "judge-999" => {
                    seed_games(
                        &pool,
                        snake_id,
                        Some(ladder_entry),
                        Some(rival),
                        999,
                        1,
                        "finished",
                    )
                    .await;
                    seed_games(
                        &pool,
                        snake_id,
                        Some(ladder_entry),
                        Some(rival),
                        1_998,
                        2,
                        "finished",
                    )
                    .await;
                }
                "judge-dirty" => {
                    seed_games(
                        &pool,
                        snake_id,
                        Some(ladder_entry),
                        Some(rival),
                        999,
                        1,
                        "finished",
                    )
                    .await;
                }
                _ => {}
            }
            if name.ends_with("dirty") {
                seed_games(
                    &pool,
                    snake_id,
                    Some(ladder_entry),
                    Some(rival),
                    1,
                    if *name == "judge-dirty" { 1 } else { 2 },
                    "waiting",
                )
                .await;
            }
            cases.push((*name, owner));
        }
        sqlx::query("ANALYZE games").execute(&pool).await.unwrap();
        sqlx::query("ANALYZE game_battlesnakes")
            .execute(&pool)
            .await
            .unwrap();
        let flags = WinFlags {
            ladder: true,
            ladder_win: true,
            ..WinFlags::default()
        };
        for (name, owner) in cases {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut conn = pool.acquire().await.unwrap();
            let start = Instant::now();
            assert_eq!(
                award_owner(&mut conn, owner, Some(flags.clone()), def_release)
                    .await
                    .unwrap()
                    .inserted,
                0
            );
            let cold = start.elapsed();
            let mut warmed = Vec::new();
            for _ in 0..20 {
                let start = Instant::now();
                assert_eq!(
                    award_owner(&mut conn, owner, Some(flags.clone()), def_release)
                        .await
                        .unwrap()
                        .inserted,
                    0
                );
                warmed.push(start.elapsed());
            }
            warmed.sort_unstable();
            println!(
                "{name}: first_after_idle={cold:?} warm_p95={:?}",
                warmed[18]
            );
        }
        for index in 0..10 {
            let batch_owner = user(&pool, 1663950 + index).await;
            let batch_snake = snake(&pool, batch_owner, "batch seed").await;
            let batch_entry = entry(&pool, batch_snake).await;
            seed_games(
                &pool,
                batch_snake,
                Some(batch_entry),
                Some(rival),
                2_999,
                2,
                "finished",
            )
            .await;
            let recent = game(&pool, "Standard", "finished", Some(1)).await;
            participant(&pool, recent, batch_snake, 2, Some(batch_entry)).await;
            participant(&pool, recent, rival, 1, None).await;
        }
        let start = Instant::now();
        reconcile_recent_achievements(&pool, def_release)
            .await
            .unwrap();
        println!("reconciliation_transaction={:?}", start.elapsed());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backfill_pagination_contention_and_recent_window(pool: PgPool) {
        let mut users = Vec::new();
        for number in 0..27 {
            users.push(user(&pool, 1644100 + number).await);
        }
        users.sort_unstable();
        let owner = users[0];
        let a = snake(&pool, owner, "a").await;
        let b = snake(&pool, owner, "b").await;
        let recent = game(&pool, "Standard", "finished", Some(1)).await;
        participant(&pool, recent, a, 1, None).await;
        participant(&pool, recent, b, 2, None).await;
        let old = game(&pool, GameType::Constrictor.as_str(), "finished", Some(3)).await;
        participant(&pool, old, a, 1, None).await;
        participant(&pool, old, b, 2, None).await;
        let legacy = game(&pool, "Standard", "finished", None).await;
        participant(&pool, legacy, a, 1, None).await;
        participant(&pool, legacy, b, 2, None).await;
        assert_eq!(
            reconcile_recent_achievements(&pool, def_release)
                .await
                .unwrap(),
            1
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "subway"));
        let mut locked = pool.begin().await.unwrap();
        sqlx::query(
            "SELECT singleton FROM achievement_backfill_cursor WHERE singleton = TRUE FOR UPDATE",
        )
        .fetch_one(&mut *locked)
        .await
        .unwrap();
        assert_eq!(
            backfill_achievement_page(&pool, def_release).await.unwrap(),
            BackfillPage {
                inserted: 0,
                processed: 0,
                complete: false
            }
        );
        locked.rollback().await.unwrap();
        let first = backfill_achievement_page(&pool, def_release).await.unwrap();
        assert_eq!(first.processed, 25);
        assert!(!first.complete);
        let cursor: Option<Uuid> = sqlx::query_scalar(
            "SELECT after_user_id FROM achievement_backfill_cursor WHERE singleton = TRUE",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cursor, Some(users[24]));
        assert!(has(&grants(&pool, owner).await, Head::KIND, "subway"));
        let second = backfill_achievement_page(&pool, def_release).await.unwrap();
        assert_eq!(second.processed, 2);
        assert!(second.complete);
        let silent_count = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM notifications WHERE kind = 'achievement_earned'"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(silent_count, 0);
        let email_count =
            sqlx::query_scalar!("SELECT COUNT(*) AS \"count!\" FROM notification_emails")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(email_count, 0);
        assert_eq!(
            backfill_achievement_page(&pool, def_release).await.unwrap(),
            BackfillPage {
                inserted: 0,
                processed: 0,
                complete: true
            }
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backfill_matches_live_at_win_and_distinct_game_boundaries(pool: PgPool) {
        let owner = user(&pool, 1644300).await;
        let opponent = user(&pool, 1644301).await;
        let winner = snake(&pool, owner, "winner").await;
        let own_peer = snake(&pool, owner, "own peer").await;
        let rival = snake(&pool, opponent, "rival").await;
        let fourth = snake(&pool, opponent, "fourth").await;
        let rival_entry = entry(&pool, rival).await;
        let winner_entry = entry(&pool, winner).await;

        let solo = game(&pool, "Standard", "finished", None).await;
        participant(&pool, solo, winner, 1, None).await;
        assert_eq!(
            award_for_game(&pool, solo, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        assert!(
            backfill_achievement_page(&pool, def_release)
                .await
                .unwrap()
                .complete
        );
        assert!(grants(&pool, owner).await.is_empty());

        let three = game(&pool, "Standard", "finished", None).await;
        participant(&pool, three, winner, 1, None).await;
        participant(&pool, three, own_peer, 2, None).await;
        participant(&pool, three, rival, 3, None).await;
        assert_eq!(
            award_for_game(&pool, three, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "monkey"));

        let lower = game(&pool, "constrictor", "finished", None).await;
        participant(&pool, lower, winner, 1, None).await;
        participant(&pool, lower, rival, 2, None).await;
        assert_eq!(
            award_for_game(&pool, lower, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "subway"));

        let waiting = game(&pool, GameType::Constrictor.as_str(), "waiting", None).await;
        participant(&pool, waiting, winner, 1, None).await;
        participant(&pool, waiting, own_peer, 2, None).await;
        participant(&pool, waiting, rival, 3, None).await;
        participant(&pool, waiting, fourth, 4, None).await;
        assert_eq!(
            award_for_game(&pool, waiting, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );

        let opponent_ladder = game(&pool, "Standard", "finished", None).await;
        participant(&pool, opponent_ladder, winner, 1, None).await;
        participant(&pool, opponent_ladder, rival, 2, Some(rival_entry)).await;
        assert_eq!(
            award_for_game(&pool, opponent_ladder, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "judge"));
        let live_before_four = grants(&pool, owner).await;
        sqlx::query("DELETE FROM customization_grants WHERE user_id = $1")
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE achievement_backfill_cursor SET after_user_id = NULL, completed_at = NULL WHERE singleton = TRUE")
            .execute(&pool).await.unwrap();
        assert!(
            backfill_achievement_page(&pool, def_release)
                .await
                .unwrap()
                .complete
        );
        assert_eq!(grants(&pool, owner).await, live_before_four);

        let four = game(&pool, GameType::Constrictor.as_str(), "finished", None).await;
        participant(&pool, four, winner, 1, None).await;
        participant(&pool, four, own_peer, 2, None).await;
        participant(&pool, four, rival, 3, None).await;
        participant(&pool, four, fourth, 4, None).await;
        assert_eq!(
            award_for_game(&pool, four, "https://arena.example", def_release)
                .await
                .unwrap(),
            4
        );

        seed_games(
            &pool,
            winner,
            Some(winner_entry),
            Some(rival),
            2_998,
            2,
            "finished",
        )
        .await;
        let almost = game(&pool, "Standard", "finished", None).await;
        participant(&pool, almost, winner, 2, Some(winner_entry)).await;
        participant(&pool, almost, own_peer, 1, None).await;
        assert_eq!(
            award_for_game(&pool, almost, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let live_2999 = grants(&pool, owner).await;
        assert!(!has(&live_2999, Head::KIND, "turtle"));
        assert!(!has(&live_2999, Head::KIND, "judge"));
        sqlx::query("DELETE FROM customization_grants WHERE user_id = $1")
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE achievement_backfill_cursor SET after_user_id = NULL, completed_at = NULL WHERE singleton = TRUE")
            .execute(&pool).await.unwrap();
        assert!(
            backfill_achievement_page(&pool, def_release)
                .await
                .unwrap()
                .complete
        );
        assert_eq!(grants(&pool, owner).await, live_2999);

        let three_thousandth = game(&pool, "Standard", "finished", None).await;
        participant(&pool, three_thousandth, winner, 2, Some(winner_entry)).await;
        participant(&pool, three_thousandth, own_peer, 2, None).await;
        assert_eq!(
            award_for_game(
                &pool,
                three_thousandth,
                "https://arena.example",
                def_release
            )
            .await
            .unwrap(),
            2
        );
        let live_3000 = grants(&pool, owner).await;
        assert!(has(&live_3000, Head::KIND, "turtle"));
        assert!(has(&live_3000, Tail::KIND, "turtle"));
        sqlx::query("DELETE FROM customization_grants WHERE user_id = $1")
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE achievement_backfill_cursor SET after_user_id = NULL, completed_at = NULL WHERE singleton = TRUE")
            .execute(&pool).await.unwrap();
        assert!(
            backfill_achievement_page(&pool, def_release)
                .await
                .unwrap()
                .complete
        );
        assert_eq!(grants(&pool, owner).await, live_3000);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn concurrent_awards_and_backfill_rollback(pool: PgPool) {
        let owner = user(&pool, 1644200).await;
        let a = snake(&pool, owner, "a").await;
        let b = snake(&pool, owner, "b").await;
        let id = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, id, a, 1, None).await;
        participant(&pool, id, b, 2, None).await;
        // Hold an uncommitted conflicting grant so the award must reach the
        // unique-index conflict path rather than seeing an already owned item.
        let mut holder = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'frog', 'admin')")
            .bind(owner).execute(&mut *holder).await.unwrap();
        let release_holder = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let blocked: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE 'INSERT INTO customization_grants%')",
                    )
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    if blocked {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("award never blocked on the uncommitted grant");
            holder.commit().await.unwrap();
        };
        let (award, ()) = tokio::join!(
            award_for_game(&pool, id, "https://arena.example", def_release),
            release_holder
        );
        assert_eq!(award.unwrap(), 0);
        assert_eq!(grants(&pool, owner).await.len(), 1);

        sqlx::query("DELETE FROM customization_grants WHERE user_id = $1")
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE FUNCTION reject_achievement_grant() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected grant failure'; END $$")
            .execute(&pool).await.unwrap();
        sqlx::query("CREATE TRIGGER reject_achievement_grant BEFORE INSERT ON customization_grants FOR EACH ROW EXECUTE FUNCTION reject_achievement_grant()")
            .execute(&pool).await.unwrap();
        assert!(backfill_achievement_page(&pool, def_release).await.is_err());
        let cursor: Option<Uuid> = sqlx::query_scalar(
            "SELECT after_user_id FROM achievement_backfill_cursor WHERE singleton = TRUE",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cursor, None);
        assert!(grants(&pool, owner).await.is_empty());
        sqlx::query("DROP TRIGGER reject_achievement_grant ON customization_grants")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP FUNCTION reject_achievement_grant()")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            backfill_achievement_page(&pool, def_release)
                .await
                .unwrap()
                .inserted,
            1
        );
        assert_eq!(
            backfill_achievement_page(&pool, def_release)
                .await
                .unwrap()
                .inserted,
            0
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn live_earn_records_provenance_and_emits_event(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1669104).await;
        let rival = user(&pool, 1669105).await;
        let winner = snake(&pool, owner, "provenance winner").await;
        let opponent = snake(&pool, rival, "provenance opponent").await;
        let game_id = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, game_id, winner, 1, None).await;
        participant(&pool, game_id, opponent, 2, None).await;
        sqlx::query("INSERT INTO turns (game_id, turn_number) VALUES ($1, 7)")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            award_for_game(&pool, game_id, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        let finished_at: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT finished_at FROM games WHERE game_id = $1")
                .bind(game_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let row = sqlx::query!(
            "SELECT achievement, battlesnake_id, game_id, turn_number, live, earned_at FROM achievement_earns WHERE user_id = $1",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.achievement, "first_win");
        assert_eq!(row.battlesnake_id, Some(winner));
        assert_eq!(row.game_id, Some(game_id));
        assert_eq!(row.turn_number, Some(7));
        assert!(row.live);
        assert_eq!(row.earned_at, finished_at);
        let events = crate::test_capture::Capture::shared().events("achievement_earned", owner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "first_win");
        assert_eq!(events[0]["snake_name"], "provenance winner");
        assert_eq!(events[0]["kind"], "getting_started");
        assert_eq!(events[0]["live"], "true");
        assert_eq!(events[0]["first"], "true");
        assert_eq!(events[0]["game_id"], game_id.to_string());
        assert_eq!(events[0]["battlesnake_id"], winner.to_string());
        assert_eq!(
            award_for_game(&pool, game_id, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1")
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 1);
        let events = crate::test_capture::Capture::shared().events("achievement_earned", owner);
        assert_eq!(events.len(), 1);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn second_live_earner_is_not_first(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let first_owner = user(&pool, 1669106).await;
        let second_owner = user(&pool, 1669107).await;
        let rival = user(&pool, 1669108).await;
        let first_snake = snake(&pool, first_owner, "first earner").await;
        let second_snake = snake(&pool, second_owner, "second earner").await;
        let rival_snake = snake(&pool, rival, "not first rival").await;
        let one = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, one, first_snake, 1, None).await;
        participant(&pool, one, rival_snake, 2, None).await;
        assert_eq!(
            award_for_game(&pool, one, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        let two = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, two, second_snake, 1, None).await;
        participant(&pool, two, rival_snake, 2, None).await;
        assert_eq!(
            award_for_game(&pool, two, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        let first_events =
            crate::test_capture::Capture::shared().events("achievement_earned", first_owner);
        assert_eq!(first_events.len(), 1);
        assert_eq!(first_events[0]["first"], "true");
        let second_events =
            crate::test_capture::Capture::shared().events("achievement_earned", second_owner);
        assert_eq!(second_events.len(), 1);
        assert_eq!(second_events[0]["first"], "false");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backfilled_holder_means_next_live_earn_is_not_first(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let holder = user(&pool, 1669109).await;
        let earner = user(&pool, 1669110).await;
        let rival = user(&pool, 1669111).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source, created_at) VALUES ($1, 'head', 'frog', 'achievement', NOW() - INTERVAL '10 days')",
        )
        .bind(holder)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            backfill_earns_from_grants(&pool, def_release)
                .await
                .unwrap(),
            1
        );
        let holder_row = sqlx::query!(
            "SELECT live, game_id, earned_at FROM achievement_earns WHERE user_id = $1",
            holder,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!holder_row.live);
        assert!(holder_row.game_id.is_none());
        let winner = snake(&pool, earner, "late earner").await;
        let opponent = snake(&pool, rival, "late rival").await;
        let game_id = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, game_id, winner, 1, None).await;
        participant(&pool, game_id, opponent, 2, None).await;
        assert_eq!(
            award_for_game(&pool, game_id, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        let events = crate::test_capture::Capture::shared().events("achievement_earned", earner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["first"], "false");
        let holder_after = sqlx::query!(
            "SELECT live, game_id, earned_at FROM achievement_earns WHERE user_id = $1",
            holder,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(holder_after.earned_at, holder_row.earned_at);
        assert!(!holder_after.live);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn reconcile_attributes_each_achievement_to_its_own_game(pool: PgPool) {
        let owner = user(&pool, 1669112).await;
        let rival = user(&pool, 1669113).await;
        let winner = snake(&pool, owner, "attributed winner").await;
        let second = snake(&pool, rival, "attributed second").await;
        let third = snake(&pool, rival, "attributed third").await;
        let fourth = snake(&pool, rival, "attributed fourth").await;
        let two = game(&pool, "Standard", "finished", Some(1)).await;
        participant(&pool, two, winner, 1, None).await;
        participant(&pool, two, second, 2, None).await;
        let four = game(&pool, GameType::Constrictor.as_str(), "finished", Some(0)).await;
        participant(&pool, four, winner, 1, None).await;
        participant(&pool, four, second, 2, None).await;
        participant(&pool, four, third, 3, None).await;
        participant(&pool, four, fourth, 4, None).await;
        assert_eq!(
            reconcile_recent_achievements(&pool, def_release)
                .await
                .unwrap(),
            5
        );
        let rows: Vec<(String, bool, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "SELECT achievement, live, game_id, battlesnake_id FROM achievement_earns WHERE user_id = $1",
        )
        .bind(owner)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 3);
        for (achievement, live, game_id, battlesnake_id) in rows {
            assert!(live, "{achievement} should be live");
            assert_eq!(battlesnake_id, Some(winner));
            match achievement.as_str() {
                "first_win" => assert_eq!(game_id, Some(two)),
                "constrictor_champ" | "crowd_pleaser" => assert_eq!(game_id, Some(four)),
                other => panic!("unexpected achievement {other}"),
            }
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backfill_earns_from_grants_records_holders_once_and_silently(pool: PgPool) {
        let full = user(&pool, 1669114).await;
        let partial = user(&pool, 1669115).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source, created_at) VALUES ($1, 'head', 'turtle', 'achievement', NOW() - INTERVAL '9 days'), ($1, 'tail', 'turtle', 'achievement', NOW() - INTERVAL '9 days')",
        )
        .bind(full)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source, created_at) VALUES ($1, 'head', 'judge', 'achievement', NOW() - INTERVAL '5 days')",
        )
        .bind(partial)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            backfill_earns_from_grants(&pool, def_release)
                .await
                .unwrap(),
            2
        );
        let full_grant_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "SELECT MIN(created_at) FROM customization_grants WHERE user_id = $1 AND slug = 'turtle'",
        )
        .bind(full)
        .fetch_one(&pool)
        .await
        .unwrap();
        let full_row = sqlx::query!(
            "SELECT achievement, battlesnake_id, game_id, turn_number, live, earned_at FROM achievement_earns WHERE user_id = $1",
            full,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(full_row.achievement, "slow_and_steady");
        assert!(!full_row.live);
        assert!(full_row.battlesnake_id.is_none());
        assert!(full_row.game_id.is_none());
        assert!(full_row.turn_number.is_none());
        assert_eq!(full_row.earned_at, full_grant_at);
        let partial_grant_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "SELECT created_at FROM customization_grants WHERE user_id = $1 AND slug = 'judge'",
        )
        .bind(partial)
        .fetch_one(&pool)
        .await
        .unwrap();
        let partial_row = sqlx::query!(
            "SELECT achievement, earned_at FROM achievement_earns WHERE user_id = $1",
            partial,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(partial_row.achievement, "ladder_regular");
        assert_eq!(partial_row.earned_at, partial_grant_at);
        let partial_tails: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1 AND customization_type = 'tail'",
        )
        .bind(partial)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(partial_tails, 0);
        let side_effects: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications), \
                    (SELECT COUNT(*) FROM notification_emails), \
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(side_effects, (0, 0, 0));
        assert_eq!(
            backfill_earns_from_grants(&pool, def_release)
                .await
                .unwrap(),
            0
        );
        let full_row_again = sqlx::query!(
            "SELECT live, game_id, earned_at FROM achievement_earns WHERE user_id = $1",
            full,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(full_row_again.earned_at, full_row.earned_at);
        assert_eq!(full_row_again.live, full_row.live);
        assert_eq!(full_row_again.game_id, full_row.game_id);
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM achievement_earns")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(total, 2);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backfill_achievements_job_records_earns_without_cursor_reset(pool: PgPool) {
        let holder = user(&pool, 1669116).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source, created_at) VALUES ($1, 'head', 'turtle', 'achievement', NOW() - INTERVAL '9 days'), ($1, 'tail', 'turtle', 'achievement', NOW() - INTERVAL '9 days')",
        )
        .bind(holder)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE achievement_backfill_cursor SET completed_at = NOW() WHERE singleton = TRUE",
        )
        .execute(&pool)
        .await
        .unwrap();
        let state = crate::state::AppState::test_from_pool(pool.clone());
        use cja::jobs::Job as _;
        crate::jobs::BackfillAchievementsJob
            .run(state)
            .await
            .unwrap();
        let row = sqlx::query!(
            "SELECT achievement, live FROM achievement_earns WHERE user_id = $1",
            holder,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.achievement, "slow_and_steady");
        assert!(!row.live);
        let completed_at: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT completed_at FROM achievement_backfill_cursor WHERE singleton = TRUE",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(completed_at.is_some());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn other_source_items_never_count_as_earned(pool: PgPool) {
        let token_holder = user(&pool, 1669117).await;
        let code_holder = user(&pool, 1669118).await;
        let rival = user(&pool, 1669119).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'frog', 'token')",
        )
        .bind(token_holder)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'monkey', 'code'), ($1, 'tail', 'monkey', 'code')",
        )
        .bind(code_holder)
        .execute(&pool)
        .await
        .unwrap();
        let token_snake = snake(&pool, token_holder, "token holder snake").await;
        let code_snake = snake(&pool, code_holder, "code holder snake").await;
        let rival_one = snake(&pool, rival, "other source rival one").await;
        let rival_two = snake(&pool, rival, "other source rival two").await;
        let rival_three = snake(&pool, rival, "other source rival three").await;
        let rival_four = snake(&pool, rival, "other source rival four").await;
        let token_win = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, token_win, token_snake, 1, None).await;
        participant(&pool, token_win, rival_one, 2, None).await;
        let code_win = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, code_win, code_snake, 1, None).await;
        participant(&pool, code_win, rival_two, 2, None).await;
        participant(&pool, code_win, rival_three, 3, None).await;
        participant(&pool, code_win, rival_four, 4, None).await;

        assert_eq!(
            backfill_earns_from_grants(&pool, def_release)
                .await
                .unwrap(),
            0
        );
        sqlx::query("UPDATE achievement_backfill_cursor SET after_user_id = NULL, completed_at = NULL WHERE singleton = TRUE")
            .execute(&pool)
            .await
            .unwrap();
        loop {
            let page = backfill_achievement_page(&pool, def_release).await.unwrap();
            if page.complete {
                break;
            }
        }
        let token_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1")
                .bind(token_holder)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(token_rows, 0);
        let code_crowd: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
        )
        .bind(code_holder)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(code_crowd, 0);
        let code_first = sqlx::query!(
            "SELECT live, game_id, turn_number FROM achievement_earns WHERE user_id = $1 AND achievement = 'first_win'",
            code_holder,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!code_first.live);
        assert!(code_first.game_id.is_none());
        assert!(code_first.turn_number.is_none());
        assert!(has(&grants(&pool, code_holder).await, Head::KIND, "frog"));
        let side_effects: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications), \
                    (SELECT COUNT(*) FROM notification_emails), \
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(side_effects, (0, 0, 0));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backfill_rule_fire_records_partial_other_source_holder(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let partial = user(&pool, 1669120).await;
        let rival = user(&pool, 1669121).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'monkey', 'code')",
        )
        .bind(partial)
        .execute(&pool)
        .await
        .unwrap();
        let own = snake(&pool, partial, "partial holder snake").await;
        let rival_two = snake(&pool, rival, "partial rival two").await;
        let rival_three = snake(&pool, rival, "partial rival three").await;
        let rival_four = snake(&pool, rival, "partial rival four").await;
        let win = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, win, own, 1, None).await;
        participant(&pool, win, rival_two, 2, None).await;
        participant(&pool, win, rival_three, 3, None).await;
        participant(&pool, win, rival_four, 4, None).await;
        sqlx::query("UPDATE achievement_backfill_cursor SET after_user_id = NULL, completed_at = NULL WHERE singleton = TRUE")
            .execute(&pool)
            .await
            .unwrap();
        loop {
            let page = backfill_achievement_page(&pool, def_release).await.unwrap();
            if page.complete {
                break;
            }
        }
        assert!(grants(&pool, partial).await.contains(&(
            Tail::KIND.to_string(),
            "monkey".to_string(),
            "achievement".to_string()
        )));
        let row = sqlx::query!(
            "SELECT battlesnake_id, game_id, turn_number, live, earned_at FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            partial,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!row.live);
        assert!(row.battlesnake_id.is_none());
        assert!(row.game_id.is_none());
        assert!(row.turn_number.is_none());
        let tail_grant_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "SELECT created_at FROM customization_grants WHERE user_id = $1 AND customization_type = 'tail' AND slug = 'monkey'",
        )
        .bind(partial)
        .fetch_one(&pool)
        .await
        .unwrap();
        let delta = (row.earned_at - tail_grant_at).num_milliseconds().abs();
        assert!(
            delta < 5_000,
            "crowd_pleaser earned_at {delta}ms from tail grant"
        );
        let first_win = sqlx::query!(
            "SELECT live FROM achievement_earns WHERE user_id = $1 AND achievement = 'first_win'",
            partial,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!first_win.live);
        let side_effects: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications), \
                    (SELECT COUNT(*) FROM notification_emails), \
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(side_effects, (0, 0, 0));
        assert!(
            crate::test_capture::Capture::shared()
                .events("achievement_earned", partial)
                .is_empty()
        );
        // Re-running both backfill paths leaves counts and earned_at unchanged.
        loop {
            let page = backfill_achievement_page(&pool, def_release).await.unwrap();
            if page.complete {
                break;
            }
        }
        assert_eq!(
            backfill_earns_from_grants(&pool, def_release)
                .await
                .unwrap(),
            0
        );
        let rows_after: Vec<(String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "SELECT achievement, earned_at FROM achievement_earns WHERE user_id = $1 ORDER BY achievement",
        )
        .bind(partial)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows_after.len(), 2);
        let crowd_again = sqlx::query!(
            "SELECT earned_at FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            partial,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(crowd_again.earned_at, row.earned_at);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn live_win_earns_recorded_for_other_source_holders(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1669122).await;
        let rival = user(&pool, 1669123).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'frog', 'code')",
        )
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let winner = snake(&pool, owner, "code frog winner").await;
        let opponent = snake(&pool, rival, "code frog opponent").await;
        let game_id = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, game_id, winner, 1, None).await;
        participant(&pool, game_id, opponent, 2, None).await;
        assert_eq!(
            award_for_game(&pool, game_id, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let notified: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(notified, 0);
        let row = sqlx::query!(
            "SELECT battlesnake_id, game_id, turn_number, live FROM achievement_earns WHERE user_id = $1",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.battlesnake_id, Some(winner));
        assert_eq!(row.game_id, Some(game_id));
        assert_eq!(row.turn_number, None);
        assert!(row.live);
        let events = crate::test_capture::Capture::shared().events("achievement_earned", owner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "first_win");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn count_based_live_earn_recorded_for_other_source_both_owner(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1669124).await;
        let rival = user(&pool, 1669125).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'turtle', 'play_import'), ($1, 'tail', 'turtle', 'play_import')",
        )
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let own = snake(&pool, owner, "imported turtle").await;
        let own_entry = entry(&pool, own).await;
        let peer = snake(&pool, rival, "turtle peer").await;
        seed_games(
            &pool,
            own,
            Some(own_entry),
            Some(peer),
            2_999,
            2,
            "finished",
        )
        .await;
        // The peer wins the milestone game; pre-owned frog keeps its award a
        // no-op so the owner's counts stay the only side effects.
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'frog', 'admin')",
        )
        .bind(rival)
        .execute(&pool)
        .await
        .unwrap();
        let milestone = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, milestone, own, 2, Some(own_entry)).await;
        participant(&pool, milestone, peer, 1, None).await;
        assert_eq!(
            award_for_game(&pool, milestone, "https://arena.example", def_release)
                .await
                .unwrap(),
            0
        );
        let row = sqlx::query!(
            "SELECT battlesnake_id, game_id, turn_number, live FROM achievement_earns WHERE user_id = $1 AND achievement = 'slow_and_steady'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.battlesnake_id, Some(own));
        assert_eq!(row.game_id, Some(milestone));
        assert_eq!(row.turn_number, None);
        assert!(row.live);
        let owner_grants = grants(&pool, owner).await;
        assert!(
            owner_grants
                .iter()
                .all(|(_, _, source)| source != "achievement")
        );
        let notified: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(notified, 0);
        let events = crate::test_capture::Capture::shared().events("achievement_earned", owner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "slow_and_steady");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn reconcile_records_live_earns_without_notifying(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1669126).await;
        let rival = user(&pool, 1669127).await;
        let own = snake(&pool, owner, "reconcile turtle").await;
        let own_entry = entry(&pool, own).await;
        let peer = snake(&pool, rival, "reconcile peer").await;
        seed_games(
            &pool,
            own,
            Some(own_entry),
            Some(peer),
            2_999,
            2,
            "finished",
        )
        .await;
        let window = game(&pool, "Standard", "finished", Some(1)).await;
        participant(&pool, window, own, 2, Some(own_entry)).await;
        participant(&pool, window, peer, 1, None).await;
        let before: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications), \
                    (SELECT COUNT(*) FROM notification_emails), \
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            reconcile_recent_achievements(&pool, def_release)
                .await
                .unwrap(),
            3
        );
        let row = sqlx::query!(
            "SELECT battlesnake_id, game_id, live FROM achievement_earns WHERE user_id = $1 AND achievement = 'slow_and_steady'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.battlesnake_id, Some(own));
        assert_eq!(row.game_id, Some(window));
        assert!(row.live);
        let events = crate::test_capture::Capture::shared().events("achievement_earned", owner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "slow_and_steady");
        assert_eq!(events[0]["snake_name"], "reconcile turtle");
        let after: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM notifications), \
                    (SELECT COUNT(*) FROM notification_emails), \
                    (SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn achievement_slugs_and_kinds_are_stable() {
        let slugs: Vec<_> = Achievement::ALL.iter().map(|a| a.slug()).collect();
        assert_eq!(
            slugs,
            vec![
                "first_win",
                "slow_and_steady",
                "constrictor_champ",
                "crowd_pleaser",
                "ladder_regular"
            ]
        );
        let unique: HashSet<_> = slugs.iter().copied().collect();
        assert_eq!(unique.len(), Achievement::ALL.len());
        for achievement in Achievement::ALL {
            assert_eq!(achievement.kind(), "getting_started");
        }
        // Share URLs name achievements by slug; both directions are stable.
        for achievement in Achievement::ALL {
            assert_eq!(
                Achievement::from_slug(achievement.slug()),
                Some(achievement)
            );
        }
        assert_eq!(Achievement::from_slug("nope"), None);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn earn_recording_failure_never_costs_a_grant(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let a = user(&pool, 1669101).await;
        let b = user(&pool, 1669102).await;
        let c = user(&pool, 1669103).await;
        let rival = user(&pool, 1669128).await;
        let a_snake = snake(&pool, a, "savepoint a").await;
        let b_snake = snake(&pool, b, "savepoint b").await;
        let c_snake = snake(&pool, c, "savepoint c").await;
        let rival_a = snake(&pool, rival, "savepoint rival a").await;
        let rival_b = snake(&pool, rival, "savepoint rival b").await;
        let rival_c = snake(&pool, rival, "savepoint rival c").await;
        sqlx::query(
            "CREATE FUNCTION reject_achievement_earn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected earn failure'; END $$",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_achievement_earn BEFORE INSERT ON achievement_earns FOR EACH ROW EXECUTE FUNCTION reject_achievement_earn()",
        )
        .execute(&pool)
        .await
        .unwrap();

        // A live award survives an earn-recording failure.
        let a_game = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, a_game, a_snake, 1, None).await;
        participant(&pool, a_game, rival_a, 2, None).await;
        assert_eq!(
            award_for_game(&pool, a_game, "https://arena.example", def_release)
                .await
                .unwrap(),
            1
        );
        assert!(has(&grants(&pool, a).await, Head::KIND, "frog"));
        let a_notified: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(a_notified, 1);
        let a_emails: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM notification_emails e JOIN notifications n USING (notification_id) WHERE n.user_id = $1",
        )
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(a_emails, 1);
        let email_jobs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'SendNotificationEmailJob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(email_jobs, 1);
        let a_earns: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(a_earns, 0);
        assert!(
            crate::test_capture::Capture::shared()
                .events("achievement_earned", a)
                .is_empty()
        );
        // DEV-2869 (review r2): the earn savepoint rolled back, so no
        // share page exists for the unlock — the notification keeps the
        // achievements-page link (which always renders) and the email
        // keeps its pre-DEV-2869 shape (no Share-it action). The share
        // page 404ing below is exactly why the fallback is required.
        let (a_link, a_text): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT n.link, e.text FROM notifications n JOIN notification_emails e USING (notification_id) \
             WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
        )
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            a_link.as_deref(),
            Some(crate::notifications::LEGACY_ACHIEVEMENT_LINK)
        );
        assert!(!a_text.unwrap().contains("Share it:"));
        let share_state = crate::state::AppState::test_from_pool(pool.clone());
        assert_eq!(
            award_get(&share_state, &format!("/achievements/first_win/{a}")).await,
            axum::http::StatusCode::NOT_FOUND
        );

        // Reconciliation completes for another owner with the trigger armed.
        let b_game = game(&pool, "Standard", "finished", Some(1)).await;
        participant(&pool, b_game, b_snake, 1, None).await;
        participant(&pool, b_game, rival_b, 2, None).await;
        reconcile_recent_achievements(&pool, def_release)
            .await
            .unwrap();
        assert!(has(&grants(&pool, b).await, Head::KIND, "frog"));
        assert!(has(&grants(&pool, a).await, Head::KIND, "frog"));
        let earns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM achievement_earns")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(earns, 0);

        // The backfill job survives too: its earn statement and its pages log
        // and continue, and the cursor still completes.
        let c_game = game(&pool, "Standard", "finished", Some(0)).await;
        participant(&pool, c_game, c_snake, 1, None).await;
        participant(&pool, c_game, rival_c, 2, None).await;
        sqlx::query("UPDATE achievement_backfill_cursor SET after_user_id = NULL, completed_at = NULL WHERE singleton = TRUE")
            .execute(&pool)
            .await
            .unwrap();
        let state = crate::state::AppState::test_from_pool(pool.clone());
        use cja::jobs::Job as _;
        crate::jobs::BackfillAchievementsJob
            .run(state)
            .await
            .unwrap();
        let completed_at: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT completed_at FROM achievement_backfill_cursor WHERE singleton = TRUE",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(completed_at.is_some());
        assert!(has(&grants(&pool, c).await, Head::KIND, "frog"));
        let earns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM achievement_earns")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(earns, 0);

        // Once recording works again, the job-top statement backfills every
        // holder with a grant-dated, non-live row.
        sqlx::query("DROP TRIGGER reject_achievement_earn ON achievement_earns")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP FUNCTION reject_achievement_earn()")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            backfill_earns_from_grants(&pool, def_release)
                .await
                .unwrap(),
            3
        );
        for owner in [a, b, c] {
            let row = sqlx::query!(
                "SELECT game_id, turn_number, live, earned_at FROM achievement_earns WHERE user_id = $1 AND achievement = 'first_win'",
                owner,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(!row.live);
            assert!(row.game_id.is_none());
            assert!(row.turn_number.is_none());
            let grant_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
                "SELECT created_at FROM customization_grants WHERE user_id = $1 AND slug = 'frog'",
            )
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(row.earned_at, grant_at);
        }
    }

    // --- DEV-2119: scheduled release gates ---------------------------------

    /// A game that STARTED before the achievement's release never earns it,
    /// even if it finishes after — and the release passing does not
    /// resurrect old games.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn scheduled_achievement_never_earns_from_pre_release_game(pool: PgPool) {
        let owner = user(&pool, 1669601).await;
        let winner = snake(&pool, owner, "pre release winner").await;
        let rivals = [
            snake(&pool, user(&pool, 1669602).await, "r1").await,
            snake(&pool, user(&pool, 1669603).await, "r2").await,
            snake(&pool, user(&pool, 1669604).await, "r3").await,
        ];
        let game_id = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        // Started 2 hours ago — before every release below.
        sqlx::query("UPDATE games SET created_at = NOW() - INTERVAL '2 hours' WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        participant(&pool, game_id, winner, 1, None).await;
        for (index, rival) in rivals.iter().enumerate() {
            participant(
                &pool,
                game_id,
                *rival,
                i32::try_from(index + 2).unwrap(),
                None,
            )
            .await;
        }

        // Capture `now` AFTER seeding (fixture-clock rule (a)).
        let now = chrono::Utc::now();
        let schedules_crowd_pleaser = |release: super::Release| {
            move |a: Achievement| {
                if a == Achievement::CrowdPleaser {
                    release.clone()
                } else {
                    super::Release::LIVE
                }
            }
        };

        let inserted = award_for_game(
            &pool,
            game_id,
            "https://arena.example",
            schedules_crowd_pleaser(super::Release::scheduled(
                None,
                now + chrono::Duration::hours(1),
            )),
        )
        .await
        .unwrap();
        // FirstWin still grants (the gate is selective, not a blanket skip).
        assert_eq!(inserted, 1);
        assert!(has(&grants(&pool, owner).await, Head::KIND, "frog"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'first_win'",
            )
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            1
        );
        // CrowdPleaser: no grants, no earn, no notification.
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "monkey"));
        assert!(!has(&grants(&pool, owner).await, Tail::KIND, "monkey"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notifications WHERE user_id = $1",)
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap(),
            1,
            "only the FirstWin notification"
        );

        // Release passing does not resurrect old games: the release is now
        // in the past but still AFTER the game started.
        award_for_game(
            &pool,
            game_id,
            "https://arena.example",
            schedules_crowd_pleaser(super::Release::scheduled(
                None,
                now - chrono::Duration::hours(1),
            )),
        )
        .await
        .unwrap();
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "monkey"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0
        );
    }

    /// The same code, only the clock relationship changed: a game that
    /// started after release earns — the no-leak proof for the
    /// achievement family ("at release time it appears and works without
    /// a deploy").
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn scheduled_achievement_earns_from_post_release_game(pool: PgPool) {
        let owner = user(&pool, 1669611).await;
        let winner = snake(&pool, owner, "post release winner").await;
        let rivals = [
            snake(&pool, user(&pool, 1669612).await, "r1").await,
            snake(&pool, user(&pool, 1669613).await, "r2").await,
            snake(&pool, user(&pool, 1669614).await, "r3").await,
        ];
        let game_id = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        // Started 30 minutes ago — after the release below.
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '30 minutes' WHERE game_id = $1",
        )
        .bind(game_id)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, game_id, winner, 1, None).await;
        for (index, rival) in rivals.iter().enumerate() {
            participant(
                &pool,
                game_id,
                *rival,
                i32::try_from(index + 2).unwrap(),
                None,
            )
            .await;
        }

        let inserted = award_for_game(&pool, game_id, "https://arena.example", |a| {
            if a == Achievement::CrowdPleaser {
                super::Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1))
            } else {
                super::Release::LIVE
            }
        })
        .await
        .unwrap();
        // Monkey granted, crowd_pleaser earned (live, with provenance), one
        // more notification (grouped in the same run as FirstWin).
        assert_eq!(inserted, 3);
        assert!(has(&grants(&pool, owner).await, Head::KIND, "monkey"));
        assert!(has(&grants(&pool, owner).await, Tail::KIND, "monkey"));
        let earn = sqlx::query!(
            "SELECT live, game_id FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(earn.live);
        assert_eq!(earn.game_id, Some(game_id));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notifications WHERE user_id = $1",)
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap(),
            1,
            "one notification, grouped in the same run"
        );
    }

    /// Backfill never touches scheduled achievements; the both-items-held
    /// verification branch (record_earns) is gated too; an empty provenance
    /// slot fails closed for scheduled achievements.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn backfill_and_held_items_respect_the_gate(pool: PgPool) {
        // (a) Backfill: a user with a qualifying historical win (started
        // before the schedule) gets nothing for the scheduled achievement,
        // while live achievements backfill as today.
        let backfill_owner = user(&pool, 1669621).await;
        let backfill_snake = snake(&pool, backfill_owner, "backfill snake").await;
        let historical = game(&pool, GameType::Standard.as_str(), "finished", Some(3)).await;
        participant(&pool, historical, backfill_snake, 1, None).await;
        let opponent = snake(&pool, user(&pool, 1669622).await, "backfill opponent").await;
        participant(&pool, historical, opponent, 2, None).await;
        let mut conn = pool.acquire().await.unwrap();
        let schedule =
            super::Release::scheduled(None, chrono::Utc::now() + chrono::Duration::hours(1));
        award_owner(&mut conn, backfill_owner, None, |a| {
            if a == Achievement::CrowdPleaser {
                schedule.clone()
            } else {
                super::Release::LIVE
            }
        })
        .await
        .unwrap();
        assert!(has(
            &grants(&pool, backfill_owner).await,
            Head::KIND,
            "frog"
        ));
        assert!(!has(
            &grants(&pool, backfill_owner).await,
            Head::KIND,
            "monkey"
        ));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(backfill_owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0
        );
        drop(conn);

        // (b) Both-items-held: a user holding BOTH monkey items from
        // source = 'admin', no earn row, then a pre-release-started
        // 4-snake win: no crowd_pleaser earn row appears (record_earns'
        // gate — the branch the fire gate never sees). FirstWin behaves
        // normally for a user not holding both frog items.
        let holder = user(&pool, 1669623).await;
        for (kind, slug) in [("head", "monkey"), ("tail", "monkey")] {
            sqlx::query(
                "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'admin') ON CONFLICT DO NOTHING",
            )
            .bind(holder)
            .bind(kind)
            .bind(slug)
            .execute(&pool)
            .await
            .unwrap();
        }
        let holder_snake = snake(&pool, holder, "both items held").await;
        let pre_release = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        sqlx::query("UPDATE games SET created_at = NOW() - INTERVAL '2 hours' WHERE game_id = $1")
            .bind(pre_release)
            .execute(&pool)
            .await
            .unwrap();
        participant(&pool, pre_release, holder_snake, 1, None).await;
        for index in 0..3 {
            let rival = snake(
                &pool,
                user(&pool, 1669624 + i64::from(index)).await,
                &format!("held rival {index}"),
            )
            .await;
            participant(&pool, pre_release, rival, 2 + index, None).await;
        }
        let schedule =
            super::Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1));
        award_for_game(&pool, pre_release, "https://arena.example", |a| {
            if a == Achievement::CrowdPleaser {
                schedule.clone()
            } else {
                super::Release::LIVE
            }
        })
        .await
        .unwrap();
        assert!(has(&grants(&pool, holder).await, Head::KIND, "frog"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(holder)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0,
            "both-items-held branch gated: the slot game started pre-release"
        );

        // (c) Empty-slot fail-closed: a user holding an achievement-source
        // grant for a future-scheduled achievement's reward WINS a 2-snake
        // game. FirstWin fires (proving record_earns really ran for this
        // owner), but CrowdPleaser's provenance slot stays empty (2 < 4
        // participants), and the gate must refuse the
        // achievement-source-grant branch of record_earns.
        let grant_holder = user(&pool, 1669631).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'monkey', 'achievement') ON CONFLICT DO NOTHING",
        )
        .bind(grant_holder)
        .execute(&pool)
        .await
        .unwrap();
        let grant_holder_snake = snake(&pool, grant_holder, "grant holder").await;
        let fire = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        participant(&pool, fire, grant_holder_snake, 1, None).await;
        let grant_rival = snake(&pool, user(&pool, 1669632).await, "grant holder rival").await;
        participant(&pool, fire, grant_rival, 2, None).await;
        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        award_for_game(&pool, fire, "https://arena.example", |a| {
            if a == Achievement::CrowdPleaser {
                super::Release::scheduled(None, future)
            } else {
                super::Release::LIVE
            }
        })
        .await
        .unwrap();
        // The call really went through record_earns: FirstWin earned and
        // granted for this owner.
        assert!(has(&grants(&pool, grant_holder).await, Head::KIND, "frog"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'first_win'",
            )
            .bind(grant_holder)
            .fetch_one(&pool)
            .await
            .unwrap(),
            1,
            "FirstWin earned: record_earns ran for the grant holder"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(grant_holder)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0,
            "empty provenance slot fails closed for scheduled achievements"
        );
    }

    /// Reconcile's 2-hour window straddles a release: only the
    /// post-release-started game earns, and the pre-release one never
    /// does — the documented self-heal at the reconcile seam.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn reconcile_straddle_only_post_release_game_earns(pool: PgPool) {
        let early_owner = user(&pool, 1669641).await;
        let late_owner = user(&pool, 1669642).await;
        let early_snake = snake(&pool, early_owner, "early straddler").await;
        let late_snake = snake(&pool, late_owner, "late straddler").await;
        let rivals = [
            user(&pool, 1669643).await,
            user(&pool, 1669644).await,
            user(&pool, 1669645).await,
            user(&pool, 1669646).await,
        ];
        let mut rival_snakes = Vec::new();
        for (index, rival) in rivals.iter().enumerate() {
            rival_snakes.push(snake(&pool, *rival, &format!("straddle rival {index}")).await);
        }

        // Release falls between the two games' starts. Both qualify (4
        // snakes, placement 1). Reconcile's window includes both.
        let now = chrono::Utc::now();
        let early = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '90 minutes' WHERE game_id = $1",
        )
        .bind(early)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, early, early_snake, 1, None).await;
        for (index, snake_id) in rival_snakes.iter().take(3).enumerate() {
            participant(
                &pool,
                early,
                *snake_id,
                i32::try_from(index + 2).unwrap(),
                None,
            )
            .await;
        }
        let late = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '30 minutes' WHERE game_id = $1",
        )
        .bind(late)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, late, late_snake, 1, None).await;
        for (index, snake_id) in rival_snakes.iter().skip(1).take(3).enumerate() {
            participant(
                &pool,
                late,
                *snake_id,
                i32::try_from(index + 2).unwrap(),
                None,
            )
            .await;
        }

        let schedule = super::Release::scheduled(None, now - chrono::Duration::hours(1));
        reconcile_recent_achievements(&pool, |a| {
            if a == Achievement::CrowdPleaser {
                schedule.clone()
            } else {
                super::Release::LIVE
            }
        })
        .await
        .unwrap();
        // The early owner's slot game is the pre-release one: gated.
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(early_owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0,
            "pre-release-started game never earns through reconcile"
        );
        // The late owner's slot game started post-release: earned.
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(late_owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            1,
            "post-release-started game earns through reconcile"
        );
    }

    /// The same-user straddle: when a user's EARLIEST qualifying game in
    /// reconcile's window started pre-release and a later one started
    /// post-release, the provenance slot holds the pre-release game and
    /// the earn is DEFERRED this tick (the documented self-heal: the
    /// post-release game earns once the window slides or through its own
    /// `AwardAchievementsForGameJob` run). The pre-release game never
    /// earns either way.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn reconcile_straddle_same_user_defers_the_earn(pool: PgPool) {
        let owner = user(&pool, 1669651).await;
        let winner = snake(&pool, owner, "same-user straddler").await;
        let rivals = [
            user(&pool, 1669652).await,
            user(&pool, 1669653).await,
            user(&pool, 1669654).await,
            user(&pool, 1669655).await,
        ];
        let mut rival_snakes = Vec::new();
        for (index, rival) in rivals.iter().enumerate() {
            rival_snakes.push(snake(&pool, *rival, &format!("same-user rival {index}")).await);
        }

        // Both games finish inside the 2-hour window and the user wins
        // both outright with 4 snakes. The early game finishes FIRST (it
        // fills the crowd slot); its start predates the release, the late
        // game's start postdates it. Release falls between the two starts.
        let early = game(&pool, GameType::Standard.as_str(), "finished", Some(1)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '90 minutes' WHERE game_id = $1",
        )
        .bind(early)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, early, winner, 1, None).await;
        for (index, snake_id) in rival_snakes.iter().take(3).enumerate() {
            participant(
                &pool,
                early,
                *snake_id,
                i32::try_from(index + 2).unwrap(),
                None,
            )
            .await;
        }
        let late = game(&pool, GameType::Standard.as_str(), "finished", Some(0)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '30 minutes' WHERE game_id = $1",
        )
        .bind(late)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, late, winner, 1, None).await;
        for (index, snake_id) in rival_snakes.iter().skip(1).take(3).enumerate() {
            participant(
                &pool,
                late,
                *snake_id,
                i32::try_from(index + 2).unwrap(),
                None,
            )
            .await;
        }

        // Captured after seeding: DB-side NOW() rows land before this.
        let now = chrono::Utc::now();
        let schedule = super::Release::scheduled(None, now - chrono::Duration::minutes(45));
        reconcile_recent_achievements(&pool, |a| {
            if a == Achievement::CrowdPleaser {
                schedule.clone()
            } else {
                super::Release::LIVE
            }
        })
        .await
        .unwrap();
        // The slot holds the pre-release-started game, so no earn and no
        // grant this tick — the deferral, not a leak.
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'crowd_pleaser'",
            )
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0,
            "earliest-window slot is the pre-release game: the earn defers"
        );
        assert!(!has(&grants(&pool, owner).await, Head::KIND, "monkey"));
        // FirstWin is LIVE, so the same call still earns it — the deferral
        // is specific to the scheduled achievement.
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1 AND achievement = 'first_win'",
            )
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap(),
            1,
            "live achievements are unaffected by the straddle"
        );
    }

    /// Long enough that a slow CI runner can't time a count out.
    const GENEROUS_BUDGET: Duration = Duration::from_secs(60);

    async fn progress_within(
        pool: &PgPool,
        owner: Uuid,
        budget: Duration,
    ) -> HashMap<Achievement, i64> {
        let counter = ProgressCounter::new(pool);
        collect_progress_counts(
            Some(owner),
            |_| false,
            def_release,
            budget,
            |user_id, rule, deadline| counter.count(user_id, rule, deadline),
        )
        .await
    }

    async fn progress(pool: &PgPool, owner: Uuid) -> HashMap<Achievement, i64> {
        progress_within(pool, owner, GENEROUS_BUDGET).await
    }

    /// The counts share one connection. Neither their timeout nor their
    /// transaction may follow it back into the pool.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn progress_counts_leave_the_connection_clean(pool: PgPool) {
        let owner = user(&pool, 3635061).await;
        let single = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let timeout = || {
            sqlx::query_scalar::<_, String>("SELECT current_setting('statement_timeout')")
                .fetch_one(&single)
        };
        let before = timeout().await.unwrap();
        assert_eq!(progress(&single, owner).await, both(0, 0));
        assert_eq!(timeout().await.unwrap(), before);
        // `now()` is fixed inside a transaction, so it only moves outside one.
        let now = || {
            sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("SELECT now()")
                .fetch_one(&single)
        };
        let first = now().await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(now().await.unwrap() > first);
    }

    fn both(games: i64, wins: i64) -> HashMap<Achievement, i64> {
        HashMap::from([
            (Achievement::SlowAndSteady, games),
            (Achievement::LadderRegular, wins),
        ])
    }

    #[test]
    fn count_rules_match_descriptions() {
        let mut counted = Vec::new();
        for achievement in Achievement::ALL {
            let def = achievement.def();
            let Some(rule) = def.count else { continue };
            counted.push(achievement);
            let first_number: String = def
                .description
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit() || *c == ',')
                .filter(|c| *c != ',')
                .collect();
            assert_eq!(first_number, rule.target.to_string(), "{}", def.name);
        }
        assert_eq!(
            counted,
            [Achievement::SlowAndSteady, Achievement::LadderRegular]
        );
    }

    /// The ladder prints all five names and descriptions without a release
    /// check, so a scheduled entry there would leak.
    #[test]
    fn getting_started_ladder_is_never_scheduled() {
        for achievement in Achievement::GETTING_STARTED {
            assert!(
                !achievement.def().release.is_scheduled(),
                "{}",
                achievement.slug()
            );
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn progress_is_zero_without_games(pool: PgPool) {
        let owner = user(&pool, 3635001).await;
        assert_eq!(progress(&pool, owner).await, both(0, 0));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn progress_counts_each_finished_ladder_game_once(pool: PgPool) {
        let owner = user(&pool, 3635011).await;
        let rival_owner = user(&pool, 3635012).await;
        let first = snake(&pool, owner, "first").await;
        let second = snake(&pool, owner, "second").await;
        let rival = snake(&pool, rival_owner, "rival").await;
        let first_entry = entry(&pool, first).await;
        let second_entry = entry(&pool, second).await;
        let (e, r) = (Some(first_entry), Some(rival));
        seed_games(&pool, first, e, r, 2_978, 2, "finished").await;
        seed_games(&pool, first, e, r, 20, 1, "finished").await;
        // Two owned snakes in one game are still one game.
        let shared = game(&pool, "Standard", "finished", None).await;
        participant(&pool, shared, first, 2, e).await;
        participant(&pool, shared, second, 3, Some(second_entry)).await;
        participant(&pool, shared, rival, 1, None).await;
        assert_eq!(progress(&pool, owner).await, both(2_999, 20));

        // Unfinished ladder games and non-ladder games move neither count.
        seed_games(&pool, first, e, r, 3, 1, "waiting").await;
        seed_games(&pool, first, None, r, 4, 1, "finished").await;
        assert_eq!(progress(&pool, owner).await, both(2_999, 20));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn progress_stops_at_the_target(pool: PgPool) {
        let owner = user(&pool, 3635021).await;
        let rival_owner = user(&pool, 3635022).await;
        let owned = snake(&pool, owner, "owned").await;
        let rival = snake(&pool, rival_owner, "rival").await;
        let owned_entry = Some(entry(&pool, owned).await);
        let r = Some(rival);
        seed_games(&pool, owned, owned_entry, r, 1_002, 1, "finished").await;
        seed_games(&pool, owned, owned_entry, r, 2_003, 2, "finished").await;
        assert_eq!(progress(&pool, owner).await, both(3_000, 1_000));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn progress_does_not_count_a_shared_first_place_as_a_win(pool: PgPool) {
        let owner = user(&pool, 3635031).await;
        let rival_owner = user(&pool, 3635032).await;
        let owned = snake(&pool, owner, "owned").await;
        let rival = snake(&pool, rival_owner, "rival").await;
        let owned_entry = Some(entry(&pool, owned).await);
        seed_games(&pool, owned, owned_entry, Some(rival), 3, 1, "finished").await;
        let draw = game(&pool, "Standard", "finished", None).await;
        participant(&pool, draw, owned, 1, owned_entry).await;
        participant(&pool, draw, rival, 1, None).await;
        assert_eq!(progress(&pool, owner).await, both(4, 3));
    }

    /// Historical rows can have no snake id; the ladder entry names the owner.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn progress_counts_rows_owned_only_through_the_ladder_entry(pool: PgPool) {
        let owner = user(&pool, 3635041).await;
        let rival_owner = user(&pool, 3635042).await;
        let owned = snake(&pool, owner, "owned").await;
        let rival = snake(&pool, rival_owner, "rival").await;
        let owned_entry = entry(&pool, owned).await;
        for (placement, rival_placement) in [(1, 2), (2, 1), (2, 1)] {
            let historical = game(&pool, "Standard", "finished", None).await;
            sqlx::query("INSERT INTO game_battlesnakes (game_id, battlesnake_id, leaderboard_entry_id, placement) VALUES ($1, NULL, $2, $3)")
                .bind(historical).bind(owned_entry).bind(placement).execute(&pool).await.unwrap();
            participant(&pool, historical, rival, rival_placement, None).await;
        }
        assert_eq!(progress(&pool, owner).await, both(3, 1));
    }

    /// Wins are checked in two batches split at twice the cap. With 25 games
    /// and a cap of 5, the wins almost never all land in the first batch.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn ladder_wins_are_counted_across_both_peer_batches(pool: PgPool) {
        let owner = user(&pool, 3635061).await;
        let rival_owner = user(&pool, 3635062).await;
        let owned = snake(&pool, owner, "owned").await;
        let rival = snake(&pool, rival_owner, "rival").await;
        let owned_entry = Some(entry(&pool, owned).await);
        seed_games(&pool, owned, owned_entry, Some(rival), 5, 1, "finished").await;
        for _ in 0..20 {
            let draw = game(&pool, "Standard", "finished", None).await;
            participant(&pool, draw, owned, 1, owned_entry).await;
            participant(&pool, draw, rival, 1, None).await;
        }
        let mut conn = pool.acquire().await.unwrap();
        for (cap, expected) in [(1, 1), (4, 4), (5, 5), (6, 5), (100, 5)] {
            assert_eq!(
                distinct_finished_count(&mut conn, owner, cap, true)
                    .await
                    .unwrap(),
                expected,
                "cap {cap}"
            );
        }
    }

    /// Both counts read the locked table, so neither can finish. The page
    /// gives up on them, and the server must stop them too.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn blocked_progress_counts_time_out_and_are_left_out(pool: PgPool) {
        let owner = user(&pool, 3635051).await;
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE leaderboard_entries IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await
            .unwrap();
        let blocked = tokio::time::timeout(
            Duration::from_secs(10),
            progress_within(&pool, owner, Duration::from_millis(200)),
        )
        .await
        .expect("the deadline ends a blocked count");
        assert_eq!(blocked, HashMap::new());
        // The lock is still held, so only `statement_timeout` can end these.
        tokio::time::timeout(Duration::from_secs(10), async {
            while sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
                > 0
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the server stops an abandoned count");
        blocker.rollback().await.unwrap();
        assert_eq!(progress(&pool, owner).await, both(0, 0));
    }

    /// A pool that reaches the test database through a proxy adding
    /// `round_trip` to every request. Holds two idle connections, neither
    /// with a prepared statement.
    async fn distant_pool(pool: &PgPool, round_trip: Duration) -> PgPool {
        let options = pool.connect_options();
        let database = (options.get_host().to_string(), options.get_port());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((app, _)) = listener.accept().await {
                let database = database.clone();
                tokio::spawn(async move {
                    let server = tokio::net::TcpStream::connect(database).await.unwrap();
                    let (mut from_app, mut to_app) = app.into_split();
                    let (mut from_server, mut to_server) = server.into_split();
                    tokio::spawn(
                        async move { tokio::io::copy(&mut from_server, &mut to_app).await },
                    );
                    let mut request = vec![0; 64 * 1024];
                    while let Ok(length @ 1..) = from_app.read(&mut request).await {
                        tokio::time::sleep(round_trip).await;
                        if to_server.write_all(&request[..length]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let distant = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.as_ref().clone().host("127.0.0.1").port(port))
            .await
            .unwrap();
        let (first, second) = tokio::join!(distant.acquire(), distant.acquire());
        drop((first.unwrap(), second.unwrap()));
        while distant.num_idle() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        distant
    }

    /// Games is blocked for its whole share, and its timeout error would take
    /// two more round trips to arrive. Each share is four, and a count on a
    /// fresh connection needs three, so wins only finishes if it doesn't wait
    /// for that error. Unblocked when wins starts, games still finishes late.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_count_blocked_on_a_distant_database_leaves_time_for_the_next(pool: PgPool) {
        let owner = user(&pool, 3_635_071).await;
        let round_trip = Duration::from_millis(400);
        let distant = distant_pool(&pool, round_trip).await;
        let mut lock = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE leaderboard_entries IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        let lock = Mutex::new(Some(lock));
        let counter = ProgressCounter::new(&distant);
        let counts = collect_progress_counts(
            Some(owner),
            |_| false,
            def_release,
            round_trip * 8,
            |user_id, rule, deadline| {
                let (counter, lock) = (&counter, &lock);
                async move {
                    if rule.source == CountSource::FinishedLadderWins {
                        let lock = lock.lock().await.take().unwrap();
                        lock.rollback().await.unwrap();
                    }
                    counter.count(user_id, rule, deadline).await
                }
            },
        )
        .await;
        assert_eq!(counts, both(0, 0));
    }

    /// A count that outlives its share: the next one starts on time anyway,
    /// and the late answer counts only if it is a good one within the budget.
    #[tokio::test(start_paused = true)]
    async fn a_late_count_does_not_delay_the_next() {
        let wins_only = HashMap::from([(Achievement::LadderRegular, 310)]);
        for (games_takes, games_result, expected) in [
            (200, Some(1_240), both(1_240, 310)),
            (200, None, wins_only.clone()),
            (10_000, Some(1_240), wins_only),
        ] {
            let start = Instant::now();
            let wins_started = RefCell::new(None);
            let counts = collect_progress_counts(
                Some(Uuid::new_v4()),
                |_| false,
                def_release,
                Duration::from_millis(250),
                |_, rule, _| {
                    let games = rule.source == CountSource::FinishedLadderGames;
                    if !games {
                        *wins_started.borrow_mut() = Some(start.elapsed());
                    }
                    async move {
                        let takes = if games { games_takes } else { 110 };
                        tokio::time::sleep(Duration::from_millis(takes)).await;
                        if games {
                            games_result.ok_or_else(|| eyre!("statement timeout"))
                        } else {
                            Ok(310)
                        }
                    }
                },
            )
            .await;
            assert_eq!(counts, expected, "games takes {games_takes} ms");
            let wins_started = wins_started.into_inner().unwrap();
            assert!(
                wins_started <= Duration::from_millis(126),
                "{wins_started:?}"
            );
            assert!(start.elapsed() <= Duration::from_millis(251));
        }
    }

    #[tokio::test]
    async fn a_failed_count_does_not_cost_the_other() {
        for (failing, expected) in [
            (
                CountSource::FinishedLadderGames,
                HashMap::from([(Achievement::LadderRegular, 310)]),
            ),
            (
                CountSource::FinishedLadderWins,
                HashMap::from([(Achievement::SlowAndSteady, 1_240)]),
            ),
        ] {
            let calls = RefCell::new(Vec::new());
            let counts = collect_progress_counts(
                Some(Uuid::new_v4()),
                |_| false,
                def_release,
                PROGRESS_DB_BUDGET,
                |_, rule, _| {
                    calls.borrow_mut().push(rule.source);
                    async move {
                        if rule.source == failing {
                            return Err(eyre!("count failed"));
                        }
                        Ok(match rule.source {
                            CountSource::FinishedLadderGames => 1_240,
                            CountSource::FinishedLadderWins => 310,
                        })
                    }
                },
            )
            .await;
            assert_eq!(counts, expected);
            // Achievements without a count rule never reach the counter.
            assert_eq!(
                calls.into_inner(),
                [
                    CountSource::FinishedLadderGames,
                    CountSource::FinishedLadderWins
                ]
            );
        }
    }

    /// The shared count includes pre-release games, so a scheduled
    /// achievement is not counted before its release or after it.
    #[tokio::test]
    async fn scheduled_achievements_are_never_counted() {
        let now = chrono::Utc::now();
        for release_at in [
            now - chrono::Duration::days(1),
            now + chrono::Duration::days(1),
        ] {
            let calls = RefCell::new(Vec::new());
            let counts = collect_progress_counts(
                Some(Uuid::new_v4()),
                |_| false,
                |achievement| match achievement {
                    Achievement::SlowAndSteady => Release::scheduled(None, release_at),
                    _ => def_release(achievement),
                },
                PROGRESS_DB_BUDGET,
                |_, rule, _| {
                    calls.borrow_mut().push(rule.source);
                    async { Ok(310) }
                },
            )
            .await;
            assert_eq!(calls.into_inner(), [CountSource::FinishedLadderWins]);
            assert_eq!(counts, HashMap::from([(Achievement::LadderRegular, 310)]));
        }
    }

    #[tokio::test]
    async fn a_spent_budget_skips_every_count() {
        let calls = RefCell::new(0);
        let counts = collect_progress_counts(
            Some(Uuid::new_v4()),
            |_| false,
            def_release,
            Duration::ZERO,
            |_, _, _| {
                *calls.borrow_mut() += 1;
                async { Ok(1) }
            },
        )
        .await;
        assert_eq!(calls.into_inner(), 0);
        assert_eq!(counts, HashMap::new());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_count_leaves_the_next_its_full_share() {
        let start = Instant::now();
        let calls = RefCell::new(Vec::new());
        let counts = collect_progress_counts(
            Some(Uuid::new_v4()),
            |_| false,
            def_release,
            Duration::from_millis(250),
            |_, rule, deadline| {
                calls
                    .borrow_mut()
                    .push((rule.source, deadline - start, deadline - Instant::now()));
                async move {
                    match rule.source {
                        CountSource::FinishedLadderGames => {
                            tokio::time::sleep_until(deadline).await;
                            Err(eyre!("canceling statement due to statement timeout"))
                        }
                        CountSource::FinishedLadderWins => Ok(310),
                    }
                }
            },
        )
        .await;
        let calls = calls.into_inner();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, CountSource::FinishedLadderGames);
        assert_eq!(calls[0].1, Duration::from_millis(125));
        assert_eq!(calls[1].0, CountSource::FinishedLadderWins);
        assert!(calls[1].2 >= Duration::from_millis(124), "{:?}", calls[1].2);
        assert_eq!(counts, HashMap::from([(Achievement::LadderRegular, 310)]));
    }

    #[tokio::test(start_paused = true)]
    async fn unused_count_time_rolls_forward() {
        for games_unlocked in [false, true] {
            let calls = RefCell::new(Vec::new());
            collect_progress_counts(
                Some(Uuid::new_v4()),
                |achievement| games_unlocked && achievement == Achievement::SlowAndSteady,
                def_release,
                Duration::from_millis(250),
                |_, rule, deadline| {
                    calls
                        .borrow_mut()
                        .push((rule.source, deadline - Instant::now()));
                    async { Ok(1) }
                },
            )
            .await;
            let calls = calls.into_inner();
            assert_eq!(calls.len(), if games_unlocked { 1 } else { 2 });
            let (source, time_left) = calls[calls.len() - 1];
            assert_eq!(source, CountSource::FinishedLadderWins);
            assert!(time_left >= Duration::from_millis(249), "{time_left:?}");
        }
    }
}
