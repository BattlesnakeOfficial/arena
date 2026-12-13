//! Code-defined Moment achievements for ladder and custom games
//! (DEV-2122).
//!
//! Moments are a third code-defined family next to [`Achievement`]
//! (win-flag rules, `achievement_earns`) and
//! [`crate::customizations::challenges::ChallengeDef`] (solo checks):
//! passive achievements a snake earns during normal multi-participant
//! games — a detector scans each finished non-private ladder or custom
//! game, records the earning turn, grants the reward cosmetics, and
//! notifies the snake's owner once per achievement. Scoring is per-user
//! per-game, not per-game: the attempt anchor is
//! `(game, moment, tier, user)`.
//!
//! The production registry holds the Season 1 ladder Moments
//! (DEV-2742); the no-leak rule holds via the DEV-2119 release
//! schedules — nothing is player-visible before its `teaser_at`, and a
//! teaser is a silhouette plus countdown only.
//!
//! Attempt rows exist only for hits (`passed = true`) and recorded
//! detector errors — clean fails leave NO row (at ladder volume, fail
//! rows would be ~30M/year); re-evaluation is deterministic and
//! award-free. One clear per `(user, moment, tier)` is the notify-once
//! anchor, independent of cosmetic grants. Earning is release-gated on
//! game START, hidden/private games are skipped via the authoritative
//! [`crate::routes::achievements::game_is_hidden`] rule, and house
//! snakes never earn. Scoring is two-phase: eligibility reads, frame
//! loads, and parsing hold NO transaction (each read acquires and
//! releases a pooled connection); the write transaction is short,
//! insert-only, and opens only when the prepared run has a hit, an
//! error, or an NthGame hard candidate (the re-evaluation /
//! registry-growth heal path — no frames, one indexed COUNT).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr as _;

use arena::design_kit::AssetKind;
use color_eyre::eyre::{Context as _, eyre};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{Head, Tail};
use crate::customizations::release::Release;
use crate::customizations::season1;
use crate::customizations::sets::SetDef;
use crate::email::messages::{self, AchievementUnlock, UnlockedItem};
use crate::models::game::{GameBoardSize, GameType};
use crate::notifications::{self, EmailRecipient, NewEmail, NewNotification, NotificationKind};

/// Every moment definition shipped in production — the Season 1 ladder
/// Moments (DEV-2742): Giant Slayer, Clean Sweep, Double Kill.
/// `exclude_same_owner` only tightens victim counting, never the card's
/// rule (the anti-farm knob from the DEV-2122 handoff).
pub const PRODUCTION: &[MomentDef] = &[GIANT_SLAYER, CLEAN_SWEEP, DOUBLE_KILL];

/// Clean Sweep's victims: house snakes, faulted victims (timeout/
/// broken — the highlights `faulted` rule), and same-owner victims are
/// not kills (DEV-2742: "not counting house, broken or timed-out
/// victims").
const VICTIM_FILTER_SWEEP: VictimFilter = VictimFilter {
    exclude_house: true,
    exclude_faulted_within: Some(2),
    exclude_same_owner: true,
};

/// Double Kill's victims: house and same-owner excluded; no faulted
/// window (the card lists house only).
const VICTIM_FILTER_DOUBLE_KILL: VictimFilter = VictimFilter {
    exclude_house: true,
    exclude_faulted_within: None,
    exclude_same_owner: true,
};

const GIANT_SLAYER: MomentDef = MomentDef {
    slug: "giant_slayer",
    name: "Giant Slayer",
    description: "Win a game where a snake at least 15 longer than yours dies into you.",
    reward: Some(MomentReward {
        head: Head::GiantSlayer,
        tail: Some(Tail::GiantSlayer),
    }),
    base: MomentTierDef {
        name: "Slay a snake 15+ longer",
        check: MomentCheck::GiantSlayer { min_advantage: 15 },
    },
    hard: Some(MomentTierDef {
        name: "Slay a snake 20+ longer",
        check: MomentCheck::GiantSlayer { min_advantage: 20 },
    }),
    release: Release::scheduled(Some(season1::TEASER_JAN_04), season1::RELEASE_JAN_08),
};

const CLEAN_SWEEP: MomentDef = MomentDef {
    slug: "clean_sweep",
    name: "Clean Sweep",
    description: "Win a 4-snake game having killed all three opponents.",
    reward: Some(MomentReward {
        head: Head::CleanSweep,
        tail: Some(Tail::CleanSweep),
    }),
    base: MomentTierDef {
        name: "Sweep a 4-snake game",
        check: MomentCheck::CleanSweep {
            players: 4,
            filter: VICTIM_FILTER_SWEEP,
        },
    },
    hard: Some(MomentTierDef {
        name: "10th sweep",
        check: MomentCheck::NthGame { n: 10 },
    }),
    release: Release::scheduled(Some(season1::TEASER_JAN_18), season1::RELEASE_JAN_22),
};

const DOUBLE_KILL: MomentDef = MomentDef {
    slug: "double_kill",
    name: "Double Kill",
    description: "Two snakes die into you on the same turn and you survive it.",
    reward: Some(MomentReward {
        head: Head::DoubleKill,
        tail: Some(Tail::DoubleKill),
    }),
    base: MomentTierDef {
        name: "Double kill",
        check: MomentCheck::DoubleKill {
            kills: 2,
            filter: VICTIM_FILTER_DOUBLE_KILL,
        },
    },
    hard: Some(MomentTierDef {
        name: "3rd double kill",
        check: MomentCheck::NthGame { n: 3 },
    }),
    release: Release::scheduled(Some(season1::TEASER_FEB_01), season1::RELEASE_FEB_05),
};

pub fn production_registry() -> &'static [MomentDef] {
    PRODUCTION
}

#[derive(Debug, Clone)]
pub struct MomentDef {
    /// Stable machine identifier: `moment_attempts.moment`,
    /// `moment_clears.moment`, and the `moment_attempt` event's `slug`.
    /// Never rename — analytics contract.
    pub slug: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// None for definitions whose clear carries no cosmetic (still
    /// notifies with a bare name).
    pub reward: Option<MomentReward>,
    pub base: MomentTierDef,
    pub hard: Option<MomentTierDef>,
    /// DEV-2119: when this moment becomes public. `Release::LIVE` for
    /// live-now definitions; Season 1 defs (DEV-2742) carry schedules
    /// const-constructible via `release::utc`. A game that STARTED
    /// before release never earns it.
    pub release: Release,
}

#[derive(Debug, Clone, Copy)]
pub struct MomentReward {
    /// Granted when the base tier clears (and when hard clears if
    /// missing).
    pub head: Head,
    /// Granted when the hard tier clears.
    pub tail: Option<Tail>,
}

#[derive(Debug, Clone, Copy)]
pub struct MomentTierDef {
    pub name: &'static str,
    pub check: MomentCheck,
}

/// A tier of a moment, as stored in moment_attempts/clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MomentTier {
    Base,
    Hard,
}

impl MomentTier {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Hard => "hard",
        }
    }
    pub const ALL: [Self; 2] = [Self::Base, Self::Hard];
}

/// Which victims count toward kill-based checks. Per-definition knobs:
/// the framework counts honestly by default and definitions choose
/// what to exclude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VictimFilter {
    /// House-snake victims don't count.
    pub exclude_house: bool,
    /// Victims faulted within this many turns of their death (inclusive
    /// of the death turn) don't count. `None`: no fault exclusion.
    /// `Some(2)` matches highlights' `faulted` rule.
    pub exclude_faulted_within: Option<i32>,
    /// Victims owned by the killer's owner don't count (anti-farm:
    /// custom games legally accept two of one user's own snakes).
    pub exclude_same_owner: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MomentCheck {
    /// You win, and an opponent at least `min_advantage` longer dies
    /// into you. Advantage = max(victim−you at the last frame before
    /// the fatal move, victim−you on the death frame); turn 0 has no
    /// prior frame.
    GiantSlayer { min_advantage: i32 },
    /// You win a `players`-snake game having killed every other
    /// participant, every victim passing `filter`.
    CleanSweep {
        players: usize,
        filter: VictimFilter,
    },
    /// `kills` opponents die into you on one turn and you survive that
    /// turn (your own death, if any, is later than it).
    DoubleKill { kills: usize, filter: VictimFilter },
    /// Count tier: passes when the user's passed base attempts for this
    /// moment (including this game's) reach `n`. Legal in the hard tier
    /// only. Never frame-derived; evaluated inside the write
    /// transaction (rule 4).
    NthGame { n: i32 },
}

/// Structural invariants: unique non-empty slugs matching [a-z0-9_]+,
/// non-empty names, schedules validate, a hard tier implies a tail
/// reward, and reward items resolve to a servable customization PNG
/// URL (the definition-time guard for `moment_unlock`'s PNG error — a
/// bad reward must fail validation here, not prod scoring, which would
/// roll the whole scoring transaction back with no terminal record).
/// Moment-specific rules: `NthGame` only in the hard tier, `n >= 1`,
/// `GiantSlayer { min_advantage } >= 1`, `DoubleKill { kills } >= 2`,
/// `CleanSweep { players } >= 2`, and `exclude_faulted_within` is
/// `None` or `>= 0`. (No set-membership rules — no `set` field.)
pub fn validate_registry(registry: &[MomentDef]) -> Result<(), String> {
    let mut slugs = HashSet::new();
    for def in registry {
        if def.slug.is_empty()
            || !def
                .slug
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(format!("moment slug {:?} must be [a-z0-9_]+", def.slug));
        }
        if !slugs.insert(def.slug) {
            return Err(format!("duplicate moment slug {}", def.slug));
        }
        if def.name.is_empty() {
            return Err(format!("moment {} has an empty name", def.slug));
        }
        // DEV-2119: a teaser after release is meaningless (a teaser
        // without a release is unrepresentable by the type).
        if let Some(schedule) = def.release.schedule() {
            schedule
                .validate()
                .map_err(|error| format!("moment {} has an invalid schedule: {error}", def.slug))?;
        }
        if def.hard.is_some() && def.reward.is_none_or(|reward| reward.tail.is_none()) {
            return Err(format!(
                "moment {} has a hard tier without a tail reward",
                def.slug
            ));
        }
        if let Some(reward) = def.reward {
            let head_slug = reward.head.slug();
            if crate::routes::og::customization_png_url(AssetKind::Head, head_slug).is_none() {
                return Err(format!(
                    "moment {} head {head_slug} has no customization PNG URL",
                    def.slug
                ));
            }
            if let Some(tail) = reward.tail {
                let tail_slug = tail.slug();
                if crate::routes::og::customization_png_url(AssetKind::Tail, tail_slug).is_none() {
                    return Err(format!(
                        "moment {} tail {tail_slug} has no customization PNG URL",
                        def.slug
                    ));
                }
            }
        }
        // Count tiers are hard-only.
        if matches!(def.base.check, MomentCheck::NthGame { .. }) {
            return Err(format!(
                "moment {} has an NthGame BASE tier — count tiers are hard-only",
                def.slug
            ));
        }
        for tier in tier_defs(def) {
            if tier.name.is_empty() {
                return Err(format!("moment {} has a tier with an empty name", def.slug));
            }
            match tier.check {
                MomentCheck::GiantSlayer { min_advantage } => {
                    if min_advantage < 1 {
                        return Err(format!(
                            "moment {} tier {} has min_advantage {min_advantage} < 1",
                            def.slug, tier.name
                        ));
                    }
                }
                MomentCheck::CleanSweep { players, filter } => {
                    if players < 2 {
                        return Err(format!(
                            "moment {} tier {} has players {players} < 2",
                            def.slug, tier.name
                        ));
                    }
                    if filter
                        .exclude_faulted_within
                        .is_some_and(|window| window < 0)
                    {
                        return Err(format!(
                            "moment {} tier {} has a negative faulted window",
                            def.slug, tier.name
                        ));
                    }
                }
                MomentCheck::DoubleKill { kills, filter } => {
                    if kills < 2 {
                        return Err(format!(
                            "moment {} tier {} has kills {kills} < 2",
                            def.slug, tier.name
                        ));
                    }
                    if filter
                        .exclude_faulted_within
                        .is_some_and(|window| window < 0)
                    {
                        return Err(format!(
                            "moment {} tier {} has a negative faulted window",
                            def.slug, tier.name
                        ));
                    }
                }
                MomentCheck::NthGame { n } => {
                    if n < 1 {
                        return Err(format!(
                            "moment {} tier {} has n {n} < 1",
                            def.slug, tier.name
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn tier_defs(def: &MomentDef) -> impl Iterator<Item = &MomentTierDef> {
    std::iter::once(&def.base).chain(def.hard.as_ref())
}

fn tier_def_of(def: &MomentDef, tier: MomentTier) -> Option<&MomentTierDef> {
    match tier {
        MomentTier::Base => Some(&def.base),
        MomentTier::Hard => def.hard.as_ref(),
    }
}

// --- Typed frame facts ------------------------------------------------------

/// One participant's roster facts (from game_battlesnakes +
/// battlesnakes + users, not from frames — frame `Author` is a display
/// name copied at game start, never a join key).
#[derive(Debug, Clone)]
pub(crate) struct MomentParticipant {
    /// The frame ID: game_battlesnake_id as a string.
    pub seat: String,
    pub user_id: Uuid,
    pub snake_id: Uuid,
    pub snake_name: String,
    pub placement: Option<i32>,
    pub is_house: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MomentDeath {
    /// `Death.Turn` from the first frame showing the death.
    pub turn: i32,
    /// EliminationCause arena slug: "snake-collision",
    /// "head-collision", …
    pub cause: String,
    /// The killer's seat, "" when none; equals the victim's own seat on
    /// self-collision.
    pub eliminated_by: String,
}

#[derive(Debug, Clone)]
pub(crate) struct MomentSnake {
    pub seat: String,
    /// (turn, Body entry count, health) ascending; post-move,
    /// post-feed. Dead snakes stay sampled — Constrictor keeps growing
    /// (only pre-death/turn-of-death samples are read by detectors).
    pub samples: Vec<(i32, usize, i32)>,
    /// Turns whose move faulted: turn >= 1 AND (StatusCode != 200 OR
    /// Error != "") — rule 8. Turn 0 (spawn, no move requested) is
    /// never faulted; a dead snake's post-death frames report
    /// StatusCode 0 (no move requested), which lands here harmlessly —
    /// only victims' fault turns within [death − k, death] are ever
    /// consulted.
    pub faulted: HashSet<i32>,
    /// First frame showing the death (authoritative; later frames
    /// repeat it).
    pub death: Option<MomentDeath>,
}

#[derive(Debug, Clone)]
pub(crate) struct MomentGame {
    pub board: (i32, i32),
    pub final_turn: i32,
    pub participants: Vec<MomentParticipant>,
    pub snakes: Vec<MomentSnake>,
}

impl MomentGame {
    fn snake(&self, seat: &str) -> Option<&MomentSnake> {
        self.snakes.iter().find(|snake| snake.seat == seat)
    }

    fn participant(&self, seat: &str) -> Option<&MomentParticipant> {
        self.participants.iter().find(|p| p.seat == seat)
    }

    /// Unique outright winner: exactly one placement==1, ≥2
    /// participants — the WinFlags draw rule, from
    /// game_battlesnakes.placement. A shared first place is a draw,
    /// not a win.
    pub(crate) fn unique_winner(&self) -> Option<&MomentParticipant> {
        let winners: Vec<&MomentParticipant> = self
            .participants
            .iter()
            .filter(|p| p.placement == Some(1))
            .collect();
        match winners.as_slice() {
            [winner] if self.participants.len() >= 2 => Some(winner),
            _ => None,
        }
    }

    /// The victims `killer` killed, in death-turn order, applying
    /// `filter`. A kill = death with cause snake-collision or
    /// head-collision and EliminatedBy == killer's seat (≠ the victim's
    /// own seat). Under `exclude_faulted_within: Some(k)`, a victim
    /// with a faulted turn in [death_turn − k, death_turn] is not a
    /// kill; under `exclude_house`, house-roster victims are not; under
    /// `exclude_same_owner`, victims whose participant's user_id equals
    /// the killer's are not.
    pub(crate) fn kills(
        &self,
        killer: &MomentParticipant,
        filter: VictimFilter,
    ) -> Vec<&MomentSnake> {
        let mut victims: Vec<&MomentSnake> = self
            .snakes
            .iter()
            .filter(|snake| {
                let Some(death) = &snake.death else {
                    return false;
                };
                // Wall/out-of-health/hazard deaths carry an empty
                // EliminatedBy; self-collision carries the victim's own
                // seat — neither is a kill.
                if death.eliminated_by.is_empty() || death.eliminated_by == snake.seat {
                    return false;
                }
                // The engine assigns EliminatedBy to the longest snake on
                // the cell; the detector trusts it, never re-derives.
                if death.eliminated_by != killer.seat {
                    return false;
                }
                if death.cause != "snake-collision" && death.cause != "head-collision" {
                    return false;
                }
                if filter.exclude_faulted_within.is_some_and(|k| {
                    (death.turn - k..=death.turn).any(|turn| snake.faulted.contains(&turn))
                }) {
                    return false;
                }
                if filter.exclude_house
                    && self
                        .participant(&snake.seat)
                        .is_some_and(|participant| participant.is_house)
                {
                    return false;
                }
                if filter.exclude_same_owner
                    && self
                        .participant(&snake.seat)
                        .is_some_and(|participant| participant.user_id == killer.user_id)
                {
                    return false;
                }
                true
            })
            .collect();
        victims.sort_by_key(|snake| snake.death.as_ref().map(|death| death.turn));
        victims
    }
}

/// One qualifying seat and its earning turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MomentHit {
    pub seat: String,
    pub turn: i32,
}

fn length_at(snake: &MomentSnake, turn: i32) -> Option<usize> {
    snake
        .samples
        .binary_search_by_key(&turn, |&(sample_turn, _, _)| sample_turn)
        .ok()
        .map(|index| snake.samples[index].1)
}

/// Giant Slayer's advantage at one turn: victim minus killer, in body
/// entry counts. An absent sample for the victim or the killer at the
/// DEATH turn is a data condition (error); the pre-death turn is
/// optional (turn 0 has no prior frame).
fn advantage_at(victim: &MomentSnake, killer: &MomentSnake, turn: i32) -> cja::Result<i32> {
    let victim_len = length_at(victim, turn).ok_or_else(|| {
        eyre!(
            "giant slayer: victim {} has no frame sample at turn {turn}",
            victim.seat
        )
    })?;
    let killer_len = length_at(killer, turn).ok_or_else(|| {
        eyre!(
            "giant slayer: killer {} has no frame sample at turn {turn}",
            killer.seat
        )
    })?;
    Ok(victim_len as i32 - killer_len as i32)
}

impl MomentCheck {
    /// Per qualifying participant: the earning turn. `NthGame` never
    /// reaches here (scoring special-cases it inside the write tx).
    pub(crate) fn hits(&self, game: &MomentGame) -> cja::Result<Vec<MomentHit>> {
        match self {
            Self::GiantSlayer { min_advantage } => {
                let Some(winner) = game.unique_winner() else {
                    return Ok(Vec::new());
                };
                let Some(killer) = game.snake(&winner.seat) else {
                    return Ok(Vec::new());
                };
                // GiantSlayer has no VictimFilter: every opponent death
                // attributed to the winner is a candidate.
                for victim in game.kills(
                    winner,
                    VictimFilter {
                        exclude_house: false,
                        exclude_faulted_within: None,
                        exclude_same_owner: false,
                    },
                ) {
                    let Some(death) = &victim.death else { continue };
                    let at_death = advantage_at(victim, killer, death.turn)?;
                    // Turn 0 has no prior frame; a missing pre-death
                    // sample skips that measurement (the death-frame gap
                    // alone decides).
                    let advantage = if death.turn >= 1 {
                        match advantage_at(victim, killer, death.turn - 1) {
                            Ok(before) => before.max(at_death),
                            Err(_) => at_death,
                        }
                    } else {
                        at_death
                    };
                    if advantage >= *min_advantage {
                        return Ok(vec![MomentHit {
                            seat: winner.seat.clone(),
                            turn: death.turn,
                        }]);
                    }
                }
                Ok(Vec::new())
            }
            Self::CleanSweep { players, filter } => {
                let Some(winner) = game.unique_winner() else {
                    return Ok(Vec::new());
                };
                // players-based detectors fail closed on shrunk rosters.
                if game.participants.len() != *players {
                    return Ok(Vec::new());
                }
                let victims = game.kills(winner, *filter);
                let swept: HashSet<&str> =
                    victims.iter().map(|victim| victim.seat.as_str()).collect();
                let others: HashSet<&str> = game
                    .participants
                    .iter()
                    .filter(|p| p.seat != winner.seat)
                    .map(|p| p.seat.as_str())
                    .collect();
                if swept != others {
                    return Ok(Vec::new());
                }
                // The earning turn: the moment the sweep completed — the
                // last victim's death turn. `kills()` only returns
                // victims with deaths; filter_map keeps that invariant
                // explicit instead of an expect().
                let turn = victims
                    .iter()
                    .filter_map(|victim| victim.death.as_ref().map(|death| death.turn))
                    .max()
                    .unwrap_or_default();
                Ok(vec![MomentHit {
                    seat: winner.seat.clone(),
                    turn,
                }])
            }
            Self::DoubleKill { kills, filter } => {
                let mut hits = Vec::new();
                for participant in &game.participants {
                    // "You survive that turn": without the participant's
                    // own frame data the survival answer is unknown —
                    // fail closed.
                    let Some(snake) = game.snake(&participant.seat) else {
                        continue;
                    };
                    let victims = game.kills(participant, *filter);
                    let mut by_turn: BTreeMap<i32, usize> = BTreeMap::new();
                    for victim in &victims {
                        // `kills()` only returns victims with deaths;
                        // the let-else keeps that invariant explicit
                        // instead of an expect().
                        let Some(death) = &victim.death else { continue };
                        *by_turn.entry(death.turn).or_insert(0) += 1;
                    }
                    for (turn, count) in by_turn {
                        let survives = snake.death.as_ref().is_none_or(|death| death.turn > turn);
                        if count >= *kills && survives {
                            // The earliest qualifying turn is the hit.
                            hits.push(MomentHit {
                                seat: participant.seat.clone(),
                                turn,
                            });
                            break;
                        }
                    }
                }
                Ok(hits)
            }
            Self::NthGame { .. } => Err(eyre!(
                "NthGame is a count tier evaluated inside the write transaction"
            )),
        }
    }
}

// --- Frame loading and fact assembly ---------------------------------------

/// A strict-parse failure on one frame row: the recorded check error
/// for the attempts. A data condition, not a transport failure —
/// `prepare_run` downcasts for it so a corrupted frame records
/// errored attempts (never retried except admin) while a DB error
/// still fails the job.
#[derive(Debug)]
struct MomentParseError(String);

impl std::fmt::Display for MomentParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MomentParseError {}

/// One projected frame row (per turn × snake). The query never
/// transfers `Body` — `jsonb_array_length` stays server-side.
#[derive(Debug, Clone)]
struct MomentFrameRow {
    turn_number: i32,
    seat: Option<String>,
    body_len: Option<i32>,
    health: Option<i32>,
    cause: Option<String>,
    death_turn: Option<i32>,
    eliminated_by: Option<String>,
    status_code: Option<i32>,
    error: Option<String>,
}

/// Load every frame's projected facts for a game on the pool — never
/// inside a transaction (the two-phase rule: parsing holds no
/// connection; the prod pool is small). Field guards
/// (`jsonb_typeof` / digit regex) are the highlights extraction
/// pattern: a malformed field yields NULL instead of failing the
/// statement, and `assemble_facts` turns NULLs into parse errors. A
/// DB transport error propagates as Err. Zero rows is NOT an error
/// here — the caller records "no frames" attempts.
async fn load_moment_frames(pool: &PgPool, game_id: Uuid) -> cja::Result<Vec<MomentFrameRow>> {
    let rows = sqlx::query!(
        r#"SELECT t.turn_number,
                  s->>'ID' AS seat,
                  CASE WHEN jsonb_typeof(s->'Body') = 'array'
                       THEN jsonb_array_length(s->'Body') END AS body_len,
                  CASE WHEN (s->>'Health') ~ '^[0-9]{1,9}$'
                       THEN (s->>'Health')::int4 END AS health,
                  s->'Death'->>'Cause' AS cause,
                  CASE WHEN (s->'Death'->>'Turn') ~ '^[0-9]{1,9}$'
                       THEN (s->'Death'->>'Turn')::int4 END AS death_turn,
                  s->'Death'->>'EliminatedBy' AS eliminated_by,
                  CASE WHEN (s->>'StatusCode') ~ '^[0-9]{1,9}$'
                       THEN (s->>'StatusCode')::int4 END AS status_code,
                  s->>'Error' AS "error"
           FROM turns t
           CROSS JOIN LATERAL jsonb_array_elements(
               CASE WHEN jsonb_typeof(t.frame_data->'Snakes') = 'array'
                    THEN t.frame_data->'Snakes' END
           ) s
           WHERE t.game_id = $1 AND t.frame_data IS NOT NULL
           ORDER BY t.turn_number"#,
        game_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load moment frames")?;
    Ok(rows
        .into_iter()
        .map(|row| MomentFrameRow {
            turn_number: row.turn_number,
            seat: row.seat,
            body_len: row.body_len,
            health: row.health,
            cause: row.cause,
            death_turn: row.death_turn,
            eliminated_by: row.eliminated_by,
            status_code: row.status_code,
            error: row.error,
        })
        .collect())
}

/// Merge projected frame rows into one [`MomentGame`]. Strictness:
/// NULL/empty `seat`, NULL `body_len`, or NULL `health` is a
/// `MomentParseError` naming the turn and field; `status_code` NULL →
/// 0; `error` NULL → ""; the death trio all-NULL means alive that
/// turn, any partial trio is a parse error, `eliminated_by` NULL → "".
/// Per seat: samples ascend by turn, the faulted set follows rule 8,
/// and the first-seen death wins (later frames repeat it).
fn assemble_facts(
    board: (i32, i32),
    participants: &[MomentParticipant],
    rows: Vec<MomentFrameRow>,
) -> cja::Result<MomentGame> {
    let mut snakes: Vec<MomentSnake> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut final_turn = 0;
    for row in rows {
        final_turn = final_turn.max(row.turn_number);
        let seat = row
            .seat
            .as_deref()
            .filter(|seat| !seat.is_empty())
            .ok_or_else(|| {
                MomentParseError(format!("frame {} has a snake with no ID", row.turn_number))
            })?;
        let body_len = row.body_len.ok_or_else(|| {
            MomentParseError(format!(
                "frame {} snake {seat} has no Body",
                row.turn_number
            ))
        })?;
        let health = row.health.ok_or_else(|| {
            MomentParseError(format!(
                "frame {} snake {seat} has no Health",
                row.turn_number
            ))
        })?;
        let death = match (row.cause, row.death_turn, row.eliminated_by) {
            (None, None, None) => None,
            (Some(cause), Some(death_turn), eliminated_by) => Some(MomentDeath {
                turn: death_turn,
                cause,
                eliminated_by: eliminated_by.unwrap_or_default(),
            }),
            (cause, death_turn, eliminated_by) => {
                return Err(MomentParseError(format!(
                    "frame {} snake {seat} has a partial Death (cause={}, turn={:?}, eliminated_by={:?})",
                    row.turn_number,
                    cause.is_some(),
                    death_turn,
                    eliminated_by.is_some(),
                ))
                .into());
            }
        };
        // Rule 8: a snake-turn is faulted iff turn >= 1 and
        // (StatusCode != 200 OR Error != ""). Turn 0 (spawn, no move
        // requested) is never a fault. NULL StatusCode reads as 0 —
        // same as the frame builder's no-reply value.
        let faulted = row.turn_number >= 1
            && (row.status_code.unwrap_or(0) != 200
                || row.error.as_deref().is_some_and(|error| !error.is_empty()));
        let seat_index = match index.get(seat) {
            Some(&seat_index) => seat_index,
            None => {
                snakes.push(MomentSnake {
                    seat: seat.to_string(),
                    samples: Vec::new(),
                    faulted: HashSet::new(),
                    death: None,
                });
                let seat_index = snakes.len() - 1;
                index.insert(seat.to_string(), seat_index);
                seat_index
            }
        };
        let snake = &mut snakes[seat_index];
        snake
            .samples
            .push((row.turn_number, body_len as usize, health));
        if faulted {
            snake.faulted.insert(row.turn_number);
        }
        // First-seen death wins: later frames repeat the same Death.
        if snake.death.is_none() {
            snake.death = death;
        }
    }
    Ok(MomentGame {
        board,
        final_turn,
        participants: participants.to_vec(),
        snakes,
    })
}

// --- Scoring ----------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MomentScoreStats {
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

impl std::ops::AddAssign for MomentScoreStats {
    fn add_assign(&mut self, rhs: Self) {
        self.attempts += rhs.attempts;
        self.passed += rhs.passed;
        self.errors += rhs.errors;
        self.clears += rhs.clears;
        self.grants += rhs.grants;
    }
}

/// A cleanly-scored attempt awaiting its post-commit Eyes event.
/// Events fire only for newly inserted PASSED attempts (fail rows
/// don't exist), so `passed` is always true — carried for event-shape
/// parity with `challenge_attempt`.
struct MomentEvent {
    user_id: Uuid,
    slug: &'static str,
    tier: &'static str,
    passed: bool,
    battlesnake_id: Option<Uuid>,
    snake_name: String,
}

/// A completed in-transaction scoring run: the stats plus everything
/// that must fire only AFTER the owning transaction commits — the
/// notification receipts and the Eyes events, with the identifiers
/// the events need. A default run (non-qualifying game) has no side
/// effects to emit.
#[derive(Default)]
struct ScoreRun {
    stats: MomentScoreStats,
    receipts: Vec<notifications::RecordResult>,
    events: Vec<MomentEvent>,
}

/// Fire a scoring run's post-commit side effects: notification
/// receipts, then Eyes `moment_attempt` events. Only valid after the
/// transaction that produced the run committed.
fn emit_post_commit(run: ScoreRun, game_id: Uuid, via: &'static str) {
    let ScoreRun {
        receipts, events, ..
    } = run;
    for receipt in receipts {
        receipt.log_enqueued();
    }
    for event in events {
        let battlesnake_id = event
            .battlesnake_id
            .map(|id| id.to_string())
            .unwrap_or_default();
        cja::product_event!(
            name: "moment_attempt",
            user_id: Some(&event.user_id),
            message: "Moment attempt scored",
            properties: {
                slug = event.slug,
                tier = event.tier,
                passed = event.passed,
                via = via,
                game_id = %game_id,
                battlesnake_id = %battlesnake_id,
                snake_name = event.snake_name.as_str(),
            }
        );
    }
}

/// A pre-existing NthGame hard candidate: a non-house user with a
/// passed base row for this game (from the skip-set) and no hard row,
/// under a release-gated def whose hard tier is an `NthGame` check.
/// Carries the base row's provenance for the healed hard row.
struct PreNthCandidate {
    def_index: usize,
    user_id: Uuid,
    battlesnake_id: Option<Uuid>,
    cleared_turn: Option<i32>,
}

/// One frame-derived pending tier: the users that still need scoring
/// (error-row targets), the computed hits for pending users only, and
/// the check's own error when it errored.
struct PreparedTier {
    def_index: usize,
    tier: MomentTier,
    users: Vec<Uuid>,
    hits: Vec<(Uuid, MomentHit)>,
    error: Option<String>,
}

/// Phase 1 output: participants, the computed hits and errors, and
/// the pre-existing NthGame candidates. `parse_error` carries the
/// loader/assembly error text when frames were required and malformed
/// (including "no frames").
#[derive(Default)]
struct PreparedRun {
    participants: Vec<MomentParticipant>,
    tiers: Vec<PreparedTier>,
    parse_error: Option<String>,
    nth_pre: Vec<PreNthCandidate>,
}

fn participant_by_seat<'a>(
    participants: &'a [MomentParticipant],
    seat: &str,
) -> Option<&'a MomentParticipant> {
    participants.iter().find(|p| p.seat == seat)
}

fn first_participant(
    participants: &[MomentParticipant],
    user_id: Uuid,
) -> Option<&MomentParticipant> {
    participants.iter().find(|p| p.user_id == user_id)
}

/// A skip-set entry for one user: `(passed, battlesnake_id, cleared_turn)`.
type SkipEntry = (bool, Option<Uuid>, Option<i32>);

/// Phase 1 — pooled reads, no transaction: eligibility, participants,
/// skip-set, pending computation, NthGame candidacy, and (only when a
/// frame-derived check is pending) the projected frame load and hit
/// computation. Every read acquires and releases a pooled connection.
/// Ineligible games return an empty prepared run (no rows, no tx).
async fn prepare_run(
    pool: &PgPool,
    registry: &[MomentDef],
    game_id: Uuid,
    house: &crate::highlights::types::HouseSnakeConfig,
    exclude_attempt: Option<Uuid>,
) -> cja::Result<PreparedRun> {
    // (a) The game read. game_type stores DISPLAY strings ('Solo',
    // 'Standard', …), so decode as a plain String and compare with
    // GameType::Solo.as_str() — a lowercase literal would match zero
    // prod rows silently. created_at is the release-gate input.
    let game = sqlx::query!(
        r#"SELECT g.board_size, g.game_type, g.status, g.created_at AS "started_at!",
                  g.engine_game_id,
                  EXISTS (SELECT 1 FROM match_games mg WHERE mg.game_id = g.game_id) AS "tournament!",
                  EXISTS (SELECT 1 FROM leaderboard_games lg WHERE lg.game_id = g.game_id) AS "ladder!"
           FROM games g WHERE g.game_id = $1"#,
        game_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to read moment game")?;
    let Some(game) = game.filter(|game| {
        game.status == "finished"
            && game.game_type != GameType::Solo.as_str()
            && !game.tournament
            && game.engine_game_id.is_none()
    }) else {
        return Ok(PreparedRun::default());
    };
    // (b) The authoritative three-clause hidden-game rule — reuse, never
    // redefine. Called after the cheap local gates so ineligible games
    // cost one query.
    if crate::routes::achievements::game_is_hidden(pool, game_id).await? {
        return Ok(PreparedRun::default());
    }
    // (c) Participants — the exact join shape award_for_game uses, so
    // leaderboard-entry rows resolve the same way. gb.battlesnake_id
    // is NULL on ~99% of recent ladder rows (leaderboard games store
    // only leaderboard_entry_id); the COALESCE join is the sanctioned
    // resolution. Deleted entries/snakes drop seats (INNER JOIN) —
    // players-based detectors fail closed on shrunk rosters.
    let rows = sqlx::query!(
        r#"SELECT gb.game_battlesnake_id, gb.placement, bs.user_id AS "user_id!",
                  bs.name AS snake_name, bs.visibility, u.username AS "login?",
                  COALESCE(gb.battlesnake_id, le.battlesnake_id) AS "snake_id!"
           FROM game_battlesnakes gb
           LEFT JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
           JOIN battlesnakes bs ON bs.battlesnake_id = COALESCE(gb.battlesnake_id, le.battlesnake_id)
           LEFT JOIN users u ON u.user_id = bs.user_id
           WHERE gb.game_id = $1
           ORDER BY gb.game_battlesnake_id"#,
        game_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to read moment participants")?;
    // Custom games fail closed in both directions: a private snake can
    // neither farm achievements nor be farmed against (game_is_hidden
    // covers the private-ladder and private-entry clauses for ladder
    // games and, via clause 2, private-entry custom seats).
    if !game.ladder && rows.iter().any(|row| row.visibility != "public") {
        return Ok(PreparedRun::default());
    }
    if rows.len() < 2 {
        return Ok(PreparedRun::default());
    }
    let participants: Vec<MomentParticipant> = rows
        .into_iter()
        .map(|row| {
            let is_house = house.is_house(row.login.as_deref(), &row.snake_name);
            MomentParticipant {
                seat: row.game_battlesnake_id.to_string(),
                user_id: row.user_id,
                snake_id: row.snake_id,
                snake_name: row.snake_name,
                placement: row.placement,
                is_house,
            }
        })
        .collect();

    // (d) The skip-set: the durable "this game was scored" records —
    // the idempotency anchor. The `passed`, `battlesnake_id`, and
    // `cleared_turn` columns feed the NthGame count rule and the
    // phase-2 candidate trigger (a pre-existing candidate carries its
    // base row's provenance). The retry path excludes the retried row
    // so it re-enters the pending set.
    let existing = sqlx::query!(
        r#"SELECT moment, tier, user_id, passed, battlesnake_id, cleared_turn
           FROM moment_attempts
           WHERE game_id = $1 AND ($2::uuid IS NULL OR moment_attempt_id <> $2)"#,
        game_id,
        exclude_attempt,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to read existing moment attempts")?;
    let mut scored: HashMap<(String, MomentTier), HashMap<Uuid, SkipEntry>> = HashMap::new();
    for row in existing {
        let tier = match row.tier.as_str() {
            "base" => MomentTier::Base,
            "hard" => MomentTier::Hard,
            _ => continue,
        };
        scored.entry((row.moment, tier)).or_default().insert(
            row.user_id,
            (row.passed, row.battlesnake_id, row.cleared_turn),
        );
    }

    // (e) Pending set and NthGame candidacy. A game that STARTED before
    // a moment's release never earns it (DEV-2119) — no attempt row, so
    // sweeps and retries stay free. House participants are excluded
    // from earning (no attempt rows, no notification noise). Only
    // frame-derived tiers enter `tiers`; an NthGame hard tier is
    // pending-but-uncomputed — its input is the write transaction, and
    // its candidacy (a PASSED base row for this game) is decided by
    // the skip-set here or by this run's base result in-tx.
    let mut tiers: Vec<PreparedTier> = Vec::new();
    let mut nth_pre: Vec<PreNthCandidate> = Vec::new();
    for (def_index, def) in registry.iter().enumerate() {
        if !def.release.earnable_by(game.started_at) {
            continue;
        }
        for tier in MomentTier::ALL {
            let Some(tier_def) = tier_def_of(def, tier) else {
                continue;
            };
            let is_nth = matches!(tier_def.check, MomentCheck::NthGame { .. });
            if is_nth && tier == MomentTier::Base {
                // validate_registry rejects this; skip defensively.
                continue;
            }
            let mut users: Vec<Uuid> = participants
                .iter()
                .filter(|p| {
                    !p.is_house
                        && !scored
                            .get(&(def.slug.to_string(), tier))
                            .is_some_and(|users| users.contains_key(&p.user_id))
                })
                .map(|p| p.user_id)
                .collect();
            users.sort();
            users.dedup();
            if users.is_empty() {
                continue;
            }
            if !is_nth {
                tiers.push(PreparedTier {
                    def_index,
                    tier,
                    users,
                    hits: Vec::new(),
                    error: None,
                });
            }
        }
        // Pre-existing NthGame hard candidates: non-house users with a
        // passed base row for this game and no hard row. Users whose
        // base row errored (or is absent) are not candidates — an
        // errored base row already covers retry (rule 4), and a
        // clean-failed base leaves no row at all.
        if let Some(hard) = &def.hard
            && matches!(hard.check, MomentCheck::NthGame { .. })
        {
            let hard_rows = scored.get(&(def.slug.to_string(), MomentTier::Hard));
            let base_rows = scored.get(&(def.slug.to_string(), MomentTier::Base));
            for participant in &participants {
                if participant.is_house {
                    continue;
                }
                if hard_rows.is_some_and(|users| users.contains_key(&participant.user_id)) {
                    continue;
                }
                if let Some((true, battlesnake_id, cleared_turn)) = base_rows
                    .and_then(|users| users.get(&participant.user_id))
                    .copied()
                {
                    nth_pre.push(PreNthCandidate {
                        def_index,
                        user_id: participant.user_id,
                        battlesnake_id,
                        cleared_turn,
                    });
                }
            }
        }
    }

    // If there are no pending frame-derived entries AND no NthGame
    // candidates, the game is fully scored (or ineligible): default
    // run — frames never loaded, no tx.
    if tiers.is_empty() && nth_pre.is_empty() {
        return Ok(PreparedRun {
            participants,
            tiers,
            parse_error: None,
            nth_pre,
        });
    }

    // (f) Frame facts via the projected query — only when a
    // frame-derived check is pending (every tier in `tiers` is
    // frame-derived; the NthGame-candidates-only heal path loads no
    // frames, the common fully-scored re-evaluation likewise).
    // Frames load on the pool with NO transaction held. Parse failures
    // are data conditions recorded per tier below; transport failures
    // fail the job (no attempt rows yet).
    let facts_result: Option<Result<MomentGame, String>> = if !tiers.is_empty() {
        let (width, height) = GameBoardSize::from_str(&game.board_size)
            .wrap_err_with(|| format!("Failed to parse board size {}", game.board_size))?
            .dimensions();
        let board = (
            i32::try_from(width).wrap_err("Board width out of i32 range")?,
            i32::try_from(height).wrap_err("Board height out of i32 range")?,
        );
        let rows = load_moment_frames(pool, game_id).await?;
        Some(if rows.is_empty() {
            Err("no frames".to_string())
        } else {
            match assemble_facts(board, &participants, rows) {
                Ok(facts) => Ok(facts),
                Err(error) => {
                    if error.downcast_ref::<MomentParseError>().is_some() {
                        Err(format!("{error:#}"))
                    } else {
                        return Err(error);
                    }
                }
            }
        })
    } else {
        None
    };
    let parse_error = facts_result
        .as_ref()
        .and_then(|result| result.as_ref().err().cloned());

    // (g) Compute frame-derived hits. A hit maps to a user via its
    // seat's participant; per user keep the earliest qualifying seat's
    // hit (a user with two snakes in one game is one attempt, one
    // qualifying game).
    for tier in &mut tiers {
        // `None` is unreachable here: the loop body only runs when
        // `tiers` is non-empty, which forces `Some` above. A `Some(Err)`
        // is the game-level parse error — it already covers this tier.
        let facts = match facts_result.as_ref() {
            Some(Ok(facts)) => facts,
            _ => continue,
        };
        let def = &registry[tier.def_index];
        let Some(tier_def) = tier_def_of(def, tier.tier) else {
            continue;
        };
        match tier_def.check.hits(facts) {
            Ok(check_hits) => {
                let mut by_user: BTreeMap<Uuid, Vec<MomentHit>> = BTreeMap::new();
                for hit in check_hits {
                    // A house seat never earns, even when the same user
                    // also holds a non-house seat that made them pending
                    // for this tier (the pending gate is per user; the
                    // hit belongs to the house seat).
                    if let Some(participant) =
                        participant_by_seat(&participants, &hit.seat).filter(|p| !p.is_house)
                    {
                        by_user.entry(participant.user_id).or_default().push(hit);
                    }
                }
                for (user_id, hits) in by_user {
                    // Only pending users score: a skip-set row already
                    // covers this (moment, tier, user).
                    if !tier.users.contains(&user_id) {
                        continue;
                    }
                    let mut hits = hits;
                    hits.sort_by(|a, b| (a.turn, &a.seat).cmp(&(b.turn, &b.seat)));
                    tier.hits.push((user_id, hits[0].clone()));
                }
            }
            Err(error) => {
                tier.error = Some(format!("{error:#}"));
            }
        }
    }

    Ok(PreparedRun {
        participants,
        tiers,
        parse_error,
        nth_pre,
    })
}

/// Per-(user, def) clear bookkeeping for the notification: whether any
/// clear row was newly inserted for this moment, which items this
/// game's clears newly granted, and whether a HARD tier was among them
/// (DEV-2869: the share link points at the hard page when it was).
#[derive(Debug, Default, Clone, Copy)]
struct ClearInfo {
    newly_cleared: bool,
    hard_cleared: bool,
    head_granted: bool,
    tail_granted: bool,
}

/// Insert one attempt row; returns false when a concurrent winner took
/// the `(game, moment, tier, user)` key (ON CONFLICT is the race
/// authority — awarding only happens on a hit, and a hit always leaves
/// a row). Single-row per key: a batched multi-row INSERT whose source
/// repeats a conflict key aborts the whole statement.
#[allow(clippy::too_many_arguments)]
async fn insert_attempt(
    tx: &mut Transaction<'_, Postgres>,
    game_id: Uuid,
    def: &MomentDef,
    tier: MomentTier,
    user_id: Uuid,
    battlesnake_id: Option<Uuid>,
    passed: bool,
    cleared_turn: Option<i32>,
    error: Option<String>,
) -> cja::Result<bool> {
    let attempt = sqlx::query!(
        r#"INSERT INTO moment_attempts
           (game_id, moment, tier, user_id, battlesnake_id, passed, cleared_turn, error, evaluated_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())
           ON CONFLICT (game_id, moment, tier, user_id) DO NOTHING
           RETURNING moment_attempt_id"#,
        game_id,
        def.slug,
        tier.key(),
        user_id,
        battlesnake_id,
        passed,
        cleared_turn,
        error,
    )
    .fetch_optional(&mut **tx)
    .await
    .wrap_err("Failed to record moment attempt")?;
    Ok(attempt.is_some())
}

/// Record the clear (notify-once anchor) and, when the clear is new,
/// grant this tier's items: base clears grant the head; hard clears
/// grant the tail plus the head when missing. A clear that already
/// exists grants nothing.
#[allow(clippy::too_many_arguments)]
async fn clear_and_grant(
    tx: &mut Transaction<'_, Postgres>,
    game_id: Uuid,
    def: &MomentDef,
    def_index: usize,
    tier: MomentTier,
    user_id: Uuid,
    battlesnake_id: Option<Uuid>,
    turn: Option<i32>,
    owned: &HashSet<(Uuid, String, String)>,
    stats: &mut MomentScoreStats,
    clear_infos: &mut BTreeMap<Uuid, BTreeMap<usize, ClearInfo>>,
) -> cja::Result<()> {
    let clear = sqlx::query!(
        r#"INSERT INTO moment_clears
           (user_id, moment, tier, battlesnake_id, game_id, turn_number, earned_at)
           VALUES ($1, $2, $3, $4, $5, $6,
                   COALESCE((SELECT finished_at FROM games WHERE game_id = $5), NOW()))
           ON CONFLICT (user_id, moment, tier) DO NOTHING
           RETURNING moment_clear_id"#,
        user_id,
        def.slug,
        tier.key(),
        battlesnake_id,
        game_id,
        turn,
    )
    .fetch_optional(&mut **tx)
    .await
    .wrap_err("Failed to record moment clear")?;
    if clear.is_none() {
        return Ok(());
    }
    stats.clears += 1;
    let info = clear_infos
        .entry(user_id)
        .or_default()
        .entry(def_index)
        .or_default();
    info.newly_cleared = true;
    // DEV-2869: a hard row in this game upgrades the share link to the
    // hard page (the highest tier newly cleared for this def).
    if tier == MomentTier::Hard {
        info.hard_cleared = true;
    }
    let Some(reward) = def.reward else {
        // A reward-less def clears and notifies with a bare name — no
        // grants (rule 5).
        return Ok(());
    };
    let wants_tail = tier == MomentTier::Hard && reward.tail.is_some();
    for (kind, slug) in [
        (Head::KIND, reward.head.slug()),
        (Tail::KIND, reward.tail.map_or("", Tail::slug)),
    ] {
        if kind == Tail::KIND && (!wants_tail || slug.is_empty()) {
            continue;
        }
        // Skip items the upfront ownership snapshot already covers;
        // ON CONFLICT stays the race authority either way (a base clear
        // in this same run holds the head row's lock, not a conflict).
        if owned.contains(&(user_id, kind.to_string(), slug.to_string())) {
            continue;
        }
        let rows = sqlx::query!(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'moment') ON CONFLICT (user_id, customization_type, slug) DO NOTHING",
            user_id, kind, slug,
        )
        .execute(&mut **tx)
        .await
        .wrap_err("Failed to insert moment grant")?
        .rows_affected();
        stats.grants += rows;
        if rows > 0 {
            if kind == Head::KIND {
                info.head_granted = true;
            } else {
                info.tail_granted = true;
            }
        }
    }
    Ok(())
}

/// Phase 2 — the write transaction, short, conditional, and
/// insert-only (plus the NthGame COUNT): attempts, clears, grants, and
/// one notification per (user, game) with a newly inserted clear. The
/// caller opens it only when the prepared run has at least one hit,
/// at least one detector error, or at least one NthGame hard
/// candidate. The tx contains no frame reads.
async fn score_game_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &[MomentDef],
    sets: &[SetDef],
    game_id: Uuid,
    base_url: &str,
    prepared: PreparedRun,
) -> cja::Result<ScoreRun> {
    let PreparedRun {
        participants,
        tiers,
        parse_error,
        nth_pre,
    } = prepared;
    let mut stats = MomentScoreStats::default();
    let mut receipts = Vec::new();
    let mut events = Vec::new();
    let mut clear_infos: BTreeMap<Uuid, BTreeMap<usize, ClearInfo>> = BTreeMap::new();

    // Ownership snapshot, at once, for every user who may earn this
    // run: hit users and NthGame candidates (a healed hard clear grants
    // the tail, so the grant decision needs their rows too).
    let mut user_ids: Vec<Uuid> = tiers
        .iter()
        .flat_map(|tier| tier.hits.iter().map(|(user_id, _)| *user_id))
        .chain(nth_pre.iter().map(|candidate| candidate.user_id))
        .collect();
    user_ids.sort();
    user_ids.dedup();
    let owned: HashSet<(Uuid, String, String)> = if user_ids.is_empty() {
        HashSet::new()
    } else {
        sqlx::query!(
            "SELECT user_id, customization_type, slug FROM customization_grants WHERE user_id = ANY($1)",
            &user_ids,
        )
        .fetch_all(&mut **tx)
        .await
        .wrap_err("Failed to read moment ownership")?
        .into_iter()
        .map(|row| (row.user_id, row.customization_type, row.slug))
        .collect()
    };

    // Per def, base tier first, then hard — NthGame counts rely on the
    // order (this run's base insert must be visible to the count).
    for (def_index, def) in registry.iter().enumerate() {
        for tier in MomentTier::ALL {
            let Some(tier_def) = tier_def_of(def, tier) else {
                continue;
            };
            if !matches!(tier_def.check, MomentCheck::NthGame { .. }) {
                // --- frame-derived tier ---
                let Some(prep) = tiers
                    .iter()
                    .find(|prep| prep.def_index == def_index && prep.tier == tier)
                else {
                    continue;
                };
                // A parse error errored-rows every pending frame-derived
                // tier; a hits() error errored-rows its own.
                if let Some(error) = prep.error.as_ref().or(parse_error.as_ref()) {
                    for user_id in &prep.users {
                        let battlesnake_id = first_participant(&participants, *user_id)
                            .map(|participant| participant.snake_id);
                        if !insert_attempt(
                            tx,
                            game_id,
                            def,
                            tier,
                            *user_id,
                            battlesnake_id,
                            false,
                            None,
                            Some(error.clone()),
                        )
                        .await?
                        {
                            continue;
                        }
                        stats.attempts += 1;
                        stats.errors += 1;
                        tracing::error!(
                            game_id = %game_id,
                            moment = def.slug,
                            tier = tier.key(),
                            error = %error,
                            "Moment check errored"
                        );
                    }
                    continue;
                }
                for (user_id, hit) in &prep.hits {
                    let participant = participant_by_seat(&participants, &hit.seat);
                    let battlesnake_id = participant.map(|participant| participant.snake_id);
                    if !insert_attempt(
                        tx,
                        game_id,
                        def,
                        tier,
                        *user_id,
                        battlesnake_id,
                        true,
                        Some(hit.turn),
                        None,
                    )
                    .await?
                    {
                        continue;
                    }
                    stats.attempts += 1;
                    stats.passed += 1;
                    events.push(MomentEvent {
                        user_id: *user_id,
                        slug: def.slug,
                        tier: tier.key(),
                        passed: true,
                        battlesnake_id,
                        snake_name: participant
                            .map(|participant| participant.snake_name.clone())
                            .unwrap_or_default(),
                    });
                    clear_and_grant(
                        tx,
                        game_id,
                        def,
                        def_index,
                        tier,
                        *user_id,
                        battlesnake_id,
                        Some(hit.turn),
                        &owned,
                        &mut stats,
                        &mut clear_infos,
                    )
                    .await?;
                }
            } else {
                // --- NthGame hard tier: count inside the write tx ---
                let MomentCheck::NthGame { n } = tier_def.check else {
                    unreachable!("guarded by the outer match");
                };
                // Candidates: pre-existing (skip-set passed base row,
                // no hard row) ∪ this run's base hits. Users whose base
                // tier errored (this run or pre-existing) are not
                // candidates — the base error row already covers retry
                // (rule 4). Users lacking both rows wait for this run's
                // base result, which lands above when it hit.
                let mut candidates: Vec<(Uuid, Option<Uuid>, Option<i32>)> = nth_pre
                    .iter()
                    .filter(|candidate| candidate.def_index == def_index)
                    .map(|candidate| {
                        (
                            candidate.user_id,
                            candidate.battlesnake_id,
                            candidate.cleared_turn,
                        )
                    })
                    .collect();
                if let Some(base) = tiers
                    .iter()
                    .find(|prep| prep.def_index == def_index && prep.tier == MomentTier::Base)
                {
                    for (user_id, hit) in &base.hits {
                        let battlesnake_id = participant_by_seat(&participants, &hit.seat)
                            .map(|participant| participant.snake_id);
                        candidates.push((*user_id, battlesnake_id, Some(hit.turn)));
                    }
                }
                candidates.sort();
                candidates.dedup_by(|a, b| a.0 == b.0);
                for (user_id, battlesnake_id, turn) in candidates {
                    let count = sqlx::query_scalar!(
                        r#"SELECT COUNT(*) AS "count!" FROM moment_attempts
                           WHERE moment = $1 AND tier = 'base' AND user_id = $2 AND passed"#,
                        def.slug,
                        user_id,
                    )
                    .fetch_one(&mut **tx)
                    .await
                    .wrap_err("Failed to count moment attempts")?;
                    // Pass iff count >= n — never == n (a fifth
                    // qualifying game re-fires the hard check and its
                    // row inserts; the CLEAR stays won-once).
                    if count < i64::from(n) {
                        continue;
                    }
                    if !insert_attempt(
                        tx,
                        game_id,
                        def,
                        tier,
                        user_id,
                        battlesnake_id,
                        true,
                        turn,
                        None,
                    )
                    .await?
                    {
                        continue;
                    }
                    stats.attempts += 1;
                    stats.passed += 1;
                    events.push(MomentEvent {
                        user_id,
                        slug: def.slug,
                        tier: tier.key(),
                        passed: true,
                        battlesnake_id,
                        // The healed row's snake name: the qualifying
                        // base row's battlesnake_id when it still
                        // resolves to a roster participant.
                        snake_name: participants
                            .iter()
                            .find(|participant| Some(participant.snake_id) == battlesnake_id)
                            .map(|participant| participant.snake_name.clone())
                            .unwrap_or_default(),
                    });
                    clear_and_grant(
                        tx,
                        game_id,
                        def,
                        def_index,
                        tier,
                        user_id,
                        battlesnake_id,
                        turn,
                        &owned,
                        &mut stats,
                        &mut clear_infos,
                    )
                    .await?;
                }
            }
        }
    }

    // Notifications: one per (user, game) with ≥1 newly inserted clear
    // — lines per newly cleared moment (base+hard of one moment in the
    // same game = one line, both items), items = newly granted, bare
    // name when none. The clear row is the anchor: a user who already
    // owns the item still hears about the achievement.
    for (user_id, defs) in &clear_infos {
        let mut unlocks = Vec::new();
        let mut lines = Vec::new();
        // DEV-2869: the link follows the notification's FIRST body line
        // (registry order — the same order the lines are built in); the
        // tier is the highest tier newly cleared in that game for that
        // def (hard page when a hard row landed, else base).
        let mut share_path: Option<String> = None;
        for (def_index, def) in registry.iter().enumerate() {
            let Some(info) = defs.get(&def_index) else {
                continue;
            };
            if !info.newly_cleared {
                continue;
            }
            let unlock = moment_unlock(def, info.head_granted, info.tail_granted)?;
            let items = [("head", &unlock.head), ("tail", &unlock.tail)]
                .into_iter()
                .filter_map(|(kind, item)| {
                    item.as_ref().map(|item| format!("{kind} {}", item.slug))
                })
                .collect::<Vec<_>>()
                .join(", ");
            if items.is_empty() {
                lines.push(unlock.name.clone());
            } else {
                lines.push(format!("{}: {items}", unlock.name));
            }
            unlocks.push(unlock);
            if share_path.is_none() {
                let tier = if info.hard_cleared {
                    MomentTier::Hard
                } else {
                    MomentTier::Base
                };
                share_path = Some(crate::routes::clear_share::moment_clear_page_path(
                    def.slug,
                    tier.key(),
                    *user_id,
                ));
            }
        }
        if unlocks.is_empty() {
            continue;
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
                    user_id: *user_id,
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

    // DEV-2742: for each user with ≥1 newly inserted clear, the same
    // transaction checks set completion (idempotent on set_clears;
    // serialized per user by an advisory xact lock — see
    // sets::award_completed_sets_in_tx). BTreeMap order = ascending
    // user_id = the global lock order (no lock-ordering deadlock).
    for (user_id, defs) in &clear_infos {
        if !defs.values().any(|info| info.newly_cleared) {
            continue;
        }
        let set_receipts = crate::customizations::sets::award_completed_sets_in_tx(
            &mut *tx, sets, *user_id, base_url,
        )
        .await?;
        receipts.extend(set_receipts);
    }

    Ok(ScoreRun {
        stats,
        receipts,
        events,
    })
}

/// Score one finished game against every matching tier. No-op (returns
/// default stats) when the registry is empty or the game is
/// ineligible. The two-phase orchestrator: phase 1 reads on the pool
/// with no transaction, phase 2 a short insert-only transaction opened
/// only when the prepared run has a hit, an error, or an NthGame hard
/// candidate. Enqueues nothing; the caller owns scheduling.
pub async fn score_game(
    pool: &PgPool,
    registry: &[MomentDef],
    sets: &[SetDef],
    game_id: Uuid,
    base_url: &str,
    via: &'static str,
    house: &crate::highlights::types::HouseSnakeConfig,
) -> cja::Result<MomentScoreStats> {
    if registry.is_empty() {
        return Ok(MomentScoreStats::default());
    }
    let prepared = prepare_run(pool, registry, game_id, house, None).await?;
    // The phase-2 trigger: at least one hit, at least one detector
    // error, or at least one NthGame hard candidate. Candidates come
    // from the skip-set here or from this run's base hits in-tx (a
    // base hit under an NthGame-hard def is a candidate by
    // construction).
    let any_hit = prepared.tiers.iter().any(|tier| !tier.hits.is_empty());
    let any_error =
        prepared.parse_error.is_some() || prepared.tiers.iter().any(|tier| tier.error.is_some());
    let any_candidate = !prepared.nth_pre.is_empty()
        || prepared.tiers.iter().any(|tier| {
            tier.tier == MomentTier::Base
                && !tier.hits.is_empty()
                && registry[tier.def_index]
                    .hard
                    .is_some_and(|hard| matches!(hard.check, MomentCheck::NthGame { .. }))
        });
    if !any_hit && !any_error && !any_candidate {
        return Ok(MomentScoreStats::default());
    }
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin moment scoring")?;
    let run = score_game_in_tx(&mut tx, registry, sets, game_id, base_url, prepared).await?;
    tx.commit()
        .await
        .wrap_err("Failed to commit moment scoring")?;
    let stats = run.stats;
    emit_post_commit(run, game_id, via);
    Ok(stats)
}

/// Hourly backstop: score every finished non-solo native game from
/// the last 2 hours, skipping hidden games (the three `NOT EXISTS`
/// clauses carry `game_is_hidden`'s ladder/entry clauses plus the
/// all-tournaments exclusion; `score_game` remains the eligibility
/// authority — pinned by outcome-level test). **The
/// `engine_game_id IS NULL` line is load-bearing:** `games` is ~5.6M
/// legacy Play import stubs vs ~129k native games and the Play-history
/// walk still imports ~23k rows/day — without it, the window can
/// contain thousands of import stubs that each burn phase-1 reads
/// before skipping. Sequential per game (one connection at a time); a
/// game that errors is logged and SKIPPED — one poisoned game never
/// blocks the rest of the window — and the function returns Err after
/// the loop when any game failed, so the job's bounded retry
/// re-attempts only the failures (already-scored games skip cheaply).
/// This is also the heal driver: in-window games with passed base
/// rows but missing hard rows re-evaluate through the candidate leg
/// (no frames, one short tx per candidate game).
pub async fn sweep_recent_moments(
    pool: &PgPool,
    registry: &[MomentDef],
    sets: &[SetDef],
    base_url: &str,
    house: &crate::highlights::types::HouseSnakeConfig,
) -> cja::Result<MomentScoreStats> {
    if registry.is_empty() {
        return Ok(MomentScoreStats::default());
    }
    // game_type stores display strings — bind GameType::Solo.as_str(),
    // never a lowercase literal.
    let game_ids = sqlx::query_scalar!(
        r#"SELECT game_id FROM games
           WHERE status = 'finished'
             AND game_type <> $1
             AND finished_at IS NOT NULL
             AND finished_at > NOW() - INTERVAL '2 hours'
             AND engine_game_id IS NULL
             AND NOT EXISTS (
                 SELECT 1 FROM match_games mg WHERE mg.game_id = games.game_id)
             AND NOT EXISTS (
                 SELECT 1 FROM leaderboard_games lg
                 JOIN leaderboards l ON l.leaderboard_id = lg.leaderboard_id
                 WHERE lg.game_id = games.game_id AND l.visibility = 'private')
             AND NOT EXISTS (
                 SELECT 1 FROM game_battlesnakes gb
                 JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id
                 JOIN leaderboards l ON l.leaderboard_id = le.leaderboard_id
                 WHERE gb.game_id = games.game_id AND l.visibility = 'private')
           ORDER BY finished_at, game_id"#,
        GameType::Solo.as_str(),
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to list recent games for moment sweep")?;
    let total = game_ids.len() as u64;
    let mut stats = MomentScoreStats::default();
    let mut failed = 0u64;
    for game_id in game_ids {
        match score_game(pool, registry, sets, game_id, base_url, "sweep", house).await {
            Ok(game_stats) => stats += game_stats,
            Err(error) => {
                tracing::error!(
                    game_id = %game_id,
                    error = %format!("{error:#}"),
                    "Failed to sweep moment game"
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
        "Moment sweep scored recent games"
    );
    if failed > 0 {
        return Err(eyre!(
            "moment sweep: {failed} of {total} game(s) failed scoring — see error logs"
        ));
    }
    Ok(stats)
}

/// Admin retry: re-score the game behind one ERRORED attempt. Refuses
/// unknown attempts, non-errored attempts, and attempts whose
/// moment/tier is no longer defined in the registry — all BEFORE any
/// mutation, so a refused retry leaves the row untouched — then
/// re-runs phase 1 with the retried row excluded from the skip-set and
/// opens ONE transaction that deletes the errored row and runs the
/// standard phase-2 insert path with via = "retry": a transport
/// failure rolls the delete back, so the errored record stays
/// retryable; a fresh parse error replaces the old error text in the
/// same tx (delete + insert an errored row). A failed retry must never
/// erase the record it was retrying: the sweep only covers the last 2
/// hours, and admins retry games that finished long before that.
pub async fn retry_moment_attempt(
    pool: &PgPool,
    registry: &[MomentDef],
    sets: &[SetDef],
    attempt_id: Uuid,
    base_url: &str,
    house: &crate::highlights::types::HouseSnakeConfig,
) -> cja::Result<MomentScoreStats> {
    let attempt = sqlx::query!(
        "SELECT game_id, moment, tier, error FROM moment_attempts WHERE moment_attempt_id = $1",
        attempt_id,
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to read moment attempt")?;
    let Some(attempt) = attempt else {
        return Err(eyre!("moment attempt {attempt_id} not found"));
    };
    if attempt.error.is_none() {
        return Err(eyre!("only errored attempts can be retried"));
    }
    let def = registry
        .iter()
        .find(|def| def.slug == attempt.moment)
        .ok_or_else(|| eyre!("moment {} is no longer defined", attempt.moment))?;
    let tier_defined = match attempt.tier.as_str() {
        "base" => true,
        "hard" => def.hard.is_some(),
        _ => false,
    };
    if !tier_defined {
        return Err(eyre!(
            "moment {} tier {} is no longer defined",
            attempt.moment,
            attempt.tier
        ));
    }
    let prepared = prepare_run(pool, registry, attempt.game_id, house, Some(attempt_id)).await?;
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin moment attempt retry")?;
    sqlx::query!(
        "DELETE FROM moment_attempts WHERE moment_attempt_id = $1",
        attempt_id,
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to delete moment attempt")?;
    let run =
        score_game_in_tx(&mut tx, registry, sets, attempt.game_id, base_url, prepared).await?;
    tx.commit()
        .await
        .wrap_err("Failed to commit moment attempt retry")?;
    let stats = run.stats;
    emit_post_commit(run, attempt.game_id, "retry");
    Ok(stats)
}

/// Build the unlock line payload for one moment, mirroring
/// [`crate::customizations::achievements::achievement_unlock`]:
/// display names via the catalog defs, PNG URLs via the OG renderer.
/// TOTAL, unlike `challenge_unlock` (which errors on `reward: None`):
/// a reward-less definition or a clear that granted nothing yields
/// `AchievementUnlock { name, head: None, tail: None }` — a bare-name
/// line, never an error. PNG-URL failures for a `Some(reward)` whose
/// item was granted still propagate (job Err);
/// `validate_registry`'s PNG rule is the definition-time guard.
fn moment_unlock(
    def: &MomentDef,
    head_granted: bool,
    tail_granted: bool,
) -> cja::Result<AchievementUnlock> {
    let Some(reward) = def.reward else {
        return Ok(AchievementUnlock {
            name: def.name.to_string(),
            head: None,
            tail: None,
        });
    };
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

/// One cleared moment tier for the public profile (DEV-2869): the
/// profile-read counterpart of `achievements::earned_for_profile`.
/// Same gates as the share-page loader (`load_moment_clear_view`):
/// unknown slug, unreleased def, tier the def doesn't define — but
/// none of the game/clip fields, which the profile never shows.
#[derive(Debug, Clone)]
pub struct ProfileMomentClear<'a> {
    pub def: &'a MomentDef,
    pub tier: MomentTier,
    pub cleared_at: chrono::DateTime<chrono::Utc>,
    /// Hard rows: a base clear row exists for this (user, def) — the
    /// same head-credit proxy the share pages use, deciding whether
    /// the profile shows the head art alongside the tail.
    pub base_clear: bool,
}

/// The user's cleared moment tiers for their public profile, newest
/// first, release-gated at `now`. Rows whose slug or tier no longer
/// resolves to a live definition are skipped silently, so a stale row
/// can never break a public page.
pub async fn cleared_for_profile<'a>(
    pool: &PgPool,
    registry: &'a [MomentDef],
    user_id: Uuid,
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Vec<ProfileMomentClear<'a>>> {
    let rows = sqlx::query!(
        "SELECT moment, tier, earned_at FROM moment_clears
         WHERE user_id = $1
         ORDER BY earned_at DESC, moment, tier",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to read moment clears for profile")?;
    // Hard rows render head art only when no base clear row exists —
    // computable in-memory from the same query result (no extra
    // EXISTS query). Owned set because rows borrow the slugs.
    let base_slugs: HashSet<String> = rows
        .iter()
        .filter(|row| row.tier == "base")
        .map(|row| row.moment.clone())
        .collect();
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let def = registry.iter().find(|def| def.slug == row.moment)?;
            if !def.release.live(now) {
                return None;
            }
            let tier = match row.tier.as_str() {
                "base" => MomentTier::Base,
                "hard" if def.hard.is_some() => MomentTier::Hard,
                // Registry drift: a tier the def no longer defines.
                _ => return None,
            };
            let base_clear = tier == MomentTier::Hard && base_slugs.contains(&row.moment);
            Some(ProfileMomentClear {
                def,
                tier,
                cleared_at: row.earned_at,
                base_clear,
            })
        })
        .collect())
}
// === Tests ===

#[cfg(test)]
mod tests {
    use super::*;

    // Test-only fixtures — NEVER part of PRODUCTION (no-leak rule). The
    // names deliberately mirror the Season 1 shapes so the framework
    // covers every planned definition (threshold detectors with two
    // tiers, count tiers, filtered kill checks, reward-less defs).
    const GIANT_SLAYER: MomentDef = MomentDef {
        slug: "giant_slayer",
        name: "Giant Slayer",
        description: "Kill a snake at least 15 (base) or 20 (hard) longer than you.",
        // Deliberately Slow and Steady's exact items: with the 'moment'
        // grant source the overlap is legal, and the
        // moment_source_grants_never_create_achievement_earns test uses
        // it to pin that moment grants never fabricate earns.
        reward: Some(MomentReward {
            head: Head::Turtle,
            tail: Some(Tail::Turtle),
        }),
        base: MomentTierDef {
            name: "15+",
            check: MomentCheck::GiantSlayer { min_advantage: 15 },
        },
        hard: Some(MomentTierDef {
            name: "20+",
            check: MomentCheck::GiantSlayer { min_advantage: 20 },
        }),
        release: Release::LIVE,
    };

    const DOUBLE_KILL: MomentDef = MomentDef {
        slug: "double_kill",
        name: "Double Kill",
        description: "Kill two opponents on one turn (base); 3rd qualifying game (hard).",
        reward: Some(MomentReward {
            head: Head::Antelope,
            tail: Some(Tail::Antelope),
        }),
        base: MomentTierDef {
            name: "Two on one turn",
            check: MomentCheck::DoubleKill {
                kills: 2,
                filter: VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                },
            },
        },
        hard: Some(MomentTierDef {
            name: "Third time",
            check: MomentCheck::NthGame { n: 3 },
        }),
        release: Release::LIVE,
    };

    const CLEAN_SWEEP: MomentDef = MomentDef {
        slug: "clean_sweep",
        name: "Clean Sweep",
        description: "Win a 4-snake game having killed every other participant.",
        reward: Some(MomentReward {
            head: Head::Rose,
            tail: None,
        }),
        base: MomentTierDef {
            name: "All four",
            check: MomentCheck::CleanSweep {
                players: 4,
                filter: VictimFilter {
                    exclude_house: true,
                    exclude_faulted_within: Some(2),
                    exclude_same_owner: true,
                },
            },
        },
        hard: None,
        release: Release::LIVE,
    };

    const REWARDLESS: MomentDef = MomentDef {
        slug: "bare_fixture",
        name: "Bare Fixture",
        description: "A reward-less moment: clears and notifies with a bare name.",
        reward: None,
        base: MomentTierDef {
            name: "Two on one turn",
            check: MomentCheck::DoubleKill {
                kills: 2,
                filter: VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                },
            },
        },
        hard: None,
        release: Release::LIVE,
    };

    fn fixture_registry() -> Vec<MomentDef> {
        vec![GIANT_SLAYER, DOUBLE_KILL, CLEAN_SWEEP, REWARDLESS]
    }

    // --- Pure-fact helpers ---

    fn participant(seat: &str, placement: Option<i32>) -> MomentParticipant {
        MomentParticipant {
            seat: seat.to_string(),
            user_id: Uuid::new_v4(),
            snake_id: Uuid::new_v4(),
            snake_name: format!("snake {seat}"),
            placement,
            is_house: false,
        }
    }

    fn facts_snake(
        seat: &str,
        samples: Vec<(i32, usize, i32)>,
        faulted: Vec<i32>,
        death: Option<MomentDeath>,
    ) -> MomentSnake {
        MomentSnake {
            seat: seat.to_string(),
            samples,
            faulted: faulted.into_iter().collect(),
            death,
        }
    }

    fn facts_game(participants: Vec<MomentParticipant>, snakes: Vec<MomentSnake>) -> MomentGame {
        MomentGame {
            board: (11, 11),
            final_turn: 40,
            participants,
            snakes,
        }
    }

    fn death(turn: i32, cause: &str, eliminated_by: &str) -> MomentDeath {
        MomentDeath {
            turn,
            cause: cause.to_string(),
            eliminated_by: eliminated_by.to_string(),
        }
    }

    /// Four participants a/b/c/d with the given placements, plus snakes
    /// with constant lengths. `deaths` maps a victim seat to
    /// (turn, cause, eliminated_by).
    fn standard_facts(
        placements: [i32; 4],
        lengths: [usize; 4],
        deaths: [Option<MomentDeath>; 4],
    ) -> MomentGame {
        let participants = ["a", "b", "c", "d"]
            .iter()
            .zip(placements)
            .map(|(&seat, placement)| participant(seat, Some(placement)))
            .collect();
        let snakes = ["a", "b", "c", "d"]
            .iter()
            .zip(lengths)
            .zip(deaths)
            .map(|((&seat, length), death)| {
                let samples = (0..=40).map(|turn| (turn, length, 90)).collect::<Vec<_>>();
                facts_snake(seat, samples, Vec::new(), death)
            })
            .collect();
        facts_game(participants, snakes)
    }

    // --- Pure unit tests ---

    #[test]
    fn production_registry_validates() {
        // Survives DEV-2742 deleting production_registry_is_empty: a
        // non-empty registry is checked by construction.
        assert_eq!(validate_registry(production_registry()), Ok(()));
        assert_eq!(PRODUCTION.len(), 3);
    }

    #[test]
    fn validate_registry_accepts_fixture_and_rejects_bad_definitions() {
        assert_eq!(validate_registry(&fixture_registry()), Ok(()));

        let mut duplicate = fixture_registry();
        duplicate.push(GIANT_SLAYER);
        assert!(
            validate_registry(&duplicate)
                .unwrap_err()
                .contains("duplicate moment slug giant_slayer")
        );

        let no_tail = MomentDef {
            slug: "no_tail",
            name: "No Tail",
            description: "A hard tier without a tail reward.",
            reward: Some(MomentReward {
                head: Head::Rose,
                tail: None,
            }),
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 15 },
            },
            hard: Some(MomentTierDef {
                name: "Hard",
                check: MomentCheck::GiantSlayer { min_advantage: 20 },
            }),
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[no_tail])
                .unwrap_err()
                .contains("hard tier without a tail reward")
        );

        let empty_name = MomentDef {
            slug: "empty_name",
            name: "",
            description: "An empty name.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::DoubleKill {
                    kills: 2,
                    filter: VictimFilter {
                        exclude_house: false,
                        exclude_faulted_within: None,
                        exclude_same_owner: false,
                    },
                },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[empty_name])
                .unwrap_err()
                .contains("empty name")
        );

        let nth_base = MomentDef {
            slug: "nth_base",
            name: "Nth Base",
            description: "An NthGame check in the base tier.",
            reward: Some(MomentReward {
                head: Head::Rose,
                tail: Some(Tail::Rose),
            }),
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::NthGame { n: 3 },
            },
            hard: Some(MomentTierDef {
                name: "Hard",
                check: MomentCheck::NthGame { n: 5 },
            }),
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[nth_base])
                .unwrap_err()
                .contains("NthGame BASE tier")
        );

        let bad_n = MomentDef {
            slug: "bad_n",
            name: "Bad N",
            description: "n < 1.",
            reward: Some(MomentReward {
                head: Head::Rose,
                tail: Some(Tail::Rose),
            }),
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 15 },
            },
            hard: Some(MomentTierDef {
                name: "Hard",
                check: MomentCheck::NthGame { n: 0 },
            }),
            release: Release::LIVE,
        };
        assert!(validate_registry(&[bad_n]).unwrap_err().contains("n 0 < 1"));

        let bad_advantage = MomentDef {
            slug: "bad_advantage",
            name: "Bad Advantage",
            description: "min_advantage < 1.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 0 },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[bad_advantage])
                .unwrap_err()
                .contains("min_advantage 0 < 1")
        );

        let bad_kills = MomentDef {
            slug: "bad_kills",
            name: "Bad Kills",
            description: "kills < 2.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::DoubleKill {
                    kills: 1,
                    filter: VictimFilter {
                        exclude_house: false,
                        exclude_faulted_within: None,
                        exclude_same_owner: false,
                    },
                },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[bad_kills])
                .unwrap_err()
                .contains("kills 1 < 2")
        );

        let bad_players = MomentDef {
            slug: "bad_players",
            name: "Bad Players",
            description: "players < 2.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::CleanSweep {
                    players: 1,
                    filter: VictimFilter {
                        exclude_house: false,
                        exclude_faulted_within: None,
                        exclude_same_owner: false,
                    },
                },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[bad_players])
                .unwrap_err()
                .contains("players 1 < 2")
        );

        let negative_window = MomentDef {
            slug: "negative_window",
            name: "Negative Window",
            description: "exclude_faulted_within < 0.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::DoubleKill {
                    kills: 2,
                    filter: VictimFilter {
                        exclude_house: false,
                        exclude_faulted_within: Some(-1),
                        exclude_same_owner: false,
                    },
                },
            },
            hard: None,
            release: Release::LIVE,
        };
        assert!(
            validate_registry(&[negative_window])
                .unwrap_err()
                .contains("negative faulted window")
        );
    }

    #[test]
    fn giant_slayer_takes_max_of_pre_death_and_death_frame_gaps() {
        // Winner len 5. Victim 20 long the frame BEFORE the fatal move,
        // 19 long on the death frame: only the max (15) qualifies.
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 19, 8, 8],
            [None, Some(death(30, "snake-collision", "a")), None, None],
        );
        // Patch the victim's samples: 20 at turn 29, 19 at turn 30.
        let mut game = game;
        let victim = game.snakes.iter_mut().find(|s| s.seat == "b").unwrap();
        victim.samples = (0..=40)
            .map(|turn| (turn, if turn < 30 { 20 } else { 19 }, 90))
            .collect();
        assert_eq!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&game)
                .unwrap(),
            vec![MomentHit {
                seat: "a".to_string(),
                turn: 30
            }]
        );
        // A 14-or-less max never qualifies.
        let victim = game.snakes.iter_mut().find(|s| s.seat == "b").unwrap();
        victim.samples = (0..=40).map(|turn| (turn, 19, 90)).collect();
        assert!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&game)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn giant_slayer_turn_0_death_uses_death_frame_gap_only() {
        // Turn 0 has no prior frame: the death-frame gap alone decides.
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 20, 8, 8],
            [None, Some(death(0, "head-collision", "a")), None, None],
        );
        assert_eq!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&game)
                .unwrap(),
            vec![MomentHit {
                seat: "a".to_string(),
                turn: 0
            }]
        );
        let game = standard_facts(
            [1, 2, 3, 4],
            [6, 20, 8, 8],
            [None, Some(death(0, "snake-collision", "a")), None, None],
        );
        assert!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&game)
                .unwrap()
                .is_empty(),
            "gap 14 at turn 0 with no prior frame never qualifies"
        );
    }

    #[test]
    fn giant_slayer_draw_never_qualifies() {
        // A shared first place is a draw, not a win (1, 2, 1, 4).
        let game = standard_facts(
            [1, 2, 1, 4],
            [5, 25, 8, 8],
            [None, Some(death(30, "snake-collision", "a")), None, None],
        );
        assert!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&game)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn giant_slayer_head_collision_kill_qualifies() {
        // A head-collision death attributed to the winner is a kill.
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 20, 8, 8],
            [None, Some(death(30, "head-collision", "a")), None, None],
        );
        assert_eq!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&game)
                .unwrap(),
            vec![MomentHit {
                seat: "a".to_string(),
                turn: 30
            }]
        );
    }

    #[test]
    fn giant_slayer_post_death_growth_cannot_inflate_the_advantage() {
        // Constrictor: the victim's body keeps growing after death. Only
        // pre-death / turn-of-death samples may be read — a detector
        // reading the latest sample would see a gap of 100 − 5.
        let mut game = standard_facts(
            [1, 2, 3, 4],
            [5, 18, 8, 8],
            [None, Some(death(30, "snake-collision", "a")), None, None],
        );
        let victim = game.snakes.iter_mut().find(|s| s.seat == "b").unwrap();
        victim.samples = (0..=40)
            .map(|turn| (turn, if turn <= 30 { 18 } else { 100 }, 90))
            .collect();
        assert!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&game)
                .unwrap()
                .is_empty(),
            "post-death growth must not count (gap at death is 13)"
        );
    }

    #[test]
    fn double_kill_two_same_turn_kills_qualify() {
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "head-collision", "a")),
                None,
            ],
        );
        assert_eq!(
            MomentCheck::DoubleKill {
                kills: 2,
                filter: VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                }
            }
            .hits(&game)
            .unwrap(),
            vec![MomentHit {
                seat: "a".to_string(),
                turn: 30
            }]
        );
    }

    #[test]
    fn double_kill_killer_dead_same_turn_never_qualifies() {
        // The killer dies ON the kill turn: "you survive that turn".
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                Some(death(30, "snake-collision", "d")),
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                None,
            ],
        );
        assert!(
            MomentCheck::DoubleKill {
                kills: 2,
                filter: VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                }
            }
            .hits(&game)
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn double_kill_killer_dead_a_later_turn_qualifies() {
        // The killer dies at 31, one turn after the double kill.
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                Some(death(31, "snake-collision", "d")),
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                None,
            ],
        );
        assert_eq!(
            MomentCheck::DoubleKill {
                kills: 2,
                filter: VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                }
            }
            .hits(&game)
            .unwrap(),
            vec![MomentHit {
                seat: "a".to_string(),
                turn: 30
            }]
        );
    }

    #[test]
    fn double_kill_self_collision_and_wall_victims_never_count() {
        // b self-collides (EliminatedBy == its own seat), c hits the wall
        // (empty EliminatedBy): only d's death is a kill.
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "self-collision", "b")),
                Some(death(30, "wall-collision", "")),
                Some(death(30, "snake-collision", "a")),
            ],
        );
        assert!(
            MomentCheck::DoubleKill {
                kills: 2,
                filter: VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                }
            }
            .hits(&game)
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn double_kill_house_victim_excluded_under_filter() {
        let no_filter = VictimFilter {
            exclude_house: false,
            exclude_faulted_within: None,
            exclude_same_owner: false,
        };
        let house_filter = VictimFilter {
            exclude_house: true,
            exclude_faulted_within: None,
            exclude_same_owner: false,
        };
        let mut game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                None,
            ],
        );
        game.participants[1].is_house = true;
        let check = MomentCheck::DoubleKill {
            kills: 2,
            filter: no_filter,
        };
        assert_eq!(
            check.hits(&game).unwrap(),
            vec![MomentHit {
                seat: "a".to_string(),
                turn: 30
            }],
            "the framework counts house victims by default"
        );
        let check = MomentCheck::DoubleKill {
            kills: 2,
            filter: house_filter,
        };
        assert!(
            check.hits(&game).unwrap().is_empty(),
            "exclude_house drops the house victim, leaving one kill"
        );
    }

    #[test]
    fn double_kill_faulted_window_semantics() {
        let no_filter = VictimFilter {
            exclude_house: false,
            exclude_faulted_within: None,
            exclude_same_owner: false,
        };
        // A faulted victim: timed out ON the death turn (StatusCode 0 +
        // timeout Error). The engine fabricated the fallback move that
        // produced the "snake-collision" cause — the label lies.
        let faulted_death_game = || {
            standard_facts(
                [1, 2, 3, 4],
                [5, 8, 8, 8],
                [
                    None,
                    Some(death(30, "snake-collision", "a")),
                    Some(death(30, "snake-collision", "a")),
                    None,
                ],
            )
        };
        let mut game = faulted_death_game();
        let victim = game.snakes.iter_mut().find(|s| s.seat == "b").unwrap();
        victim.faulted = [30].into_iter().collect();

        let check = |filter: VictimFilter| MomentCheck::DoubleKill { kills: 2, filter };
        // A genuine victim (c) never carries the exclusion alone; the
        // faulted one (b) is excluded under any window that covers the
        // death turn.
        for window in [0, 1, 2, 5] {
            assert!(
                check(VictimFilter {
                    exclude_faulted_within: Some(window),
                    ..no_filter
                })
                .hits(&game)
                .unwrap()
                .is_empty(),
                "a timeout on the death turn is excluded under Some({window})"
            );
        }
        assert_eq!(
            check(no_filter).hits(&game).unwrap().len(),
            1,
            "None excludes nothing: both victims count"
        );

        // Faulted one turn BEFORE the death (death turn clean): excluded
        // under Some(2), not under Some(0) — the highlights-alignment
        // case.
        let mut game = faulted_death_game();
        let victim = game.snakes.iter_mut().find(|s| s.seat == "b").unwrap();
        victim.faulted = [29].into_iter().collect();
        assert!(
            check(VictimFilter {
                exclude_faulted_within: Some(2),
                ..no_filter
            })
            .hits(&game)
            .unwrap()
            .is_empty(),
            "a timeout at t-1 is excluded under Some(2)"
        );
        assert_eq!(
            check(VictimFilter {
                exclude_faulted_within: Some(0),
                ..no_filter
            })
            .hits(&game)
            .unwrap()
            .len(),
            1,
            "a timeout at t-1 is NOT excluded under Some(0)"
        );

        // The engine-proxy fault: StatusCode 0 with EMPTY Error (no
        // answer at all — ~3/10 of status-0 deaths measured). Excluded
        // under any window covering the death turn.
        let mut game = faulted_death_game();
        let victim = game.snakes.iter_mut().find(|s| s.seat == "b").unwrap();
        // faulted is the parsed set; turn 30 qualifies via the status
        // rule (StatusCode != 200), error text aside.
        victim.faulted = [30].into_iter().collect();
        assert!(
            check(VictimFilter {
                exclude_faulted_within: Some(0),
                ..no_filter
            })
            .hits(&game)
            .unwrap()
            .is_empty(),
            "a status-0 no-answer death turn is excluded under Some(0)"
        );

        // A fully genuine victim: clean on every turn in [death-2,
        // death] — never excluded, by construction of these facts (the
        // faulted set is empty). Prove the window itself doesn't
        // over-exclude:
        let genuine = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                None,
            ],
        );
        assert_eq!(
            check(VictimFilter {
                exclude_faulted_within: Some(2),
                ..no_filter
            })
            .hits(&genuine)
            .unwrap()
            .len(),
            1,
            "genuine moves are never excluded"
        );
    }

    #[test]
    fn clean_sweep_exact_players_all_killed_qualifies() {
        // Staggered deaths 30/31/32: the earning turn is the LAST
        // victim's death (the moment the sweep completed).
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(31, "snake-collision", "a")),
                Some(death(32, "snake-collision", "a")),
            ],
        );
        assert_eq!(
            MomentCheck::CleanSweep {
                players: 4,
                filter: VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                }
            }
            .hits(&game)
            .unwrap(),
            vec![MomentHit {
                seat: "a".to_string(),
                turn: 32
            }]
        );
    }

    #[test]
    fn clean_sweep_wrong_player_count_and_survivor_fail_closed() {
        let filter = VictimFilter {
            exclude_house: false,
            exclude_faulted_within: None,
            exclude_same_owner: false,
        };
        // A survivor: never a sweep.
        let survivor = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                None,
            ],
        );
        assert!(
            MomentCheck::CleanSweep { players: 4, filter }
                .hits(&survivor)
                .unwrap()
                .is_empty()
        );
        // players=5 against a 4-snake roster: fail closed.
        assert!(
            MomentCheck::CleanSweep { players: 5, filter }
                .hits(&survivor)
                .unwrap()
                .is_empty()
        );
        // A draw is never a sweep (unique winner required).
        let draw = standard_facts(
            [1, 2, 1, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
            ],
        );
        assert!(
            MomentCheck::CleanSweep { players: 4, filter }
                .hits(&draw)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn clean_sweep_filtered_victims_fail_closed() {
        let strict = VictimFilter {
            exclude_house: true,
            exclude_faulted_within: Some(2),
            exclude_same_owner: true,
        };
        // House victim under the filter.
        let mut game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
            ],
        );
        game.participants[1].is_house = true;
        assert!(
            MomentCheck::CleanSweep {
                players: 4,
                filter: strict
            }
            .hits(&game)
            .unwrap()
            .is_empty(),
            "a house victim under exclude_house breaks the sweep"
        );
        // Faulted victim under the window.
        let mut game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
            ],
        );
        game.snakes[1].faulted = [30].into_iter().collect();
        assert!(
            MomentCheck::CleanSweep {
                players: 4,
                filter: strict
            }
            .hits(&game)
            .unwrap()
            .is_empty(),
            "a faulted victim under Some(2) breaks the sweep"
        );
        // Same-owner victim under the flag.
        let mut game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
            ],
        );
        let killer_user = game.participants[0].user_id;
        game.participants[1].user_id = killer_user;
        assert!(
            MomentCheck::CleanSweep {
                players: 4,
                filter: strict
            }
            .hits(&game)
            .unwrap()
            .is_empty(),
            "a same-owner victim under exclude_same_owner breaks the sweep"
        );
    }

    #[test]
    fn same_owner_victims_are_counted_or_excluded_by_the_flag() {
        // The framework counts honestly by default; definitions choose.
        let no_filter = VictimFilter {
            exclude_house: false,
            exclude_faulted_within: None,
            exclude_same_owner: false,
        };
        let same_owner_filter = VictimFilter {
            exclude_house: false,
            exclude_faulted_within: None,
            exclude_same_owner: true,
        };
        let mut game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(30, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                None,
            ],
        );
        let killer_user = game.participants[0].user_id;
        game.participants[1].user_id = killer_user;
        let kills = |filter: VictimFilter| {
            let killer = game.participants[0].clone();
            game.kills(&killer, filter).len()
        };
        assert_eq!(kills(no_filter), 2, "counted when the flag is off");
        assert_eq!(
            kills(same_owner_filter),
            1,
            "excluded under exclude_same_owner"
        );
    }

    #[test]
    fn kills_are_ordered_by_death_turn() {
        let game = standard_facts(
            [1, 2, 3, 4],
            [5, 8, 8, 8],
            [
                None,
                Some(death(31, "snake-collision", "a")),
                Some(death(30, "snake-collision", "a")),
                Some(death(32, "snake-collision", "a")),
            ],
        );
        let killer = game.participants[0].clone();
        let seats: Vec<&str> = game
            .kills(
                &killer,
                VictimFilter {
                    exclude_house: false,
                    exclude_faulted_within: None,
                    exclude_same_owner: false,
                },
            )
            .iter()
            .map(|snake| snake.seat.as_str())
            .collect();
        assert_eq!(seats, vec!["c", "b", "d"]);
    }

    // --- Fact assembly ---

    fn frame_row(turn: i32, seat: &str) -> MomentFrameRow {
        MomentFrameRow {
            turn_number: turn,
            seat: Some(seat.to_string()),
            body_len: Some(5),
            health: Some(90),
            cause: None,
            death_turn: None,
            eliminated_by: None,
            status_code: Some(200),
            error: Some(String::new()),
        }
    }

    #[test]
    fn assemble_facts_rejects_missing_fields() {
        // NULL seat.
        let mut row = frame_row(7, "a");
        row.seat = None;
        let error = assemble_facts((11, 11), &[], vec![row]).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("frame 7"), "{text}");
        assert!(text.contains("no ID"), "{text}");

        // Empty seat.
        let mut row = frame_row(7, "a");
        row.seat = Some(String::new());
        let error = assemble_facts((11, 11), &[], vec![row]).unwrap_err();
        assert!(format!("{error:#}").contains("frame 7"));

        // NULL body_len.
        let mut row = frame_row(9, "a");
        row.body_len = None;
        let error = assemble_facts((11, 11), &[], vec![row]).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("frame 9"), "{text}");
        assert!(text.contains("no Body"), "{text}");

        // NULL health.
        let mut row = frame_row(11, "a");
        row.health = None;
        let error = assemble_facts((11, 11), &[], vec![row]).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("frame 11"), "{text}");
        assert!(text.contains("no Health"), "{text}");

        // Partial death trio: cause set, turn and eliminated_by NULL.
        let mut row = frame_row(13, "a");
        row.cause = Some("snake-collision".to_string());
        let error = assemble_facts((11, 11), &[], vec![row]).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("frame 13"), "{text}");
        assert!(text.contains("partial Death"), "{text}");
    }

    #[test]
    fn assemble_facts_null_status_and_error_defaults() {
        // NULL StatusCode reads as 0 (faulted at turn >= 1); NULL Error
        // reads as "". A NULL status at turn 5 IS a fault (no reply).
        let mut row = frame_row(5, "a");
        row.status_code = None;
        row.error = None;
        let facts = assemble_facts((11, 11), &[], vec![row]).unwrap();
        assert_eq!(facts.snakes.len(), 1);
        assert!(facts.snakes[0].faulted.contains(&5));
        // Turn 0 is never faulted even with StatusCode 0.
        let mut row = frame_row(0, "a");
        row.status_code = Some(0);
        row.error = None;
        let facts = assemble_facts((11, 11), &[], vec![row]).unwrap();
        assert!(facts.snakes[0].faulted.is_empty());
    }

    #[test]
    fn assemble_facts_first_seen_death_wins() {
        // The death repeats in later frames; the first one wins and its
        // values are authoritative.
        let mut first = frame_row(52, "a");
        first.cause = Some("snake-collision".to_string());
        first.death_turn = Some(52);
        first.eliminated_by = Some("b".to_string());
        let mut repeat = frame_row(53, "a");
        repeat.cause = Some("wall-collision".to_string());
        repeat.death_turn = Some(99);
        repeat.eliminated_by = Some("c".to_string());
        let facts = assemble_facts((11, 11), &[], vec![first, repeat]).unwrap();
        let death = facts.snakes[0].death.as_ref().unwrap();
        assert_eq!(death.turn, 52);
        assert_eq!(death.cause, "snake-collision");
        assert_eq!(death.eliminated_by, "b");
        // eliminated_by NULL inside the trio reads as "".
        let mut partial = frame_row(10, "a");
        partial.cause = Some("wall-collision".to_string());
        partial.death_turn = Some(10);
        partial.eliminated_by = None;
        let facts = assemble_facts((11, 11), &[], vec![partial]).unwrap();
        assert_eq!(
            facts.snakes[0].death.as_ref().unwrap().eliminated_by,
            "",
            "wall deaths carry an empty killer seat"
        );
    }
    // --- DB helpers ---------------------------------------------------------

    const DEATH_TURN: i32 = 30;
    const FINAL_TURN: i32 = 40;

    async fn user(pool: &PgPool, number: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("moment-{number}"))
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

    async fn private_snake(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO battlesnakes (user_id, name, url, visibility) VALUES ($1, $2, 'https://example.com', 'private') RETURNING battlesnake_id",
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

    async fn seat(pool: &PgPool, game_id: Uuid, snake_id: Uuid, placement: i32) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) \
             VALUES ($1, $2, $3) RETURNING game_battlesnake_id",
        )
        .bind(game_id)
        .bind(snake_id)
        .bind(placement)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Resolve the battlesnake id a seat row carries — attempt
    /// provenance (battlesnake_id) stores the SNAKE id, while seat
    /// fixtures return the game_battlesnake id.
    async fn seat_snake(pool: &PgPool, seat: Uuid) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT battlesnake_id FROM game_battlesnakes WHERE game_battlesnake_id = $1",
        )
        .bind(seat)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Link a PUBLIC leaderboard (defaults: Standard, 11x11, 4) to the
    /// game — the ladder-game marker. The model fn stamps the active
    /// season (the `create_leaderboard_preseason_after_insert` trigger
    /// creates one on every leaderboard insert).
    async fn public_ladder(pool: &PgPool, game_id: Uuid) {
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
        )
        .bind("moment fixture ladder")
        .fetch_one(pool)
        .await
        .unwrap();
        crate::models::leaderboard::create_leaderboard_game(pool, leaderboard_id, game_id)
            .await
            .unwrap();
    }

    /// Create a PRIVATE leaderboard (the model generates the invite
    /// code the CHECK constraint requires).
    async fn private_ladder(pool: &PgPool, name: &str) -> Uuid {
        crate::models::private_leaderboard::create(
            pool,
            &crate::models::private_leaderboard::CreatePrivateLeaderboard {
                name: name.to_string(),
                game_type: "Standard".to_string(),
                board_size: "11x11".to_string(),
                match_size: 2,
            },
        )
        .await
        .unwrap()
    }

    /// Enter a seat through a private leaderboard's entry — the
    /// second `game_is_hidden` clause, with no leaderboard_games row on
    /// the game at all.
    async fn ladder_entry_seat(
        pool: &PgPool,
        game_id: Uuid,
        snake_id: Uuid,
        placement: i32,
        leaderboard_id: Uuid,
    ) -> Uuid {
        let entry = crate::models::leaderboard::get_or_create_entry(pool, leaderboard_id, snake_id)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement, leaderboard_entry_id) \
             VALUES ($1, $2, $3, $4) RETURNING game_battlesnake_id",
        )
        .bind(game_id)
        .bind(snake_id)
        .bind(placement)
        .bind(entry)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// The 4-insert users→tournaments→tournament_matches→match_games
    /// chain (any match_games row makes the game a tournament game).
    async fn tournament_link(pool: &PgPool, game_id: Uuid, number: i64) {
        let organizer = user(pool, number).await;
        let tournament_id: Uuid = sqlx::query_scalar(
            "INSERT INTO tournaments (name, user_id) VALUES ('moment fixture tournament', $1) RETURNING tournament_id",
        )
        .bind(organizer)
        .fetch_one(pool)
        .await
        .unwrap();
        let match_id: Uuid = sqlx::query_scalar(
            "INSERT INTO tournament_matches (tournament_id, round, position, visual_column, visual_row) \
             VALUES ($1, 1, 0, 0, 0) RETURNING match_id",
        )
        .bind(tournament_id)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO match_games (match_id, game_id, game_number) VALUES ($1, $2, 1)")
            .bind(match_id)
            .bind(game_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// One snake's per-frame shape. The death repeats in later frames
    /// with StatusCode 0 (post-death: no move requested) — exactly like
    /// real engine frames.
    struct FrameSpec {
        seat: String,
        body_len: usize,
        /// (cause, death_turn, eliminated_by)
        death: Option<(String, i32, String)>,
    }

    fn build_frames(specs: &[FrameSpec]) -> Vec<(i32, serde_json::Value)> {
        let mut frames = Vec::new();
        for turn in 0..=FINAL_TURN {
            let snakes: Vec<serde_json::Value> = specs
                .iter()
                .map(|spec| {
                    let (death, status, error) = match &spec.death {
                        Some((cause, death_turn, eliminated_by)) if turn >= *death_turn => (
                            Some(serde_json::json!({
                                "Cause": cause,
                                "Turn": death_turn,
                                "EliminatedBy": eliminated_by,
                            })),
                            if turn == *death_turn { 200 } else { 0 },
                            "",
                        ),
                        _ => (None, 200, ""),
                    };
                    // Turn 0 is the spawn frame: StatusCode 0 for every
                    // snake (no move requested), never a fault.
                    let status = if turn == 0 { 0 } else { status };
                    serde_json::json!({
                        "ID": spec.seat,
                        "Name": format!("snake {}", spec.seat),
                        "Body": (0..spec.body_len)
                            .map(|i| serde_json::json!({"X": i, "Y": 0}))
                            .collect::<Vec<_>>(),
                        "Health": 90,
                        "Death": death,
                        "StatusCode": status,
                        "Error": error,
                        "Latency": "42",
                    })
                })
                .collect();
            frames.push((
                turn,
                serde_json::json!({"Turn": turn, "Snakes": snakes, "Food": [], "Hazards": []}),
            ));
        }
        frames
    }

    /// Batched turns insert (QueryBuilder multi-row VALUES, chunked to
    /// keep one statement bounded).
    async fn write_frames(pool: &PgPool, game_id: Uuid, frames: &[(i32, serde_json::Value)]) {
        for chunk in frames.chunks(50) {
            let mut builder =
                sqlx::QueryBuilder::new("INSERT INTO turns (game_id, turn_number, frame_data) ");
            builder.push_values(chunk.iter(), |mut row, (turn, frame)| {
                row.push_bind(game_id)
                    .push_bind(*turn)
                    .push_bind(frame.clone());
            });
            builder.build().execute(pool).await.unwrap();
        }
    }

    /// Seed one finished 4-snake game with fresh users (seat 0 is the
    /// winner), the given lengths, and (victim seat, killer seat)
    /// clean collision deaths on DEATH_TURN. Placements 1..=4. No
    /// ladder/tournament links — the caller adds those. Returns
    /// (game_id, seats, users).
    async fn seeded_game(
        pool: &PgPool,
        number: i64,
        victims: &[usize],
        winner_len: usize,
        victim_len: usize,
        age_minutes: Option<i32>,
    ) -> (Uuid, Vec<Uuid>, Vec<Uuid>) {
        let game_id = game(
            pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            age_minutes,
        )
        .await;
        let mut seats = Vec::new();
        let mut users = Vec::new();
        for index in 0..4 {
            let owner = user(pool, number + index as i64).await;
            let snake_id = snake(pool, owner, &format!("moment snake {}-{index}", number)).await;
            let seat_id = seat(pool, game_id, snake_id, index + 1).await;
            seats.push(seat_id);
            users.push(owner);
        }
        let lengths = [winner_len, victim_len, victim_len, victim_len];
        let specs: Vec<FrameSpec> = seats
            .iter()
            .zip(lengths)
            .enumerate()
            .map(|(index, (seat, body_len))| FrameSpec {
                seat: seat.to_string(),
                body_len,
                death: victims.contains(&index).then(|| {
                    (
                        "snake-collision".to_string(),
                        DEATH_TURN,
                        seats[0].to_string(),
                    )
                }),
            })
            .collect();
        write_frames(pool, game_id, &build_frames(&specs)).await;
        (game_id, seats, users)
    }

    /// The canonical qualifying fixture: a 4-snake PUBLIC LADDER game
    /// where seat 0 kills the seats in `victims` on DEATH_TURN (clean),
    /// with a Giant-Slayer gap of `victim_len - winner_len`.
    async fn qualifying_ladder_game(
        pool: &PgPool,
        number: i64,
        victims: &[usize],
        winner_len: usize,
        victim_len: usize,
        age_minutes: Option<i32>,
    ) -> (Uuid, Vec<Uuid>, Uuid) {
        let (game_id, seats, users) =
            seeded_game(pool, number, victims, winner_len, victim_len, age_minutes).await;
        public_ladder(pool, game_id).await;
        (game_id, seats, users[0])
    }

    async fn count(pool: &PgPool, sql: &'static str, id: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(sql)
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn house() -> crate::highlights::types::HouseSnakeConfig {
        crate::highlights::types::HouseSnakeConfig::default()
    }

    // --- DB integration tests ----------------------------------------------

    #[sqlx::test(migrations = "../migrations")]
    async fn qualifying_ladder_game_clears_base_awards_head_and_notifies(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // Gap 15: base (15+) hits, hard (20+) clean-fails.
        let (game_id, seats, winner) =
            qualifying_ladder_game(&pool, 2122001, &[1], 5, 20, Some(0)).await;
        let winner_snake = seat_snake(&pool, seats[0]).await;

        let registry = [GIANT_SLAYER];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats {
                attempts: 1,
                passed: 1,
                errors: 0,
                clears: 1,
                grants: 1,
            }
        );

        let attempts = sqlx::query!(
            "SELECT moment, tier, user_id, battlesnake_id, passed, cleared_turn, error \
             FROM moment_attempts WHERE game_id = $1",
            game_id,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(attempts.len(), 1, "clean fails leave no row");
        assert_eq!(attempts[0].moment, "giant_slayer");
        assert_eq!(attempts[0].tier, "base");
        assert_eq!(attempts[0].user_id, winner);
        assert_eq!(attempts[0].battlesnake_id, Some(winner_snake));
        assert!(attempts[0].passed);
        assert_eq!(attempts[0].cleared_turn, Some(DEATH_TURN));
        assert_eq!(attempts[0].error, None);

        let clear = sqlx::query!(
            "SELECT moment, tier, battlesnake_id, game_id, turn_number, earned_at \
             FROM moment_clears WHERE user_id = $1",
            winner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(clear.moment, "giant_slayer");
        assert_eq!(clear.tier, "base");
        assert_eq!(clear.battlesnake_id, Some(winner_snake));
        assert_eq!(clear.game_id, Some(game_id));
        assert_eq!(clear.turn_number, Some(DEATH_TURN));
        let finished_at: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT finished_at FROM games WHERE game_id = $1")
                .bind(game_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(clear.earned_at, finished_at);

        let grants = sqlx::query!(
            "SELECT customization_type, slug, source FROM customization_grants WHERE user_id = $1",
            winner,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].customization_type, "head");
        assert_eq!(grants[0].slug, "turtle");
        assert_eq!(grants[0].source, "moment");

        let row = sqlx::query!(
            "SELECT n.title, n.body, n.link, e.text FROM notifications n \
             JOIN notification_emails e USING (notification_id) \
             WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
            winner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.title, "Achievement unlocked: Giant Slayer");
        assert_eq!(row.body, "Giant Slayer: head turtle");
        assert_eq!(
            row.link,
            Some(format!("/moments/giant_slayer/cleared/base/{winner}"))
        );
        let text = row.text.unwrap();
        assert!(text.contains("set head to \"turtle\""));
        // DEV-2869: the email's Share-it action carries the share page,
        // absolute, in both bodies.
        let share_url = format!("https://arena.example/moments/giant_slayer/cleared/base/{winner}");
        assert!(text.contains(&format!("Share it: {share_url}")), "{text}");
        let html_body: Option<String> = sqlx::query_scalar(
            "SELECT e.html_body FROM notification_emails e JOIN notifications n USING (notification_id) \
             WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
        )
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(html_body.unwrap().contains(&share_url));
        // Following the notification link as the owner returns 200: the
        // clear row exists (the page 404s without one). Fixture defs
        // aren't in `production_registry()`, so call the same inner
        // function the route calls.
        let state = crate::state::AppState::test_from_pool(pool.clone());
        let factory = crate::components::page_factory::PageFactory {
            flash: crate::components::flash::Flash {
                message: None,
                flash_type: None,
            },
            user: None,
            path: "/moments".to_string(),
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
                crate::routes::clear_share::moment_clear_page_response(
                    &state,
                    None,
                    &registry,
                    chrono::Utc::now(),
                    "giant_slayer",
                    "base",
                    &winner.to_string(),
                    &headers,
                    factory,
                )
                .await
            ),
            axum::http::StatusCode::OK
        );

        let events = crate::test_capture::Capture::shared().events("moment_attempt", winner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "giant_slayer");
        assert_eq!(events[0]["tier"], "base");
        assert_eq!(events[0]["passed"], "true");
        assert_eq!(events[0]["game_id"], game_id.to_string());
        assert_eq!(events[0]["battlesnake_id"], winner_snake.to_string());
        assert_eq!(events[0]["via"], "game");
        assert_eq!(events[0]["snake_name"], "moment snake 2122001-0");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn hard_threshold_clears_same_game_single_notification(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // Gap 20: base and hard BOTH hit in the same game.
        let (game_id, _seats, winner) =
            qualifying_ladder_game(&pool, 2122010, &[1], 5, 25, Some(0)).await;

        let registry = [GIANT_SLAYER];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats {
                attempts: 2,
                passed: 2,
                errors: 0,
                clears: 2,
                grants: 2,
            }
        );

        // One notification with BOTH items: base+hard of one moment is
        // one line.
        let row = sqlx::query!(
            "SELECT title, body FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
            winner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.body, "Giant Slayer: head turtle, tail turtle");
        // DEV-2869: base+hard cleared in one game — the notification
        // links the hard page (the highest tier newly cleared).
        let link: Option<String> = sqlx::query_scalar(
            "SELECT link FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
        )
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            link,
            Some(format!("/moments/giant_slayer/cleared/hard/{winner}"))
        );
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 1, "one notification, not one per item");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn nth_game_tier_clears_on_the_nth_qualifying_game(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // DOUBLE_KILL: base DoubleKill{2}, hard NthGame{3}. One user
        // winning four qualifying games.
        let winner = user(&pool, 2122020).await;
        let mut games = Vec::new();
        for index in 0..4 {
            let number = 2122030 + index * 10;
            let game_id = game(
                &pool,
                "11x11",
                GameType::Standard.as_str(),
                "finished",
                Some(0),
            )
            .await;
            let mut seats = Vec::new();
            // Seat 0: the winner's snake; seats 1-3: fresh opponents.
            let winner_snake = snake(&pool, winner, &format!("nth winner {index}")).await;
            seats.push(seat(&pool, game_id, winner_snake, 1).await);
            for opponent in 0..3 {
                let opponent_user = user(&pool, number + opponent).await;
                let opponent_snake = snake(
                    &pool,
                    opponent_user,
                    &format!("nth rival {index}-{opponent}"),
                )
                .await;
                seats.push(seat(&pool, game_id, opponent_snake, (opponent + 2) as i32).await);
            }
            public_ladder(&pool, game_id).await;
            let lengths = [5, 8, 8, 8];
            let specs: Vec<FrameSpec> = seats
                .iter()
                .zip(lengths)
                .enumerate()
                .map(|(seat_index, (seat, body_len))| FrameSpec {
                    seat: seat.to_string(),
                    body_len,
                    // Seats 1 and 2 die into the winner on the same turn.
                    death: (seat_index == 1 || seat_index == 2).then(|| {
                        (
                            "snake-collision".to_string(),
                            DEATH_TURN,
                            seats[0].to_string(),
                        )
                    }),
                })
                .collect();
            write_frames(&pool, game_id, &build_frames(&specs)).await;
            games.push(game_id);
        }

        let registry = [DOUBLE_KILL];
        // Games 1-2: base attempts only — no hard row, no hard clear.
        for (index, &game_id) in games.iter().take(2).enumerate() {
            let stats = score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game",
                &house(),
            )
            .await
            .unwrap();
            assert_eq!(stats.attempts, 1, "game {}", index + 1);
            assert_eq!(stats.clears, if index == 0 { 1 } else { 0 });
        }
        let hard_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .await;
        assert_eq!(hard_rows, 0, "count 1 and 2 < n=3");
        let hard_clears: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .await;
        assert_eq!(hard_clears, 0);

        // Game 3: the hard tier passes on count 3 — one notification
        // for the hard clear (the base clear conflicted in game 1).
        let stats = score_game(
            &pool,
            &registry,
            &[],
            games[2],
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 2, "base + hard attempts");
        assert_eq!(stats.clears, 1, "the hard clear only");
        assert_eq!(stats.grants, 1, "the tail only — the head is owned");
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(
            notifications, 2,
            "base clear (game 1) + hard clear (game 3)"
        );
        let hard_clear = sqlx::query!(
            "SELECT battlesnake_id, game_id, turn_number FROM moment_clears \
             WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hard_clear.game_id, Some(games[2]));
        assert_eq!(hard_clear.turn_number, Some(DEATH_TURN));

        // Game 4: base + hard attempt rows land, but the hard CLEAR
        // conflicts — no new notification.
        let stats = score_game(
            &pool,
            &registry,
            &[],
            games[3],
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.clears, 0);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(
            notifications, 2,
            "no re-notification on a later qualifying game"
        );
        let hard_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .await;
        assert_eq!(
            hard_rows, 2,
            "games 3 and 4 both record hard rows (count >= n)"
        );
    }
    #[sqlx::test(migrations = "../migrations")]
    async fn nth_game_tier_passes_with_pre_existing_base_row(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // The registry-growth case (DEV-2742 deploy shape): game 1
        // scored with no hard tier, then re-scored with the NthGame
        // hard tier newly present and the base count already >= n —
        // the re-run has NO new frame hit and NO error, so the tx
        // opens via the candidate leg.
        let (game_id, seats, winner) =
            qualifying_ladder_game(&pool, 2122040, &[1, 2], 5, 8, Some(0)).await;

        let no_hard = MomentDef {
            hard: None,
            ..DOUBLE_KILL.clone()
        };
        let winner_snake = seat_snake(&pool, seats[0]).await;
        let first = score_game(
            &pool,
            &[no_hard],
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(first.attempts, 1);
        assert_eq!(first.clears, 1);

        // Re-run with the hard tier present (n = 1: the base count
        // already qualifies).
        let with_hard = MomentDef {
            hard: Some(MomentTierDef {
                name: "First time",
                check: MomentCheck::NthGame { n: 1 },
            }),
            ..DOUBLE_KILL.clone()
        };
        let second = score_game(
            &pool,
            &[with_hard],
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        // No new base attempt (skip-set), one healed hard attempt.
        assert_eq!(second.attempts, 1);
        assert_eq!(second.passed, 1);
        assert_eq!(second.clears, 1);

        // The healed hard row's provenance is the PRE-EXISTING base
        // row's battlesnake_id/cleared_turn — the clip anchor is the
        // game that actually qualified.
        let hard = sqlx::query!(
            "SELECT battlesnake_id, cleared_turn FROM moment_attempts \
             WHERE game_id = $1 AND tier = 'hard'",
            game_id,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hard.battlesnake_id, Some(winner_snake));
        assert_eq!(hard.cleared_turn, Some(DEATH_TURN));
        let hard_clear = sqlx::query!(
            "SELECT turn_number, battlesnake_id FROM moment_clears \
             WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hard_clear.turn_number, Some(DEATH_TURN));
        assert_eq!(hard_clear.battlesnake_id, Some(winner_snake));
        // The base attempt count is unchanged — the candidate leg ran
        // without any frame work.
        let base_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1 AND tier = 'base'",
            game_id,
        )
        .await;
        assert_eq!(base_rows, 1);
        // One notification for the healed hard clear (tail grant).
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 2, "base clear + healed hard clear");
        // The healed event carries via = "game" here (this run's via).
        let events = crate::test_capture::Capture::shared().events("moment_attempt", winner);
        let hard_events: Vec<_> = events
            .iter()
            .filter(|fields| fields["tier"] == "hard")
            .collect();
        assert_eq!(hard_events.len(), 1);
        assert_eq!(hard_events[0]["slug"], "double_kill");
        assert_eq!(hard_events[0]["battlesnake_id"], winner_snake.to_string());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn nth_game_race_self_heals_via_sweep(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // Two of one user's qualifying games scored in SEPARATE
        // committed transactions (count 2 < n=3, neither passes hard),
        // a third missed by the job, then the sweep: game 3's base hit
        // brings the count to 3 and the hard tier passes with via =
        // "sweep". A second sweep heals the first two games' hard rows
        // through the candidate leg — each writes ONLY the hard
        // attempt, no base attempt, no frames.
        let winner = user(&pool, 2122060).await;
        let mut games = Vec::new();
        for index in 0..3 {
            let number = 2122070 + index as i64 * 10;
            let game_id = game(
                &pool,
                "11x11",
                GameType::Standard.as_str(),
                "finished",
                // Deterministic sweep order: game 0 (90m), game 1
                // (85m), game 2 (80m).
                Some(90 - index * 5),
            )
            .await;
            let winner_snake = snake(&pool, winner, &format!("race winner {index}")).await;
            let seat0 = seat(&pool, game_id, winner_snake, 1).await;
            let mut seats = vec![seat0];
            for opponent in 0..3 {
                let opponent_user = user(&pool, number + opponent as i64).await;
                let opponent_snake = snake(
                    &pool,
                    opponent_user,
                    &format!("race rival {index}-{opponent}"),
                )
                .await;
                seats.push(seat(&pool, game_id, opponent_snake, opponent + 2).await);
            }
            public_ladder(&pool, game_id).await;
            let lengths = [5, 8, 8, 8];
            let specs: Vec<FrameSpec> = seats
                .iter()
                .zip(lengths)
                .enumerate()
                .map(|(seat_index, (seat, body_len))| FrameSpec {
                    seat: seat.to_string(),
                    body_len,
                    death: (seat_index == 1 || seat_index == 2).then(|| {
                        (
                            "snake-collision".to_string(),
                            DEATH_TURN,
                            seats[0].to_string(),
                        )
                    }),
                })
                .collect();
            write_frames(&pool, game_id, &build_frames(&specs)).await;
            games.push(game_id);
        }

        let registry = [DOUBLE_KILL];
        // The job path scored games 0 and 1 (separate transactions).
        for &game_id in &games[..2] {
            score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game",
                &house(),
            )
            .await
            .unwrap();
        }

        // Sweep 1: games 0 and 1 re-visit via the candidate leg (count
        // 2, no hard row); game 2 scores for the first time — its base
        // hit brings the count to 3, the hard tier passes.
        let swept = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(
            swept.attempts, 2,
            "game 2's base + hard attempts; games 0/1 contributed none (count 2 < 3 in sweep order)"
        );
        assert_eq!(swept.clears, 1, "the hard clear");
        let base_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'base'",
            winner,
        )
        .await;
        assert_eq!(base_rows, 3, "one base row per game");
        let hard_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .await;
        assert_eq!(hard_rows, 1, "game 2's hard row only");
        let hard_clears: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .await;
        assert_eq!(hard_clears, 1);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(
            notifications, 2,
            "base clear (game 0) + hard clear (game 2)"
        );

        // Sweep 2: games 0 and 1 heal — each writes ONLY a hard attempt
        // (the candidate leg, no frames, no base attempt this run).
        let healed = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(healed.attempts, 2, "two healed hard rows");
        assert_eq!(healed.clears, 0, "the hard clear already exists");
        let base_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'base'",
            winner,
        )
        .await;
        assert_eq!(base_rows, 3, "no new base rows from the heal");
        let hard_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'hard'",
            winner,
        )
        .await;
        assert_eq!(hard_rows, 3, "one hard row per game");
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 2, "healed rows never re-notify");
        // The healed hard attempts emit events with via = "sweep" and
        // tier = "hard".
        let events = crate::test_capture::Capture::shared().events("moment_attempt", winner);
        let healed_events: Vec<_> = events
            .iter()
            .filter(|fields| fields["tier"] == "hard" && fields["via"] == "sweep")
            .collect();
        assert_eq!(healed_events.len(), 3, "game 2's sweep pass + two heals");
        assert!(
            healed_events
                .iter()
                .all(|fields| fields["slug"] == "double_kill")
        );

        // A third sweep is a no-op: the game is fully scored.
        let third = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(third, MomentScoreStats::default());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn second_qualifying_game_does_not_renotify(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // Base already cleared: a new qualifying game records a new
        // base attempt row but no new grant and no new notification.
        let (first, _seats, winner) =
            qualifying_ladder_game(&pool, 2122080, &[1], 5, 20, Some(0)).await;
        let (second, _seats, _same) =
            qualifying_ladder_game(&pool, 2122090, &[1], 5, 20, Some(0)).await;
        // Make the second game the SAME winner: re-point seat 0's owner.
        let winner_snake = snake(&pool, winner, "renotify winner").await;
        sqlx::query(
            "UPDATE game_battlesnakes SET battlesnake_id = $2 WHERE game_id = $1 AND placement = 1",
        )
        .bind(second)
        .bind(winner_snake)
        .execute(&pool)
        .await
        .unwrap();

        let registry = [GIANT_SLAYER];
        let first_stats = score_game(
            &pool,
            &registry,
            &[],
            first,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(first_stats.grants, 1);
        let second_stats = score_game(
            &pool,
            &registry,
            &[],
            second,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(second_stats.attempts, 1, "a new base attempt row");
        assert_eq!(second_stats.clears, 0, "the clear already exists");
        assert_eq!(second_stats.grants, 0);

        let base_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'base'",
            winner,
        )
        .await;
        assert_eq!(base_rows, 2);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 1);
        let grants: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(grants, 1);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn rewardless_moment_clears_and_notifies_with_bare_name(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (game_id, _seats, winner) =
            qualifying_ladder_game(&pool, 2122100, &[1, 2], 5, 8, Some(0)).await;

        let registry = [REWARDLESS];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats {
                attempts: 1,
                passed: 1,
                errors: 0,
                clears: 1,
                grants: 0,
            }
        );

        let grants: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(grants, 0, "a reward-less def grants nothing");
        let row = sqlx::query!(
            "SELECT n.title, n.body FROM notifications n \
             WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
            winner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.title, "Achievement unlocked: Bare Fixture");
        assert_eq!(row.body, "Bare Fixture", "a bare-name line, no items");
        let events = crate::test_capture::Capture::shared().events("moment_attempt", winner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "bare_fixture");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn already_owned_reward_still_notifies(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // The weekly-token shape: the user already owns the head — the
        // clear still lands and still notifies, with a bare-name line.
        let (game_id, _seats, winner) =
            qualifying_ladder_game(&pool, 2122120, &[1], 5, 20, Some(0)).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) \
             VALUES ($1, 'head', 'turtle', 'token')",
        )
        .bind(winner)
        .execute(&pool)
        .await
        .unwrap();

        let registry = [GIANT_SLAYER];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 1);
        assert_eq!(stats.clears, 1);
        assert_eq!(stats.grants, 0, "no duplicate grant");

        let row = sqlx::query!(
            "SELECT body FROM notifications WHERE user_id = $1 AND kind = 'achievement_earned'",
            winner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row.body, "Giant Slayer",
            "a bare-name line when nothing is newly granted"
        );
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 1);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn two_snakes_one_user_is_one_qualifying_game(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // A custom game with two of one user's snakes: BOTH seats hit
        // the DoubleKill check — one attempt row, and the NthGame count
        // counts the game once (n = 2: the hard row lands on the SECOND
        // game, proving the count is games, not seats).
        let owner = user(&pool, 2122140).await;
        let count_def = MomentDef {
            hard: Some(MomentTierDef {
                name: "Second time",
                check: MomentCheck::NthGame { n: 2 },
            }),
            ..DOUBLE_KILL.clone()
        };
        let registry = [count_def];

        let mut games = Vec::new();
        for game_number in 0..2 {
            let game_id = game(
                &pool,
                "11x11",
                GameType::Standard.as_str(),
                "finished",
                Some(0),
            )
            .await;
            // Six seats: two of the owner's snakes plus four fresh
            // opponents. Seats 1 and 2 die into seat 0; seats 4 and 5
            // die into seat 1 — both owner seats double-kill.
            let mut seats = Vec::new();
            let owner_snakes = [
                snake(&pool, owner, &format!("pair alpha {game_number}")).await,
                snake(&pool, owner, &format!("pair beta {game_number}")).await,
            ];
            seats.push(seat(&pool, game_id, owner_snakes[0], 1).await);
            seats.push(seat(&pool, game_id, owner_snakes[1], 2).await);
            for opponent in 0..4 {
                let opponent_user = user(&pool, 2122150 + game_number * 10 + opponent).await;
                let opponent_snake = snake(
                    &pool,
                    opponent_user,
                    &format!("pair rival {game_number}-{opponent}"),
                )
                .await;
                seats.push(seat(&pool, game_id, opponent_snake, (opponent + 3) as i32).await);
            }
            // No ladder link: a custom game.
            let lengths = [5, 5, 8, 8, 8, 8];
            let specs: Vec<FrameSpec> = seats
                .iter()
                .zip(lengths)
                .enumerate()
                .map(|(seat_index, (seat, body_len))| FrameSpec {
                    seat: seat.to_string(),
                    body_len,
                    death: matches!(seat_index, 2..=5).then(|| {
                        let killer = if matches!(seat_index, 2 | 3) { 0 } else { 1 };
                        (
                            "snake-collision".to_string(),
                            DEATH_TURN,
                            seats[killer].to_string(),
                        )
                    }),
                })
                .collect();
            write_frames(&pool, game_id, &build_frames(&specs)).await;
            games.push(game_id);
        }

        // Game 1: both owner seats hit; ONE base attempt row, and the
        // NthGame count is 1 — below n = 2.
        let stats = score_game(
            &pool,
            &registry,
            &[],
            games[0],
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 1, "two hitting seats dedupe to one row");
        assert_eq!(stats.clears, 1);
        let base_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1 AND tier = 'base'",
            games[0],
        )
        .await;
        assert_eq!(base_rows, 1);
        let hard_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1 AND tier = 'hard'",
            games[0],
        )
        .await;
        assert_eq!(hard_rows, 0, "count 1 < n = 2: seats must not double-count");

        // Game 2: one more base row (count 2) — the hard tier now
        // passes.
        let stats = score_game(
            &pool,
            &registry,
            &[],
            games[1],
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 2, "one base + one hard row");
        let hard_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1 AND tier = 'hard'",
            games[1],
        )
        .await;
        assert_eq!(hard_rows, 1);
        let hard_clears: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1 AND tier = 'hard'",
            owner,
        )
        .await;
        assert_eq!(hard_clears, 1);
    }
    #[sqlx::test(migrations = "../migrations")]
    async fn ineligible_games_write_no_rows(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let registry = [GIANT_SLAYER, DOUBLE_KILL, CLEAN_SWEEP];

        // A solo game — a complete, qualifying roster and frames, so the
        // game-type predicate is the ONLY thing excluding it (a seatless
        // fixture would also be rejected by the <2-participants rule and
        // would prove nothing about the Solo guard; the award job sees
        // finished Solo games in normal use).
        let (solo, _seats, _users) = seeded_game(&pool, 2122160, &[1, 2], 5, 8, Some(0)).await;
        sqlx::query("UPDATE games SET game_type = 'Solo' WHERE game_id = $1")
            .bind(solo)
            .execute(&pool)
            .await
            .unwrap();

        // A tournament game (any match_games row).
        let (tournament, _seats, _users) =
            seeded_game(&pool, 2122170, &[1, 2], 5, 8, Some(0)).await;
        tournament_link(&pool, tournament, 2122175).await;

        // A private-ladder game.
        let (private_ladder_game, _seats, _users) =
            seeded_game(&pool, 2122180, &[1, 2], 5, 8, Some(0)).await;
        let private_lb = private_ladder(&pool, "moment hidden").await;
        crate::models::leaderboard::create_leaderboard_game(&pool, private_lb, private_ladder_game)
            .await
            .unwrap();

        // A custom game with a private participant.
        let private_owner = user(&pool, 2122190).await;
        let private_snake_id = private_snake(&pool, private_owner, "moment private").await;
        let custom_private = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let public_owner = user(&pool, 2122191).await;
        let public_snake_a = snake(&pool, public_owner, "moment custom a").await;
        let public_snake_b = snake(&pool, private_owner, "moment custom b").await;
        seat(&pool, custom_private, public_snake_a, 1).await;
        seat(&pool, custom_private, public_snake_b, 2).await;
        seat(&pool, custom_private, private_snake_id, 3).await;

        // The private-entry custom game: no leaderboard_games row, one
        // seat entered via a private ladder's entry — game_is_hidden's
        // second clause.
        let entry_owner = user(&pool, 2122192).await;
        let entry_snake = snake(&pool, entry_owner, "moment entry snake").await;
        let entry_game = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let entry_lb = private_ladder(&pool, "moment entry ladder").await;
        let entry_other_owner = user(&pool, 2122193).await;
        let entry_other_snake = snake(&pool, entry_other_owner, "moment entry other").await;
        seat(&pool, entry_game, entry_other_snake, 1).await;
        ladder_entry_seat(&pool, entry_game, entry_snake, 2, entry_lb).await;

        // A Play-import stub.
        let (stub, _seats, _users) = seeded_game(&pool, 2122195, &[1, 2], 5, 8, Some(0)).await;
        sqlx::query("UPDATE games SET engine_game_id = 'legacy-stub' WHERE game_id = $1")
            .bind(stub)
            .execute(&pool)
            .await
            .unwrap();

        // A waiting game — same shape: a complete, qualifying roster and
        // frames, so the finished-status predicate is the only thing
        // excluding it (a one-seat fixture would also be rejected by the
        // <2-participants rule). finished_at stays set from the seed, so
        // flipping the status back is the ONLY change needed to score.
        let (waiting, _seats, _users) = seeded_game(&pool, 2122205, &[1, 2], 5, 8, Some(0)).await;
        sqlx::query("UPDATE games SET status = 'waiting' WHERE game_id = $1")
            .bind(waiting)
            .execute(&pool)
            .await
            .unwrap();

        for game_id in [
            solo,
            tournament,
            private_ladder_game,
            custom_private,
            entry_game,
            stub,
            waiting,
        ] {
            let stats = score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game",
                &house(),
            )
            .await
            .unwrap();
            assert_eq!(stats, MomentScoreStats::default());
            let rows: i64 = count(
                &pool,
                "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
                game_id,
            )
            .await;
            assert_eq!(rows, 0, "game {game_id} must write no rows");
        }
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moment_attempts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(total, 0);

        // A lowercase-stored game_type row does NOT match the Solo
        // comparison (display strings, never lowercase literals): the
        // game is treated as a non-solo game and IS scored.
        let (lowercase, _seats, _users) = seeded_game(&pool, 2122210, &[1, 2], 5, 8, Some(0)).await;
        sqlx::query("UPDATE games SET game_type = 'solo' WHERE game_id = $1")
            .bind(lowercase)
            .execute(&pool)
            .await
            .unwrap();
        public_ladder(&pool, lowercase).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            lowercase,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats.attempts, 1,
            "a lowercase 'solo' row is not a Solo game"
        );

        // The Solo and waiting fixtures above prove their guards only if
        // the same fixture scores when the one excluded predicate flips
        // to its eligible value — otherwise those guards could be
        // deleted and the zero-row loop would still pass via the
        // <2-participants rule.
        sqlx::query("UPDATE games SET game_type = 'Standard' WHERE game_id = $1")
            .bind(solo)
            .execute(&pool)
            .await
            .unwrap();
        let stats = score_game(
            &pool,
            &registry,
            &[],
            solo,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 1, "the solo fixture scores once eligible");

        sqlx::query("UPDATE games SET status = 'finished' WHERE game_id = $1")
            .bind(waiting)
            .execute(&pool)
            .await
            .unwrap();
        let stats = score_game(
            &pool,
            &registry,
            &[],
            waiting,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats.attempts, 1,
            "the waiting fixture scores once eligible"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_predicate_matches_score_game_eligibility(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // The outcome-level agreement between the sweep SQL and
        // score_game's predicate: seed the full eligibility matrix, run
        // the sweep, and assert moment rows exist iff the game is
        // eligible.
        let registry = [DOUBLE_KILL];

        let mut eligible = Vec::new();
        let mut ineligible = Vec::new();

        // Public ladder: eligible.
        let (public_ladder, _s, _u) =
            qualifying_ladder_game(&pool, 2122210, &[1, 2], 5, 8, Some(30)).await;
        eligible.push(public_ladder);

        // Public custom (no links at all): eligible.
        let (public_custom, _s, _u) = seeded_game(&pool, 2122220, &[1, 2], 5, 8, Some(30)).await;
        eligible.push(public_custom);

        // Private ladder: the sweep's second NOT EXISTS excludes it.
        let (private_ladder_game, _s, _u) =
            seeded_game(&pool, 2122230, &[1, 2], 5, 8, Some(30)).await;
        let private_lb = private_ladder(&pool, "sweep hidden").await;
        crate::models::leaderboard::create_leaderboard_game(&pool, private_lb, private_ladder_game)
            .await
            .unwrap();
        ineligible.push(private_ladder_game);

        // Private entry (no leaderboard_games row): the sweep's third
        // NOT EXISTS excludes it.
        let entry_game = seeded_game(&pool, 2122241, &[1, 2], 5, 8, Some(30)).await;
        let entry_lb = private_ladder(&pool, "sweep entry ladder").await;
        let entry_snake: Uuid = sqlx::query_scalar(
            "SELECT battlesnake_id FROM game_battlesnakes WHERE game_id = $1 AND placement = 3",
        )
        .bind(entry_game.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        let entry = crate::models::leaderboard::get_or_create_entry(&pool, entry_lb, entry_snake)
            .await
            .unwrap()
            .expect("live snake joins")
            .leaderboard_entry_id;
        sqlx::query(
            "UPDATE game_battlesnakes SET battlesnake_id = NULL, leaderboard_entry_id = $2 \
             WHERE game_id = $1 AND placement = 3",
        )
        .bind(entry_game.0)
        .bind(entry)
        .execute(&pool)
        .await
        .unwrap();
        ineligible.push(entry_game.0);

        // Tournament game: the first NOT EXISTS excludes it.
        let (tournament, _s, _u) = seeded_game(&pool, 2122250, &[1, 2], 5, 8, Some(30)).await;
        tournament_link(&pool, tournament, 2122255).await;
        ineligible.push(tournament);

        // Private-participant custom game: the sweep SQL does not carry
        // the all-public rule, but score_game skips it — agreement is
        // asserted at the outcome level (no rows). Flip the fourth
        // participant's SNAKE (not its seat id) to private.
        let custom_private = seeded_game(&pool, 2122261, &[1, 2], 5, 8, Some(30)).await;
        let custom_private_snake = seat_snake(&pool, custom_private.1[3]).await;
        sqlx::query("UPDATE battlesnakes SET visibility = 'private' WHERE battlesnake_id = $1")
            .bind(custom_private_snake)
            .execute(&pool)
            .await
            .unwrap();
        ineligible.push(custom_private.0);

        let stats = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(
            stats.attempts,
            eligible.len() as u64,
            "one base row per eligible game"
        );

        for game_id in &eligible {
            let rows: i64 = count(
                &pool,
                "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
                *game_id,
            )
            .await;
            assert_eq!(rows, 1, "eligible game {game_id} must have rows");
        }
        for game_id in &ineligible {
            let rows: i64 = count(
                &pool,
                "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
                *game_id,
            )
            .await;
            assert_eq!(rows, 0, "ineligible game {game_id} must have no rows");
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn house_snakes_never_earn(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // The winning seat is a house snake (owner login 'byte-the-bot'
        // under the default HouseSnakeConfig): no attempt rows, no
        // notification — and no rows for the other players either (the
        // Giant Slayer hit belongs to the house seat, which is never
        // pending).
        let house_owner = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO users (username) VALUES ('byte-the-bot') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let house_snake = snake(&pool, house_owner, "moment house winner").await;
        let game_id = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let winner_seat = seat(&pool, game_id, house_snake, 1).await;
        let mut seats = vec![winner_seat];
        for index in 0..3 {
            let opponent = user(&pool, 2122290 + index).await;
            let opponent_snake =
                snake(&pool, opponent, &format!("moment house rival {index}")).await;
            seats.push(seat(&pool, game_id, opponent_snake, (index + 2) as i32).await);
        }
        public_ladder(&pool, game_id).await;
        let lengths = [5, 20, 8, 8];
        let specs: Vec<FrameSpec> = seats
            .iter()
            .zip(lengths)
            .enumerate()
            .map(|(seat_index, (seat, body_len))| FrameSpec {
                seat: seat.to_string(),
                body_len,
                death: (seat_index == 1).then(|| {
                    (
                        "snake-collision".to_string(),
                        DEATH_TURN,
                        seats[0].to_string(),
                    )
                }),
            })
            .collect();
        write_frames(&pool, game_id, &build_frames(&specs)).await;

        let registry = [GIANT_SLAYER];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default());
        let rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            game_id,
        )
        .await;
        assert_eq!(rows, 0);
        let notifications: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(notifications, 0, "no house notification noise");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn house_seat_hit_never_earns_for_its_owner(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // The shared-owner gap (PR review round 1): one user holds a
        // house-named seat AND a regular seat in the same game. The
        // regular seat makes the user pending for the tier, and the
        // Giant Slayer hit belongs to the house-named seat — a house
        // participant never earns, so the hit-to-user mapping must drop
        // it (and nothing else lands either: the hit is the only one).
        let shared_owner = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO users (username) VALUES ('moment-shared-owner') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        // House by NAME under the default HouseSnakeConfig
        // ("Bombastic Bob"), owned by a regular user.
        let house_named_snake = snake(&pool, shared_owner, "Bombastic Bob").await;
        let regular_snake = snake(&pool, shared_owner, "moment shared regular").await;
        let game_id = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let winner_seat = seat(&pool, game_id, house_named_snake, 1).await;
        let victim_user = user(&pool, 2122291).await;
        let victim_snake = snake(&pool, victim_user, "moment shared victim").await;
        let victim_seat = seat(&pool, game_id, victim_snake, 2).await;
        let shared_seat = seat(&pool, game_id, regular_snake, 3).await;
        let other_user = user(&pool, 2122292).await;
        let other_snake = snake(&pool, other_user, "moment shared other").await;
        let other_seat = seat(&pool, game_id, other_snake, 4).await;
        public_ladder(&pool, game_id).await;
        let seats = [winner_seat, victim_seat, shared_seat, other_seat];
        let lengths = [5, 20, 8, 8];
        let specs: Vec<FrameSpec> = seats
            .iter()
            .zip(lengths)
            .map(|(seat, body_len)| FrameSpec {
                seat: seat.to_string(),
                body_len,
                death: (*seat == victim_seat).then(|| {
                    (
                        "snake-collision".to_string(),
                        DEATH_TURN,
                        winner_seat.to_string(),
                    )
                }),
            })
            .collect();
        write_frames(&pool, game_id, &build_frames(&specs)).await;

        let registry = [GIANT_SLAYER];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default());
        let rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            game_id,
        )
        .await;
        assert_eq!(rows, 0, "a house-named seat's hit never earns");
        let notifications: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(notifications, 0);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn reruns_and_sweep_do_not_double_award_or_notify(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // Gap 20: base AND hard both hit, so after the first run every
        // pending entry is resolved (hard rows included) — the re-run
        // is fully scored: default stats, no frames, no tx.
        let (game_id, _seats, winner) =
            qualifying_ladder_game(&pool, 2122300, &[1], 5, 25, Some(0)).await;

        let registry = [GIANT_SLAYER];
        let first = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(first.attempts, 2);
        assert_eq!(first.grants, 2);
        let second = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(second, MomentScoreStats::default());
        let swept = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(
            swept,
            MomentScoreStats::default(),
            "the sweep path skips already-scored games too"
        );

        let attempts: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            game_id,
        )
        .await;
        assert_eq!(attempts, 2);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 1);
        let grants: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(grants, 2);
        let events = crate::test_capture::Capture::shared().events("moment_attempt", winner);
        assert_eq!(events.len(), 2, "base + hard fire exactly once each");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_covers_missed_game_within_window(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let registry = [GIANT_SLAYER];

        // A game finished 30 minutes ago, never job-scored.
        let (missed, _seats, missed_owner) =
            qualifying_ladder_game(&pool, 2122310, &[1], 5, 20, Some(30)).await;
        // Outside the 2h window: never touched.
        let (old, _seats, old_owner) =
            qualifying_ladder_game(&pool, 2122320, &[1], 5, 20, Some(180)).await;
        // Already fully scored: contributes nothing new.
        let (scored, _seats, scored_owner) =
            qualifying_ladder_game(&pool, 2122330, &[1], 5, 25, Some(30)).await;
        score_game(
            &pool,
            &registry,
            &[],
            scored,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();

        let stats = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(stats.attempts, 1);
        assert_eq!(stats.clears, 1);
        assert_eq!(stats.grants, 1);

        let missed_clears: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1",
            missed_owner,
        )
        .await;
        assert_eq!(missed_clears, 1, "the sweep awarded the missed game");
        let missed_attempts: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            missed,
        )
        .await;
        assert_eq!(missed_attempts, 1, "the missed game's base attempt row");
        let old_attempts: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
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
        let scored_events =
            crate::test_capture::Capture::shared().events("moment_attempt", scored_owner);
        assert_eq!(
            scored_events.len(),
            2,
            "the pre-scored game fired at finish-time only"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_scoring_does_not_double_notify(pool: PgPool) {
        let (game_id, _seats, winner) =
            qualifying_ladder_game(&pool, 2122340, &[1], 5, 20, Some(0)).await;

        let registry = [GIANT_SLAYER];
        let house_config = house();
        let (a, b) = tokio::join!(
            score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game",
                &house_config,
            ),
            score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game",
                &house_config,
            ),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(
            a.attempts + b.attempts,
            1,
            "ON CONFLICT is the race authority"
        );
        assert_eq!(a.clears + b.clears, 1);
        assert_eq!(a.grants + b.grants, 1);
        let clears: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(clears, 1);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 1);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn errored_check_is_recorded_and_never_retried(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // A corrupt frame (a snake entry without Body): errored attempt
        // rows for EVERY eligible non-house user of the frame-derived
        // tiers, no NthGame rows, and no grant/clear/notification/event.
        let (game_id, seats, _winner) =
            qualifying_ladder_game(&pool, 2122350, &[1, 2], 5, 8, Some(0)).await;
        sqlx::query("UPDATE turns SET frame_data = $2 WHERE game_id = $1 AND turn_number = $3")
            .bind(game_id)
            .bind(serde_json::json!({
                "Turn": DEATH_TURN,
                "Snakes": [{"ID": seats[0].to_string(), "Health": 50}],
            }))
            .bind(DEATH_TURN)
            .execute(&pool)
            .await
            .unwrap();

        let registry = [DOUBLE_KILL];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 4, "one errored row per non-house user");
        assert_eq!(stats.errors, 4);
        assert_eq!(stats.passed, 0);
        assert_eq!(stats.clears, 0);
        assert_eq!(stats.grants, 0);

        let attempts = sqlx::query!(
            "SELECT tier, passed, cleared_turn, error FROM moment_attempts WHERE game_id = $1",
            game_id,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(attempts.len(), 4);
        for attempt in &attempts {
            assert_eq!(attempt.tier, "base");
            assert!(!attempt.passed);
            assert_eq!(attempt.cleared_turn, None);
            let error = attempt.error.as_deref().unwrap();
            assert!(
                error.contains("frame 30") && error.contains("no Body"),
                "error should name the frame and field: {error}"
            );
        }

        let clear_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moment_clears")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(clear_rows, 0, "errored checks award nothing: moment_clears");
        let grant_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM customization_grants")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            grant_rows, 0,
            "errored checks award nothing: customization_grants"
        );
        let notification_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            notification_rows, 0,
            "errored checks award nothing: notifications"
        );
        let events: Vec<_> =
            crate::test_capture::Capture::shared().events("moment_attempt", _winner);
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
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(again, MomentScoreStats::default());
        let swept = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(swept, MomentScoreStats::default());
        let rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            game_id,
        )
        .await;
        assert_eq!(rows, 4, "no new attempt rows from rerun or sweep");

        // A finished game with ZERO turns rows: "no frames" errored
        // attempts (deterministic, honest, retryable-but-hopeless).
        let empty = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let empty_owner = user(&pool, 2122360).await;
        let empty_snake = snake(&pool, empty_owner, "moment frameless").await;
        seat(&pool, empty, empty_snake, 1).await;
        let empty_rival = user(&pool, 2122361).await;
        let empty_rival_snake = snake(&pool, empty_rival, "moment frameless rival").await;
        seat(&pool, empty, empty_rival_snake, 2).await;
        public_ladder(&pool, empty).await;
        let stats = score_game(
            &pool,
            &registry,
            &[],
            empty,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.errors, 2);
        let errors: Vec<String> =
            sqlx::query_scalar("SELECT error FROM moment_attempts WHERE game_id = $1")
                .bind(empty)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(errors.iter().all(|error| error == "no frames"));
    }
    #[sqlx::test(migrations = "../migrations")]
    async fn errored_moments_do_not_block_other_awards(pool: PgPool) {
        crate::test_capture::Capture::shared();
        // The award job runs achievements and moments in SEPARATE
        // transactions: a poisoned moment scoring records errors and
        // leaves the achievement earns, grants, and notifications
        // standing.
        let (game_id, seats, winner) =
            qualifying_ladder_game(&pool, 2122370, &[1, 2], 5, 8, Some(0)).await;
        sqlx::query("UPDATE turns SET frame_data = $2 WHERE game_id = $1 AND turn_number = $3")
            .bind(game_id)
            .bind(serde_json::json!({
                "Turn": DEATH_TURN,
                "Snakes": [{"ID": seats[0].to_string(), "Health": 50}],
            }))
            .bind(DEATH_TURN)
            .execute(&pool)
            .await
            .unwrap();

        crate::customizations::achievements::award_for_game(
            &pool,
            game_id,
            "https://arena.example",
            crate::customizations::achievements::def_release,
        )
        .await
        .unwrap();
        let registry = [DOUBLE_KILL];
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.errors, 4, "the moment side records its errors");

        // The achievement side of the DB stands.
        let earns: Vec<String> =
            sqlx::query_scalar("SELECT achievement FROM achievement_earns WHERE user_id = $1")
                .bind(winner)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            earns.contains(&"first_win".to_string()),
            "achievement earns: {earns:?}"
        );
        let achievement_grants: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1 AND source = 'achievement'",
        )
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(achievement_grants >= 1);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn admin_retry_rescores_after_fix(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (game_id, seats, winner) =
            qualifying_ladder_game(&pool, 2122380, &[1, 2], 5, 8, Some(0)).await;
        let original_frame: serde_json::Value = sqlx::query_scalar(
            "SELECT frame_data FROM turns WHERE game_id = $1 AND turn_number = $2",
        )
        .bind(game_id)
        .bind(DEATH_TURN)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE turns SET frame_data = $2 WHERE game_id = $1 AND turn_number = $3")
            .bind(game_id)
            .bind(serde_json::json!({
                "Turn": DEATH_TURN,
                "Snakes": [{"ID": seats[0].to_string(), "Health": 50}],
            }))
            .bind(DEATH_TURN)
            .execute(&pool)
            .await
            .unwrap();

        let registry = [DOUBLE_KILL];
        let errored = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(errored.errors, 4);
        let base_attempt_id: Uuid = sqlx::query_scalar(
            "SELECT moment_attempt_id FROM moment_attempts WHERE game_id = $1 AND tier = 'base' AND user_id = $2",
        )
        .bind(game_id)
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();

        // Restore the frame, then retry the winner's errored attempt.
        sqlx::query("UPDATE turns SET frame_data = $2 WHERE game_id = $1 AND turn_number = $3")
            .bind(game_id)
            .bind(original_frame)
            .bind(DEATH_TURN)
            .execute(&pool)
            .await
            .unwrap();
        let stats = retry_moment_attempt(
            &pool,
            &registry,
            &[],
            base_attempt_id,
            "https://arena.example",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats.attempts, 1,
            "only the retried (moment, tier, user) re-scores"
        );
        assert_eq!(stats.passed, 1);
        assert_eq!(stats.clears, 1);
        assert_eq!(stats.grants, 1);

        // The old errored row is gone; a new passed attempt exists for
        // the retried user; the OTHER users' errored rows stay.
        let rows = sqlx::query!(
            "SELECT user_id, passed, cleared_turn, error FROM moment_attempts \
             WHERE game_id = $1 AND tier = 'base'",
            game_id,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 4);
        let retried = rows.iter().find(|row| row.user_id == winner).unwrap();
        assert!(retried.passed);
        assert_eq!(retried.cleared_turn, Some(DEATH_TURN));
        assert_eq!(retried.error, None);
        assert!(
            rows.iter().filter(|row| !row.passed).count() == 3,
            "the other users' errored rows are untouched"
        );
        let clear: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(clear, 1);
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 1);

        // The retried pass emits its event with via = "retry"; the
        // errored attempt never emitted one.
        let events = crate::test_capture::Capture::shared().events("moment_attempt", winner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["slug"], "double_kill");
        assert_eq!(events[0]["tier"], "base");
        assert_eq!(events[0]["passed"], "true");
        assert_eq!(events[0]["via"], "retry");

        // A retried CLEANLY-PASSED attempt is refused and left
        // untouched. The successful retry DELETED the errored row and
        // inserted a new passed one — refusal needs the new row's id.
        let retried_passed_id: Uuid = sqlx::query_scalar(
            "SELECT moment_attempt_id FROM moment_attempts \
             WHERE game_id = $1 AND tier = 'base' AND user_id = $2",
        )
        .bind(game_id)
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();
        let refused = retry_moment_attempt(
            &pool,
            &registry,
            &[],
            retried_passed_id,
            "https://arena.example",
            &house(),
        )
        .await;
        let message = format!("{}", refused.unwrap_err());
        assert!(
            message.contains("only errored attempts can be retried"),
            "{message}"
        );
        let untouched: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE moment_attempt_id = $1",
            retried_passed_id,
        )
        .await;
        assert_eq!(untouched, 1);

        // An unknown attempt id errors.
        let unknown = retry_moment_attempt(
            &pool,
            &registry,
            &[],
            Uuid::new_v4(),
            "https://arena.example",
            &house(),
        )
        .await;
        let message = format!("{}", unknown.unwrap_err());
        assert!(message.contains("not found"), "{message}");
    }

    /// Lifecycle pin (DEV-2122): a failed retry must not erase the
    /// record it was retrying. The delete and the re-score share ONE
    /// transaction — here the re-score fails mid-transaction (the
    /// moment_clears table is gone), so the delete rolls back and the
    /// errored attempt stays recorded. For a 3h-old game nothing ever
    /// re-scores it, and /admin/moments no longer lists a retryable
    /// path once the row is gone.
    #[sqlx::test(migrations = "../migrations")]
    async fn failed_retry_keeps_errored_attempt_for_out_of_window_game(pool: PgPool) {
        let (game_id, seats, winner) =
            qualifying_ladder_game(&pool, 2122390, &[1, 2], 5, 8, Some(180)).await;
        let original_frame: serde_json::Value = sqlx::query_scalar(
            "SELECT frame_data FROM turns WHERE game_id = $1 AND turn_number = $2",
        )
        .bind(game_id)
        .bind(DEATH_TURN)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE turns SET frame_data = $2 WHERE game_id = $1 AND turn_number = $3")
            .bind(game_id)
            .bind(serde_json::json!({
                "Turn": DEATH_TURN,
                "Snakes": [{"ID": seats[0].to_string(), "Health": 50}],
            }))
            .bind(DEATH_TURN)
            .execute(&pool)
            .await
            .unwrap();
        let registry = [DOUBLE_KILL];
        let errored = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(errored.errors, 4);
        // Retry the WINNER's errored row: an unpinned `LIMIT 1` picks
        // an arbitrary one of the four errored rows (user UUIDs are
        // random, so the first in scan order is a per-run coin toss),
        // and only the winner's re-score passes and reaches the clear
        // insert — any other user's row makes the retry a no-op Ok.
        let base_attempt_id: Uuid = sqlx::query_scalar(
            "SELECT moment_attempt_id FROM moment_attempts \
             WHERE game_id = $1 AND tier = 'base' AND user_id = $2 LIMIT 1",
        )
        .bind(game_id)
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();

        // The re-score must reach the clear insert to fail INSIDE the
        // transaction (after the delete): restore the frame so the
        // winner's check passes, then drop the clears table.
        sqlx::query("UPDATE turns SET frame_data = $2 WHERE game_id = $1 AND turn_number = $3")
            .bind(game_id)
            .bind(original_frame)
            .bind(DEATH_TURN)
            .execute(&pool)
            .await
            .unwrap();
        // CASCADE: the clips FK (DEV-2867) depends on this table — the
        // drop's dependents are incidental to what this test probes.
        sqlx::query("DROP TABLE moment_clears CASCADE")
            .execute(&pool)
            .await
            .unwrap();
        let retried = retry_moment_attempt(
            &pool,
            &registry,
            &[],
            base_attempt_id,
            "https://arena.example",
            &house(),
        )
        .await;
        assert!(
            retried.is_err(),
            "the re-score fails without the clears table"
        );

        // The sweep cannot recover a 3h-old game.
        let _ =
            sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house()).await;

        let remaining: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE moment_attempt_id = $1",
            base_attempt_id,
        )
        .await;
        assert_eq!(
            remaining, 1,
            "a failed admin retry must leave the errored attempt recorded (and retryable)"
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn moment_source_grants_never_create_achievement_earns(pool: PgPool) {
        let (game_id, _seats, owner) =
            qualifying_ladder_game(&pool, 2122400, &[1], 5, 20, Some(0)).await;

        let balance_before = crate::customizations::token_balance(&pool, owner)
            .await
            .unwrap();
        let registry = [GIANT_SLAYER];
        score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();

        // Turtle is Slow and Steady's exact item, but the grant source
        // is 'moment' — legal overlap, invisible to earn inference.
        let grant = sqlx::query!(
            "SELECT source FROM customization_grants WHERE user_id = $1 AND slug = 'turtle'",
            owner,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(grant.source, "moment");
        let balance_after = crate::customizations::token_balance(&pool, owner)
            .await
            .unwrap();
        assert_eq!(
            balance_after, balance_before,
            "moment rewards never touch the token balance"
        );

        crate::customizations::achievements::backfill_earns_from_grants(
            &pool,
            crate::customizations::achievements::def_release,
        )
        .await
        .unwrap();
        let earns: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM achievement_earns WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(earns, 0, "no achievement_earns fabricated for the owner");

        // Control: the same turtle slug granted with source =
        // 'achievement' DOES fabricate the earn — the source, not the
        // slug, does the separating.
        let control = user(&pool, 2122410).await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) \
             VALUES ($1, 'head', 'turtle', 'achievement')",
        )
        .bind(control)
        .execute(&pool)
        .await
        .unwrap();
        crate::customizations::achievements::backfill_earns_from_grants(
            &pool,
            crate::customizations::achievements::def_release,
        )
        .await
        .unwrap();
        let control_earn: Option<String> =
            sqlx::query_scalar("SELECT achievement FROM achievement_earns WHERE user_id = $1")
                .bind(control)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(control_earn.as_deref(), Some("slow_and_steady"));
    }

    // --- DEV-2119: scheduled release gates ----------------------------------

    #[sqlx::test(migrations = "../migrations")]
    async fn pre_release_game_never_earns_even_after_finishing(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (game_id, _seats, winner) =
            qualifying_ladder_game(&pool, 2122420, &[1], 5, 20, Some(0)).await;
        // Started 2 hours ago — before every release below; finished
        // now (a game that straddles the release).
        sqlx::query("UPDATE games SET created_at = NOW() - INTERVAL '2 hours' WHERE game_id = $1")
            .bind(game_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut registry = [GIANT_SLAYER];
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() + chrono::Duration::hours(1));
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default());
        for sql in [
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1",
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
        ] {
            assert_eq!(count(&pool, sql, winner).await, 0, "{sql}");
        }
        assert!(
            crate::test_capture::Capture::shared()
                .events("moment_attempt", winner)
                .is_empty()
        );

        // Release passing does not resurrect old games: the release is
        // now in the past but still AFTER the game started.
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1));
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
                game_id
            )
            .await,
            0
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn post_release_game_earns_and_notifies(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let (game_id, _seats, winner) =
            qualifying_ladder_game(&pool, 2122430, &[1], 5, 20, Some(0)).await;
        // Started 30 minutes ago — after the release below.
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '30 minutes' WHERE game_id = $1",
        )
        .bind(game_id)
        .execute(&pool)
        .await
        .unwrap();

        let mut registry = [GIANT_SLAYER];
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1));
        let stats = score_game(
            &pool,
            &registry,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats.attempts, 1,
            "the base tier attempts (the hard tier clean-fails)"
        );
        assert_eq!(stats.passed, 1);
        assert_eq!(stats.clears, 1);
        assert_eq!(stats.grants, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                winner
            )
            .await,
            1
        );
        assert_eq!(
            crate::test_capture::Capture::shared()
                .events("moment_attempt", winner)
                .len(),
            1
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_and_retry_respect_the_gate(pool: PgPool) {
        crate::test_capture::Capture::shared();
        let registry = [GIANT_SLAYER];
        // Straddle: one game started before the release, one after.
        let (early, _seats, early_owner) =
            qualifying_ladder_game(&pool, 2122440, &[1], 5, 20, Some(0)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '90 minutes' WHERE game_id = $1",
        )
        .bind(early)
        .execute(&pool)
        .await
        .unwrap();
        let (late, _seats, late_owner) =
            qualifying_ladder_game(&pool, 2122450, &[1], 5, 20, Some(0)).await;
        sqlx::query(
            "UPDATE games SET created_at = NOW() - INTERVAL '30 minutes' WHERE game_id = $1",
        )
        .bind(late)
        .execute(&pool)
        .await
        .unwrap();

        let mut registry = registry;
        registry[0].release =
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1));
        let swept = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        assert_eq!(swept.attempts, 1, "only the late game scores");
        assert_eq!(swept.grants, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
                early
            )
            .await,
            0,
            "the sweep records nothing for a pre-release-started game"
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
        let early_snake: Uuid = sqlx::query_scalar(
            "SELECT COALESCE(gb.battlesnake_id, le.battlesnake_id) FROM game_battlesnakes gb \
             LEFT JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id \
             WHERE gb.game_id = $1 AND gb.placement = 1",
        )
        .bind(early)
        .fetch_one(&pool)
        .await
        .unwrap();
        let errored_id: Uuid = sqlx::query_scalar(
            "INSERT INTO moment_attempts \
             (game_id, moment, tier, user_id, battlesnake_id, passed, error, evaluated_at) \
             VALUES ($1, 'giant_slayer', 'base', $2, $3, FALSE, 'manufactured', NOW()) \
             RETURNING moment_attempt_id",
        )
        .bind(early)
        .bind(early_owner)
        .bind(early_snake)
        .fetch_one(&pool)
        .await
        .unwrap();
        let stats = retry_moment_attempt(
            &pool,
            &registry,
            &[],
            errored_id,
            "https://arena.example",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
                early
            )
            .await,
            0,
            "the errored row is gone and no replacement row exists"
        );
    }
    // --- Load checks (DEV-2122 success criteria) ----------------------------

    /// Volume leg: ~200 finished public-ladder 4-snake games with ~40
    /// turns of frames each, three moments × 2 tiers. Every game's
    /// winner double-kills (base hit), the Giant Slayer gap is 3 (clean
    /// fail), and one opponent survives (no sweep) — so the expected
    /// rows are exactly 200 base attempts plus the NthGame hard rows
    /// the count reaches (the regular player's third game). The sweep
    /// must complete inside a generous sanity bound (>2 games/s ≫ the
    /// 0.058 games/s of 5,000/day).
    #[sqlx::test(migrations = "../migrations")]
    async fn sweep_load_check_at_ladder_volume(pool: PgPool) {
        let registry = [GIANT_SLAYER, DOUBLE_KILL, CLEAN_SWEEP];
        let regular = user(&pool, 2122700).await;
        let mut game_ids = Vec::new();
        for index in 0..200i64 {
            let game_id = game(
                &pool,
                "11x11",
                GameType::Standard.as_str(),
                "finished",
                Some(30),
            )
            .await;
            let number = if index < 3 {
                2122710 + index * 10
            } else {
                2122800 + index * 10
            };
            let mut seats = Vec::new();
            for seat_index in 0..4i64 {
                let owner = if index < 3 && seat_index == 0 {
                    regular
                } else {
                    user(&pool, number + seat_index).await
                };
                let snake_id =
                    snake(&pool, owner, &format!("volume snake {index}-{seat_index}")).await;
                seats.push(seat(&pool, game_id, snake_id, (seat_index + 1) as i32).await);
            }
            public_ladder(&pool, game_id).await;
            let lengths = [5usize, 8, 8, 8];
            let specs: Vec<FrameSpec> = seats
                .iter()
                .zip(lengths)
                .enumerate()
                .map(|(seat_index, (seat, body_len))| FrameSpec {
                    seat: seat.to_string(),
                    body_len,
                    death: (seat_index == 1 || seat_index == 2).then(|| {
                        (
                            "snake-collision".to_string(),
                            DEATH_TURN,
                            seats[0].to_string(),
                        )
                    }),
                })
                .collect();
            write_frames(&pool, game_id, &build_frames(&specs)).await;
            game_ids.push(game_id);
        }
        // The job path scored the regular player's first two games
        // (separate transactions; count 2 < n = 3 — the hard tier can
        // not pass in either).
        for &game_id in &game_ids[..2] {
            score_game(
                &pool,
                &registry,
                &[],
                game_id,
                "https://arena.example",
                "game",
                &house(),
            )
            .await
            .unwrap();
        }
        // One Play-import stub (engine_game_id set, finished 30 minutes
        // ago): the load-bearing engine_game_id IS NULL filter must
        // skip it — the row count asserts it.
        let (stub, _seats, _users) = seeded_game(&pool, 2122590, &[1, 2], 5, 8, Some(30)).await;
        public_ladder(&pool, stub).await;
        sqlx::query("UPDATE games SET engine_game_id = 'legacy-volume-stub' WHERE game_id = $1")
            .bind(stub)
            .execute(&pool)
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let stats = sweep_recent_moments(&pool, &registry, &[], "https://arena.example", &house())
            .await
            .unwrap();
        let elapsed = started.elapsed();
        tracing::info!(
            games = 200,
            seconds = elapsed.as_secs_f64(),
            games_per_second = 200.0 / elapsed.as_secs_f64(),
            "Moment sweep load check"
        );
        assert!(
            elapsed.as_secs_f64() < 90.0,
            "200 games took {elapsed:?} — CI variance cannot flake at this bound, a real regression (frames inside a transaction, connection holding) blows far past it"
        );

        // The expected total rows: one double_kill base attempt per
        // game (200) plus the regular player's healed hard row on game
        // 3 (count 3 — the candidate path is part of the measured
        // time). The stub contributes none.
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moment_attempts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(total, 201, "200 base + 1 healed hard");
        let stub_rows: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            stub,
        )
        .await;
        assert_eq!(stub_rows, 0, "import stubs are skipped by the sweep");
        // The sweep's own counts: 198 base (200 minus the 2
        // pre-scored) + 1 hard.
        assert_eq!(stats.attempts, 199);
    }

    /// Interference leg: a 5-connection pool (prod parity,
    /// ARENA_PG_MAX_CONNECTIONS default) under an UNBOUNDED burst of
    /// 24 concurrent scorings — deliberately worse than prod's
    /// PerProcess(2) claim-time cap, so the test proves the two-phase
    /// design (reads and parsing hold no transaction), not the cap.
    /// The row-count assertion is primary; the probe bound is a
    /// generous order-of-magnitude margin.
    #[sqlx::test(migrations = "../migrations")]
    async fn scoring_burst_keeps_pool_responsive(pool: PgPool) {
        let mut game_ids = Vec::new();
        // ~6 qualifying (double-kill) and ~18 clean-fail games —
        // deliberately richer in hits than prod rarity (0.13–5.5% of
        // games) so both the conditional-tx path and the no-tx path
        // run at volume.
        for index in 0..24i64 {
            let victims: &[usize] = if index < 6 { &[1, 2] } else { &[1] };
            let (game_id, _seats, _users) =
                seeded_game(&pool, 2125500 + index * 10, victims, 5, 8, Some(0)).await;
            game_ids.push(game_id);
        }

        let small = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .unwrap();

        let mut tasks = tokio::task::JoinSet::new();
        for &game_id in &game_ids {
            let pool_for_task = small.clone();
            tasks.spawn(async move {
                let registry = [DOUBLE_KILL];
                score_game(
                    &pool_for_task,
                    &registry,
                    &[],
                    game_id,
                    "https://arena.example",
                    "game",
                    &house(),
                )
                .await
                .unwrap()
            });
        }

        // Probe loop: acquire + a trivial indexed query, contending
        // with the burst for the same 5 connections.
        let mut latencies = Vec::new();
        for _ in 0..20 {
            let probe_start = std::time::Instant::now();
            let mut connection = small.acquire().await.unwrap();
            let _: Option<Uuid> =
                sqlx::query_scalar("SELECT game_id FROM games WHERE game_id = $1")
                    .bind(game_ids[0])
                    .fetch_optional(&mut *connection)
                    .await
                    .unwrap();
            drop(connection);
            latencies.push(probe_start.elapsed());
        }

        let mut scored = 0;
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
            scored += 1;
        }
        assert_eq!(scored, 24, "every scoring completed");

        // (a) Primary, deterministic: one base attempt per qualifying
        // game (distinct winners, so the NthGame count stays 1 — no
        // hard rows).
        let base_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM moment_attempts WHERE tier = 'base'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(base_rows, 6);

        // (b) Every probe completed inside the bound (the healthy path
        // is sub-second even at full saturation).
        assert!(
            latencies.iter().all(|latency| latency.as_secs_f64() < 10.0),
            "probe latencies: {latencies:?}"
        );
        latencies.sort();
        let p95 = latencies[(latencies.len() * 95 / 100).clamp(0, latencies.len() - 1)];
        tracing::info!(p95_ms = p95.as_millis() as u64, "Moment burst probe p95");
    }

    /// Mechanism leg: the award job's claim-time concurrency cap. cja
    /// enforces CONCURRENCY at claim — the structural guarantee that a
    /// matchmaker-round burst of award jobs leaves matchmaking, rating,
    /// and web their pool capacity (the structural no-delay argument is
    /// pinned by the existing game_runner post-commit job tests).
    #[test]
    fn award_job_concurrency_is_bounded() {
        use cja::jobs::{Concurrency, Job as _};
        match crate::jobs::AwardAchievementsForGameJob::CONCURRENCY {
            Concurrency::PerProcess(limit) => {
                assert!(limit.get() >= 1, "the cap must be nonzero");
                assert!(
                    limit.get() <= 4,
                    "a matchmaker-round burst must leave pool capacity, got {}",
                    limit.get()
                );
            }
            _ => panic!("AwardAchievementsForGameJob must declare PerProcess concurrency"),
        }
    }

    // --- Real-capture parser fixture ---------------------------------------

    /// Raw `turns.frame_data` captured read-only from prod ladder game
    /// 577e3a96-e461-412b-a84f-bf8e26f1a70c (turns 0, 1, 51, 52, 53):
    /// turn-0 spawn statuses (StatusCode 0 for every snake, never a
    /// fault), a genuine timeout death at turn 52 whose recorded cause
    /// says "snake-collision" (the label lies on fallback moves —
    /// StatusCode 0 + "A response was not received before the timeout"),
    /// and the death repeating with StatusCode 0 in later frames
    /// (post-death: no move requested). NOT captured from
    /// GET /api/games/{id}/frames: normalize_public_frame fills missing
    /// StatusCode with 0 and rewrites Latency, so a normalized fixture
    /// would never exercise the loader's null-tolerance branches.
    /// The Name/Author fields inside the frames belong to the captured
    /// game; the test roster uses synthetic identities — the loader
    /// reads neither field.
    const REAL_CAPTURE_FRAMES: &str = r##"{"frame_data": {"Food": [{"X": 10, "Y": 2}, {"X": 2, "Y": 10}, {"X": 2, "Y": 0}, {"X": 10, "Y": 8}, {"X": 5, "Y": 5}], "Turn": 0, "Snakes": [{"ID": "4111abc8-4139-4757-9445-60bacdc6162a", "URL": "", "Body": [{"X": 9, "Y": 1}, {"X": 9, "Y": 1}, {"X": 9, "Y": 1}], "Name": "lyk", "Color": "#7b2ff7", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "helen521653", "Health": 100, "Latency": "0", "HeadType": "evil", "ProxyURL": "", "TailType": "bolt", "APIVersion": "1", "StatusCode": 0, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "62b09fb7-b7b8-4c38-9b95-03b35ed6d0e4", "URL": "", "Body": [{"X": 1, "Y": 9}, {"X": 1, "Y": 9}, {"X": 1, "Y": 9}], "Name": "Snakes on a Control Plane", "Color": "#fff200", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "wiggels", "Health": 100, "Latency": "0", "HeadType": "sand-worm", "ProxyURL": "", "TailType": "replit-notmark", "APIVersion": "1", "StatusCode": 0, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "99200c91-ed7b-4568-8c12-919d12c4a5d3", "URL": "", "Body": [{"X": 1, "Y": 1}, {"X": 1, "Y": 1}, {"X": 1, "Y": 1}], "Name": "Typhon", "Color": "#8a0303", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "n0nuser", "Health": 100, "Latency": "0", "HeadType": "lantern-fish", "ProxyURL": "", "TailType": "cosmic-horror", "APIVersion": "1", "StatusCode": 0, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "a19d486e-978e-4a21-97ac-5ef3d5f9fc63", "URL": "", "Body": [{"X": 9, "Y": 9}, {"X": 9, "Y": 9}, {"X": 9, "Y": 9}], "Name": "manhart", "Color": "#215c44", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "OverLordic", "Health": 100, "Latency": "0", "HeadType": "default", "ProxyURL": "", "TailType": "default", "APIVersion": "1", "StatusCode": 0, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}], "Hazards": [], "GameState": {}, "PointState": []}, "turn_number": 0}
{"frame_data": {"Food": [{"X": 10, "Y": 2}, {"X": 2, "Y": 10}, {"X": 2, "Y": 0}, {"X": 10, "Y": 8}, {"X": 5, "Y": 5}, {"X": 5, "Y": 3}], "Turn": 1, "Snakes": [{"ID": "4111abc8-4139-4757-9445-60bacdc6162a", "URL": "", "Body": [{"X": 8, "Y": 1}, {"X": 9, "Y": 1}, {"X": 9, "Y": 1}], "Name": "lyk", "Color": "#7b2ff7", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "helen521653", "Health": 99, "Latency": "351", "HeadType": "evil", "ProxyURL": "", "TailType": "bolt", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "62b09fb7-b7b8-4c38-9b95-03b35ed6d0e4", "URL": "", "Body": [{"X": 2, "Y": 9}, {"X": 1, "Y": 9}, {"X": 1, "Y": 9}], "Name": "Snakes on a Control Plane", "Color": "#fff200", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "wiggels", "Health": 99, "Latency": "6", "HeadType": "sand-worm", "ProxyURL": "", "TailType": "replit-notmark", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "99200c91-ed7b-4568-8c12-919d12c4a5d3", "URL": "", "Body": [{"X": 1, "Y": 0}, {"X": 1, "Y": 1}, {"X": 1, "Y": 1}], "Name": "Typhon", "Color": "#8a0303", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "n0nuser", "Health": 99, "Latency": "391", "HeadType": "lantern-fish", "ProxyURL": "", "TailType": "cosmic-horror", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "a19d486e-978e-4a21-97ac-5ef3d5f9fc63", "URL": "", "Body": [{"X": 9, "Y": 8}, {"X": 9, "Y": 9}, {"X": 9, "Y": 9}], "Name": "manhart", "Color": "#215c44", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "OverLordic", "Health": 99, "Latency": "110", "HeadType": "default", "ProxyURL": "", "TailType": "default", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}], "Hazards": [], "GameState": {}, "PointState": []}, "turn_number": 1}
{"frame_data": {"Food": [{"X": 6, "Y": 10}, {"X": 9, "Y": 0}], "Turn": 51, "Snakes": [{"ID": "4111abc8-4139-4757-9445-60bacdc6162a", "URL": "", "Body": [{"X": 4, "Y": 3}, {"X": 4, "Y": 4}, {"X": 5, "Y": 4}, {"X": 6, "Y": 4}, {"X": 7, "Y": 4}, {"X": 8, "Y": 4}, {"X": 8, "Y": 3}, {"X": 8, "Y": 2}], "Name": "lyk", "Color": "#7b2ff7", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "helen521653", "Health": 91, "Latency": "397", "HeadType": "evil", "ProxyURL": "", "TailType": "bolt", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "62b09fb7-b7b8-4c38-9b95-03b35ed6d0e4", "URL": "", "Body": [{"X": 6, "Y": 7}, {"X": 5, "Y": 7}, {"X": 5, "Y": 8}, {"X": 4, "Y": 8}], "Name": "Snakes on a Control Plane", "Color": "#fff200", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "wiggels", "Health": 51, "Latency": "6", "HeadType": "sand-worm", "ProxyURL": "", "TailType": "replit-notmark", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "99200c91-ed7b-4568-8c12-919d12c4a5d3", "URL": "", "Body": [{"X": 5, "Y": 0}, {"X": 4, "Y": 0}, {"X": 4, "Y": 1}, {"X": 4, "Y": 2}, {"X": 3, "Y": 2}, {"X": 3, "Y": 1}], "Name": "Typhon", "Color": "#8a0303", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "n0nuser", "Health": 94, "Latency": "355", "HeadType": "lantern-fish", "ProxyURL": "", "TailType": "cosmic-horror", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "a19d486e-978e-4a21-97ac-5ef3d5f9fc63", "URL": "", "Body": [{"X": 7, "Y": 6}, {"X": 6, "Y": 6}, {"X": 5, "Y": 6}], "Name": "manhart", "Color": "#215c44", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "OverLordic", "Health": 49, "Latency": "97", "HeadType": "default", "ProxyURL": "", "TailType": "default", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}], "Hazards": [{"X": 0, "Y": 0}, {"X": 0, "Y": 1}, {"X": 0, "Y": 2}, {"X": 0, "Y": 3}, {"X": 0, "Y": 4}, {"X": 0, "Y": 5}, {"X": 0, "Y": 6}, {"X": 0, "Y": 7}, {"X": 0, "Y": 8}, {"X": 0, "Y": 9}, {"X": 0, "Y": 10}, {"X": 1, "Y": 10}, {"X": 2, "Y": 10}, {"X": 3, "Y": 10}, {"X": 4, "Y": 10}, {"X": 5, "Y": 10}, {"X": 6, "Y": 10}, {"X": 7, "Y": 10}, {"X": 8, "Y": 10}, {"X": 9, "Y": 10}, {"X": 10, "Y": 10}], "GameState": {}, "PointState": []}, "turn_number": 51}
{"frame_data": {"Food": [{"X": 6, "Y": 10}, {"X": 9, "Y": 0}, {"X": 0, "Y": 4}], "Turn": 52, "Snakes": [{"ID": "4111abc8-4139-4757-9445-60bacdc6162a", "URL": "", "Body": [{"X": 4, "Y": 2}, {"X": 4, "Y": 3}, {"X": 4, "Y": 4}, {"X": 5, "Y": 4}, {"X": 6, "Y": 4}, {"X": 7, "Y": 4}, {"X": 8, "Y": 4}, {"X": 8, "Y": 3}], "Name": "lyk", "Color": "#7b2ff7", "Death": {"Turn": 52, "Cause": "snake-collision", "EliminatedBy": "99200c91-ed7b-4568-8c12-919d12c4a5d3"}, "Error": "A response was not received before the timeout", "IsBot": false, "Shout": "", "Squad": "", "Author": "helen521653", "Health": 90, "Latency": "500", "HeadType": "evil", "ProxyURL": "", "TailType": "bolt", "APIVersion": "1", "StatusCode": 0, "EliminatedBy": "99200c91-ed7b-4568-8c12-919d12c4a5d3", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": "snake-collision"}, {"ID": "62b09fb7-b7b8-4c38-9b95-03b35ed6d0e4", "URL": "", "Body": [{"X": 7, "Y": 7}, {"X": 6, "Y": 7}, {"X": 5, "Y": 7}, {"X": 5, "Y": 8}], "Name": "Snakes on a Control Plane", "Color": "#fff200", "Death": null, "Error": "", "IsBot": false, "Shout": "Don't giv'em the stick", "Squad": "", "Author": "wiggels", "Health": 50, "Latency": "6", "HeadType": "sand-worm", "ProxyURL": "", "TailType": "replit-notmark", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "99200c91-ed7b-4568-8c12-919d12c4a5d3", "URL": "", "Body": [{"X": 6, "Y": 0}, {"X": 5, "Y": 0}, {"X": 4, "Y": 0}, {"X": 4, "Y": 1}, {"X": 4, "Y": 2}, {"X": 3, "Y": 2}], "Name": "Typhon", "Color": "#8a0303", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "n0nuser", "Health": 93, "Latency": "360", "HeadType": "lantern-fish", "ProxyURL": "", "TailType": "cosmic-horror", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "a19d486e-978e-4a21-97ac-5ef3d5f9fc63", "URL": "", "Body": [{"X": 7, "Y": 5}, {"X": 7, "Y": 6}, {"X": 6, "Y": 6}], "Name": "manhart", "Color": "#215c44", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "OverLordic", "Health": 48, "Latency": "57", "HeadType": "default", "ProxyURL": "", "TailType": "default", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}], "Hazards": [{"X": 0, "Y": 0}, {"X": 0, "Y": 1}, {"X": 0, "Y": 2}, {"X": 0, "Y": 3}, {"X": 0, "Y": 4}, {"X": 0, "Y": 5}, {"X": 0, "Y": 6}, {"X": 0, "Y": 7}, {"X": 0, "Y": 8}, {"X": 0, "Y": 9}, {"X": 0, "Y": 10}, {"X": 1, "Y": 10}, {"X": 2, "Y": 10}, {"X": 3, "Y": 10}, {"X": 4, "Y": 10}, {"X": 5, "Y": 10}, {"X": 6, "Y": 10}, {"X": 7, "Y": 10}, {"X": 8, "Y": 10}, {"X": 9, "Y": 10}, {"X": 10, "Y": 10}], "GameState": {}, "PointState": []}, "turn_number": 52}
{"frame_data": {"Food": [{"X": 6, "Y": 10}, {"X": 9, "Y": 0}, {"X": 0, "Y": 4}, {"X": 1, "Y": 2}], "Turn": 53, "Snakes": [{"ID": "4111abc8-4139-4757-9445-60bacdc6162a", "URL": "", "Body": [{"X": 4, "Y": 2}, {"X": 4, "Y": 3}, {"X": 4, "Y": 4}, {"X": 5, "Y": 4}, {"X": 6, "Y": 4}, {"X": 7, "Y": 4}, {"X": 8, "Y": 4}, {"X": 8, "Y": 3}], "Name": "lyk", "Color": "#7b2ff7", "Death": {"Turn": 52, "Cause": "snake-collision", "EliminatedBy": "99200c91-ed7b-4568-8c12-919d12c4a5d3"}, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "helen521653", "Health": 90, "Latency": "0", "HeadType": "evil", "ProxyURL": "", "TailType": "bolt", "APIVersion": "1", "StatusCode": 0, "EliminatedBy": "99200c91-ed7b-4568-8c12-919d12c4a5d3", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": "snake-collision"}, {"ID": "62b09fb7-b7b8-4c38-9b95-03b35ed6d0e4", "URL": "", "Body": [{"X": 7, "Y": 8}, {"X": 7, "Y": 7}, {"X": 6, "Y": 7}, {"X": 5, "Y": 7}], "Name": "Snakes on a Control Plane", "Color": "#fff200", "Death": null, "Error": "", "IsBot": false, "Shout": "Look at all your different colored hats", "Squad": "", "Author": "wiggels", "Health": 49, "Latency": "5", "HeadType": "sand-worm", "ProxyURL": "", "TailType": "replit-notmark", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "99200c91-ed7b-4568-8c12-919d12c4a5d3", "URL": "", "Body": [{"X": 7, "Y": 0}, {"X": 6, "Y": 0}, {"X": 5, "Y": 0}, {"X": 4, "Y": 0}, {"X": 4, "Y": 1}, {"X": 4, "Y": 2}], "Name": "Typhon", "Color": "#8a0303", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "n0nuser", "Health": 92, "Latency": "327", "HeadType": "lantern-fish", "ProxyURL": "", "TailType": "cosmic-horror", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}, {"ID": "a19d486e-978e-4a21-97ac-5ef3d5f9fc63", "URL": "", "Body": [{"X": 6, "Y": 5}, {"X": 7, "Y": 5}, {"X": 7, "Y": 6}], "Name": "manhart", "Color": "#215c44", "Death": null, "Error": "", "IsBot": false, "Shout": "", "Squad": "", "Author": "OverLordic", "Health": 47, "Latency": "57", "HeadType": "default", "ProxyURL": "", "TailType": "default", "APIVersion": "1", "StatusCode": 200, "EliminatedBy": "", "TimingMicros": {}, "IsEnvironment": false, "EliminatedCause": ""}], "Hazards": [{"X": 0, "Y": 0}, {"X": 0, "Y": 1}, {"X": 0, "Y": 2}, {"X": 0, "Y": 3}, {"X": 0, "Y": 4}, {"X": 0, "Y": 5}, {"X": 0, "Y": 6}, {"X": 0, "Y": 7}, {"X": 0, "Y": 8}, {"X": 0, "Y": 9}, {"X": 0, "Y": 10}, {"X": 1, "Y": 10}, {"X": 2, "Y": 10}, {"X": 3, "Y": 10}, {"X": 4, "Y": 10}, {"X": 5, "Y": 10}, {"X": 6, "Y": 10}, {"X": 7, "Y": 10}, {"X": 8, "Y": 10}, {"X": 9, "Y": 10}, {"X": 10, "Y": 10}], "GameState": {}, "PointState": []}, "turn_number": 53}"##;

    #[sqlx::test(migrations = "../migrations")]
    async fn real_capture_frames_parse_and_exclude_the_faulted_kill(pool: PgPool) {
        // The captured game's roster shape: seat IDs are the
        // game_battlesnake_ids the frames reference and placements come
        // from game_battlesnakes — but the owner logins and snake names
        // are synthetic. The test needs the frame shape, not the real
        // players' identities (the loader reads neither Name nor Author
        // from frames, so the captured frame_data can keep its own).
        let roster = [
            (
                "a19d486e-978e-4a21-97ac-5ef3d5f9fc63",
                1,
                "capture winner",
                "moment-capture-winner",
            ),
            (
                "99200c91-ed7b-4568-8c12-919d12c4a5d3",
                2,
                "capture killer",
                "moment-capture-killer",
            ),
            (
                "62b09fb7-b7b8-4c38-9b95-03b35ed6d0e4",
                3,
                "capture bystander",
                "moment-capture-bystander",
            ),
            (
                "4111abc8-4139-4757-9445-60bacdc6162a",
                4,
                "capture victim",
                "moment-capture-victim",
            ),
        ];
        let game_id = game(
            &pool,
            "11x11",
            GameType::Royale.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let mut participants = Vec::new();
        for (seat, placement, snake_name, login) in roster.iter() {
            let owner: Uuid =
                sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
                    .bind(*login)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let snake_id = snake(&pool, owner, snake_name).await;
            let seat_id: Uuid = sqlx::query_scalar(
                "INSERT INTO game_battlesnakes (game_battlesnake_id, game_id, battlesnake_id, placement) \
                 VALUES ($1, $2, $3, $4) RETURNING game_battlesnake_id",
            )
            .bind(Uuid::parse_str(seat).unwrap())
            .bind(game_id)
            .bind(snake_id)
            .bind(*placement)
            .fetch_one(&pool)
            .await
            .unwrap();
            participants.push(MomentParticipant {
                seat: seat_id.to_string(),
                user_id: owner,
                snake_id,
                snake_name: snake_name.to_string(),
                placement: Some(*placement),
                is_house: false,
            });
        }
        for line in REAL_CAPTURE_FRAMES.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            let turn = value["turn_number"].as_i64().unwrap() as i32;
            sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
                .bind(game_id)
                .bind(turn)
                .bind(value["frame_data"].clone())
                .execute(&pool)
                .await
                .unwrap();
        }

        // The projected loader + assemble_facts, end to end.
        let rows = load_moment_frames(&pool, game_id).await.unwrap();
        assert_eq!(rows.len(), 20, "5 turns × 4 snakes");
        let facts = assemble_facts((11, 11), &participants, rows).unwrap();
        assert_eq!(facts.board, (11, 11));
        assert_eq!(facts.final_turn, 53);
        assert_eq!(facts.snakes.len(), 4);

        // Turn 0 is the spawn frame: StatusCode 0 for every snake, and
        // turn 0 is never faulted.
        assert!(facts.snakes.iter().all(|snake| !snake.faulted.contains(&0)));

        // The victim died at turn 52 into the killer — first-seen
        // death, real cause and killer seat.
        let victim = facts
            .snakes
            .iter()
            .find(|snake| snake.seat.starts_with("4111abc8"))
            .unwrap();
        let death = victim.death.as_ref().unwrap();
        assert_eq!(death.turn, 52);
        assert_eq!(death.cause, "snake-collision");
        assert_eq!(death.eliminated_by, "99200c91-ed7b-4568-8c12-919d12c4a5d3");
        // The timeout fault is visible in the victim's faulted set
        // (turn 52: StatusCode 0 + timeout Error) — and the post-death
        // turn 53 also lands there (st0, no move requested), which is
        // harmless: only [death − k, death] is ever consulted.
        assert!(victim.faulted.contains(&52));
        assert!(victim.faulted.contains(&53));
        // Lengths at the pre-death and death frames: 8 vs the killer's
        // 6 — the giant slayer gap is 2.
        assert_eq!(length_at(victim, 51), Some(8));
        assert_eq!(length_at(victim, 52), Some(8));
        let killer = facts
            .snakes
            .iter()
            .find(|snake| snake.seat.starts_with("99200c91"))
            .unwrap();
        assert_eq!(length_at(killer, 52), Some(6));

        // The unique winner is the placement-1 seat (exactly one
        // placement 1).
        let winner = facts.unique_winner().unwrap();
        assert!(winner.seat.starts_with("a19d486e"));

        // The killer's kill of the timed-out victim: counted with no
        // filter, EXCLUDED under the highlights-aligned faulted
        // window — the frame's cause label says "snake-collision", but
        // the victim timed out and the engine fabricated the move.
        let killer_participant = facts
            .participants
            .iter()
            .find(|participant| participant.seat.starts_with("99200c91"))
            .unwrap()
            .clone();
        let no_filter = VictimFilter {
            exclude_house: false,
            exclude_faulted_within: None,
            exclude_same_owner: false,
        };
        let kills = facts.kills(&killer_participant, no_filter);
        assert_eq!(kills.len(), 1);
        assert!(kills[0].seat.starts_with("4111abc8"));
        let faulted_filter = VictimFilter {
            exclude_house: false,
            exclude_faulted_within: Some(2),
            exclude_same_owner: false,
        };
        assert!(
            facts.kills(&killer_participant, faulted_filter).is_empty(),
            "the timeout kill is excluded under Some(2)"
        );

        // End to end: no giant slayer (gap 2 < 15) and a double kill of
        // exactly one — the faulted window is the difference between an
        // achievement and an infrastructure receipt.
        assert!(
            MomentCheck::GiantSlayer { min_advantage: 15 }
                .hits(&facts)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            MomentCheck::DoubleKill {
                kills: 1,
                filter: no_filter
            }
            .hits(&facts)
            .unwrap()
            .len(),
            1
        );
        assert!(
            MomentCheck::DoubleKill {
                kills: 1,
                filter: faulted_filter
            }
            .hits(&facts)
            .unwrap()
            .is_empty()
        );
    }

    // --- Admin route tests (the routes use the empty production
    // registry, so attempt rows are seeded via direct SQL) ----------

    async fn admin_request(
        state: &crate::state::AppState,
        session: Option<Uuid>,
        method: &str,
        path: &str,
    ) -> axum::response::Response {
        use tower::ServiceExt as _;
        let mut builder = axum::http::Request::builder().method(method).uri(path);
        if let Some(session) = session {
            builder = builder.header(
                axum::http::header::COOKIE,
                format!(
                    "{}={}",
                    crate::models::session::SESSION_COOKIE_NAME,
                    crate::routes::test_support::signed_session_cookie(state, session)
                ),
            );
        }
        crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
            .oneshot(builder.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn response_body(response: axum::response::Response) -> String {
        use axum::body::to_bytes;
        String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn admin_moment_retry_routes_guard_and_refuse(pool: PgPool) {
        use axum::http::StatusCode;
        let state = crate::state::AppState::test_from_pool(pool.clone());
        let admin =
            crate::routes::test_support::create_user_session(&state.db, 2122650, true).await;
        let regular =
            crate::routes::test_support::create_user_session(&state.db, 2122651, false).await;

        // Non-admin (signed in) GET: 403.
        let response = admin_request(&state, Some(regular), "GET", "/admin/moments").await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // Seed an errored attempt and a cleanly-passed attempt directly.
        let owner = user(&pool, 2122652).await;
        let game_id = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let errored_id: Uuid = sqlx::query_scalar(
            "INSERT INTO moment_attempts \
             (game_id, moment, tier, user_id, passed, error) \
             VALUES ($1, 'ghost', 'base', $2, FALSE, 'frame 3 snake x has no Body') \
             RETURNING moment_attempt_id",
        )
        .bind(game_id)
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        let passed_id: Uuid = sqlx::query_scalar(
            "INSERT INTO moment_attempts \
             (game_id, moment, tier, user_id, passed, cleared_turn) \
             VALUES ($1, 'phantom', 'base', $2, TRUE, 30) \
             RETURNING moment_attempt_id",
        )
        .bind(game_id)
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();

        // Admin GET lists the errored attempt with its error text, and
        // the retry action only appears on errored rows.
        let response = admin_request(&state, Some(admin), "GET", "/admin/moments").await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = response_body(response).await;
        assert!(html.contains("frame 3 snake x has no Body"), "{html}");
        assert!(html.contains("ghost"));
        assert!(html.contains("Moment attempts"));
        assert!(html.contains(&format!("/admin/moments/attempts/{errored_id}/retry")));
        assert!(
            !html.contains(&format!("/admin/moments/attempts/{passed_id}/retry")),
            "no retry action on cleanly-scored rows"
        );

        // POST retry on an unknown id: 404.
        let response = admin_request(
            &state,
            Some(admin),
            "POST",
            &format!("/admin/moments/attempts/{}/retry", Uuid::new_v4()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // POST retry on a passed (non-errored) attempt: 400, row
        // untouched.
        let response = admin_request(
            &state,
            Some(admin),
            "POST",
            &format!("/admin/moments/attempts/{passed_id}/retry"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let untouched: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE moment_attempt_id = $1",
            passed_id,
        )
        .await;
        assert_eq!(untouched, 1);

        // POST retry on an errored attempt whose moment slug is not in
        // the (empty) production registry: 404 "no longer defined", and
        // the row was NOT deleted (registry resolution precedes the
        // delete).
        let response = admin_request(
            &state,
            Some(admin),
            "POST",
            &format!("/admin/moments/attempts/{errored_id}/retry"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let still: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM moment_attempts WHERE moment_attempt_id = $1",
            errored_id,
        )
        .await;
        assert_eq!(still, 1, "a refused retry leaves the row untouched");
    }

    // --- DEV-2742: real-def earning + false-clear (PRODUCTION defs) -----------

    /// Set a game's created_at to a literal instant — the release gate
    /// compares created_at to fixed epoch constants, so literal bindings
    /// are deterministic at any wall clock (never NOW()-relative here).
    async fn set_started_at(pool: &PgPool, game_id: Uuid, at: chrono::DateTime<chrono::Utc>) {
        sqlx::query("UPDATE games SET created_at = $1 WHERE game_id = $2")
            .bind(at)
            .bind(game_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A 4-snake public ladder game where `victims` die into seat 0
    /// (owned by `winner`) on `death_turn` (per victim), with the given
    /// lengths. Mirrors `seeded_game` but with per-victim death turns
    /// and a fixed winner user.
    #[allow(clippy::too_many_arguments)]
    async fn season1_ladder_game(
        pool: &PgPool,
        number: i64,
        winner: Uuid,
        victims: &[usize],
        death_turns: &[i32],
        winner_len: usize,
        victim_len: usize,
    ) -> Uuid {
        let game_id = game(
            pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let mut seats = Vec::new();
        let winner_snake = snake(pool, winner, &format!("season1 winner {number}")).await;
        seats.push(seat(pool, game_id, winner_snake, 1).await);
        for opponent in 0..3 {
            let opponent_user = user(pool, number + opponent as i64).await;
            let opponent_snake = snake(
                pool,
                opponent_user,
                &format!("season1 rival {number}-{opponent}"),
            )
            .await;
            seats.push(seat(pool, game_id, opponent_snake, opponent + 2).await);
        }
        public_ladder(pool, game_id).await;
        let lengths = [winner_len, victim_len, victim_len, victim_len];
        let specs: Vec<FrameSpec> = seats
            .iter()
            .zip(lengths)
            .enumerate()
            .map(|(seat_index, (seat, body_len))| FrameSpec {
                seat: seat.to_string(),
                body_len,
                death: victims
                    .iter()
                    .position(|victim| *victim == seat_index)
                    .map(|position| {
                        (
                            "snake-collision".to_string(),
                            death_turns.get(position).copied().unwrap_or(DEATH_TURN),
                            seats[0].to_string(),
                        )
                    }),
            })
            .collect();
        write_frames(pool, game_id, &build_frames(&specs)).await;
        game_id
    }

    /// Fault one snake's frame at `turn` (an arena timeout: StatusCode
    /// 0, Latency the timeout value as a string, non-empty Error — the
    /// plan's fixture-shaping note: match on non-empty, never the
    /// message).
    fn fault_at(frames: &mut [(i32, serde_json::Value)], seat: &str, turn: i32) {
        for (frame_turn, frame) in frames.iter_mut() {
            if *frame_turn != turn {
                continue;
            }
            for snake in frame["Snakes"].as_array_mut().expect("snakes") {
                if snake["ID"].as_str() == Some(seat) {
                    snake["StatusCode"] = serde_json::json!(0);
                    snake["Latency"] = serde_json::json!("500");
                    snake["Error"] = serde_json::json!("upstream timeout");
                }
            }
        }
    }

    /// The real Giant Slayer def: a post-release 4-snake public ladder
    /// game with a 15+-longer victim dying into the winner earns; the
    /// same game started an hour BEFORE the Jan 8 release never does.
    #[sqlx::test(migrations = "../migrations")]
    async fn real_moment_defs_earn_only_after_release(pool: PgPool) {
        let winner = user(&pool, 2122901).await;

        let early = season1_ladder_game(&pool, 2122910, winner, &[1], &[DEATH_TURN], 5, 20).await;
        set_started_at(
            &pool,
            early,
            crate::customizations::season1::RELEASE_JAN_08 - chrono::Duration::hours(1),
        )
        .await;
        let late = season1_ladder_game(&pool, 2122920, winner, &[1], &[DEATH_TURN], 5, 20).await;
        set_started_at(
            &pool,
            late,
            crate::customizations::season1::RELEASE_JAN_08 + chrono::Duration::hours(1),
        )
        .await;

        // Pre-release: the gate skips every def — zero rows everywhere.
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            early,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default());
        for sql in [
            "SELECT COUNT(*) FROM moment_attempts WHERE game_id = $1",
            "SELECT COUNT(*) FROM moment_clears WHERE user_id = $1",
            "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
        ] {
            assert_eq!(count(&pool, sql, winner).await, 0, "{sql}");
        }

        // Post-release: the real detector fires — base clear, head
        // grant (source 'moment'), one notification.
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            late,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 1, "giant_slayer base hit only");
        assert_eq!(stats.passed, 1);
        assert_eq!(stats.clears, 1);
        assert_eq!(stats.grants, 1);
        let grant: (String, String) = sqlx::query_as(
            "SELECT customization_type, slug FROM customization_grants WHERE user_id = $1",
        )
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(grant, ("head".to_string(), "giant-slayer".to_string()));
        let notification_body: String =
            sqlx::query_scalar("SELECT body FROM notifications WHERE user_id = $1")
                .bind(winner)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            notification_body.contains("Giant Slayer"),
            "{notification_body}"
        );
        assert!(
            notification_body.contains("head giant-slayer"),
            "{notification_body}"
        );
    }

    /// False-clear matrix for the real defs. Each fixture pins the
    /// refusal side; the earning sides are pinned by
    /// `real_moment_defs_earn_only_after_release` and
    /// `real_nth_game_tiers_clear_on_the_nth_game`.
    #[sqlx::test(migrations = "../migrations")]
    async fn real_moment_defs_false_clears(pool: PgPool) {
        let post_jan_8 =
            crate::customizations::season1::RELEASE_JAN_08 + chrono::Duration::hours(1);
        let post_jan_22 =
            crate::customizations::season1::RELEASE_JAN_22 + chrono::Duration::hours(1);
        let post_feb_5 =
            crate::customizations::season1::RELEASE_FEB_05 + chrono::Duration::hours(1);

        // Giant Slayer: a 14-longer victim is not enough.
        let user_a = user(&pool, 2122930).await;
        let game_id = season1_ladder_game(&pool, 2122940, user_a, &[1], &[DEATH_TURN], 6, 20).await;
        set_started_at(&pool, game_id, post_jan_8).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            game_id,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default(), "gap 14 < 15: no hit");

        // Giant Slayer: a draw (two placement-1) is not a win.
        let user_b = user(&pool, 2122950).await;
        let draw = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let mut seats = Vec::new();
        for index in 0..4 {
            let owner = if index == 0 {
                user_b
            } else {
                user(&pool, 2122951 + index as i64).await
            };
            let snake_id = snake(&pool, owner, &format!("draw snake {index}")).await;
            // Two winners: a shared first place.
            let placement = if index < 2 { 1 } else { index + 1 };
            seats.push(seat(&pool, draw, snake_id, placement).await);
        }
        public_ladder(&pool, draw).await;
        let lengths = [5, 20, 8, 8];
        let specs: Vec<FrameSpec> = seats
            .iter()
            .zip(lengths)
            .enumerate()
            .map(|(seat_index, (seat, body_len))| FrameSpec {
                seat: seat.to_string(),
                body_len,
                death: (seat_index == 1).then(|| {
                    (
                        "snake-collision".to_string(),
                        DEATH_TURN,
                        seats[0].to_string(),
                    )
                }),
            })
            .collect();
        write_frames(&pool, draw, &build_frames(&specs)).await;
        set_started_at(&pool, draw, post_jan_8).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            draw,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats, MomentScoreStats::default(), "a draw is not a win");

        // Clean Sweep: one victim timed out on its death turn — the
        // faulted-window rule drops the kill, so the sweep fails.
        let user_c = user(&pool, 2122960).await;
        let sweep =
            season1_ladder_game(&pool, 2122970, user_c, &[1, 2, 3], &[DEATH_TURN; 3], 5, 8).await;
        // Fetch the victim seat id to fault its death-turn frame.
        let victim_seat: Uuid = sqlx::query_scalar(
            "SELECT game_battlesnake_id FROM game_battlesnakes WHERE game_id = $1 ORDER BY placement LIMIT 1 OFFSET 1",
        )
        .bind(sweep)
        .fetch_one(&pool)
        .await
        .unwrap();
        let mut frames = {
            // Rebuild the frames the same way the game was seeded, then
            // fault the victim's death-turn frame.
            let mut frames = Vec::new();
            let rows = sqlx::query!(
                "SELECT turn_number, frame_data FROM turns WHERE game_id = $1 ORDER BY turn_number",
                sweep,
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            for row in rows {
                frames.push((row.turn_number, row.frame_data.expect("frame")));
            }
            frames
        };
        fault_at(&mut frames, &victim_seat.to_string(), DEATH_TURN);
        sqlx::query("DELETE FROM turns WHERE game_id = $1")
            .bind(sweep)
            .execute(&pool)
            .await
            .unwrap();
        write_frames(&pool, sweep, &frames).await;
        set_started_at(&pool, sweep, post_jan_22).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            sweep,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats::default(),
            "a timed-out victim breaks the sweep (faulted window)"
        );

        // Clean Sweep: a 3-participant game fails closed on the roster.
        let user_d = user(&pool, 2122980).await;
        let shrunk = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let mut shrunk_seats = Vec::new();
        for index in 0..3 {
            let owner = if index == 0 {
                user_d
            } else {
                user(&pool, 2122981 + index as i64).await
            };
            let snake_id = snake(&pool, owner, &format!("shrunk snake {index}")).await;
            shrunk_seats.push(seat(&pool, shrunk, snake_id, index + 1).await);
        }
        public_ladder(&pool, shrunk).await;
        let specs: Vec<FrameSpec> = shrunk_seats
            .iter()
            .enumerate()
            .map(|(seat_index, seat)| FrameSpec {
                seat: seat.to_string(),
                body_len: 5,
                death: (seat_index > 0).then(|| {
                    (
                        "snake-collision".to_string(),
                        DEATH_TURN,
                        shrunk_seats[0].to_string(),
                    )
                }),
            })
            .collect();
        write_frames(&pool, shrunk, &build_frames(&specs)).await;
        set_started_at(&pool, shrunk, post_jan_22).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            shrunk,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats::default(),
            "3 participants is not a 4-snake sweep"
        );

        // Double Kill: the two kills on different turns.
        let user_e = user(&pool, 2122990).await;
        let split = season1_ladder_game(
            &pool,
            2122991,
            user_e,
            &[1, 2],
            &[DEATH_TURN, DEATH_TURN + 2],
            5,
            8,
        )
        .await;
        set_started_at(&pool, split, post_feb_5).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            split,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats::default(),
            "kills two turns apart is not a double kill"
        );

        // Double Kill: the killer dies on the same turn (survives rule).
        // 21230xx user numbers from here on: the split game above
        // already created 2122991-2122993 via its helper, and the old
        // 21229xx picks collided with them (CI round 1).
        let user_f = user(&pool, 2123010).await;
        let mutual = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let mut mutual_seats = Vec::new();
        for index in 0..4 {
            let owner = if index == 0 {
                user_f
            } else {
                user(&pool, 2123011 + index as i64).await
            };
            let snake_id = snake(&pool, owner, &format!("mutual snake {index}")).await;
            mutual_seats.push(seat(&pool, mutual, snake_id, index + 1).await);
        }
        public_ladder(&pool, mutual).await;
        let specs: Vec<FrameSpec> = mutual_seats
            .iter()
            .enumerate()
            .map(|(seat_index, seat)| FrameSpec {
                seat: seat.to_string(),
                body_len: 5,
                // Seats 1 and 2 die into seat 0 — and seat 0 itself
                // dies on the SAME turn (a head-collision with seat 1).
                death: (seat_index <= 2).then(|| {
                    (
                        "head-collision".to_string(),
                        DEATH_TURN,
                        if seat_index == 0 {
                            mutual_seats[1].to_string()
                        } else {
                            mutual_seats[0].to_string()
                        },
                    )
                }),
            })
            .collect();
        write_frames(&pool, mutual, &build_frames(&specs)).await;
        set_started_at(&pool, mutual, post_feb_5).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            mutual,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats::default(),
            "the killer dying on the same turn is not a double kill"
        );

        // Double Kill: a house-snake victim never counts.
        let house_owner: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username) VALUES ('byte-the-bot') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let user_g = user(&pool, 2123030).await;
        let farmed = game(
            &pool,
            "11x11",
            GameType::Standard.as_str(),
            "finished",
            Some(0),
        )
        .await;
        let killer_snake = snake(&pool, user_g, "farmer killer").await;
        let killer_seat = seat(&pool, farmed, killer_snake, 1).await;
        let house_snake = snake(&pool, house_owner, "farmed house victim").await;
        let house_seat = seat(&pool, farmed, house_snake, 2).await;
        let rival_user = user(&pool, 2123031).await;
        let rival_snake = snake(&pool, rival_user, "farmed rival victim").await;
        let rival_seat = seat(&pool, farmed, rival_snake, 3).await;
        let bystander_user = user(&pool, 2123032).await;
        let bystander_snake = snake(&pool, bystander_user, "farmed bystander").await;
        let bystander_seat = seat(&pool, farmed, bystander_snake, 4).await;
        public_ladder(&pool, farmed).await;
        let specs = vec![
            FrameSpec {
                seat: killer_seat.to_string(),
                body_len: 5,
                death: None,
            },
            FrameSpec {
                seat: house_seat.to_string(),
                body_len: 8,
                death: Some((
                    "snake-collision".to_string(),
                    DEATH_TURN,
                    killer_seat.to_string(),
                )),
            },
            FrameSpec {
                seat: rival_seat.to_string(),
                body_len: 8,
                death: Some((
                    "snake-collision".to_string(),
                    DEATH_TURN,
                    killer_seat.to_string(),
                )),
            },
            FrameSpec {
                seat: bystander_seat.to_string(),
                body_len: 8,
                death: None,
            },
        ];
        write_frames(&pool, farmed, &build_frames(&specs)).await;
        set_started_at(&pool, farmed, post_feb_5).await;
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            farmed,
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(
            stats,
            MomentScoreStats::default(),
            "one real + one house victim is only one countable kill"
        );
    }

    /// The real NthGame tails: double_kill hard (3rd) — two qualifying
    /// games clear nothing hard; the third clears the hard tier, grants
    /// the tail, and notifies exactly once for it.
    #[sqlx::test(migrations = "../migrations")]
    async fn real_nth_game_tiers_clear_on_the_nth_game(pool: PgPool) {
        let winner = user(&pool, 2122870).await;
        let post_feb_5 =
            crate::customizations::season1::RELEASE_FEB_05 + chrono::Duration::hours(1);
        let mut games = Vec::new();
        for index in 0..3 {
            let game_id = season1_ladder_game(
                &pool,
                2122871 + index as i64 * 10,
                winner,
                &[1, 2],
                &[DEATH_TURN; 2],
                5,
                8,
            )
            .await;
            set_started_at(&pool, game_id, post_feb_5).await;
            games.push(game_id);
        }

        // Games 1-2: base clears (the first also grants the head and
        // notifies); no hard row.
        for (index, &game_id) in games.iter().take(2).enumerate() {
            let stats = score_game(
                &pool,
                PRODUCTION,
                &[],
                game_id,
                "https://arena.example",
                "game",
                &house(),
            )
            .await
            .unwrap();
            assert_eq!(stats.attempts, 1, "game {index}: base hit only");
            assert_eq!(stats.clears, u64::from(index == 0), "clear only on game 0");
        }
        let hard_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM moment_attempts WHERE user_id = $1 AND tier = 'hard'",
        )
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hard_rows, 0, "no hard attempt before the 3rd game");

        // Game 3: the NthGame count reaches 3 — hard clear + tail grant.
        let stats = score_game(
            &pool,
            PRODUCTION,
            &[],
            games[2],
            "https://arena.example",
            "game",
            &house(),
        )
        .await
        .unwrap();
        assert_eq!(stats.attempts, 2, "base + hard rows");
        assert_eq!(stats.clears, 1, "the hard clear");
        let tail_grant: Option<(String, String)> = sqlx::query_as(
            "SELECT customization_type, slug FROM customization_grants WHERE user_id = $1 AND customization_type = 'tail'",
        )
        .bind(winner)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(
            tail_grant,
            Some(("tail".to_string(), "double-kill".to_string())),
            "the hard tier grants the tail"
        );
        // Exactly two notifications ever: the base (game 1) and the
        // hard (game 3) — game 2's clear already existed.
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(notifications, 2);
        let last_body: String = sqlx::query_scalar(
            "SELECT body FROM notifications WHERE user_id = $1 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(winner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(last_body.contains("tail double-kill"), "{last_body}");
    }
}
