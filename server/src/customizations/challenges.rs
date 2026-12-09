//! Code-defined solo Challenges and their scoring (DEV-2117).
//!
//! Challenges are a parallel code-defined family, not [`Achievement`]
//! variants: they award the same cosmetics through the same
//! `customization_grants` machinery (with grant source `'challenge'`), but
//! they are scored per tier from solo game frames rather than win flags.
//! The production registry holds the Season 1 lineup (DEV-2742); the
//! no-leak rule holds via the DEV-2119 release schedules — nothing is
//! player-visible before its `teaser_at`, and a teaser is a silhouette
//! plus countdown only.
//!
//! Scoring is idempotent: one attempt row per `(game, challenge, tier)`
//! with `UNIQUE` + `ON CONFLICT DO NOTHING`, one clear row per
//! `(user, challenge, tier)`, notifications only on newly-inserted grants,
//! and Eyes events only on newly-inserted cleanly-scored attempt rows.
//! A check that errors is recorded on the attempt (never re-run except by
//! errored-only admin retry) and awards nothing.

use std::collections::HashSet;
use std::str::FromStr as _;

use arena::design_kit::AssetKind;
use color_eyre::eyre::{Context as _, eyre};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{Head, Tail};
use crate::customizations::release::Release;
use crate::customizations::season1;
use crate::customizations::sets::SetDef;
use crate::email::messages::{self, AchievementUnlock, UnlockedItem};
use crate::models::game::{GameBoardSize, GameType};
use crate::notifications::{self, EmailRecipient, NewEmail, NewNotification, NotificationKind};

/// Every challenge definition shipped in production — the Season 1
/// lineup (DEV-2742): three starter-ladder members (reward-less; the
/// starter_ladder SET rewards them), then the three weekly drop
/// challenges. The slugs/thresholds deliberately match the DEV-2117
/// test fixtures, so the framework tests already cover these exact
/// shapes.
pub const PRODUCTION: &[ChallengeDef] = &[
    AVOID_WALLS,
    AVOID_YOURSELF,
    FIND_FOOD,
    SURVIVE_BOX,
    MAX_SNAKE,
    CORNERS_FRAME,
];

/// Starter-ladder member: no reward of its own (`set:` tag — the set
/// rewards it; `challenges::validate_registry` requires exactly this
/// shape for tagged defs).
const AVOID_WALLS: ChallengeDef = ChallengeDef {
    slug: "avoid_walls",
    name: "Avoid Walls",
    description: "Survive 100 turns of a 7x7 solo game.",
    reward: None,
    set: Some("starter_ladder"),
    base: ChallengeTierDef {
        name: "Avoid Walls",
        setup: SoloSetup { board: "7x7" },
        check: ChallengeCheck::SurviveTurns { turns: 100 },
    },
    hard: None,
    release: Release::scheduled(Some(season1::TEASER_DEC_28), season1::RELEASE_JAN_01),
};

const AVOID_YOURSELF: ChallengeDef = ChallengeDef {
    slug: "avoid_yourself",
    name: "Avoid Yourself",
    description: "Survive 100 turns of an 11x11 solo game.",
    reward: None,
    set: Some("starter_ladder"),
    base: ChallengeTierDef {
        name: "Avoid Yourself",
        setup: SoloSetup { board: "11x11" },
        check: ChallengeCheck::SurviveTurns { turns: 100 },
    },
    hard: None,
    release: Release::scheduled(Some(season1::TEASER_DEC_28), season1::RELEASE_JAN_01),
};

const FIND_FOOD: ChallengeDef = ChallengeDef {
    slug: "find_food",
    name: "Find Food",
    description: "Survive 250 turns of a 19x19 solo game.",
    reward: None,
    set: Some("starter_ladder"),
    base: ChallengeTierDef {
        name: "Find Food",
        setup: SoloSetup { board: "19x19" },
        check: ChallengeCheck::SurviveTurns { turns: 250 },
    },
    hard: None,
    release: Release::scheduled(Some(season1::TEASER_DEC_28), season1::RELEASE_JAN_01),
};

const SURVIVE_BOX: ChallengeDef = ChallengeDef {
    slug: "survive_box",
    name: "Survive the Box",
    description: "Survive 500 turns (base) or 2,000 turns (hard) of a 7x7 solo game.",
    reward: Some(ChallengeReward {
        head: Head::SurviveBox,
        tail: Some(Tail::SurviveBox),
    }),
    set: None,
    base: ChallengeTierDef {
        name: "Survive 500",
        setup: SoloSetup { board: "7x7" },
        check: ChallengeCheck::SurviveTurns { turns: 500 },
    },
    hard: Some(ChallengeTierDef {
        name: "Survive 2,000",
        setup: SoloSetup { board: "7x7" },
        check: ChallengeCheck::SurviveTurns { turns: 2000 },
    }),
    release: Release::scheduled(Some(season1::TEASER_DEC_28), season1::RELEASE_JAN_01),
};

const MAX_SNAKE: ChallengeDef = ChallengeDef {
    slug: "max_snake",
    name: "Maximum Snake",
    description: "Reach body length 48 (base) or 50 (hard) in a 7x7 solo game — stacked body segments count.",
    reward: Some(ChallengeReward {
        head: Head::MaxSnake,
        tail: Some(Tail::MaxSnake),
    }),
    set: None,
    base: ChallengeTierDef {
        name: "Length 48",
        setup: SoloSetup { board: "7x7" },
        check: ChallengeCheck::BodyLength { length: 48 },
    },
    hard: Some(ChallengeTierDef {
        name: "Length 50",
        setup: SoloSetup { board: "7x7" },
        check: ChallengeCheck::BodyLength { length: 50 },
    }),
    release: Release::scheduled(Some(season1::TEASER_JAN_11), season1::RELEASE_JAN_15),
};

const CORNERS_FRAME: ChallengeDef = ChallengeDef {
    slug: "corners_frame",
    name: "Occupy 4 Corners",
    description: "Cover all four corners of a 19x19 board (base); fill the perfect frame on an 11x11 board (hard). Both checks scan any frame, not just the last.",
    reward: Some(ChallengeReward {
        head: Head::OccupyCorners,
        tail: Some(Tail::PerfectFrame),
    }),
    set: None,
    base: ChallengeTierDef {
        name: "Occupy 4 Corners",
        setup: SoloSetup { board: "19x19" },
        check: ChallengeCheck::OccupyCorners,
    },
    hard: Some(ChallengeTierDef {
        name: "Perfect Frame",
        setup: SoloSetup { board: "11x11" },
        check: ChallengeCheck::PerfectFrame,
    }),
    release: Release::scheduled(Some(season1::TEASER_JAN_25), season1::RELEASE_JAN_29),
};

pub fn production_registry() -> &'static [ChallengeDef] {
    PRODUCTION
}

#[derive(Debug, Clone)]
pub struct ChallengeDef {
    /// Stable machine identifier: `challenge_attempts.challenge`,
    /// `challenge_clears.challenge`, and the `challenge_attempt` event's
    /// `slug`. Never rename — analytics contract.
    pub slug: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// None for set-ladder members whose reward comes from the set.
    pub reward: Option<ChallengeReward>,
    /// Set membership (e.g. "starter_ladder") for DEV-2742/DEV-2126.
    pub set: Option<&'static str>,
    pub base: ChallengeTierDef,
    pub hard: Option<ChallengeTierDef>,
    /// DEV-2119: when this challenge becomes public. `Release::LIVE` for
    /// live-now definitions; Season 1 defs (DEV-2742) carry schedules
    /// const-constructible via `release::utc`. A game that STARTED before
    /// release never earns it.
    pub release: Release,
}

#[derive(Debug, Clone, Copy)]
pub struct ChallengeReward {
    /// Granted when the base tier clears (and when hard clears if missing).
    pub head: Head,
    /// Granted when the hard tier clears.
    pub tail: Option<Tail>,
}

#[derive(Debug, Clone, Copy)]
pub struct ChallengeTierDef {
    pub name: &'static str,
    pub setup: SoloSetup,
    pub check: ChallengeCheck,
}

#[derive(Debug, Clone, Copy)]
pub struct SoloSetup {
    /// games.board_size this tier scores: '7x7' | '11x11' | '19x19'.
    /// Arena solo games all use the fixed solo ruleset, so board size is
    /// the whole setup.
    pub board: &'static str,
}

/// A tier of a challenge, as stored in challenge_attempts/clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeTier {
    Base,
    Hard,
}

impl ChallengeTier {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Hard => "hard",
        }
    }
    pub const ALL: [Self; 2] = [Self::Base, Self::Hard];
}

#[derive(Debug, Clone, Copy)]
pub enum ChallengeCheck {
    /// First frame whose turn number >= turns (a death at turn 600
    /// survived 600 — Play's solo_survival scored game.turn; the death
    /// frame itself counts, so dying ON turn 500 clears {turns: 500}).
    SurviveTurns { turns: i32 },
    /// First frame whose RAW Body entry count >= length — stacked and
    /// off-board segments count; deduping caps 7x7 at 49 and makes 50
    /// unreachable.
    BodyLength { length: usize },
    /// First frame whose distinct body cells cover all four corners.
    OccupyCorners,
    /// First frame whose distinct body cell SET equals exactly the
    /// board's edge cells (11x11: 40 cells; length 41 can qualify via
    /// head/tail overlap — compare sets, never lengths).
    PerfectFrame,
}

/// Structural invariants: unique non-empty slugs matching [a-z0-9_]+,
/// non-empty names, boards parse to the three standard sizes, a hard
/// tier implies a tail reward, set members have no own reward, and
/// reward items resolve to a servable customization PNG URL (the
/// definition-time guard for `challenge_unlock`'s PNG error — a bad
/// reward must fail validation here, not prod scoring, which would
/// roll the whole scoring transaction back with no terminal record).
pub fn validate_registry(registry: &[ChallengeDef]) -> Result<(), String> {
    let mut slugs = HashSet::new();
    for def in registry {
        if def.slug.is_empty()
            || !def
                .slug
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(format!("challenge slug {:?} must be [a-z0-9_]+", def.slug));
        }
        if !slugs.insert(def.slug) {
            return Err(format!("duplicate challenge slug {}", def.slug));
        }
        if def.name.is_empty() {
            return Err(format!("challenge {} has an empty name", def.slug));
        }
        // DEV-2119: a teaser after release is meaningless (a teaser
        // without a release is unrepresentable by the type).
        if let Some(schedule) = def.release.schedule() {
            schedule.validate().map_err(|error| {
                format!("challenge {} has an invalid schedule: {error}", def.slug)
            })?;
        }
        if def.set.is_some() && def.reward.is_some() {
            return Err(format!(
                "challenge {} is a set member with its own reward",
                def.slug
            ));
        }
        if def.hard.is_some() && def.reward.is_none_or(|reward| reward.tail.is_none()) {
            return Err(format!(
                "challenge {} has a hard tier without a tail reward",
                def.slug
            ));
        }
        if let Some(reward) = def.reward {
            let head_slug = reward.head.slug();
            if crate::routes::og::customization_png_url(AssetKind::Head, head_slug).is_none() {
                return Err(format!(
                    "challenge {} head {head_slug} has no customization PNG URL",
                    def.slug
                ));
            }
            if let Some(tail) = reward.tail {
                let tail_slug = tail.slug();
                if crate::routes::og::customization_png_url(AssetKind::Tail, tail_slug).is_none() {
                    return Err(format!(
                        "challenge {} tail {tail_slug} has no customization PNG URL",
                        def.slug
                    ));
                }
            }
        }
        for tier in tier_defs(def) {
            if tier.name.is_empty() {
                return Err(format!(
                    "challenge {} has a tier with an empty name",
                    def.slug
                ));
            }
            match GameBoardSize::from_str(tier.setup.board) {
                Ok(GameBoardSize::Small | GameBoardSize::Medium | GameBoardSize::Large) => {}
                _ => {
                    return Err(format!(
                        "challenge {} tier {} has non-standard board {}",
                        def.slug, tier.name, tier.setup.board
                    ));
                }
            }
        }
    }
    Ok(())
}

fn tier_defs(def: &ChallengeDef) -> impl Iterator<Item = &ChallengeTierDef> {
    std::iter::once(&def.base).chain(def.hard.as_ref())
}

fn tier_def_of(def: &ChallengeDef, tier: ChallengeTier) -> Option<&ChallengeTierDef> {
    match tier {
        ChallengeTier::Base => Some(&def.base),
        ChallengeTier::Hard => def.hard.as_ref(),
    }
}

/// One frame's body as raw (X, Y) cells, duplicates and off-board
/// entries preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SoloFrame {
    pub turn: i32,
    pub body: Vec<(i32, i32)>,
}

/// The frames a check reads: board dimensions (parsed from the game's
/// board_size, converted to i32 — off-board body coords can be negative)
/// plus every renderable frame ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SoloGameFrames {
    pub board: (i32, i32),
    pub frames: Vec<SoloFrame>,
}

impl ChallengeCheck {
    /// The first frame (ascending) where the condition holds — the
    /// earning turn — or None. Errors on malformed data only.
    pub(crate) fn first_clear(&self, game: &SoloGameFrames) -> cja::Result<Option<i32>> {
        match self {
            Self::SurviveTurns { turns } => Ok(game
                .frames
                .iter()
                .find(|frame| frame.turn >= *turns)
                .map(|frame| frame.turn)),
            Self::BodyLength { length } => Ok(game
                .frames
                .iter()
                .find(|frame| frame.body.len() >= *length)
                .map(|frame| frame.turn)),
            Self::OccupyCorners => {
                let (width, height) = game.board;
                let corners = [
                    (0, 0),
                    (width - 1, 0),
                    (0, height - 1),
                    (width - 1, height - 1),
                ];
                Ok(game
                    .frames
                    .iter()
                    .find(|frame| {
                        let cells: HashSet<_> = frame.body.iter().copied().collect();
                        corners.iter().all(|corner| cells.contains(corner))
                    })
                    .map(|frame| frame.turn))
            }
            Self::PerfectFrame => {
                let (width, height) = game.board;
                let mut edges = HashSet::new();
                for x in 0..width {
                    edges.insert((x, 0));
                    edges.insert((x, height - 1));
                }
                for y in 0..height {
                    edges.insert((0, y));
                    edges.insert((width - 1, y));
                }
                Ok(game
                    .frames
                    .iter()
                    .find(|frame| {
                        let cells: HashSet<_> = frame.body.iter().copied().collect();
                        cells == edges
                    })
                    .map(|frame| frame.turn))
            }
        }
    }
}

/// A strict-parse failure on one frame's body: the recorded check error
/// for the attempt. A data condition, not a transport failure —
/// `score_game` downcasts for it so a corrupted frame records errored
/// attempts (never retried) while a DB error still fails the job.
#[derive(Debug)]
struct FrameParseError(String);

impl std::fmt::Display for FrameParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FrameParseError {}

/// Parse one frame's Body JSON (NULL/absent/malformed -> Err, carrying
/// the frame's turn for the recorded error).
fn parse_body(body: Option<&serde_json::Value>, turn: i32) -> cja::Result<Vec<(i32, i32)>> {
    let body =
        body.ok_or_else(|| FrameParseError(format!("frame {turn} has no Snakes[0].Body")))?;
    let elements = body
        .as_array()
        .ok_or_else(|| FrameParseError(format!("frame {turn} Snakes[0].Body is not an array")))?;
    let mut cells = Vec::with_capacity(elements.len());
    for element in elements {
        let object = element.as_object().ok_or_else(|| {
            FrameParseError(format!("frame {turn} body element is not an object"))
        })?;
        cells.push((
            body_coord(object.get("X"), turn)?,
            body_coord(object.get("Y"), turn)?,
        ));
    }
    Ok(cells)
}

fn body_coord(value: Option<&serde_json::Value>, turn: i32) -> cja::Result<i32> {
    let number = value.and_then(serde_json::Value::as_i64).ok_or_else(|| {
        FrameParseError(format!("frame {turn} body coordinate is not an integer"))
    })?;
    Ok(i32::try_from(number)
        .map_err(|_| FrameParseError(format!("frame {turn} body coordinate is out of range")))?)
}

/// Load every frame's turn + body for a game (body-only projection).
/// Board dimensions convert (u32, u32) -> (i32, i32) via i32::try_from
/// (GameBoardSize::dimensions returns u32; body cells can be negative).
/// Runs on the caller's connection (the scoring transaction): a scorer
/// must never hold its transaction on one pooled connection while
/// acquiring a second for the frames — the prod pool is small (5
/// connections shared by web, cron, and job workers), and several
/// concurrent scorers would stall on the acquire timeout.
/// A DB transport error propagates as Err (no attempt rows; the job
/// retries). A NULL or malformed body is a data condition: it also
/// returns Err, but as a [`FrameParseError`] score_game can distinguish,
/// recording per tier as an errored attempt instead of retrying.
/// Zero frame rows is NOT an error from this loader — it returns an
/// empty `frames` vec, and `score_game` records each matching tier as an
/// errored attempt with error "no frames".
async fn load_solo_frames(
    tx: &mut PgConnection,
    game_id: Uuid,
    board: (i32, i32),
) -> cja::Result<SoloGameFrames> {
    let rows = sqlx::query!(
        r#"SELECT turn_number,
                  frame_data -> 'Snakes' -> 0 -> 'Body' AS "body?: serde_json::Value"
           FROM turns
           WHERE game_id = $1 AND frame_data IS NOT NULL
           ORDER BY turn_number ASC"#,
        game_id,
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to load solo challenge frames")?;
    let mut frames = Vec::with_capacity(rows.len());
    for row in rows {
        // Unwrapped: the FrameParseError type must stay reachable to
        // score_game's downcast.
        let body = parse_body(row.body.as_ref(), row.turn_number)?;
        frames.push(SoloFrame {
            turn: row.turn_number,
            body,
        });
    }
    Ok(SoloGameFrames { board, frames })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChallengeScoreStats {
    /// Attempt rows inserted.
    pub attempts: u64,
    /// Cleanly passed attempts.
    pub passed: u64,
    /// Errored attempts.
    pub errors: u64,
    /// Clear rows inserted.
    pub clears: u64,
    /// Customization grants inserted.
    pub grants: u64,
}

impl std::ops::AddAssign for ChallengeScoreStats {
    fn add_assign(&mut self, rhs: Self) {
        self.attempts += rhs.attempts;
        self.passed += rhs.passed;
        self.errors += rhs.errors;
        self.clears += rhs.clears;
        self.grants += rhs.grants;
    }
}

/// A cleanly-scored attempt awaiting its post-commit Eyes event.
struct AttemptEvent {
    slug: &'static str,
    tier: &'static str,
    passed: bool,
}

/// A completed in-transaction scoring run: the stats plus everything
/// that must fire only AFTER the owning transaction commits — the
/// notification receipts and the Eyes events, with the identifiers the
/// events need. A default run (non-qualifying game) has no side
/// effects to emit.
#[derive(Default)]
struct ScoreRun {
    stats: ChallengeScoreStats,
    user_id: Uuid,
    snake_id: Uuid,
    snake_name: String,
    receipts: Vec<notifications::RecordResult>,
    events: Vec<AttemptEvent>,
}

/// Fire a scoring run's post-commit side effects: notification
/// receipts, then Eyes `challenge_attempt` events. Only valid after the
/// transaction that produced the run committed.
fn emit_post_commit(run: ScoreRun, game_id: Uuid, via: &'static str) {
    let ScoreRun {
        user_id,
        snake_id,
        snake_name,
        receipts,
        events,
        ..
    } = run;
    for receipt in receipts {
        receipt.log_enqueued();
    }
    for event in events {
        cja::product_event!(
            name: "challenge_attempt",
            user_id: Some(&user_id),
            message: "Challenge attempt scored",
            properties: {
                slug = event.slug,
                tier = event.tier,
                passed = event.passed,
                via = via,
                game_id = %game_id,
                battlesnake_id = %snake_id,
                snake_name = snake_name.as_str(),
            }
        );
    }
}

/// Score one finished game against every matching tier. No-op (returns
/// default stats) when the registry is empty or the game is not a
/// finished Solo game. Enqueues nothing; the caller owns scheduling.
pub async fn score_game(
    pool: &PgPool,
    registry: &[ChallengeDef],
    sets: &[SetDef],
    game_id: Uuid,
    base_url: &str,
    via: &'static str,
) -> cja::Result<ChallengeScoreStats> {
    if registry.is_empty() {
        return Ok(ChallengeScoreStats::default());
    }
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin challenge scoring")?;
    let run = score_game_in_tx(&mut tx, registry, sets, game_id, base_url).await?;
    tx.commit()
        .await
        .wrap_err("Failed to commit challenge scoring")?;
    let stats = run.stats;
    emit_post_commit(run, game_id, via);
    Ok(stats)
}

/// The transactional body of [`score_game`], run on the caller's
/// transaction: everything from the game read to the notification
/// insert. The caller commits and then calls [`emit_post_commit`]. Also
/// the re-score half of [`retry_attempt`], which deletes the errored
/// attempt and re-scores in ONE transaction — a failed re-score rolls
/// the delete back, so the errored record stays recorded and
/// retryable.
async fn score_game_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &[ChallengeDef],
    sets: &[SetDef],
    game_id: Uuid,
    base_url: &str,
) -> cja::Result<ScoreRun> {
    // games.game_type stores display strings ('Solo'), not ruleset names:
    // decode as a plain String and compare with GameType::as_str.
    // `created_at` is DEV-2119's release gate input: a game that STARTED
    // before a challenge's release never earns it.
    let game = sqlx::query!(
        r#"SELECT board_size, game_type, status, created_at AS "started_at!" FROM games WHERE game_id = $1"#,
        game_id
    )
    .fetch_optional(&mut **tx)
    .await
    .wrap_err("Failed to read challenge game")?;
    let Some(game) =
        game.filter(|game| game.status == "finished" && game.game_type == GameType::Solo.as_str())
    else {
        return Ok(ScoreRun::default());
    };
    // Participants — the exact join award_for_game uses so
    // leaderboard-entry rows resolve the same way. A solo game must have
    // exactly one row (creation paths guarantee it via
    // validate_battlesnake_count).
    let rows = sqlx::query!(
        r#"SELECT bs.user_id, bs.name AS snake_name,
                  COALESCE(gb.battlesnake_id, le.battlesnake_id) AS "snake_id!"
           FROM game_battlesnakes gb
           LEFT JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
           JOIN battlesnakes bs ON bs.battlesnake_id = COALESCE(gb.battlesnake_id, le.battlesnake_id)
           WHERE gb.game_id = $1"#,
        game_id,
    )
    .fetch_all(&mut **tx)
    .await
    .wrap_err("Failed to read challenge participants")?;
    let (user_id, snake_id, snake_name) = match rows.as_slice() {
        [participant] => (
            participant.user_id,
            participant.snake_id,
            participant.snake_name.clone(),
        ),
        [] => return Err(eyre!("solo game {game_id} has no participants")),
        _ => return Err(eyre!("solo game {game_id} has {} participants", rows.len())),
    };
    // The durable "this game was scored against this tier" records —
    // the idempotency anchor (skip-set).
    let existing = sqlx::query!(
        "SELECT challenge, tier FROM challenge_attempts WHERE game_id = $1",
        game_id,
    )
    .fetch_all(&mut **tx)
    .await
    .wrap_err("Failed to read existing challenge attempts")?;
    let scored: HashSet<(String, String)> = existing
        .into_iter()
        .map(|row| (row.challenge, row.tier))
        .collect();
    let mut to_evaluate: Vec<(&ChallengeDef, ChallengeTier, &ChallengeTierDef)> = Vec::new();
    for def in registry {
        // A game that started before the challenge's release never earns
        // it, even after it finishes (DEV-2119) — same treatment as a
        // board mismatch: no attempt row, so sweeps and retries stay
        // free.
        if !def.release.earnable_by(game.started_at) {
            continue;
        }
        for tier in ChallengeTier::ALL {
            let Some(tier_def) = tier_def_of(def, tier) else {
                continue;
            };
            if tier_def.setup.board != game.board_size {
                continue;
            }
            if scored.contains(&(def.slug.to_string(), tier.key().to_string())) {
                continue;
            }
            to_evaluate.push((def, tier, tier_def));
        }
    }
    if to_evaluate.is_empty() {
        return Ok(ScoreRun::default());
    }
    let (width, height) = GameBoardSize::from_str(&game.board_size)
        .wrap_err_with(|| format!("Failed to parse board size {}", game.board_size))?
        .dimensions();
    let board = (
        i32::try_from(width).wrap_err("Board width out of i32 range")?,
        i32::try_from(height).wrap_err("Board height out of i32 range")?,
    );
    // Frames load on the transaction's own connection — never a second
    // pooled connection while the transaction is held (see
    // [`load_solo_frames`]). Parse failures are data conditions recorded
    // per tier below; transport failures fail the job (no attempt rows
    // yet).
    let frames: Result<SoloGameFrames, String> = match load_solo_frames(tx, game_id, board).await {
        Ok(frames) => Ok(frames),
        Err(error) => {
            if error.downcast_ref::<FrameParseError>().is_some() {
                Err(format!("{error:#}"))
            } else {
                return Err(error);
            }
        }
    };
    // Ownership snapshot: one upfront read for every grant decision.
    let owned: HashSet<(String, String)> = sqlx::query!(
        "SELECT customization_type, slug FROM customization_grants WHERE user_id = $1",
        user_id,
    )
    .fetch_all(&mut **tx)
    .await
    .wrap_err("Failed to read challenge ownership")?
    .into_iter()
    .map(|row| (row.customization_type, row.slug))
    .collect();

    let mut stats = ChallengeScoreStats::default();
    let mut receipts = Vec::new();
    let mut events = Vec::new();
    // Per challenge: (head, tail) newly granted by THIS game's clears,
    // plus the highest tier whose clear row landed in this game
    // (DEV-2869: the tier the notification's share link points at —
    // tracked at the clear, not the grant, because a hard row that
    // grants nothing still earns the hard page).
    let mut grants_by_slug: Vec<(&'static str, ChallengeTier, bool, bool)> = Vec::new();

    for (def, tier, tier_def) in to_evaluate {
        let outcome: Result<Option<i32>, String> =
            if frames.as_ref().is_ok_and(|frames| frames.frames.is_empty()) {
                Err("no frames".to_string())
            } else {
                match &frames {
                    Ok(frames) => tier_def
                        .check
                        .first_clear(frames)
                        .map_err(|error| format!("{error:#}")),
                    Err(error) => Err(error.clone()),
                }
            };
        let (passed, cleared_turn, error) = match outcome {
            Ok(Some(turn)) => (true, Some(turn), None),
            Ok(None) => (false, None, None),
            Err(error) => (false, None, Some(error)),
        };
        // ON CONFLICT is authoritative: a None return means a concurrent
        // run won this tier — skip everything else for it.
        let attempt = sqlx::query!(
            r#"INSERT INTO challenge_attempts
               (game_id, challenge, tier, user_id, battlesnake_id, passed, cleared_turn, error, evaluated_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())
               ON CONFLICT (game_id, challenge, tier) DO NOTHING
               RETURNING challenge_attempt_id"#,
            game_id,
            def.slug,
            tier.key(),
            user_id,
            snake_id,
            passed,
            cleared_turn,
            error,
        )
        .fetch_optional(&mut **tx)
        .await
        .wrap_err("Failed to record challenge attempt")?;
        if attempt.is_none() {
            continue;
        }
        stats.attempts += 1;
        if let Some(error) = &error {
            stats.errors += 1;
            tracing::error!(
                game_id = %game_id,
                challenge = def.slug,
                tier = tier.key(),
                error = %error,
                "Challenge check errored"
            );
        } else {
            // Cleanly scored (passed or clean fail): Eyes event after
            // commit. Errored attempts emit no event — a data error is
            // not a fail.
            events.push(AttemptEvent {
                slug: def.slug,
                tier: tier.key(),
                passed,
            });
            if passed {
                stats.passed += 1;
            }
        }
        if !passed {
            continue;
        }
        // A clear that already exists (another game's clear) grants
        // nothing from this attempt.
        let clear = sqlx::query!(
            r#"INSERT INTO challenge_clears
               (user_id, challenge, tier, battlesnake_id, game_id, turn_number, earned_at)
               VALUES ($1, $2, $3, $4, $5, $6,
                       COALESCE((SELECT finished_at FROM games WHERE game_id = $5), NOW()))
               ON CONFLICT (user_id, challenge, tier) DO NOTHING
               RETURNING challenge_clear_id"#,
            user_id,
            def.slug,
            tier.key(),
            snake_id,
            game_id,
            cleared_turn,
        )
        .fetch_optional(&mut **tx)
        .await
        .wrap_err("Failed to record challenge clear")?;
        if clear.is_none() {
            continue;
        }
        stats.clears += 1;
        // DEV-2869 (review r2): a newly landed clear row upgrades the
        // def's link tier even when it grants nothing new (its items can
        // already be owned) — the hard share page exists whenever a hard
        // clear row landed in this game. Base runs first in
        // `to_evaluate` (`ChallengeTier::ALL == [Base, Hard]`), so this
        // only ever upgrades, never downgrades.
        if tier == ChallengeTier::Hard
            && let Some(entry) = grants_by_slug
                .iter_mut()
                .find(|(slug, _, _, _)| *slug == def.slug)
        {
            entry.1 = ChallengeTier::Hard;
        }
        let Some(reward) = def.reward else {
            // No-reward set members clear silently: no grant, no
            // notification, no unlock line.
            continue;
        };
        // Rule 8: base clears grant the head; hard clears grant the tail
        // plus the head when missing. The head insert's ON CONFLICT is
        // the authority when base granted it in this same run.
        let wants_tail = matches!(tier, ChallengeTier::Hard) && reward.tail.is_some();
        let mut head_granted = false;
        let mut tail_granted = false;
        for (kind, slug) in [
            (Head::KIND, reward.head.slug()),
            (Tail::KIND, reward.tail.map_or("", Tail::slug)),
        ] {
            if kind == Tail::KIND && (!wants_tail || slug.is_empty()) {
                continue;
            }
            // Skip items the upfront ownership snapshot already covers;
            // ON CONFLICT stays the race authority either way.
            if owned.contains(&(kind.to_string(), slug.to_string())) {
                continue;
            }
            let rows = sqlx::query!(
                "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'challenge') ON CONFLICT (user_id, customization_type, slug) DO NOTHING",
                user_id, kind, slug,
            )
            .execute(&mut **tx)
            .await
            .wrap_err("Failed to insert challenge grant")?
            .rows_affected();
            stats.grants += rows;
            if rows > 0 {
                if kind == Head::KIND {
                    head_granted = true;
                } else {
                    tail_granted = true;
                }
            }
        }
        if head_granted || tail_granted {
            // The entry's tier is maintained at the clear site above;
            // a fresh push keeps this iteration's own tier (the highest
            // when it is the first grant for the def in this game).
            if let Some(entry) = grants_by_slug
                .iter_mut()
                .find(|(slug, _, _, _)| *slug == def.slug)
            {
                entry.2 |= head_granted;
                entry.3 |= tail_granted;
            } else {
                grants_by_slug.push((def.slug, tier, head_granted, tail_granted));
            }
        }
    }

    // One notification per (user, game): one line per challenge that
    // granted something new, items = everything newly granted.
    if !grants_by_slug.is_empty() {
        let mut unlocks = Vec::new();
        let mut lines = Vec::new();
        // DEV-2869: the link follows the notification's FIRST body line
        // (registry order — the same order the lines are built in).
        let mut share_path: Option<String> = None;
        for def in registry {
            let Some(&(_slug, tier, head_granted, tail_granted)) = grants_by_slug
                .iter()
                .find(|(slug, _, _, _)| *slug == def.slug)
            else {
                continue;
            };
            let unlock = challenge_unlock(def, head_granted, tail_granted)?;
            let items = [("head", &unlock.head), ("tail", &unlock.tail)]
                .into_iter()
                .filter_map(|(kind, item)| {
                    item.as_ref().map(|item| format!("{kind} {}", item.slug))
                })
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("{}: {items}", unlock.name));
            unlocks.push(unlock);
            if share_path.is_none() {
                share_path = Some(crate::routes::clear_share::challenge_clear_page_path(
                    def.slug,
                    tier.key(),
                    user_id,
                ));
            }
        }
        let body = lines.join("\n");
        let achievements_url = format!(
            "{}/customizations/achievements",
            base_url.trim_end_matches('/')
        );
        let share_url = share_path
            .as_deref()
            .map(|path| format!("{}{}", base_url.trim_end_matches('/'), path));
        let content =
            messages::achievement_earned(&unlocks, &achievements_url, share_url.as_deref());
        receipts.push(
            notifications::record_in_tx(
                &mut *tx,
                NewNotification {
                    user_id,
                    kind: NotificationKind::AchievementEarned,
                    title: content.subject.clone(),
                    body,
                    link: share_path,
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

    // DEV-2742: whichever clear finishes a set, the same transaction
    // grants it (idempotent on set_clears; serialized per user by an
    // advisory xact lock — see sets::award_completed_sets_in_tx).
    if stats.clears > 0 {
        let set_receipts = crate::customizations::sets::award_completed_sets_in_tx(
            &mut *tx, sets, user_id, base_url,
        )
        .await?;
        receipts.extend(set_receipts);
    }

    Ok(ScoreRun {
        stats,
        user_id,
        snake_id,
        snake_name,
        receipts,
        events,
    })
}

/// Hourly backstop: score every finished solo game from the last 2
/// hours. Missed qualifying games are awarded within 1 hour of finish
/// (hourly cadence + 2h window). A game that errors (e.g. a missing
/// participant row) is logged and SKIPPED — one poisoned game never
/// blocks the rest of the window — and the function returns Err after
/// the loop when any game failed, so the job's bounded retry
/// re-attempts only the failures (already-scored games skip cheaply).
pub async fn sweep_recent_games(
    pool: &PgPool,
    registry: &[ChallengeDef],
    sets: &[SetDef],
    base_url: &str,
) -> cja::Result<ChallengeScoreStats> {
    if registry.is_empty() {
        return Ok(ChallengeScoreStats::default());
    }
    let game_ids = sqlx::query_scalar!(
        "SELECT game_id FROM games
         WHERE game_type = 'Solo' AND status = 'finished'
           AND finished_at IS NOT NULL AND finished_at > NOW() - INTERVAL '2 hours'
         ORDER BY finished_at, game_id"
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to list recent solo games for challenge sweep")?;
    let total = game_ids.len() as u64;
    let mut stats = ChallengeScoreStats::default();
    let mut failed = 0u64;
    for game_id in game_ids {
        match score_game(pool, registry, sets, game_id, base_url, "sweep").await {
            Ok(game_stats) => stats += game_stats,
            Err(error) => {
                tracing::error!(
                    game_id = %game_id,
                    error = %format!("{error:#}"),
                    "Failed to sweep solo challenge game"
                );
                failed += 1;
            }
        }
    }
    tracing::info!(
        games = total,
        attempts = stats.attempts,
        clears = stats.clears,
        grants = stats.grants,
        failed,
        "Challenge sweep scored recent solo games"
    );
    if failed > 0 {
        return Err(eyre!(
            "challenge sweep: {failed} of {total} game(s) failed scoring — see error logs"
        ));
    }
    Ok(stats)
}

/// Admin retry: re-score the game behind one ERRORED attempt. Refuses
/// non-errored attempts and attempts whose challenge/tier is no longer
/// defined in the registry — both BEFORE deleting anything, so a refused
/// retry leaves the row untouched — then deletes the row and re-scores
/// with via = "retry" in the SAME transaction: a failed re-score (a
/// transient DB error, the participant-count bail, a notification
/// insert failure) rolls the delete back, so the errored attempt stays
/// recorded — and retryable. A failed retry must never erase the
/// record it was retrying: the sweep only covers the last 2 hours, and
/// admins retry games that finished long before that. Err when the
/// attempt is missing, not errored, or no longer defined.
pub async fn retry_attempt(
    pool: &PgPool,
    registry: &[ChallengeDef],
    sets: &[SetDef],
    attempt_id: Uuid,
    base_url: &str,
) -> cja::Result<ChallengeScoreStats> {
    let attempt = sqlx::query!(
        "SELECT game_id, challenge, tier, error FROM challenge_attempts WHERE challenge_attempt_id = $1",
        attempt_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to read challenge attempt")?;
    let Some(attempt) = attempt else {
        return Err(eyre!("challenge attempt {attempt_id} not found"));
    };
    if attempt.error.is_none() {
        return Err(eyre!("only errored attempts can be retried"));
    }
    let def = registry
        .iter()
        .find(|def| def.slug == attempt.challenge)
        .ok_or_else(|| eyre!("challenge {} is no longer defined", attempt.challenge))?;
    let tier_defined = match attempt.tier.as_str() {
        "base" => true,
        "hard" => def.hard.is_some(),
        _ => false,
    };
    if !tier_defined {
        return Err(eyre!(
            "challenge {} is no longer defined",
            attempt.challenge
        ));
    }
    // The delete and the re-score share ONE transaction: if the re-score
    // fails, the delete rolls back and the errored attempt stays
    // recorded (and retryable). Emitting the Eyes events and the
    // notification receipts only happens after the commit.
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin challenge attempt retry")?;
    sqlx::query!(
        "DELETE FROM challenge_attempts WHERE challenge_attempt_id = $1",
        attempt_id,
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to delete challenge attempt")?;
    let run = score_game_in_tx(&mut tx, registry, sets, attempt.game_id, base_url).await?;
    tx.commit()
        .await
        .wrap_err("Failed to commit challenge attempt retry")?;
    let stats = run.stats;
    emit_post_commit(run, attempt.game_id, "retry");
    Ok(stats)
}

/// Build the unlock line payload for one challenge, mirroring
/// [`crate::customizations::achievements::achievement_unlock`]:
/// display names via the catalog defs, PNG URLs via the OG renderer.
fn challenge_unlock(
    def: &ChallengeDef,
    head_granted: bool,
    tail_granted: bool,
) -> cja::Result<AchievementUnlock> {
    let reward = def
        .reward
        .ok_or_else(|| eyre!("Challenge {} granted items with no reward", def.name))?;
    let head = if head_granted {
        let slug = reward.head.slug();
        Some(UnlockedItem {
            display_name: reward.head.def().display_name.to_string(),
            slug: slug.to_string(),
            png_url: crate::routes::og::customization_png_url(AssetKind::Head, slug)
                .ok_or_else(|| eyre!("Missing head PNG for {}: {slug}", def.name))
                .wrap_err_with(|| format!("Failed to render {} head", def.name))?,
        })
    } else {
        None
    };
    let tail = if tail_granted {
        let item = reward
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

/// One cleared challenge tier for the public profile (DEV-2869): the
/// profile-read counterpart of `achievements::earned_for_profile`.
/// Same gates as the share-page loader (`load_challenge_clear_view`):
/// unknown slug, unreleased def, tier the def doesn't define — but
/// none of the game/clip fields, which the profile never shows.
#[derive(Debug, Clone)]
pub struct ProfileChallengeClear<'a> {
    pub def: &'a ChallengeDef,
    pub tier: ChallengeTier,
    pub cleared_at: chrono::DateTime<chrono::Utc>,
    /// Hard rows: a base clear row exists for this (user, def) — the
    /// same head-credit proxy the share pages use, deciding whether
    /// the profile shows the head art alongside the tail.
    pub base_clear: bool,
}

/// The user's cleared challenge tiers for their public profile,
/// newest first, release-gated at `now`. Rows whose slug or tier no
/// longer resolves to a live definition are skipped silently, so a
/// stale row can never break a public page.
pub async fn cleared_for_profile<'a>(
    pool: &PgPool,
    registry: &'a [ChallengeDef],
    user_id: Uuid,
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Vec<ProfileChallengeClear<'a>>> {
    let rows = sqlx::query!(
        "SELECT challenge, tier, earned_at FROM challenge_clears
         WHERE user_id = $1
         ORDER BY earned_at DESC, challenge, tier",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to read challenge clears for profile")?;
    // Hard rows render head art only when no base clear row exists —
    // computable in-memory from the same query result (no extra
    // EXISTS query). Owned set because rows borrow the slugs.
    let base_slugs: HashSet<String> = rows
        .iter()
        .filter(|row| row.tier == "base")
        .map(|row| row.challenge.clone())
        .collect();
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let def = registry.iter().find(|def| def.slug == row.challenge)?;
            if !def.release.live(now) {
                return None;
            }
            let tier = match row.tier.as_str() {
                "base" => ChallengeTier::Base,
                "hard" if def.hard.is_some() => ChallengeTier::Hard,
                // Registry drift: a tier the def no longer defines.
                _ => return None,
            };
            let base_clear = tier == ChallengeTier::Hard && base_slugs.contains(&row.challenge);
            Some(ProfileChallengeClear {
                def,
                tier,
                cleared_at: row.earned_at,
                base_clear,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test-only fixtures — NEVER part of PRODUCTION (no-leak rule). The
    // names deliberately mirror the Season 1 shapes so the framework
    // covers every planned definition (same-setup thresholds, per-tier
    // setups, no-reward set members).
    const SURVIVE_BOX: ChallengeDef = ChallengeDef {
        slug: "survive_box",
        name: "Survive the Box",
        description: "Survive 500 turns (base) or 2,000 turns (hard) of a 7x7 solo game.",
        // Deliberately Slow and Steady's exact items: with the 'challenge'
        // grant source the overlap is legal, and the
        // challenge_source_grants_never_create_achievement_earns test
        // uses it to pin that challenge grants never fabricate earns.
        reward: Some(ChallengeReward {
            head: Head::Turtle,
            tail: Some(Tail::Turtle),
        }),
        set: None,
        base: ChallengeTierDef {
            name: "Survive 500",
            setup: SoloSetup { board: "7x7" },
            check: ChallengeCheck::SurviveTurns { turns: 500 },
        },
        hard: Some(ChallengeTierDef {
            name: "Survive 2,000",
            setup: SoloSetup { board: "7x7" },
            check: ChallengeCheck::SurviveTurns { turns: 2000 },
        }),
        release: Release::LIVE,
    };

    const MAX_SNAKE: ChallengeDef = ChallengeDef {
        slug: "max_snake",
        name: "Maximum Snake",
        description: "Reach length 48 (base) or 50 (hard) in a 7x7 solo game.",
        reward: Some(ChallengeReward {
            head: Head::Antelope,
            tail: Some(Tail::Antelope),
        }),
        set: None,
        base: ChallengeTierDef {
            name: "Length 48",
            setup: SoloSetup { board: "7x7" },
            check: ChallengeCheck::BodyLength { length: 48 },
        },
        hard: Some(ChallengeTierDef {
            name: "Length 50",
            setup: SoloSetup { board: "7x7" },
            check: ChallengeCheck::BodyLength { length: 50 },
        }),
        release: Release::LIVE,
    };

    const CORNERS_FRAME: ChallengeDef = ChallengeDef {
        slug: "corners_frame",
        name: "Occupy 4 Corners",
        description: "Cover all four corners of a 19x19 board (base); fill the perfect frame on 11x11 (hard).",
        reward: Some(ChallengeReward {
            head: Head::Rose,
            tail: Some(Tail::Rose),
        }),
        set: None,
        base: ChallengeTierDef {
            name: "Occupy 4 Corners",
            setup: SoloSetup { board: "19x19" },
            check: ChallengeCheck::OccupyCorners,
        },
        hard: Some(ChallengeTierDef {
            name: "Perfect Frame",
            setup: SoloSetup { board: "11x11" },
            check: ChallengeCheck::PerfectFrame,
        }),
        release: Release::LIVE,
    };

    const AVOID_WALLS_STARTER: ChallengeDef = ChallengeDef {
        slug: "avoid_walls",
        name: "Avoid Walls",
        description: "Survive 100 turns of a 7x7 solo game.",
        reward: None,
        set: Some("starter_ladder"),
        base: ChallengeTierDef {
            name: "Avoid Walls",
            setup: SoloSetup { board: "7x7" },
            check: ChallengeCheck::SurviveTurns { turns: 100 },
        },
        hard: None,
        release: Release::LIVE,
    };

    fn fixture_registry() -> Vec<ChallengeDef> {
        vec![SURVIVE_BOX, MAX_SNAKE, CORNERS_FRAME, AVOID_WALLS_STARTER]
    }

    fn frames(turns: std::ops::RangeInclusive<i32>, body: &[(i32, i32)]) -> SoloGameFrames {
        SoloGameFrames {
            board: (7, 7),
            frames: turns
                .step_by(1)
                .map(|turn| SoloFrame {
                    turn,
                    body: body.to_vec(),
                })
                .collect(),
        }
    }

    fn edge_cells(size: i32) -> Vec<(i32, i32)> {
        let mut cells = Vec::new();
        for x in 0..size {
            cells.push((x, 0));
            cells.push((x, size - 1));
        }
        for y in 1..size - 1 {
            cells.push((0, y));
            cells.push((size - 1, y));
        }
        cells
    }

    async fn user(pool: &PgPool, number: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("challenge-{number}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn snake(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, 'https://example.com') RETURNING battlesnake_id",
        )
        .bind(owner)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn game(
        pool: &PgPool,
        board: &str,
        game_type: &str,
        status: &str,
        age_minutes: Option<i32>,
    ) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO games (board_size, game_type, status, finished_at) \
             VALUES ($1, $2, $3, \
                     CASE WHEN $4::int IS NULL THEN NULL \
                          ELSE NOW() - $4 * INTERVAL '1 minute' END) \
             RETURNING game_id",
        )
        .bind(board)
        .bind(game_type)
        .bind(status)
        .bind(age_minutes)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn solo_game(pool: &PgPool, board: &str, age_minutes: Option<i32>) -> Uuid {
        game(
            pool,
            board,
            GameType::Solo.as_str(),
            "finished",
            age_minutes,
        )
        .await
    }

    async fn participant(pool: &PgPool, game_id: Uuid, snake_id: Uuid) {
        sqlx::query(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) VALUES ($1, $2, 1)",
        )
        .bind(game_id)
        .bind(snake_id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn frame(turn: i32, body: &[(i32, i32)]) -> serde_json::Value {
        serde_json::json!({
            "Turn": turn,
            "Snakes": [{
                "ID": "solo",
                "Name": "Solo Snake",
                "Body": body.iter()
                    .map(|&(x, y)| serde_json::json!({"X": x, "Y": y}))
                    .collect::<Vec<_>>(),
                "Health": 100,
            }],
            "Food": [],
            "Hazards": [],
        })
    }

    async fn turn_row(
        pool: &PgPool,
        game_id: Uuid,
        turn: i32,
        frame_data: Option<serde_json::Value>,
    ) {
        sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
            .bind(game_id)
            .bind(turn)
            .bind(frame_data)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn dense_frames(pool: &PgPool, game_id: Uuid, to_turn: i32, step: usize) {
        for turn in (0..=to_turn).step_by(step) {
            turn_row(
                pool,
                game_id,
                turn,
                Some(frame(turn, &[(3, 3), (3, 2), (3, 1)])),
            )
            .await;
        }
    }

    async fn count(pool: &PgPool, sql: &'static str, game_or_user: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(sql)
            .bind(game_or_user)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    // --- Pure unit tests ---

    #[test]
    fn production_registry_validates() {
        // Survives a non-empty registry by construction: the real
        // Season 1 defs (DEV-2742) are checked exactly like fixtures.
        assert_eq!(validate_registry(PRODUCTION), Ok(()));
        assert_eq!(PRODUCTION.len(), 6);
    }

    #[test]
    fn validate_registry_accepts_fixture_and_rejects_bad_definitions() {
        assert_eq!(validate_registry(&fixture_registry()), Ok(()));

        let mut duplicate = fixture_registry();
        duplicate.push(SURVIVE_BOX);
        assert!(
            validate_registry(&duplicate)
                .unwrap_err()
                .contains("duplicate challenge slug survive_box")
        );

        let no_tail = ChallengeDef {
            slug: "no_tail",
            name: "No Tail",
            description: "A hard tier without a tail reward.",
            reward: Some(ChallengeReward {
                head: Head::Rose,
                tail: None,
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: Some(ChallengeTierDef {
                name: "Hard",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 20 },
            }),
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[no_tail])
                .unwrap_err()
                .contains("hard tier without a tail reward")
        );

        let custom_board = ChallengeDef {
            slug: "custom_board",
            name: "Custom Board",
            description: "A non-standard board size.",
            reward: Some(ChallengeReward {
                head: Head::Rose,
                tail: Some(Tail::Rose),
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "13x13" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[custom_board])
                .unwrap_err()
                .contains("non-standard board 13x13")
        );

        let empty_name = ChallengeDef {
            slug: "empty_name",
            name: "",
            description: "An empty name.",
            reward: None,
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[empty_name])
                .unwrap_err()
                .contains("empty name")
        );

        let set_with_reward = ChallengeDef {
            slug: "set_with_reward",
            name: "Set With Reward",
            description: "A set member with its own reward.",
            reward: Some(ChallengeReward {
                head: Head::Rose,
                tail: Some(Tail::Rose),
            }),
            set: Some("starter_ladder"),
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[set_with_reward])
                .unwrap_err()
                .contains("set member with its own reward")
        );
    }

    #[test]
    fn survive_turns_clears_at_threshold_frame() {
        // Frames to turn 600: the earning turn is the first frame at or
        // past 500 — 500, not 600.
        let game = frames(0..=600, &[(3, 3)]);
        assert_eq!(
            ChallengeCheck::SurviveTurns { turns: 500 }
                .first_clear(&game)
                .unwrap(),
            Some(500)
        );
    }

    #[test]
    fn survive_turns_death_frame_clears_at_threshold() {
        // The snake dies ON turn 500: the death frame is the last frame
        // and still counts (Play's solo_survival scored game.turn). Do
        // NOT "fix" this to require a living snake in the threshold frame.
        let game = frames(0..=500, &[(3, 3)]);
        assert_eq!(
            ChallengeCheck::SurviveTurns { turns: 500 }
                .first_clear(&game)
                .unwrap(),
            Some(500)
        );
    }

    #[test]
    fn survive_turns_rolled_back_turn_never_clears() {
        // Real frames stop at 400; a rolled-back NULL frame row at 600 is
        // filtered by the loader, so no frame ever reaches 500 — a naive
        // MAX(turn_number) predicate would clear here.
        let game = frames(0..=400, &[(3, 3)]);
        assert_eq!(
            ChallengeCheck::SurviveTurns { turns: 500 }
                .first_clear(&game)
                .unwrap(),
            None
        );
    }

    #[test]
    fn body_length_counts_raw_entries() {
        // 50 raw entries: 48 distinct on-board cells, one stacked
        // duplicate, and an off-board head at (7, 0) — Maximum Snake's
        // real end shape. Deduping caps 7x7 at 49 cells, so any
        // distinct-cell count false-fails this.
        let mut body: Vec<(i32, i32)> = (0..7)
            .flat_map(|y| (0..7).map(move |x| (x, y)))
            .take(48)
            .collect();
        body.push(body[0]);
        body.push((7, 0));
        assert_eq!(body.len(), 50);
        let game = SoloGameFrames {
            board: (7, 7),
            frames: vec![
                SoloFrame {
                    turn: 336,
                    body: vec![(0, 0), (0, 1)],
                },
                SoloFrame { turn: 337, body },
            ],
        };
        assert_eq!(
            ChallengeCheck::BodyLength { length: 50 }
                .first_clear(&game)
                .unwrap(),
            Some(337)
        );
    }

    #[test]
    fn body_length_near_miss() {
        let game = SoloGameFrames {
            board: (7, 7),
            frames: vec![SoloFrame {
                turn: 300,
                body: vec![(0, 0); 47],
            }],
        };
        assert_eq!(
            ChallengeCheck::BodyLength { length: 50 }
                .first_clear(&game)
                .unwrap(),
            None
        );
    }

    #[test]
    fn occupy_corners_set_semantics() {
        let corners = vec![(0, 0), (0, 0), (18, 0), (0, 18), (18, 18), (9, 9)];
        let covered = SoloGameFrames {
            board: (19, 19),
            frames: vec![
                SoloFrame {
                    turn: 10,
                    body: vec![(9, 9)],
                },
                SoloFrame {
                    turn: 11,
                    body: corners.clone(),
                },
            ],
        };
        // A duplicated corner cell doesn't change the set: still clears.
        assert_eq!(
            ChallengeCheck::OccupyCorners.first_clear(&covered).unwrap(),
            Some(11)
        );

        // False-clear case: a long body hugging three corners (with
        // stacked duplicates) never clears while the fourth is missing.
        let mut three = Vec::new();
        for x in 0..19 {
            three.push((x, 0));
        }
        // Row 18 stops one cell short: the fourth corner (18, 18) stays
        // uncovered — three corners hugged, the fourth missing.
        for x in 0..18 {
            three.push((x, 18));
        }
        for y in 0..19 {
            three.push((0, y));
        }
        let duplicated = three[..10].to_vec();
        three.extend_from_slice(&duplicated); // stacked duplicates
        assert!(!three.contains(&(18, 18)));
        let missed = SoloGameFrames {
            board: (19, 19),
            frames: vec![SoloFrame {
                turn: 20,
                body: three,
            }],
        };
        assert_eq!(
            ChallengeCheck::OccupyCorners.first_clear(&missed).unwrap(),
            None
        );
    }

    #[test]
    fn perfect_frame_set_equality() {
        // 41 raw entries whose distinct set is exactly the 40 edge cells
        // (head/tail overlap): length 41 qualifies via set equality.
        let mut body = edge_cells(11);
        body.push(body[0]);
        assert_eq!(body.len(), 41);
        let game = SoloGameFrames {
            board: (11, 11),
            frames: vec![
                SoloFrame {
                    turn: 4,
                    body: vec![(5, 5)],
                },
                SoloFrame {
                    turn: 5,
                    body: body.clone(),
                },
            ],
        };
        assert_eq!(
            ChallengeCheck::PerfectFrame.first_clear(&game).unwrap(),
            Some(5)
        );

        // (a) 40+ raw entries all on edges, but one edge cell missing and
        // another duplicated: a raw edge-segment count >= 40 false-clears.
        let mut missing_one = edge_cells(11);
        missing_one.retain(|&cell| cell != (5, 0));
        missing_one.push(missing_one[0]);
        assert_eq!(missing_one.len(), 40);
        let missing = SoloGameFrames {
            board: (11, 11),
            frames: vec![SoloFrame {
                turn: 5,
                body: missing_one,
            }],
        };
        assert_eq!(
            ChallengeCheck::PerfectFrame.first_clear(&missing).unwrap(),
            None
        );

        // (b) len(body) >= 40 with interior cells covered: never a match.
        let mut interiorish = edge_cells(11);
        interiorish.truncate(30);
        interiorish.extend((1..=10).map(|x| (x, 5)));
        assert_eq!(interiorish.len(), 40);
        let interiors = SoloGameFrames {
            board: (11, 11),
            frames: vec![SoloFrame {
                turn: 5,
                body: interiorish,
            }],
        };
        assert_eq!(
            ChallengeCheck::PerfectFrame
                .first_clear(&interiors)
                .unwrap(),
            None
        );

        // (c) an off-board cell present: the set has an extra member.
        let mut with_off_board = edge_cells(11);
        with_off_board.push((11, 5));
        let off_board = SoloGameFrames {
            board: (11, 11),
            frames: vec![SoloFrame {
                turn: 5,
                body: with_off_board,
            }],
        };
        assert_eq!(
            ChallengeCheck::PerfectFrame
                .first_clear(&off_board)
                .unwrap(),
            None
        );
    }

    // --- DB integration tests ---

    #[sqlx::test(migrations = "../migrations")]
    async fn qualifying_game_clears_base_awards_head_and_notifies(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1671001).await;
        let solo = snake(&pool, owner, "challenge survivor").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;

        let registry = [SURVIVE_BOX];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 2,
                passed: 1,
                errors: 0,
                clears: 1,
                grants: 1,
            }
        );

        let attempts = sqlx::query!(
            "SELECT challenge, tier, passed, cleared_turn, error, user_id, battlesnake_id
             FROM challenge_attempts WHERE game_id = $1 ORDER BY tier",
            game_id,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].challenge, "survive_box");
        assert_eq!(attempts[0].tier, "base");
        assert!(attempts[0].passed);
        assert_eq!(attempts[0].cleared_turn, Some(500));
        assert_eq!(attempts[0].error, None);
        assert_eq!(attempts[0].user_id, owner);
        assert_eq!(attempts[0].battlesnake_id, Some(solo));
        assert!(!attempts[1].passed, "600 turns < hard threshold 2000");
        assert_eq!(attempts[1].cleared_turn, None);
        assert_eq!(attempts[1].error, None);

        let clear = sqlx::query!(
            "SELECT challenge, tier, battlesnake_id, game_id, turn_number, earned_at
             FROM challenge_clears WHERE user_id = $1",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(clear.challenge, "survive_box");
        assert_eq!(clear.tier, "base");
        assert_eq!(clear.battlesnake_id, Some(solo));
        assert_eq!(clear.game_id, Some(game_id));
        assert_eq!(clear.turn_number, Some(500));
        let finished_at: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT finished_at FROM games WHERE game_id = $1")
                .bind(game_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(clear.earned_at, finished_at);

        let grants = sqlx::query!(
            "SELECT customization_type, slug, source FROM customization_grants WHERE user_id = $1",
            owner,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].customization_type, "head");
        assert_eq!(grants[0].slug, "turtle");
        assert_eq!(grants[0].source, "challenge");

        let row = sqlx::query!(
            "SELECT n.title, n.body, n.link, e.text FROM notifications n
             JOIN notification_emails e USING (notification_id)
             WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.title, "Achievement unlocked: Survive the Box");
        assert_eq!(row.body, "Survive the Box: head turtle");
        assert_eq!(
            row.link,
            Some(format!("/challenges/survive_box/cleared/base/{owner}"))
        );
        let text = row.text.unwrap();
        assert!(text.contains("set head to \"turtle\""));
        // DEV-2869: the email's Share-it action carries the share page,
        // absolute, in both bodies.
        let share_url =
            format!("https://arena.example/challenges/survive_box/cleared/base/{owner}");
        assert!(text.contains(&format!("Share it: {share_url}")), "{text}");
        let html_body: Option<String> = sqlx::query_scalar(
            "SELECT e.html_body FROM notification_emails e JOIN notifications n USING (notification_id) \
             WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(html_body.unwrap().contains(&share_url));
        // Following the notification link as the owner returns 200: the
        // clear row exists (the page 404s without one). Fixture defs
        // aren't in `production_registry()`, so the real route would
        // 404 — call the same inner function the route calls.
        let state = crate::state::AppState::test_from_pool(pool.clone());
        let factory = crate::components::page_factory::PageFactory {
            flash: crate::components::flash::Flash {
                message: None,
                flash_type: None,
            },
            user: None,
            path: "/challenges".to_string(),
            base_url: "http://localhost:3000".to_string(),
            unread_count: None,
        };
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            axum::http::HeaderValue::from_static(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36",
            ),
        );
        assert_eq!(
            crate::routes::test_support::resolved_response_status(
                crate::routes::clear_share::challenge_clear_page_response(
                    &state,
                    None,
                    &registry,
                    chrono::Utc::now(),
                    "survive_box",
                    "base",
                    &owner.to_string(),
                    &headers,
                    factory,
                )
                .await
            ),
            axum::http::StatusCode::OK
        );

        let events = crate::test_capture::Capture::shared().events("challenge_attempt", owner);
        assert_eq!(events.len(), 2);
        let base = events
            .iter()
            .find(|fields| fields["tier"] == "base")
            .unwrap();
        assert_eq!(base["slug"], "survive_box");
        assert_eq!(base["passed"], "true");
        assert_eq!(base["game_id"], game_id.to_string());
        assert_eq!(base["via"], "game");
        let hard = events
            .iter()
            .find(|fields| fields["tier"] == "hard")
            .unwrap();
        assert_eq!(hard["slug"], "survive_box");
        assert_eq!(hard["passed"], "false");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn hard_clear_grants_tail_and_missing_head(pool: PgPool) {
        let owner = user(&pool, 1671002).await;
        let solo = snake(&pool, owner, "challenge framer").await;
        // 11x11: only CORNERS_FRAME's hard tier (PerfectFrame) matches.
        let game_id = solo_game(&pool, "11x11", Some(0)).await;
        participant(&pool, game_id, solo).await;
        turn_row(&pool, game_id, 4, Some(frame(4, &[(5, 5)]))).await;
        turn_row(&pool, game_id, 5, Some(frame(5, &edge_cells(11)))).await;

        let registry = [CORNERS_FRAME];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 1,
                passed: 1,
                errors: 0,
                clears: 1,
                grants: 2,
            }
        );

        // Rule 8: a hard clear grants the tail AND the head when missing —
        // and does NOT insert a base clear row.
        let tiers: Vec<String> = sqlx::query_scalar(
            "SELECT tier FROM challenge_clears WHERE user_id = $1 ORDER BY tier",
        )
        .bind(owner)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(tiers, vec!["hard".to_string()]);

        let grants: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT customization_type, slug, source FROM customization_grants WHERE user_id = $1 ORDER BY customization_type",
        )
        .bind(owner)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            grants,
            vec![
                (
                    "head".to_string(),
                    "rose".to_string(),
                    "challenge".to_string()
                ),
                (
                    "tail".to_string(),
                    "rose".to_string(),
                    "challenge".to_string()
                ),
            ]
        );

        let row = sqlx::query!(
            "SELECT title, body FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.title, "Achievement unlocked: Occupy 4 Corners");
        assert_eq!(row.body, "Occupy 4 Corners: head rose, tail rose");
        // DEV-2869: a hard clear with no base row links the hard page.
        let link: Option<String> = sqlx::query_scalar(
            "SELECT link FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            link,
            Some(format!("/challenges/corners_frame/cleared/hard/{owner}"))
        );
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(notifications, 1, "one notification, not one per item");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn same_setup_hard_clear_also_clears_base(pool: PgPool) {
        let owner = user(&pool, 1671003).await;
        let solo = snake(&pool, owner, "challenge marathon").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 2500, 100).await;

        let registry = [SURVIVE_BOX];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 2,
                passed: 2,
                errors: 0,
                clears: 2,
                grants: 2,
            }
        );

        let clears = sqlx::query!(
            "SELECT tier, turn_number FROM challenge_clears WHERE user_id = $1 ORDER BY tier",
            owner,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(clears.len(), 2);
        assert_eq!(clears[0].tier, "base");
        assert_eq!(clears[0].turn_number, Some(500));
        assert_eq!(clears[1].tier, "hard");
        assert_eq!(clears[1].turn_number, Some(2000));

        let row = sqlx::query!(
            "SELECT title, body FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.body, "Survive the Box: head turtle, tail turtle");
        // DEV-2869: base+hard cleared in one game — the notification
        // links the hard page (the highest tier newly cleared).
        let link: Option<String> = sqlx::query_scalar(
            "SELECT link FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            link,
            Some(format!("/challenges/survive_box/cleared/hard/{owner}"))
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn same_setup_hard_clear_with_preowned_tail_links_hard_page(pool: PgPool) {
        let owner = user(&pool, 1671018).await;
        let solo = snake(&pool, owner, "challenge reowned").await;
        // Review r2: the tail is already owned from another source, so one
        // game that clears base AND hard grants only the head — but the
        // hard clear row still landed, and the notification link must
        // follow the highest newly cleared tier, not the tier that
        // granted an item.
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'tail', 'turtle', 'achievement')",
        )
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 2500, 100).await;

        let registry = [SURVIVE_BOX];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 2,
                passed: 2,
                errors: 0,
                clears: 2,
                grants: 1,
            }
        );

        let tiers: Vec<String> = sqlx::query_scalar(
            "SELECT tier FROM challenge_clears WHERE user_id = $1 ORDER BY tier",
        )
        .bind(owner)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(tiers, vec!["base".to_string(), "hard".to_string()]);

        let grants: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT customization_type, slug, source FROM customization_grants WHERE user_id = $1 ORDER BY customization_type",
        )
        .bind(owner)
        .fetch_all(&pool)
        .await
        .unwrap();
        // The only tail row is the pre-seeded one (source 'achievement'):
        // the hard clear granted nothing — the tail was already owned and
        // the head insert hit the base tier's grant from this transaction.
        assert_eq!(
            grants,
            vec![
                (
                    "head".to_string(),
                    "turtle".to_string(),
                    "challenge".to_string()
                ),
                (
                    "tail".to_string(),
                    "turtle".to_string(),
                    "achievement".to_string()
                ),
            ]
        );

        let row = sqlx::query!(
            "SELECT title, body FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.title, "Achievement unlocked: Survive the Box");
        assert_eq!(row.body, "Survive the Box: head turtle");
        // The hard clear row landed in this game, so the link — and the
        // email's Share-it URL — point at the hard page even though only
        // the base tier granted an item.
        let link: Option<String> = sqlx::query_scalar(
            "SELECT link FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            link,
            Some(format!("/challenges/survive_box/cleared/hard/{owner}"))
        );
        let text: Option<String> = sqlx::query_scalar(
            "SELECT e.text FROM notification_emails e JOIN notifications n USING (notification_id) \
             WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(text.unwrap().contains(&format!(
            "Share it: https://arena.example/challenges/survive_box/cleared/hard/{owner}"
        )));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn non_qualifying_games_award_nothing(pool: PgPool) {
        let owner = user(&pool, 1671004).await;
        let solo = snake(&pool, owner, "challenge bystander").await;
        let registry = [SURVIVE_BOX, MAX_SNAKE, AVOID_WALLS_STARTER];

        // An 11x11 solo game against the 7x7-only registry: nothing.
        let mismatched = solo_game(&pool, "11x11", Some(0)).await;
        participant(&pool, mismatched, solo).await;
        dense_frames(&pool, mismatched, 600, 100).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            mismatched,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
                mismatched
            )
            .await,
            0
        );

        // A finished Standard 2-snake game: nothing.
        let standard = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        participant(&pool, standard, solo).await;
        let rival = snake(&pool, owner, "challenge rival").await;
        participant(&pool, standard, rival).await;
        dense_frames(&pool, standard, 600, 100).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            standard,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());

        // A waiting solo game: nothing.
        let waiting = game(&pool, "7x7", GameType::Solo.as_str(), "waiting", None).await;
        participant(&pool, waiting, solo).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            waiting,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());

        // A solo game stored with a lowercase game_type string: the
        // display-string comparison matches nothing.
        let lowercase = game(&pool, "7x7", "solo", "finished", Some(0)).await;
        participant(&pool, lowercase, solo).await;
        dense_frames(&pool, lowercase, 600, 100).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            lowercase,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());

        // A nonexistent game id: default stats, no error.
        let stats = score_game(
            &pool,
            &registry,
            &[],
            Uuid::new_v4(),
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());

        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_attempts WHERE user_id = $1",
                owner
            )
            .await,
            0,
            "no attempts for any non-qualifying game"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
                owner
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
                owner
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                owner
            )
            .await,
            0
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn reruns_and_sweep_do_not_double_award_or_notify(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1671005).await;
        let solo = snake(&pool, owner, "challenge rescorer").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;

        let registry = [SURVIVE_BOX];
        let first = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(first.grants, 1);
        let second = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(second, ChallengeScoreStats::default());
        let swept = sweep_recent_games(&pool, &registry, &[], "https://arena.example")
            .await
            .unwrap();
        assert_eq!(
            swept,
            ChallengeScoreStats::default(),
            "the sweep path skips already-scored games too"
        );

        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                owner
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
                owner
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
                owner
            )
            .await,
            1
        );
        let events = crate::test_capture::Capture::shared().events("challenge_attempt", owner);
        assert_eq!(events.len(), 2);
        let base_events = events
            .iter()
            .filter(|fields| fields["tier"] == "base")
            .count();
        assert_eq!(base_events, 1, "the base event fires exactly once");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_scoring_does_not_double_notify(pool: PgPool) {
        let owner = user(&pool, 1671006).await;
        let solo = snake(&pool, owner, "challenge racer").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;

        let registry = [SURVIVE_BOX];
        let (a, b) = tokio::join!(
            score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game"
            ),
            score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game"
            ),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.attempts + b.attempts, 2);
        assert_eq!(a.clears + b.clears, 1);
        assert_eq!(a.grants + b.grants, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
                owner
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                owner
            )
            .await,
            1
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn errored_check_is_recorded_and_never_retried(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1671007).await;
        let solo = snake(&pool, owner, "challenge corrupt").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;
        sqlx::query("UPDATE turns SET frame_data = '{\"Turn\": 500}' WHERE game_id = $1 AND turn_number = 500")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();

        let registry = [SURVIVE_BOX];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 2,
                passed: 0,
                errors: 2,
                clears: 0,
                grants: 0,
            }
        );

        let attempts = sqlx::query!(
            "SELECT tier, passed, cleared_turn, error FROM challenge_attempts WHERE game_id = $1 ORDER BY tier",
            game_id,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(attempts.len(), 2);
        for attempt in &attempts {
            assert!(!attempt.passed);
            assert_eq!(attempt.cleared_turn, None);
            let error = attempt.error.as_deref().unwrap();
            assert!(
                error.contains("frame 500"),
                "error should name the frame: {error}"
            );
        }

        for table in ["challenge_clears", "customization_grants", "notifications"] {
            let sql = match table {
                "challenge_clears" => "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
                "customization_grants" => {
                    "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1"
                }
                _ => "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            };
            let rows: i64 = sqlx::query_scalar(sql)
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(rows, 0, "errored checks award nothing: {table}");
        }
        let events = crate::test_capture::Capture::shared().events("challenge_attempt", owner);
        assert!(events.is_empty(), "errored attempts emit no event");

        // The recorded rows are the retry-stop: a rerun and the sweep
        // both leave the game untouched.
        let again = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(again, ChallengeScoreStats::default());
        let swept = sweep_recent_games(&pool, &registry, &[], "https://arena.example")
            .await
            .unwrap();
        assert_eq!(swept, ChallengeScoreStats::default());
        let rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
            game_id,
        )
        .await;
        assert_eq!(rows, 2, "no new attempt rows from rerun or sweep");

        // A finished solo game with zero turns rows: errored attempts
        // with "no frames" (deterministic, honest, retryable-but-hopeless).
        let empty = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, empty, solo).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            empty,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.errors, 2);
        let errors: Vec<String> =
            sqlx::query_scalar("SELECT error FROM challenge_attempts WHERE game_id = $1")
                .bind(empty)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(errors.iter().all(|error| error == "no frames"));

        // Rolled-back shape: real frames to 400 plus a NULL frame_data row
        // at 600 — the NULL row never counts as a frame (the DB variant
        // of the pure rolled-back-turn trap).
        let rolled_back = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, rolled_back, solo).await;
        dense_frames(&pool, rolled_back, 400, 100).await;
        turn_row(&pool, rolled_back, 600, None).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            rolled_back,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 2,
                passed: 0,
                errors: 0,
                clears: 0,
                grants: 0,
            },
            "a clean fail, not an error: MAX(turn_number) would have cleared"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn admin_retry_rescores_after_fix(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1671008).await;
        let solo = snake(&pool, owner, "challenge retryee").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;
        sqlx::query("UPDATE turns SET frame_data = '{\"Turn\": 500}' WHERE game_id = $1 AND turn_number = 500")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();

        let registry = [SURVIVE_BOX];
        let errored = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(errored.errors, 2);
        let base_attempt_id: Uuid = sqlx::query_scalar(
            "SELECT challenge_attempt_id FROM challenge_attempts WHERE game_id = $1 AND tier = 'base'",
        )
        .bind(game_id)
        .fetch_one(&pool)
        .await
        .unwrap();

        // Restore the frame body, then retry the errored attempt.
        sqlx::query("UPDATE turns SET frame_data = $2 WHERE game_id = $1 AND turn_number = 500")
            .bind(game_id)
            .bind(frame(500, &[(3, 3), (3, 2), (3, 1)]))
            .execute(&pool)
            .await
            .unwrap();
        let stats = retry_attempt(
            &pool,
            &registry,
            &[],
            base_attempt_id,
            "https://arena.example",
        )
        .await
        .unwrap();
        assert_eq!(stats.passed, 1);
        assert_eq!(stats.clears, 1);
        assert_eq!(stats.grants, 1);

        // The old errored row is gone; a new passed attempt exists.
        let rows = sqlx::query!(
            "SELECT passed, cleared_turn, error FROM challenge_attempts WHERE game_id = $1 AND tier = 'base'",
            game_id,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "the errored row was replaced");
        assert!(rows[0].passed);
        assert_eq!(rows[0].cleared_turn, Some(500));
        assert_eq!(rows[0].error, None);
        let clear: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(clear, 1);
        let grants: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(grants, 1);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(notifications, 1);

        // Exactly one challenge_attempt event for (game, challenge, tier):
        // the errored attempt never emitted one, the retried pass did.
        let events = crate::test_capture::Capture::shared().events("challenge_attempt", owner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "survive_box");
        assert_eq!(events[0]["tier"], "base");
        assert_eq!(events[0]["passed"], "true");
        assert_eq!(events[0]["via"], "retry");

        // A retried CLEANLY-PASSED attempt is refused and left untouched.
        let passed_id: Uuid = sqlx::query_scalar(
            "SELECT challenge_attempt_id FROM challenge_attempts WHERE game_id = $1 AND tier = 'base'",
        )
        .bind(game_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let refused =
            retry_attempt(&pool, &registry, &[], passed_id, "https://arena.example").await;
        let message = format!("{}", refused.unwrap_err());
        assert!(
            message.contains("only errored attempts can be retried"),
            "{message}"
        );
        let untouched: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE challenge_attempt_id = $1",
            passed_id,
        )
        .await;
        assert_eq!(untouched, 1);

        // An unknown attempt id errors.
        let unknown = retry_attempt(
            &pool,
            &registry,
            &[],
            Uuid::new_v4(),
            "https://arena.example",
        )
        .await;
        let message = format!("{}", unknown.unwrap_err());
        assert!(message.contains("not found"), "{message}");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_covers_missed_game_within_window(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let recent_owner = user(&pool, 1671009).await;
        let recent_snake = snake(&pool, recent_owner, "challenge missed").await;
        let recent = solo_game(&pool, "7x7", Some(30)).await;
        participant(&pool, recent, recent_snake).await;
        dense_frames(&pool, recent, 600, 100).await;

        // Outside the 2h window: never touched.
        let old_owner = user(&pool, 1671010).await;
        let old_snake = snake(&pool, old_owner, "challenge ancient").await;
        let old = solo_game(&pool, "7x7", Some(180)).await;
        participant(&pool, old, old_snake).await;
        dense_frames(&pool, old, 600, 100).await;

        // Already fully scored: contributes zero new attempts.
        let scored_owner = user(&pool, 1671017).await;
        let scored_snake = snake(&pool, scored_owner, "challenge prescored").await;
        let scored = solo_game(&pool, "7x7", Some(30)).await;
        participant(&pool, scored, scored_snake).await;
        dense_frames(&pool, scored, 600, 100).await;

        let registry = [SURVIVE_BOX];
        score_game(
            &pool,
            &registry,
            &[],
            scored,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();

        let stats = sweep_recent_games(&pool, &registry, &[], "https://arena.example")
            .await
            .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 2,
                passed: 1,
                errors: 0,
                clears: 1,
                grants: 1,
            }
        );

        // The missed game was awarded by the sweep.
        let clear: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
            recent_owner,
        )
        .await;
        assert_eq!(clear, 1);
        let grants: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            recent_owner,
        )
        .await;
        assert_eq!(grants, 1);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            recent_owner,
        )
        .await;
        assert_eq!(notifications, 1);

        // The old game scored nothing.
        let old_attempts: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
            old,
        )
        .await;
        assert_eq!(old_attempts, 0);
        let old_notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            old_owner,
        )
        .await;
        assert_eq!(old_notifications, 0);

        // The pre-scored game contributed nothing new.
        let scored_notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            scored_owner,
        )
        .await;
        assert_eq!(scored_notifications, 1);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_continues_past_poisoned_game(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let good_owner = user(&pool, 1671011).await;
        let good_snake = snake(&pool, good_owner, "challenge healthy").await;
        let good = solo_game(&pool, "7x7", Some(10)).await;
        participant(&pool, good, good_snake).await;
        dense_frames(&pool, good, 600, 100).await;

        let poisoned_owner = user(&pool, 1671012).await;
        let poisoned_snake = snake(&pool, poisoned_owner, "challenge poisoned").await;
        let poisoned = solo_game(&pool, "7x7", Some(10)).await;
        participant(&pool, poisoned, poisoned_snake).await;
        dense_frames(&pool, poisoned, 600, 100).await;
        // Poison: the participant row is deleted, so score_game errors
        // before writing any attempt row.
        sqlx::query("DELETE FROM game_battlesnakes WHERE game_id = $1")
            .bind(poisoned)
            .execute(&pool)
            .await
            .unwrap();

        let registry = [SURVIVE_BOX];
        let result = sweep_recent_games(&pool, &registry, &[], "https://arena.example").await;
        let message = format!("{}", result.unwrap_err());
        assert!(
            message.contains("1 of 2"),
            "sweep reports the failure count: {message}"
        );
        // The poisoned game's failure was logged with its game id.
        let poisoned_logs =
            crate::test_capture::Capture::shared().log_lines_containing(&poisoned.to_string());
        assert!(
            poisoned_logs.iter().any(|fields| fields
                .values()
                .any(|value| value.contains("Failed to sweep solo challenge game"))),
            "the sweep error log names the poisoned game"
        );

        // One poisoned game never blocks the window: the good game was
        // scored, cleared, granted, and notified anyway.
        let good_attempts: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
            good,
        )
        .await;
        assert_eq!(good_attempts, 2);
        let good_clears: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
            good_owner,
        )
        .await;
        assert_eq!(good_clears, 1);
        let good_grants: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            good_owner,
        )
        .await;
        assert_eq!(good_grants, 1);
        let good_notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            good_owner,
        )
        .await;
        assert_eq!(good_notifications, 1);
        let poisoned_attempts: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
            poisoned,
        )
        .await;
        assert_eq!(poisoned_attempts, 0);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn no_reward_set_member_clears_silently(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1671013).await;
        let solo = snake(&pool, owner, "challenge starter").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 200, 25).await;

        let registry = [AVOID_WALLS_STARTER];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            ChallengeScoreStats {
                attempts: 1,
                passed: 1,
                errors: 0,
                clears: 1,
                grants: 0,
            }
        );

        let attempt = sqlx::query!(
            "SELECT challenge, tier, passed, cleared_turn FROM challenge_attempts WHERE game_id = $1",
            game_id,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(attempt.challenge, "avoid_walls");
        assert_eq!(attempt.tier, "base");
        assert!(attempt.passed);
        assert_eq!(attempt.cleared_turn, Some(100));
        let clear: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(clear, 1);
        let grants: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(grants, 0, "no-reward set members grant nothing");
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(
            notifications, 0,
            "an unlock notification listing zero items would be wrong"
        );
        let events = crate::test_capture::Capture::shared().events("challenge_attempt", owner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "avoid_walls");
        assert_eq!(events[0]["passed"], "true");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn challenge_source_grants_never_create_achievement_earns(pool: PgPool) {
        let a = user(&pool, 1671014).await;
        let snake_a = snake(&pool, a, "turtle overlap").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        participant(&pool, game_id, snake_a).await;
        dense_frames(&pool, game_id, 600, 100).await;

        let balance_before = crate::customizations::token_balance(&pool, a)
            .await
            .unwrap();
        let registry = [SURVIVE_BOX];
        score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();

        // Turtle is Slow and Steady's exact item, but the grant source is
        // 'challenge' — legal overlap, invisible to earn inference.
        let grant = sqlx::query!(
            "SELECT source FROM customization_grants WHERE user_id = $1 AND slug = 'turtle'",
            a,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(grant.source, "challenge");
        let balance_after = crate::customizations::token_balance(&pool, a)
            .await
            .unwrap();
        assert_eq!(
            balance_after, balance_before,
            "challenge rewards never touch the token balance"
        );

        crate::customizations::achievements::backfill_earns_from_grants(
            &pool,
            crate::customizations::achievements::def_release,
        )
        .await
        .unwrap();
        let a_earns: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1",
            a,
        )
        .await;
        assert_eq!(a_earns, 0, "no achievement_earns fabricated for A");

        // Control: the same turtle slug granted with source =
        // 'achievement' DOES fabricate the earn — the source, not the
        // slug, does the separating.
        let b = user(&pool, 1671015).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) \
             VALUES ($1, 'head', 'turtle', 'achievement')",
        )
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
        crate::customizations::achievements::backfill_earns_from_grants(
            &pool,
            crate::customizations::achievements::def_release,
        )
        .await
        .unwrap();
        let b_earn: Option<String> =
            sqlx::query_scalar("SELECT achievement FROM achievement_earns WHERE user_id = $1")
                .bind(b)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(b_earn.as_deref(), Some("slow_and_steady"));
    }

    // --- Admin route tests (the routes use the empty production
    // registry, so attempt rows are seeded via direct SQL) ---

    use crate::routes::test_support::{create_user_session, signed_session_cookie};
    use crate::state::AppState;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt as _;

    async fn admin_request(
        state: &AppState,
        session: Option<Uuid>,
        method: &str,
        path: &str,
    ) -> axum::response::Response {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(session) = session {
            builder = builder.header(
                header::COOKIE,
                format!(
                    "{}={}",
                    crate::models::session::SESSION_COOKIE_NAME,
                    signed_session_cookie(state, session)
                ),
            );
        }
        crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn response_body(response: axum::response::Response) -> String {
        String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn admin_challenge_retry_routes_guard_and_refuse(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let admin = create_user_session(&state.db, 1671016, true).await;
        let regular = create_user_session(&state.db, 1671018, false).await;

        // Non-admin (signed in) GET: 403.
        let response = admin_request(&state, Some(regular), "GET", "/admin/challenges").await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // Seed an errored attempt and a cleanly-passed attempt directly.
        let owner = user(&pool, 1671019).await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        let errored_id: Uuid = sqlx::query_scalar(
            "INSERT INTO challenge_attempts \
             (game_id, challenge, tier, user_id, passed, error) \
             VALUES ($1, 'ghost', 'base', $2, FALSE, 'frame 3 has no Snakes[0].Body') \
             RETURNING challenge_attempt_id",
        )
        .bind(game_id)
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        let passed_id: Uuid = sqlx::query_scalar(
            "INSERT INTO challenge_attempts \
             (game_id, challenge, tier, user_id, passed, cleared_turn) \
             VALUES ($1, 'phantom', 'base', $2, TRUE, 500) \
             RETURNING challenge_attempt_id",
        )
        .bind(game_id)
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();

        // Admin GET lists the errored attempt with its error text, and
        // the retry action only appears on errored rows.
        let response = admin_request(&state, Some(admin), "GET", "/admin/challenges").await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = response_body(response).await;
        assert!(html.contains("frame 3 has no Snakes[0].Body"), "{html}");
        assert!(html.contains("ghost"));
        assert!(html.contains(&format!("/admin/challenges/attempts/{errored_id}/retry")));
        assert!(
            !html.contains(&format!("/admin/challenges/attempts/{passed_id}/retry")),
            "no retry action on cleanly-scored rows"
        );

        // POST retry on an unknown id: 404.
        let response = admin_request(
            &state,
            Some(admin),
            "POST",
            &format!("/admin/challenges/attempts/{}/retry", Uuid::new_v4()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // POST retry on a passed (non-errored) attempt: 400, row untouched.
        let response = admin_request(
            &state,
            Some(admin),
            "POST",
            &format!("/admin/challenges/attempts/{passed_id}/retry"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let untouched: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE challenge_attempt_id = $1",
            passed_id,
        )
        .await;
        assert_eq!(untouched, 1);

        // POST retry on an errored attempt whose challenge slug is not in
        // the (empty) production registry: 404 "no longer defined", and
        // the row was NOT deleted (registry resolution precedes the delete).
        let response = admin_request(
            &state,
            Some(admin),
            "POST",
            &format!("/admin/challenges/attempts/{errored_id}/retry"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let still: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE challenge_attempt_id = $1",
            errored_id,
        )
        .await;
        assert_eq!(still, 1, "a refused retry leaves the row untouched");
    }

    /// Lifecycle pin (DEV-2117 lifecycle check LC-1): admin retry commits
    /// the DELETE of the errored attempt in its own transaction BEFORE
    /// re-scoring. When the re-score then fails, the errored record is
    /// gone. For a game older than the 2h sweep window nothing ever
    /// re-scores it, and /admin/challenges no longer lists it, so the
    /// admin can never retry it again. Contract: "a check that errors is
    /// recorded ... can be retried by an admin" — a failed retry must not
    /// erase the record it was retrying.
    #[sqlx::test(migrations = "../migrations")]
    async fn failed_retry_keeps_errored_attempt_for_out_of_window_game(pool: PgPool) {
        let owner = user(&pool, 1671777).await;
        let solo = snake(&pool, owner, "challenge failed retry").await;
        // Finished 3 hours ago: outside the 2h sweep window.
        let game_id = solo_game(&pool, "7x7", Some(180)).await;
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;
        sqlx::query("UPDATE turns SET frame_data = '{\"Turn\": 500}' WHERE game_id = $1 AND turn_number = 500")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        let registry = [SURVIVE_BOX];
        let errored = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(errored.errors, 2);
        let base_attempt_id: Uuid = sqlx::query_scalar(
            "SELECT challenge_attempt_id FROM challenge_attempts WHERE game_id = $1 AND tier = 'base'",
        )
        .bind(game_id)
        .fetch_one(&pool)
        .await
        .unwrap();

        // The re-score fails after the delete (here: the participant row
        // is gone; a transient DB error or a deploy kill between the two
        // transactions lands in the same state).
        sqlx::query("DELETE FROM game_battlesnakes WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        let retried = retry_attempt(
            &pool,
            &registry,
            &[],
            base_attempt_id,
            "https://arena.example",
        )
        .await;
        assert!(retried.is_err(), "re-score fails without a participant");

        // The sweep cannot recover a 3h-old game.
        let _ = sweep_recent_games(&pool, &registry, &[], "https://arena.example").await;

        let remaining = count(
            &pool,
            "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1 AND tier = 'base'",
            game_id,
        )
        .await;
        assert_eq!(
            remaining, 1,
            "a failed admin retry must leave the errored attempt recorded (and retryable)"
        );
    }

    // --- DEV-2119: scheduled release gates ---------------------------------

    #[test]
    fn validate_registry_release_rules() {
        let at = chrono::Utc::now();
        // A teaser after release is meaningless: `Schedule::validate`
        // rejects it, and `Release::scheduled` panics on it (const-checkable
        // — see the const assert inside), so no code-defined schedule can
        // carry one.
        let bad = crate::customizations::release::Schedule {
            teaser_at: Some(at + chrono::Duration::hours(1)),
            release_at: at,
        };
        assert!(bad.validate().is_err());

        let mut teaser_equals_release = SURVIVE_BOX.clone();
        teaser_equals_release.release = Release::scheduled(Some(at), at);
        assert_eq!(validate_registry(&[teaser_equals_release]), Ok(()));

        let mut no_teaser = SURVIVE_BOX.clone();
        no_teaser.release = Release::scheduled(None, at);
        assert_eq!(validate_registry(&[no_teaser]), Ok(()));
    }

    #[test]
    #[should_panic(expected = "release: teaser_at must not be after release_at")]
    fn scheduled_panics_on_teaser_after_release() {
        let at = chrono::Utc::now();
        let _ = Release::scheduled(Some(at + chrono::Duration::hours(1)), at);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn pre_release_game_never_earns_even_after_finishing(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1671101).await;
        let solo = snake(&pool, owner, "pre release challenge").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        // Started 2 hours ago — before every release below; finished now
        // (a game that straddles the release).
        sqlx::query("UPDATE games SET created_at = NOW() - INTERVAL '2 hours' WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;

        let mut registry = [SURVIVE_BOX.clone()];
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() + chrono::Duration::hours(1));
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());
        for sql in [
            "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1",
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
        ] {
            assert_eq!(count(&pool, sql, owner).await, 0, "{sql}");
        }
        assert!(
            crate::test_capture::Capture::shared()
                .events("challenge_attempt", owner)
                .is_empty()
        );

        // Release passing does not resurrect old games: the release is now
        // in the past but still AFTER the game started.
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1));
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
                game_id
            )
            .await,
            0
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn post_release_game_earns_and_notifies(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let owner = user(&pool, 1671102).await;
        let solo = snake(&pool, owner, "post release challenge").await;
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        // Started 30 minutes ago — after the release below.
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '30 minutes' WHERE game_id = $1",
        )
        .bind(game_id)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, game_id, solo).await;
        dense_frames(&pool, game_id, 600, 100).await;

        let mut registry = [SURVIVE_BOX.clone()];
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1));
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 2, "base and hard both attempt");
        assert_eq!(stats.passed, 1, "base clears at 500 turns");
        assert_eq!(stats.clears, 1);
        assert_eq!(stats.grants, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                owner
            )
            .await,
            1
        );
        assert_eq!(
            crate::test_capture::Capture::shared()
                .events("challenge_attempt", owner)
                .len(),
            2
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_and_retry_respect_the_gate(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let early_owner = user(&pool, 1671103).await;
        let late_owner = user(&pool, 1671104).await;
        let early_snake = snake(&pool, early_owner, "sweep early").await;
        let late_snake = snake(&pool, late_owner, "sweep late").await;
        // Seed at ~90 minutes (inside the 2h sweep window, comfortably off
        // its edge): started before the release below.
        let early = solo_game(&pool, "7x7", Some(0)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '90 minutes' WHERE game_id = $1",
        )
        .bind(early)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, early, early_snake).await;
        dense_frames(&pool, early, 600, 100).await;
        // A good post-release-started game in the same window.
        let late = solo_game(&pool, "7x7", Some(0)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '30 minutes' WHERE game_id = $1",
        )
        .bind(late)
        .execute(&pool)
        .await
        .unwrap();
        participant(&pool, late, late_snake).await;
        dense_frames(&pool, late, 600, 100).await;

        let mut registry = [SURVIVE_BOX.clone()];
        // Release between the two games' starts.
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1));
        let swept = sweep_recent_games(&pool, &registry, &[], "https://arena.example")
            .await
            .unwrap();
        // Only the late game scores (2 attempts: base + hard, 1 clear, 1
        // grant); the early game is non-qualifying — no attempt row.
        assert_eq!(swept.attempts, 2);
        assert_eq!(swept.grants, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
                early
            )
            .await,
            0,
            "sweep records nothing for a pre-release-started game"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
                late_owner
            )
            .await,
            1
        );

        // Retry path: an errored attempt row for the pre-release-started
        // game (manufactured directly — errored attempts only exist for
        // qualifying games in the real flow). The retry deletes and
        // re-scores in one tx; the re-score records no replacement row.
        let errored_id: Uuid = sqlx::query_scalar(
            "INSERT INTO challenge_attempts \
             (game_id, challenge, tier, user_id, battlesnake_id, passed, error, evaluated_at) \
             VALUES ($1, 'survive_box', 'base', $2, $3, FALSE, 'manufactured', NOW()) \
             RETURNING challenge_attempt_id",
        )
        .bind(early)
        .bind(early_owner)
        .bind(early_snake)
        .fetch_one(&pool)
        .await
        .unwrap();
        let stats = retry_attempt(&pool, &registry, &[], errored_id, "https://arena.example")
            .await
            .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
                early
            )
            .await,
            0,
            "the errored row is gone and no replacement row exists"
        );
    }

    // --- DEV-2742: real-def earning + false-clear (PRODUCTION defs) -----------

    /// Set a game's created_at to a literal instant — the release gate
    /// compares created_at to fixed epoch constants, so literal bindings
    /// are deterministic at any wall clock (never NOW()-relative for
    /// release-gated fixtures).
    async fn set_started_at(pool: &PgPool, game_id: Uuid, at: chrono::DateTime<chrono::Utc>) {
        sqlx::query("UPDATE games SET created_at = $1 WHERE game_id = $2")
            .bind(at)
            .bind(game_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Frames at the given turns with the given raw body. `dense_frames`
    /// fixes a 3-cell body; the real-def tests need arbitrary bodies.
    async fn body_frames(
        pool: &PgPool,
        game_id: Uuid,
        turns: impl Iterator<Item = i32>,
        body: &[(i32, i32)],
    ) {
        for turn in turns {
            turn_row(pool, game_id, turn, Some(frame(turn, body))).await;
        }
    }

    /// PRODUCTION filtered to one def. A boundary sub-case must count
    /// clears for the def under test only: the full registry also
    /// clears avoid_walls on any 100+ turn 7x7 game, which pollutes
    /// `stats.clears` for the survive_box boundary sequence (the
    /// step_by frame seeding below also stopped short of the boundary
    /// turn — both pinned in CI round 1).
    fn production_only(slug: &str) -> Vec<ChallengeDef> {
        vec![
            PRODUCTION
                .iter()
                .find(|def| def.slug == slug)
                .unwrap_or_else(|| panic!("no production challenge {slug}"))
                .clone(),
        ]
    }

    /// The real defs: a post-release 7x7 game reaching turn 600 clears
    /// avoid_walls (base, reward-less set member) and survive_box (base,
    /// head reward); the same game started an hour BEFORE the Jan 1
    /// release records nothing at all.
    #[sqlx::test(migrations = "../migrations")]
    async fn real_defs_earn_only_after_release(pool: PgPool) {
        let owner = user(&pool, 1671301).await;
        let solo = snake(&pool, owner, "season1 release gate").await;

        let early = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(
            &pool,
            early,
            season1::RELEASE_JAN_01 - chrono::Duration::hours(1),
        )
        .await;
        participant(&pool, early, solo).await;
        dense_frames(&pool, early, 600, 100).await;

        let late = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(
            &pool,
            late,
            season1::RELEASE_JAN_01 + chrono::Duration::hours(1),
        )
        .await;
        participant(&pool, late, solo).await;
        dense_frames(&pool, late, 600, 100).await;

        // Pre-release: the gate skips every def — no attempt rows, so
        // sweeps and retries stay free.
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            early,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats, ChallengeScoreStats::default());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM challenge_attempts WHERE game_id = $1",
                early
            )
            .await,
            0
        );

        // Post-release: the real boards/checks accept the fixture —
        // avoid_walls base (turns 100) and survive_box base (500) pass;
        // survive_box hard (2,000) cleanly fails; the avoid_yourself
        // (11x11) and find_food (19x19) tiers skip on board mismatch.
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            late,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats.attempts, 3,
            "avoid_walls base + survive_box base+hard"
        );
        assert_eq!(stats.passed, 2);
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.clears, 2);
        assert_eq!(
            stats.grants, 1,
            "survive_box head only; the set member is reward-less"
        );
        for (challenge, tier) in [("avoid_walls", "base"), ("survive_box", "base")] {
            let rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1 AND challenge = $2 AND tier = $3",
            )
            .bind(owner)
            .bind(challenge)
            .bind(tier)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(rows, 1, "{challenge}/{tier} cleared");
        }
        let grant: (String, String) = sqlx::query_as(
            "SELECT customization_type, slug FROM customization_grants WHERE user_id = $1",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(grant, ("head".to_string(), "survive-box".to_string()));
        // Exactly one notification — the reward-less set member clears
        // silently (its line is the set's, on a later game).
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(notifications, 1);
        let notification_body: String =
            sqlx::query_scalar("SELECT body FROM notifications WHERE user_id = $1")
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            notification_body.contains("Survive the Box"),
            "{notification_body}"
        );
        assert!(
            notification_body.contains("head survive-box"),
            "{notification_body}"
        );
    }

    /// False-clear matrix for the real defs — every arbiter's refusal
    /// side, at the boundary. The earning sides are pinned by
    /// `real_defs_earn_only_after_release`.
    #[sqlx::test(migrations = "../migrations")]
    async fn real_defs_false_clears(pool: PgPool) {
        let owner = user(&pool, 1671302).await;
        let solo = snake(&pool, owner, "season1 boundary").await;

        // avoid_walls at 99 turns: one short — no clear (100 clears).
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(
            &pool,
            game_id,
            season1::RELEASE_JAN_01 + chrono::Duration::hours(1),
        )
        .await;
        participant(&pool, game_id, solo).await;
        body_frames(&pool, game_id, 0..=99, &[(3, 3), (3, 2), (3, 1)]).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 0, "99 turns does not clear 100");

        // survive_box base at 499 turns: no clear. Scored with a
        // single-def slice (avoid_walls would otherwise clear on the
        // same 7x7 game), and the last frame lands ON turn 499 — the
        // boundary itself, not the 450 the step_by ladder stops at.
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(
            &pool,
            game_id,
            season1::RELEASE_JAN_01 + chrono::Duration::hours(1),
        )
        .await;
        participant(&pool, game_id, solo).await;
        body_frames(
            &pool,
            game_id,
            (0..=499).step_by(50).chain(std::iter::once(499)),
            &[(3, 3), (3, 2), (3, 1)],
        )
        .await;
        let stats = score_game(
            &pool,
            &production_only("survive_box"),
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 0, "499 turns does not clear 500");

        // survive_box hard: 1,999 does not clear; dying ON turn 2,000
        // does (the death frame counts). Same single-def slice, last
        // frame exactly on turn 1,999.
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(
            &pool,
            game_id,
            season1::RELEASE_JAN_01 + chrono::Duration::hours(1),
        )
        .await;
        participant(&pool, game_id, solo).await;
        body_frames(
            &pool,
            game_id,
            (0..=1999).step_by(100).chain(std::iter::once(1999)),
            &[(3, 3), (3, 2), (3, 1)],
        )
        .await;
        let stats = score_game(
            &pool,
            &production_only("survive_box"),
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats.clears, 1,
            "the base tier clears at 500; hard does not"
        );
        let hard: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1 AND challenge = 'survive_box' AND tier = 'hard'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hard, 0, "1,999 turns does not clear the hard 2,000");

        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(
            &pool,
            game_id,
            season1::RELEASE_JAN_01 + chrono::Duration::hours(1),
        )
        .await;
        participant(&pool, game_id, solo).await;
        body_frames(
            &pool,
            game_id,
            (0..=2000).step_by(100),
            &[(3, 3), (3, 2), (3, 1)],
        )
        .await;
        let stats = score_game(
            &pool,
            &production_only("survive_box"),
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats.clears, 1,
            "the hard clear only (base already cleared)"
        );
        let hard: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1 AND challenge = 'survive_box' AND tier = 'hard'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hard, 1, "the death frame at 2,000 clears");

        // max_snake: raw body 47 does not clear; 48 with a stacked
        // segment does (raw entries count, duplicates included).
        let post_jan_15 = season1::RELEASE_JAN_15 + chrono::Duration::hours(1);
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(&pool, game_id, post_jan_15).await;
        participant(&pool, game_id, solo).await;
        // 47 raw entries with an intentional duplicate to pin the raw
        // rule even below the threshold.
        let mut raw_47 = (0..46).map(|i| (i % 7, i / 7)).collect::<Vec<_>>();
        raw_47.push((0, 0)); // 47 entries, one stacked pair.
        body_frames(&pool, game_id, 0..=10, &raw_47).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 0, "47 raw entries do not clear 48");

        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(&pool, game_id, post_jan_15).await;
        participant(&pool, game_id, solo).await;
        // 48 raw entries incl. one stacked pair.
        let mut raw_48 = (0..47).map(|i| (i % 7, i / 7)).collect::<Vec<_>>();
        raw_48.push((0, 0));
        assert_eq!(raw_48.len(), 48);
        body_frames(&pool, game_id, 0..=10, &raw_48).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 1, "48 raw entries clear (stacked counts)");

        // max_snake hard at raw 50 with an off-board head cell: the raw
        // count includes off-board entries (deduping or dropping them
        // would make 50 unreachable — this pins the raw-count rule).
        let game_id = solo_game(&pool, "7x7", Some(0)).await;
        set_started_at(&pool, game_id, post_jan_15).await;
        participant(&pool, game_id, solo).await;
        let mut raw_50 = (0..47).map(|i| (i % 7, i / 7)).collect::<Vec<_>>();
        raw_50.push((0, 0));
        raw_50.push((-1, 0)); // off-board head cell.
        raw_50.push((-1, 1)); // a second off-board entry.
        assert_eq!(raw_50.len(), 50);
        body_frames(&pool, game_id, 0..=10, &raw_50).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 1, "hard-only clear (base cleared above)");
        let max_hard: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1 AND challenge = 'max_snake' AND tier = 'hard'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(max_hard, 1, "50 raw entries incl. off-board clear hard");

        // corners_frame base on 19x19: 3 of 4 corners — no clear.
        let post_jan_29 = season1::RELEASE_JAN_29 + chrono::Duration::hours(1);
        let game_id = solo_game(&pool, "19x19", Some(0)).await;
        set_started_at(&pool, game_id, post_jan_29).await;
        participant(&pool, game_id, solo).await;
        let three_corners = [(0, 0), (18, 0), (0, 18), (5, 5)];
        body_frames(&pool, game_id, 0..=10, &three_corners).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 0, "3 of 4 corners does not clear");

        // corners_frame hard on 11x11: the 40 edges PLUS one interior
        // cell — a superset, not equality — no clear; exactly the 40
        // edges at any frame clears.
        let game_id = solo_game(&pool, "11x11", Some(0)).await;
        set_started_at(&pool, game_id, post_jan_29).await;
        participant(&pool, game_id, solo).await;
        let mut superset = edge_cells(11);
        superset.push((5, 5));
        assert_eq!(superset.len(), 41);
        body_frames(&pool, game_id, 0..=10, &superset).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats.clears, 0,
            "edges + one interior is not the perfect frame"
        );

        let game_id = solo_game(&pool, "11x11", Some(0)).await;
        set_started_at(&pool, game_id, post_jan_29).await;
        participant(&pool, game_id, solo).await;
        let edges = edge_cells(11);
        assert_eq!(edges.len(), 40);
        // The perfect frame lands on a MIDDLE frame, not the last —
        // any-frame semantics.
        let mut turn_bodies: Vec<(i32, Vec<(i32, i32)>)> = (0..=10)
            .map(|turn| (turn, (0..3).map(|i| (i, i)).collect()))
            .collect();
        turn_bodies[5].1 = edges.clone();
        for (turn, body) in turn_bodies {
            turn_row(&pool, game_id, turn, Some(frame(turn, &body))).await;
        }
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(
            stats.clears, 1,
            "exactly the 40 edges on a middle frame clears"
        );
        let frame_clear: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM challenge_clears WHERE user_id = $1 AND challenge = 'corners_frame' AND tier = 'hard'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(frame_clear, 1);
    }
}
