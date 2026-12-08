//! The set-reward family (DEV-2742): code-defined sets of base-tier
//! clears across the challenge and moment families. A set grants its
//! reward items and notifies ONCE per (user, set) — anchored on a
//! `set_clears` row — whichever member's clear finishes the set.
//! Release-gated on the DB clock; evaluation serialized per user by a
//! transaction-scoped advisory lock (see
//! [`award_completed_sets_in_tx`]).
//!
//! DEV-2864: a set's achievements-page CARD may appear earlier than its
//! award gate — [`SetDef::reveal_at`] is the display-only "card visible
//! from" instant (Season One: the season's first drop), while `release`
//! stays the single award gate. Placeholder rows inside a visible card
//! leak nothing (no names, slugs, descriptions, art).
//!
//! Membership lives HERE, in [`SetDef::members`] — the single source of
//! truth for membership and rewards. A challenge's `set: Some(slug)`
//! tag is a one-way hint ("this challenge has no reward of its own; the
//! set rewards it"); [`validate_registry`] cross-checks the two
//! representations in both directions.
//!
//! Known limit: a set def must ship with (or before) its member defs —
//! a user whose members all cleared BEFORE a set def exists never
//! triggers the completion check (the hook fires only when a clear row
//! lands in the scoring transaction). Season 1 ships everything at
//! once, so this is unreachable; a future season can add a sweep if
//! growth needs it.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context as _, eyre};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::release::Release;
use super::season1;
use super::{Head, Tail};
use crate::email::messages::{self, AchievementUnlock, UnlockedItem};
use crate::notifications::{self, EmailRecipient, NewEmail, NewNotification, NotificationKind};

/// Every set definition shipped in production (DEV-2742: the starter
/// ladder and the Season One completion set).
pub const PRODUCTION: &[SetDef] = &[STARTER_LADDER, SEASON_ONE];

/// The slug of the Season One completion set — single-sourced so the
/// `SEASON_ONE` def and the profile's distinct season badge (DEV-2869)
/// key on the same value.
pub const SEASON_ONE_SLUG: &str = "season_1";

pub fn production_registry() -> &'static [SetDef] {
    PRODUCTION
}

#[derive(Debug, Clone)]
pub struct SetDef {
    /// `set_clears.set_slug` — the notify-once key. Never rename.
    pub slug: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// THE source of truth for membership: the BASE-tier clear of each
    /// (family, slug) counts.
    pub members: &'static [SetMember],
    pub reward: SetReward,
    /// The award gate: completing and granting never happen before
    /// `release` (unchanged by DEV-2864).
    pub release: Release,
    /// DEV-2864: the instant the achievements-page card first renders —
    /// at or after the first member's release, at or before `release`.
    /// `None`: the card follows `release` itself (the pre-DEV-2864
    /// behavior). Awarding never keys on this field.
    pub reveal_at: Option<DateTime<Utc>>,
}

impl SetDef {
    /// The instant the achievements card first renders (DEV-2864):
    /// `reveal_at` when set, else the set's own `release_at`. `None`
    /// for a live set with no `reveal_at` — always visible. Never
    /// after `release_at` (`validate_registry` enforces reveal ≤
    /// release).
    pub fn card_visible_from(&self) -> Option<DateTime<Utc>> {
        match self.reveal_at {
            Some(at) => Some(at),
            None => self.release.schedule().map(|schedule| schedule.release_at),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SetFamily {
    Challenge,
    Moment,
}

#[derive(Debug, Clone, Copy)]
pub struct SetMember {
    pub family: SetFamily,
    pub slug: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct SetReward {
    /// Granted when the set completes.
    pub head: Head,
    /// Granted when the set completes, when defined.
    pub tail: Option<Tail>,
}

const STARTER_LADDER: SetDef = SetDef {
    slug: "starter_ladder",
    name: "Starter Ladder",
    description: "Finish the three starter challenges.",
    members: &[
        SetMember {
            family: SetFamily::Challenge,
            slug: "avoid_walls",
        },
        SetMember {
            family: SetFamily::Challenge,
            slug: "avoid_yourself",
        },
        SetMember {
            family: SetFamily::Challenge,
            slug: "find_food",
        },
    ],
    reward: SetReward {
        head: Head::StarterLadder,
        tail: None,
    },
    release: Release::scheduled(Some(season1::TEASER_DEC_28), season1::RELEASE_JAN_01),
    // DEV-2864: the card follows the set's own release (all members
    // release with the set) — the pre-DEV-2864 behavior.
    reveal_at: None,
};

const SEASON_ONE: SetDef = SetDef {
    slug: SEASON_ONE_SLUG,
    name: "Season One",
    description: "Clear the base tier of all six Season 1 drops.",
    members: &[
        SetMember {
            family: SetFamily::Challenge,
            slug: "survive_box",
        },
        SetMember {
            family: SetFamily::Challenge,
            slug: "max_snake",
        },
        SetMember {
            family: SetFamily::Challenge,
            slug: "corners_frame",
        },
        SetMember {
            family: SetFamily::Moment,
            slug: "giant_slayer",
        },
        SetMember {
            family: SetFamily::Moment,
            slug: "clean_sweep",
        },
        SetMember {
            family: SetFamily::Moment,
            slug: "double_kill",
        },
    ],
    reward: SetReward {
        head: Head::SeasonOne,
        tail: None,
    },
    release: Release::scheduled(Some(season1::TEASER_FEB_01), season1::RELEASE_FEB_05),
    // DEV-2864: the card is visible from the season's FIRST drop (Jan 1)
    // with dated placeholders for unreleased members; awarding stays
    // gated on `release` (Feb 5) above.
    reveal_at: Some(season1::RELEASE_JAN_01),
};

/// Structural invariants (definition-time, CI-enforced via
/// `production_registry_validates`): slug [a-z0-9_]+ unique, non-empty
/// name/description, schedule validates, non-empty unique members,
/// every member resolves to a def in the given challenge/moment
/// registries, the set's release_at equals the max member release_at
/// (completion is then provably post-release — the last member to
/// clear can only do so at/after its own release, which is at/after
/// the set's), and challenge-set tagging is consistent in BOTH
/// directions — [`SetDef::members`] is the source of truth: every
/// challenge with `set: Some(s)` must appear in the members of set `s`
/// and `s` must exist; a challenge member whose own `set` is `Some(x)`
/// must have `x == set.slug`. Reward-bearing members with `set: None`
/// (the Season One drops) are legal. A live (unscheduled) set with
/// any scheduled member is rejected outright (DEV-2126): live sets
/// render member names and counts immediately (the Sets card,
/// DEV-2841's reward line), so a scheduled member would leak. DEV-2864
/// adds the reveal rules: `reveal_at` (the card-visible instant) must
/// be at or before the set's `release`, at or after the first
/// scheduled member's release, and absent on a live set (a reveal
/// would hide a completable set).
///
/// Reward items must resolve to a servable customization PNG URL — the
/// same belt-and-braces guard the other families carry. Unreachable
/// for typed `Head`/`Tail` rewards (kept for symmetry with them): a
/// runtime guard, not a fixture-testable rule.
pub fn validate_registry(
    sets: &[SetDef],
    challenges: &[crate::customizations::challenges::ChallengeDef],
    moments: &[crate::customizations::moments::MomentDef],
) -> Result<(), String> {
    let mut slugs = HashSet::new();
    for def in sets {
        if def.slug.is_empty()
            || !def
                .slug
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(format!("set slug {:?} must be [a-z0-9_]+", def.slug));
        }
        if !slugs.insert(def.slug) {
            return Err(format!("duplicate set slug {}", def.slug));
        }
        if def.name.is_empty() {
            return Err(format!("set {} has an empty name", def.slug));
        }
        if def.description.is_empty() {
            return Err(format!("set {} has an empty description", def.slug));
        }
        if let Some(schedule) = def.release.schedule() {
            schedule
                .validate()
                .map_err(|error| format!("set {} has an invalid schedule: {error}", def.slug))?;
        }
        if def.members.is_empty() {
            return Err(format!("set {} has no members", def.slug));
        }
        let mut members = HashSet::new();
        for member in def.members {
            if !members.insert((member.family, member.slug)) {
                return Err(format!(
                    "set {} has a duplicate member {} {}",
                    def.slug,
                    family_name(member.family),
                    member.slug
                ));
            }
            match member.family {
                SetFamily::Challenge => {
                    let Some(challenge) = challenges
                        .iter()
                        .find(|challenge| challenge.slug == member.slug)
                    else {
                        return Err(format!(
                            "set {} member {} {} is not in the challenge registry",
                            def.slug,
                            family_name(member.family),
                            member.slug
                        ));
                    };
                    // Backward tagging: a challenge member tagged with
                    // some other set's slug is a mis-tag (members is the
                    // source of truth). `set: None` members are legal —
                    // the Season One drops carry their own rewards.
                    if let Some(tag) = challenge.set
                        && tag != def.slug
                    {
                        return Err(format!(
                            "set {} lists challenge {} which is tagged with set {tag}",
                            def.slug, member.slug
                        ));
                    }
                }
                SetFamily::Moment => {
                    if !moments.iter().any(|moment| moment.slug == member.slug) {
                        return Err(format!(
                            "set {} member {} {} is not in the moment registry",
                            def.slug,
                            family_name(member.family),
                            member.slug
                        ));
                    }
                }
            }
        }
        // The set's release_at equals the max member release_at when the
        // set is scheduled and any member is scheduled (both directions
        // rejected). A scheduled set with no scheduled member is
        // rejected outright: its completion could predate its release
        // with no heal (the known set-defs-ship-with-members limit).
        if let Some(schedule) = def.release.schedule() {
            let member_release_ats: Vec<DateTime<Utc>> = def
                .members
                .iter()
                .filter_map(|member| match member.family {
                    SetFamily::Challenge => challenges
                        .iter()
                        .find(|challenge| challenge.slug == member.slug)
                        .and_then(|challenge| challenge.release.schedule())
                        .map(|schedule| schedule.release_at),
                    SetFamily::Moment => moments
                        .iter()
                        .find(|moment| moment.slug == member.slug)
                        .and_then(|moment| moment.release.schedule())
                        .map(|schedule| schedule.release_at),
                })
                .collect();
            match member_release_ats.iter().max() {
                Some(max) if *max != schedule.release_at => {
                    return Err(format!(
                        "set {} releases at {} but its last member releases at {max}",
                        def.slug, schedule.release_at
                    ));
                }
                None => {
                    return Err(format!(
                        "set {} is scheduled but no member is scheduled",
                        def.slug
                    ));
                }
                _ => {}
            }
            // DEV-2864: the reveal rules — the card-visible instant may
            // move a set's CARD earlier than its award gate, never
            // later, and never before its first member's drop.
            if let Some(reveal) = def.reveal_at {
                if reveal > schedule.release_at {
                    return Err(format!(
                        "set {} reveal_at {reveal} is after its release {}",
                        def.slug, schedule.release_at
                    ));
                }
                if let Some(first) = member_release_ats.iter().min()
                    && *first > reveal
                {
                    return Err(format!(
                        "set {} reveal_at {reveal} precedes its first member release {first}",
                        def.slug
                    ));
                }
            }
        }
        // A LIVE (unscheduled) set renders immediately — the DEV-2126 Sets
        // card prints member names and an "N of M" count, and DEV-2841's
        // reward line prints "finish all N" — so a scheduled member would
        // leak its name and inflate the visible count before it releases.
        // Fail closed at definition time: every member of a live set must
        // itself be unscheduled (symmetric with the scheduled-set rules
        // above, which need scheduled members with max release == the set's).
        if def.release.schedule().is_none() {
            // DEV-2864: a live set's card renders immediately; a
            // reveal_at would hide a completable set. Fail closed.
            if let Some(reveal) = def.reveal_at {
                return Err(format!(
                    "set {} is live but carries reveal_at {reveal}",
                    def.slug
                ));
            }
            for member in def.members {
                let member_scheduled = match member.family {
                    SetFamily::Challenge => challenges
                        .iter()
                        .find(|challenge| challenge.slug == member.slug)
                        .is_some_and(|challenge| challenge.release.schedule().is_some()),
                    SetFamily::Moment => moments
                        .iter()
                        .find(|moment| moment.slug == member.slug)
                        .is_some_and(|moment| moment.release.schedule().is_some()),
                };
                if member_scheduled {
                    return Err(format!(
                        "set {} is live but member {} {} is scheduled",
                        def.slug,
                        family_name(member.family),
                        member.slug
                    ));
                }
            }
        }
        let head_slug = def.reward.head.slug();
        if crate::routes::og::customization_png_url(arena::design_kit::AssetKind::Head, head_slug)
            .is_none()
        {
            return Err(format!(
                "set {} head {head_slug} has no customization PNG URL",
                def.slug
            ));
        }
        if let Some(tail) = def.reward.tail {
            let tail_slug = tail.slug();
            if crate::routes::og::customization_png_url(
                arena::design_kit::AssetKind::Tail,
                tail_slug,
            )
            .is_none()
            {
                return Err(format!(
                    "set {} tail {tail_slug} has no customization PNG URL",
                    def.slug
                ));
            }
        }
    }
    // Forward tagging: every challenge tagged with a set must be a
    // member of that set, and the set must exist.
    for challenge in challenges {
        if let Some(tag) = challenge.set {
            let Some(set) = sets.iter().find(|set| set.slug == tag) else {
                return Err(format!(
                    "challenge {} is tagged with unknown set {tag}",
                    challenge.slug
                ));
            };
            if !set.members.iter().any(|member| {
                member.family == SetFamily::Challenge && member.slug == challenge.slug
            }) {
                return Err(format!(
                    "challenge {} is tagged with set {tag} but is not one of its members",
                    challenge.slug
                ));
            }
        }
    }
    Ok(())
}

fn family_name(family: SetFamily) -> &'static str {
    match family {
        SetFamily::Challenge => "challenge",
        SetFamily::Moment => "moment",
    }
}

/// The advisory-lock key text serializing set evaluation for one user
/// (the `oauth.user_client:` pattern from `models/oauth.rs`): the
/// prefix keeps this lock in its own `hashtextextended(_, 0)`
/// keyspace. Built in exactly one place so the concurrency test can
/// hold the same lock.
pub(crate) fn set_clears_advisory_key(user_id: Uuid) -> String {
    format!("customizations.set_clears:{user_id}")
}

/// Build the unlock line payload for one set, mirroring
/// [`crate::customizations::moments::moment_unlock`]'s totality: items
/// `None` when not granted; a bare-name line when nothing was granted.
fn set_unlock(
    def: &SetDef,
    head_granted: bool,
    tail_granted: bool,
) -> cja::Result<AchievementUnlock> {
    let reward = &def.reward;
    let head = if head_granted {
        let slug = reward.head.slug();
        Some(UnlockedItem {
            display_name: reward.head.def().display_name.to_string(),
            slug: slug.to_string(),
            png_url: crate::routes::og::customization_png_url(
                arena::design_kit::AssetKind::Head,
                slug,
            )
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
            png_url: crate::routes::og::customization_png_url(
                arena::design_kit::AssetKind::Tail,
                slug,
            )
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

/// Award every set this user has just completed, inside the caller's
/// scoring transaction. FIRST takes the per-user advisory xact lock —
/// under READ COMMITTED two concurrent scoring transactions for the
/// same user each insert a different last member clear and neither
/// would see the other's uncommitted row, so the set would never award
/// (member clears are unique per (user, def, tier); nothing heals it).
/// The lock makes the second evaluation wait for the first commit.
/// Then: reads NOW() from the DB (belt-and-braces release gate), the
/// user's base-tier challenge and moment clears, and their existing
/// set_clears; for each set not yet cleared whose members are all
/// cleared and whose release is live: INSERT set_clears ON CONFLICT DO
/// NOTHING (None => already done), grant the reward items (source
/// 'set', ON CONFLICT DO NOTHING), and record one AchievementEarned
/// notification (link /customizations/achievements, payload via
/// [`set_unlock`] — items = newly granted, possibly none; bare name
/// then). Returns the notification receipts for the caller's
/// post-commit `log_enqueued`. No Eyes event. The notification links
/// the set's share page (DEV-2869) and its email carries a Share-it
/// action.
///
/// Lock-ordering: the challenge path has one user; the moment path
/// iterates users in ascending `user_id` (its `clear_infos` is a
/// `BTreeMap<Uuid, …>`); the advisory lock is the only per-user lock
/// in these paths and is taken after the member-clear inserts, so all
/// takers acquire user locks in one global order — no lock-ordering
/// deadlock.
pub async fn award_completed_sets_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    sets: &[SetDef],
    user_id: Uuid,
    base_url: &str,
) -> cja::Result<Vec<notifications::RecordResult>> {
    if sets.is_empty() {
        return Ok(Vec::new());
    }
    // 1. The per-user advisory lock — FIRST statement, before any read
    // the award decision depends on (a concurrent winner's commit must
    // be visible to this evaluation).
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))",
        set_clears_advisory_key(user_id),
    )
    .execute(&mut **tx)
    .await
    .wrap_err("Failed to take set-clears advisory lock")?;
    // 2. The DB clock: a belt-and-braces release gate so fixture sets
    // are deterministic (the definition-time validation already pins
    // set release_at == max member release_at).
    let now: DateTime<Utc> = sqlx::query_scalar!(r#"SELECT NOW() AS "now!""#)
        .fetch_one(&mut **tx)
        .await
        .wrap_err("Failed to read database clock for set completion")?;
    // 3. The user's base-tier clears, both families.
    let challenge_clears: HashSet<String> = sqlx::query_scalar!(
        "SELECT challenge FROM challenge_clears WHERE user_id = $1 AND tier = 'base'",
        user_id,
    )
    .fetch_all(&mut **tx)
    .await
    .wrap_err("Failed to read challenge clears for set completion")?
    .into_iter()
    .collect();
    let moment_clears: HashSet<String> = sqlx::query_scalar!(
        "SELECT moment FROM moment_clears WHERE user_id = $1 AND tier = 'base'",
        user_id,
    )
    .fetch_all(&mut **tx)
    .await
    .wrap_err("Failed to read moment clears for set completion")?
    .into_iter()
    .collect();
    // 4. Sets already completed (the notify-once skip-set).
    let completed: HashSet<String> = sqlx::query_scalar!(
        "SELECT set_slug FROM set_clears WHERE user_id = $1",
        user_id,
    )
    .fetch_all(&mut **tx)
    .await
    .wrap_err("Failed to read completed sets")?
    .into_iter()
    .collect();
    // 5. Ownership snapshot: skip already-owned items.
    let owned: HashSet<(String, String)> = sqlx::query!(
        "SELECT customization_type, slug FROM customization_grants WHERE user_id = $1",
        user_id,
    )
    .fetch_all(&mut **tx)
    .await
    .wrap_err("Failed to read ownership for set completion")?
    .into_iter()
    .map(|row| (row.customization_type, row.slug))
    .collect();

    let mut receipts = Vec::new();
    for def in sets {
        if completed.contains(def.slug) || !def.release.live(now) {
            continue;
        }
        let all_cleared = def.members.iter().all(|member| match member.family {
            SetFamily::Challenge => challenge_clears.contains(member.slug),
            SetFamily::Moment => moment_clears.contains(member.slug),
        });
        if !all_cleared {
            continue;
        }
        // 6. The notify-once anchor: None => a concurrent run (or an
        // earlier one) already completed this set.
        let clear = sqlx::query!(
            r#"INSERT INTO set_clears (user_id, set_slug, completed_at)
               VALUES ($1, $2, NOW())
               ON CONFLICT (user_id, set_slug) DO NOTHING
               RETURNING set_clear_id AS "set_clear_id!""#,
            user_id,
            def.slug,
        )
        .fetch_optional(&mut **tx)
        .await
        .wrap_err("Failed to record set clear")?;
        if clear.is_none() {
            continue;
        }
        // 7. Reward items, skipping owned ones (ON CONFLICT stays the
        // race authority either way).
        let mut head_granted = false;
        let mut tail_granted = false;
        let mut items = Vec::new();
        for (kind, slug) in [
            (Head::KIND, def.reward.head.slug()),
            (Tail::KIND, def.reward.tail.map_or("", Tail::slug)),
        ] {
            if kind == Tail::KIND && slug.is_empty() {
                continue;
            }
            if owned.contains(&(kind.to_string(), slug.to_string())) {
                continue;
            }
            let rows = sqlx::query!(
                "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'set') ON CONFLICT (user_id, customization_type, slug) DO NOTHING",
                user_id, kind, slug,
            )
            .execute(&mut **tx)
            .await
            .wrap_err("Failed to insert set grant")?
            .rows_affected();
            if rows > 0 {
                if kind == Head::KIND {
                    head_granted = true;
                } else {
                    tail_granted = true;
                }
                items.push(format!("{kind} {slug}"));
            }
        }
        // 8. One notification per (user, set): items = newly granted,
        // bare name when the user already owned everything.
        let unlock = set_unlock(def, head_granted, tail_granted)?;
        let body = if items.is_empty() {
            def.name.to_string()
        } else {
            format!("{}: {}", def.name, items.join(", "))
        };
        let achievements_url = format!(
            "{}/customizations/achievements",
            base_url.trim_end_matches('/')
        );
        // DEV-2869: one notification per set, so the link is simply the
        // set's share page; the email's Share-it button carries the
        // same page as an absolute URL.
        let share_path = crate::routes::clear_share::set_completion_page_path(def.slug, user_id);
        let share_url = format!("{}{}", base_url.trim_end_matches('/'), share_path);
        let content = messages::achievement_earned(&[unlock], &achievements_url, Some(&share_url));
        receipts.push(
            notifications::record_in_tx(
                &mut *tx,
                NewNotification {
                    user_id,
                    kind: NotificationKind::AchievementEarned,
                    title: content.subject.clone(),
                    body,
                    link: Some(share_path),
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
    Ok(receipts)
}

/// One completed set for the public profile (DEV-2869): the
/// profile-read counterpart of `achievements::earned_for_profile`.
#[derive(Debug, Clone)]
pub struct ProfileSetCompletion<'a> {
    pub def: &'a SetDef,
    pub completed_at: chrono::DateTime<chrono::Utc>,
}

/// The user's completed sets for their public profile, newest first.
/// Gated on each set's AWARD release — not `reveal_at` — so a
/// `set_clears` row seeded inside the reveal window stays hidden
/// (the same gate `load_set_clear_view` applies; they can't disagree).
/// Rows whose slug no longer resolves to a live definition are
/// skipped silently.
pub async fn completed_for_profile<'a>(
    pool: &sqlx::PgPool,
    sets: &'a [SetDef],
    user_id: Uuid,
    now: chrono::DateTime<chrono::Utc>,
) -> cja::Result<Vec<ProfileSetCompletion<'a>>> {
    let rows = sqlx::query!(
        "SELECT set_slug, completed_at FROM set_clears
         WHERE user_id = $1
         ORDER BY completed_at DESC, set_slug",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to read set completions for profile")?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let def = sets.iter().find(|def| def.slug == row.set_slug)?;
            if !def.release.live(now) {
                return None;
            }
            Some(ProfileSetCompletion {
                def,
                completed_at: row.completed_at,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::customizations::challenges::{
        ChallengeCheck, ChallengeDef, ChallengeReward, ChallengeTierDef, SoloSetup,
    };
    use crate::customizations::moments::{MomentCheck, MomentDef, MomentTierDef};
    use crate::customizations::release::utc;
    use crate::customizations::{challenges, moments};
    use sqlx::PgPool;
    use sqlx::Row as _;

    /// A LIVE challenge def (no reward — a set member shape).
    fn member_challenge(slug: &'static str, set: Option<&'static str>) -> ChallengeDef {
        ChallengeDef {
            slug,
            name: "Fixture member",
            description: "Test-only set-member challenge.",
            reward: None,
            set,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::LIVE,
        }
    }

    /// A LIVE challenge def with its own reward (the Season One drop
    /// shape — a reward-bearing `set: None` member).
    fn rewarding_challenge(slug: &'static str) -> ChallengeDef {
        ChallengeDef {
            slug,
            name: "Fixture rewarding member",
            description: "Test-only reward-bearing member challenge.",
            reward: Some(ChallengeReward {
                head: Head::Frog,
                tail: None,
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::LIVE,
        }
    }

    /// A LIVE moment def (reward-less: clears and notifies bare).
    fn member_moment(slug: &'static str) -> MomentDef {
        MomentDef {
            slug,
            name: "Fixture moment member",
            description: "Test-only set-member moment.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 1 },
            },
            hard: None,
            release: Release::LIVE,
        }
    }

    /// A runtime-constructible set over `members` releasing at `release`.
    fn fixture_set(
        slug: &'static str,
        members: Vec<SetMember>,
        head: Head,
        release: Release,
    ) -> SetDef {
        SetDef {
            slug,
            name: "Fixture set",
            description: "Test-only set.",
            members: Box::leak(members.into_boxed_slice()),
            reward: SetReward { head, tail: None },
            release,
            reveal_at: None,
        }
    }

    async fn user(pool: &PgPool, number: i64) -> Uuid {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(format!("set-{number}"))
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

    async fn count(pool: &PgPool, sql: &'static str, id: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(sql)
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn seed_clear(pool: &PgPool, user_id: Uuid, challenge: &str) {
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier) VALUES ($1, $2, 'base')",
        )
        .bind(user_id)
        .bind(challenge)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_moment_clear(pool: &PgPool, user_id: Uuid, moment: &str) {
        sqlx::query("INSERT INTO moment_clears (user_id, moment, tier) VALUES ($1, $2, 'base')")
            .bind(user_id)
            .bind(moment)
            .execute(pool)
            .await
            .unwrap();
    }

    #[test]
    fn production_registry_validates() {
        assert_eq!(
            validate_registry(PRODUCTION, challenges::PRODUCTION, moments::PRODUCTION),
            Ok(())
        );
        // The two shipped sets and their member shapes, pinned.
        assert_eq!(PRODUCTION.len(), 2);
        assert_eq!(PRODUCTION[0].slug, "starter_ladder");
        assert_eq!(PRODUCTION[0].members.len(), 3);
        assert_eq!(PRODUCTION[0].reward.head, Head::StarterLadder);
        assert_eq!(PRODUCTION[1].slug, "season_1");
        assert_eq!(PRODUCTION[1].members.len(), 6);
        assert_eq!(PRODUCTION[1].reward.head, Head::SeasonOne);
        assert_eq!(
            PRODUCTION[1].release.schedule().map(|s| s.release_at),
            Some(season1::RELEASE_FEB_05)
        );
        // DEV-2864: the reveal pins — Starter follows its own release,
        // Season One's card is visible from its first drop (Jan 1).
        assert_eq!(PRODUCTION[0].reveal_at, None);
        assert_eq!(PRODUCTION[1].reveal_at, Some(season1::RELEASE_JAN_01));
    }

    #[test]
    fn validate_registry_rejects_bad_sets() {
        // Positive baseline: a reward-bearing `set: None` challenge
        // member is ACCEPTED (the Season One shape), and a scheduled set
        // equals the max scheduled member release_at.
        let scheduled_member = ChallengeDef {
            slug: "scheduled_member",
            name: "Scheduled member",
            description: "Releases with the set.",
            reward: Some(ChallengeReward {
                head: Head::Frog,
                tail: None,
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::scheduled(None, utc(1_800_000_000)),
        };
        let aligned = fixture_set(
            "aligned",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "scheduled_member",
            }],
            Head::Frog,
            Release::scheduled(None, utc(1_800_000_000)),
        );
        assert_eq!(
            validate_registry(&[aligned], std::slice::from_ref(&scheduled_member), &[]),
            Ok(())
        );

        // Member slug missing from the challenge registry.
        let missing_member = fixture_set(
            "missing_member",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "no_such_challenge",
            }],
            Head::Frog,
            Release::LIVE,
        );
        let challenges = [member_challenge("c1", None)];
        assert!(
            validate_registry(&[missing_member], &challenges, &[])
                .unwrap_err()
                .contains("no_such_challenge is not in the challenge registry")
        );

        // Member slug missing from the moment registry.
        let missing_moment = fixture_set(
            "missing_moment",
            vec![SetMember {
                family: SetFamily::Moment,
                slug: "no_such_moment",
            }],
            Head::Frog,
            Release::LIVE,
        );
        assert!(
            validate_registry(&[missing_moment], &challenges, &[])
                .unwrap_err()
                .contains("no_such_moment is not in the moment registry")
        );

        // Release_at != max member release_at, both directions. Members
        // are LIVE here, so use scheduled members.
        let late = fixture_set(
            "late",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "scheduled_member",
            }],
            Head::Frog,
            Release::scheduled(None, utc(1_800_000_000) + chrono::Duration::hours(1)),
        );
        assert!(
            validate_registry(&[late], std::slice::from_ref(&scheduled_member), &[])
                .unwrap_err()
                .contains("releases at")
        );
        let early = fixture_set(
            "early",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "scheduled_member",
            }],
            Head::Frog,
            Release::scheduled(None, utc(1_800_000_000) - chrono::Duration::hours(1)),
        );
        assert!(
            validate_registry(&[early], std::slice::from_ref(&scheduled_member), &[])
                .unwrap_err()
                .contains("releases at")
        );

        // A LIVE set with a scheduled member: rejected — a live set's card
        // and reward line render member names and counts immediately, so
        // a scheduled member would leak (the DEV-2126 fail-closed rule).
        let live_with_scheduled = fixture_set(
            "live_with_scheduled",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "scheduled_member",
            }],
            Head::Frog,
            Release::LIVE,
        );
        assert!(
            validate_registry(
                &[live_with_scheduled],
                std::slice::from_ref(&scheduled_member),
                &[]
            )
            .unwrap_err()
            .contains(
                "live_with_scheduled is live but member challenge scheduled_member is scheduled"
            )
        );
        // The positive shape: a LIVE set over LIVE members still validates.
        let live_over_live = fixture_set(
            "live_over_live",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "c1",
            }],
            Head::Frog,
            Release::LIVE,
        );
        assert_eq!(
            validate_registry(&[live_over_live], &challenges, &[]),
            Ok(())
        );

        // A LIVE set with a scheduled MOMENT member: the moment arm of
        // the same fail-closed rule — a live set's card and reward line
        // render member names and counts immediately, so a scheduled
        // member would leak whichever family it belongs to.
        let scheduled_moment = MomentDef {
            slug: "scheduled_moment",
            name: "Scheduled moment member",
            description: "Releases with the set.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 1 },
            },
            hard: None,
            release: Release::scheduled(None, utc(1_800_000_000)),
        };
        let live_with_scheduled_moment = fixture_set(
            "live_with_scheduled_moment",
            vec![SetMember {
                family: SetFamily::Moment,
                slug: "scheduled_moment",
            }],
            Head::Frog,
            Release::LIVE,
        );
        assert!(
            validate_registry(&[live_with_scheduled_moment], &[], &[scheduled_moment])
                .unwrap_err()
                .contains(
                    "live_with_scheduled_moment is live but member moment scheduled_moment is scheduled"
                )
        );
        // The positive shape: a LIVE set over a LIVE moment member
        // validates too.
        let live_over_live_moment = fixture_set(
            "live_over_live_moment",
            vec![SetMember {
                family: SetFamily::Moment,
                slug: "m1",
            }],
            Head::Frog,
            Release::LIVE,
        );
        assert_eq!(
            validate_registry(&[live_over_live_moment], &[], &[member_moment("m1")]),
            Ok(())
        );

        // A scheduled set with no scheduled member: rejected.
        let no_scheduled_members = fixture_set(
            "no_scheduled_members",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "c1",
            }],
            Head::Frog,
            Release::scheduled(None, utc(1_800_000_000)),
        );
        assert!(
            validate_registry(&[no_scheduled_members], &challenges, &[])
                .unwrap_err()
                .contains("no member is scheduled")
        );

        // Mis-tag: a challenge member tagged with some OTHER set.
        let tagged = [member_challenge("c1", Some("other_set"))];
        let mis_tagged = fixture_set(
            "mis_tagged",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "c1",
            }],
            Head::Frog,
            Release::LIVE,
        );
        assert!(
            validate_registry(&[mis_tagged], &tagged, &[])
                .unwrap_err()
                .contains("which is tagged with set other_set")
        );

        // Dangling tag: a challenge tagged with a set that doesn't
        // exist.
        let dangling = [member_challenge("c1", Some("no_such_set"))];
        assert!(
            validate_registry(&[], &dangling, &[])
                .unwrap_err()
                .contains("tagged with unknown set no_such_set")
        );

        // Tagged but not a member: the set exists but doesn't list the
        // tagged challenge.
        let other = fixture_set(
            "other_set",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "c2",
            }],
            Head::Frog,
            Release::LIVE,
        );
        let tagged_other = [
            member_challenge("c1", Some("other_set")),
            member_challenge("c2", None),
        ];
        assert!(
            validate_registry(&[other], &tagged_other, &[])
                .unwrap_err()
                .contains("tagged with set other_set but is not one of its members")
        );

        // Duplicate member.
        let duplicate = fixture_set(
            "duplicate",
            vec![
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "c1",
                },
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "c1",
                },
            ],
            Head::Frog,
            Release::LIVE,
        );
        assert!(
            validate_registry(&[duplicate], &challenges, &[])
                .unwrap_err()
                .contains("duplicate member")
        );

        // No members at all.
        let empty = fixture_set("empty", vec![], Head::Frog, Release::LIVE);
        assert!(
            validate_registry(&[empty], &challenges, &[])
                .unwrap_err()
                .contains("no members")
        );

        // An unschedulable teaser (teaser_at after release_at) cannot
        // be fixture-built: `Release::scheduled` panics on the ordering
        // at construction (pinned by challenges.rs's
        // `scheduled_panics_on_teaser_after_release`), and `Release`'s
        // schedule field is private, so no runtime-built SetDef can
        // carry one into the validator. The schedule rule
        // `validate_registry` applies is `Schedule::validate`, covered
        // directly by release.rs's and challenges.rs's own tests — the
        // branch stays as a runtime guard, like the PNG-URL rule.

        // Empty name and description.
        let mut unnamed = fixture_set(
            "unnamed",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "c1",
            }],
            Head::Frog,
            Release::LIVE,
        );
        unnamed.name = "";
        assert!(
            validate_registry(&[unnamed], &challenges, &[])
                .unwrap_err()
                .contains("empty name")
        );

        // Duplicate set slugs.
        let one = fixture_set(
            "dupe",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "c1",
            }],
            Head::Frog,
            Release::LIVE,
        );
        let two = fixture_set(
            "dupe",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "c2",
            }],
            Head::Frog,
            Release::LIVE,
        );
        assert!(
            validate_registry(&[one, two], &challenges, &[])
                .unwrap_err()
                .contains("duplicate set slug dupe")
        );
    }

    /// The DEV-2864 reveal rules: `reveal_at` (the card-visible instant)
    /// may move the CARD earlier than the award gate — never later than
    /// `release`, never before the first scheduled member's release,
    /// and never onto a live set (a reveal would hide a completable
    /// set). The positive shapes pin the Starter ladder (reveal ==
    /// release == first member) and Season One (reveal == first member,
    /// release == last member).
    #[test]
    fn validate_registry_rejects_bad_reveal() {
        let scheduled_member = ChallengeDef {
            slug: "scheduled_member",
            name: "Scheduled member",
            description: "Releases with the set.",
            reward: Some(ChallengeReward {
                head: Head::Frog,
                tail: None,
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::scheduled(None, utc(1_800_000_000)),
        };
        let later_member = ChallengeDef {
            slug: "later_member",
            release: Release::scheduled(None, utc(1_800_000_000) + chrono::Duration::hours(2)),
            ..scheduled_member.clone()
        };
        let one_member_sets = |reveal_at: Option<DateTime<Utc>>| {
            vec![SetDef {
                reveal_at,
                ..fixture_set(
                    "one_member",
                    vec![SetMember {
                        family: SetFamily::Challenge,
                        slug: "scheduled_member",
                    }],
                    Head::Frog,
                    Release::scheduled(None, utc(1_800_000_000)),
                )
            }]
        };
        let two_member_sets = |reveal_at: Option<DateTime<Utc>>| {
            vec![SetDef {
                reveal_at,
                ..fixture_set(
                    "two_members",
                    vec![
                        SetMember {
                            family: SetFamily::Challenge,
                            slug: "scheduled_member",
                        },
                        SetMember {
                            family: SetFamily::Challenge,
                            slug: "later_member",
                        },
                    ],
                    Head::Frog,
                    Release::scheduled(None, utc(1_800_000_000) + chrono::Duration::hours(2)),
                )
            }]
        };

        // The Starter shape: reveal == release == first member — Ok.
        assert_eq!(
            validate_registry(
                &one_member_sets(Some(utc(1_800_000_000))),
                std::slice::from_ref(&scheduled_member),
                &[]
            ),
            Ok(())
        );

        // reveal after release: rejected.
        assert!(
            validate_registry(
                &one_member_sets(Some(utc(1_800_000_000) + chrono::Duration::hours(1))),
                std::slice::from_ref(&scheduled_member),
                &[]
            )
            .unwrap_err()
            .contains("is after its release")
        );

        // Two members (set release = the max, so the equality rule
        // passes): reveal before the first member — rejected.
        let both = [scheduled_member.clone(), later_member.clone()];
        assert!(
            validate_registry(
                &two_member_sets(Some(utc(1_800_000_000) - chrono::Duration::seconds(1))),
                &both,
                &[]
            )
            .unwrap_err()
            .contains("precedes its first member release")
        );
        // reveal == first member (the Season One shape) — Ok.
        assert_eq!(
            validate_registry(&two_member_sets(Some(utc(1_800_000_000))), &both, &[]),
            Ok(())
        );

        // A LIVE set with reveal_at: rejected — the card renders
        // immediately; a reveal would hide a completable set.
        let live_challenges = [member_challenge("c1", None)];
        let live_reveal = SetDef {
            reveal_at: Some(utc(1_800_000_000)),
            ..fixture_set(
                "live_reveal",
                vec![SetMember {
                    family: SetFamily::Challenge,
                    slug: "c1",
                }],
                Head::Frog,
                Release::LIVE,
            )
        };
        assert!(
            validate_registry(&[live_reveal], &live_challenges, &[])
                .unwrap_err()
                .contains("is live but carries reveal_at")
        );
    }

    /// Completion inserts one set_clear, one grant (source 'set'), and
    /// exactly one notification; a second call is a no-op.
    #[sqlx::test(migrations = "../migrations")]
    async fn set_completion_grants_notifies_once(pool: PgPool) {
        let user_id = user(&pool, 274_2001).await;
        let set = fixture_set(
            "fixture_set",
            vec![
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "m1",
                },
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "m2",
                },
            ],
            Head::Frog,
            // A past release: completion is release-legal at any wall
            // clock (the DB-clock gate is the fixture determinism).
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1)),
        );
        seed_clear(&pool, user_id, "m1").await;

        let mut tx = pool.begin().await.unwrap();
        seed_clear(&pool, user_id, "m2").await;
        let receipts = award_completed_sets_in_tx(
            &mut tx,
            std::slice::from_ref(&set),
            user_id,
            "https://arena.example",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(receipts.len(), 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                user_id
            )
            .await,
            1
        );
        let grant = sqlx::query(
            "SELECT source FROM customization_grants WHERE user_id = $1 AND customization_type = 'head' AND slug = 'frog'",
        )
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let source: &str = grant.get("source");
        assert_eq!(source, "set");
        let notifications = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            user_id,
        )
        .await;
        assert_eq!(notifications, 1);
        let body: String = sqlx::query_scalar("SELECT body FROM notifications WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(body.contains("Fixture set"), "body: {body}");
        assert!(body.contains("head frog"), "body: {body}");
        // DEV-2869: the notification links the set's share page, and the
        // email's Share-it action carries the same page as an absolute
        // URL in both bodies.
        let (link, text, html_body): (Option<String>, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT n.link, e.text, e.html_body FROM notifications n \
                 JOIN notification_emails e USING (notification_id) \
                 WHERE n.user_id = $1 AND n.kind = 'achievement_earned'",
            )
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(link, Some(format!("/sets/fixture_set/completed/{user_id}")));
        let share_url = format!("https://arena.example/sets/fixture_set/completed/{user_id}");
        assert!(text.unwrap().contains(&format!("Share it: {share_url}")));
        assert!(html_body.unwrap().contains(&share_url));
        // Following the notification link as the owner returns 200: the
        // set_clears row exists (the page 404s without one). The fixture
        // set isn't in `production_registry()`, so call the same inner
        // function the route calls.
        let state = crate::state::AppState::test_from_pool(pool.clone());
        let factory = crate::components::page_factory::PageFactory {
            flash: crate::components::flash::Flash {
                message: None,
                flash_type: None,
            },
            user: None,
            path: "/sets".to_string(),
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
                crate::routes::clear_share::set_completion_page_response(
                    &state,
                    None,
                    std::slice::from_ref(&set),
                    &[],
                    &[],
                    chrono::Utc::now(),
                    "fixture_set",
                    &user_id.to_string(),
                    &headers,
                    factory,
                )
                .await
            ),
            axum::http::StatusCode::OK
        );

        // Second call in a fresh transaction: no new rows, no receipt.
        let mut tx = pool.begin().await.unwrap();
        let receipts =
            award_completed_sets_in_tx(&mut tx, &[set], user_id, "https://arena.example")
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert!(receipts.is_empty());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                user_id
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                user_id
            )
            .await,
            1
        );
    }

    /// A user who already owns the reward from another source still gets
    /// the set_clear row and one bare-name notification.
    #[sqlx::test(migrations = "../migrations")]
    async fn set_completion_notifies_with_bare_name_when_item_already_owned(pool: PgPool) {
        let user_id = user(&pool, 274_2002).await;
        let set = fixture_set(
            "fixture_set",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "m1",
            }],
            Head::Frog,
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1)),
        );
        seed_clear(&pool, user_id, "m1").await;
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'frog', 'token')",
        )
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();

        let mut tx = pool.begin().await.unwrap();
        let receipts =
            award_completed_sets_in_tx(&mut tx, &[set], user_id, "https://arena.example")
                .await
                .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(receipts.len(), 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                user_id
            )
            .await,
            1
        );
        // The pre-existing grant is untouched (source stays 'token', no
        // new row: ON CONFLICT).
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1 AND slug = 'frog'",
                user_id
            )
            .await,
            1
        );
        let body: String = sqlx::query_scalar("SELECT body FROM notifications WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(body, "Fixture set");
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                user_id
            )
            .await,
            1
        );
    }

    /// A future release never awards, even with every member cleared.
    #[sqlx::test(migrations = "../migrations")]
    async fn future_release_set_never_awards(pool: PgPool) {
        let user_id = user(&pool, 274_2003).await;
        let set = fixture_set(
            "future_set",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "m1",
            }],
            Head::Frog,
            Release::scheduled(None, chrono::Utc::now() + chrono::Duration::hours(1)),
        );
        seed_clear(&pool, user_id, "m1").await;

        let mut tx = pool.begin().await.unwrap();
        let receipts =
            award_completed_sets_in_tx(&mut tx, &[set], user_id, "https://arena.example")
                .await
                .unwrap();
        tx.commit().await.unwrap();

        assert!(receipts.is_empty());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                user_id
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                user_id
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
                user_id
            )
            .await,
            0
        );
    }

    /// DEV-2864: a REVEALED set — the card-visible instant has passed —
    /// with its award gate still in the future never completes or
    /// grants, even with every member cleared: `reveal_at` is
    /// display-only; awarding keys on `release` alone. The sibling of
    /// [`future_release_set_never_awards`], differing only in the
    /// passed reveal.
    #[sqlx::test(migrations = "../migrations")]
    async fn revealed_set_before_release_never_awards(pool: PgPool) {
        let user_id = user(&pool, 274_2006).await;
        let set = SetDef {
            reveal_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
            ..fixture_set(
                "revealed_future_set",
                vec![SetMember {
                    family: SetFamily::Challenge,
                    slug: "m1",
                }],
                Head::Frog,
                Release::scheduled(None, chrono::Utc::now() + chrono::Duration::hours(1)),
            )
        };
        seed_clear(&pool, user_id, "m1").await;

        let mut tx = pool.begin().await.unwrap();
        let receipts =
            award_completed_sets_in_tx(&mut tx, &[set], user_id, "https://arena.example")
                .await
                .unwrap();
        tx.commit().await.unwrap();

        assert!(receipts.is_empty());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                user_id
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                user_id
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1",
                user_id
            )
            .await,
            0
        );
    }

    /// A season-shaped set spans both families: challenge clears plus
    /// one moment clear complete it on the moment side.
    #[sqlx::test(migrations = "../migrations")]
    async fn season_set_spans_families(pool: PgPool) {
        let user_id = user(&pool, 274_2004).await;
        let set = fixture_set(
            "spanning_set",
            vec![
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "sc1",
                },
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "sc2",
                },
                SetMember {
                    family: SetFamily::Moment,
                    slug: "sm1",
                },
            ],
            Head::Frog,
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1)),
        );
        seed_clear(&pool, user_id, "sc1").await;
        seed_clear(&pool, user_id, "sc2").await;
        // The moment clear is the LAST member, inserted inside the
        // transaction — the moment-path shape.
        let mut tx = pool.begin().await.unwrap();
        seed_moment_clear(&pool, user_id, "sm1").await;
        let receipts =
            award_completed_sets_in_tx(&mut tx, &[set], user_id, "https://arena.example")
                .await
                .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(receipts.len(), 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1 AND set_slug = 'spanning_set'",
                user_id
            )
            .await,
            1
        );
    }

    /// The lost-update pin, deterministic: two concurrent member clears
    /// for one user serialize on the advisory lock; the second
    /// evaluation sees the first's committed clear and the set awards
    /// exactly once. Without the lock, both would read 2/3 members and
    /// neither would award.
    #[sqlx::test(migrations = "../migrations")]
    async fn concurrent_member_clears_award_the_set_exactly_once(pool: PgPool) {
        let user_id = user(&pool, 274_2005).await;
        let set = fixture_set(
            "concurrent_set",
            vec![
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "k1",
                },
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "k2",
                },
                SetMember {
                    family: SetFamily::Challenge,
                    slug: "k3",
                },
            ],
            Head::Frog,
            Release::scheduled(None, chrono::Utc::now() - chrono::Duration::hours(1)),
        );
        // Member 1's clear, committed.
        seed_clear(&pool, user_id, "k1").await;

        // Transaction A: member 2's clear, then the award call — sees
        // 2/3 members, awards nothing, and HOLDS the advisory lock.
        let mut tx_a = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier) VALUES ($1, 'k2', 'base')",
        )
        .bind(user_id)
        .execute(&mut *tx_a)
        .await
        .unwrap();
        award_completed_sets_in_tx(
            &mut tx_a,
            std::slice::from_ref(&set),
            user_id,
            "https://arena.example",
        )
        .await
        .unwrap();

        // Transaction B, on another connection: member 3's clear, then
        // its award call — blocks on A's advisory lock (not yet
        // committed).
        let pool_b = pool.clone();
        let task = tokio::spawn(async move {
            let mut tx_b = pool_b.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO challenge_clears (user_id, challenge, tier) VALUES ($1, 'k3', 'base')",
            )
            .bind(user_id)
            .execute(&mut *tx_b)
            .await
            .unwrap();
            award_completed_sets_in_tx(&mut tx_b, &[set], user_id, "https://arena.example")
                .await
                .unwrap();
            tx_b.commit().await.unwrap();
        });

        // Wait until exactly one backend waits on the set-clears lock —
        // bounded, so a bug fails the test instead of hanging it.
        let blocked = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let waiting: i64 = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM pg_stat_activity \
                     WHERE query LIKE 'SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))%' \
                       AND wait_event_type = 'Lock' \
                       AND datname = current_database()",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                if waiting == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            blocked.is_ok(),
            "transaction B never blocked on the advisory lock"
        );

        tx_a.commit().await.unwrap();
        task.await.unwrap();

        // Exactly once: one clear row, one notification, one grant.
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                user_id
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
                user_id
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM customization_grants WHERE user_id = $1 AND slug = 'frog'",
                user_id
            )
            .await,
            1
        );
    }

    // --- DEV-2742: scoring-path integrations (the set hook) -------------------

    async fn game(pool: &PgPool, board: &str, game_type: &str) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO games (board_size, game_type, status, finished_at)              VALUES ($1, $2, 'finished', NOW()) RETURNING game_id",
        )
        .bind(board)
        .bind(game_type)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn participant(pool: &PgPool, game_id: Uuid, snake_id: Uuid, placement: i32) -> Uuid {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement)              VALUES ($1, $2, $3) RETURNING game_battlesnake_id",
        )
        .bind(game_id)
        .bind(snake_id)
        .bind(placement)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn frame(turn: i32, bodies: &[(&str, Vec<(i32, i32)>)]) -> serde_json::Value {
        serde_json::json!({
            "Turn": turn,
            "Snakes": bodies
                .iter()
                .map(|(id, body)| {
                    serde_json::json!({
                        "ID": id,
                        "Name": format!("snake {id}"),
                        "Body": body.iter()
                            .map(|&(x, y)| serde_json::json!({"X": x, "Y": y}))
                            .collect::<Vec<_>>(),
                        "Health": 90,
                    })
                })
                .collect::<Vec<_>>(),
            "Food": [],
            "Hazards": [],
        })
    }

    async fn turn_row(pool: &PgPool, game_id: Uuid, turn: i32, frame_data: serde_json::Value) {
        sqlx::query("INSERT INTO turns (game_id, turn_number, frame_data) VALUES ($1, $2, $3)")
            .bind(game_id)
            .bind(turn)
            .bind(frame_data)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The challenge scoring path, reward-less set member: the one game
    /// that finishes the set inserts the challenge clear, the set clear,
    /// the set grant — and EXACTLY ONE notification (the set's; the
    /// member clears silently), all in one transaction.
    #[sqlx::test(migrations = "../migrations")]
    async fn challenge_path_completes_set_with_one_notification(pool: PgPool) {
        let owner = user(&pool, 274_2101).await;
        let solo = snake(&pool, owner, "set member snake").await;
        let challenge = ChallengeDef {
            slug: "member_clear",
            name: "Fixture Member",
            description: "Test-only set member.",
            reward: None,
            set: Some("fixture_set"),
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::LIVE,
        };
        let set = fixture_set(
            "fixture_set",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "member_clear",
            }],
            Head::Frog,
            // LIVE members + a LIVE set: the runtime DB-clock gate passes.
            Release::LIVE,
        );
        let registry = [challenge];

        let game_id = game(&pool, "7x7", "Solo").await;
        participant(&pool, game_id, solo, 1).await;
        for turn in 0..=10 {
            turn_row(
                &pool,
                game_id,
                turn,
                frame(turn, &[("solo", vec![(3, 3), (3, 2), (3, 1)])]),
            )
            .await;
        }

        let stats = crate::customizations::challenges::score_game(
            &pool,
            &registry,
            &[set],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1 AND set_slug = 'fixture_set'",
                owner
            )
            .await,
            1
        );
        let grant: (String, String) = sqlx::query_as(
            "SELECT customization_type, slug FROM customization_grants WHERE user_id = $1",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(grant, ("head".to_string(), "frog".to_string()));
        // Exactly ONE notification: the set's (the reward-less member
        // adds none of its own).
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(notifications, 1, "only the set's notification");
        let notification_body: String =
            sqlx::query_scalar("SELECT body FROM notifications WHERE user_id = $1")
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            notification_body.contains("Fixture set"),
            "{notification_body}"
        );
        assert!(
            notification_body.contains("head frog"),
            "{notification_body}"
        );
        assert!(
            !notification_body.contains("Fixture Member"),
            "the reward-less member has no line: {notification_body}"
        );
    }

    /// The challenge scoring path, reward-bearing member: the completing
    /// game produces EXACTLY TWO notifications — the member's own line
    /// plus the set's — both recorded in the same transaction.
    #[sqlx::test(migrations = "../migrations")]
    async fn challenge_path_rewarding_member_notifies_twice(pool: PgPool) {
        let owner = user(&pool, 274_2102).await;
        let solo = snake(&pool, owner, "rewarding member snake").await;
        let challenge = ChallengeDef {
            slug: "rewarding_member",
            name: "Fixture Rewarding Member",
            description: "Test-only reward-bearing member.",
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
            hard: None,
            release: Release::LIVE,
        };
        let set = fixture_set(
            "fixture_set",
            vec![SetMember {
                family: SetFamily::Challenge,
                slug: "rewarding_member",
            }],
            Head::Frog,
            Release::LIVE,
        );
        let registry = [challenge];

        let game_id = game(&pool, "7x7", "Solo").await;
        participant(&pool, game_id, solo, 1).await;
        for turn in 0..=10 {
            turn_row(
                &pool,
                game_id,
                turn,
                frame(turn, &[("solo", vec![(3, 3), (3, 2), (3, 1)])]),
            )
            .await;
        }

        let stats = crate::customizations::challenges::score_game(
            &pool,
            &registry,
            &[set],
            game_id,
            "https://arena.example",
            "game",
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 1);
        // `stats.grants` counts only the CHALLENGE family's own grant
        // (the member's head); the set's grant lands via
        // `award_completed_sets_in_tx` and never touches challenge
        // stats — assert it by provenance below instead.
        assert_eq!(stats.grants, 1, "the member's own head grant only");
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                owner
            )
            .await,
            1
        );
        // Two grants with distinct provenance: the member's own reward
        // (source 'challenge') and the set's (source 'set'). Sorted
        // Rust-side — never ORDER BY a text column across collations.
        let mut grants: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT customization_type, slug, source FROM customization_grants WHERE user_id = $1",
        )
        .bind(owner)
        .fetch_all(&pool)
        .await
        .unwrap();
        grants.sort();
        assert_eq!(
            grants,
            vec![
                ("head".to_string(), "frog".to_string(), "set".to_string()),
                (
                    "head".to_string(),
                    "rose".to_string(),
                    "challenge".to_string()
                ),
            ]
        );
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            owner,
        )
        .await;
        assert_eq!(notifications, 2, "the member's own line plus the set's");
        let bodies: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM notifications WHERE user_id = $1 ORDER BY created_at",
        )
        .bind(owner)
        .fetch_all(&pool)
        .await
        .unwrap();
        let all = bodies.join("\n---\n");
        assert!(all.contains("Fixture Rewarding Member"), "{all}");
        assert!(all.contains("head rose"), "{all}");
        assert!(all.contains("Fixture set"), "{all}");
        assert!(all.contains("head frog"), "{all}");
    }

    /// The moment scoring path: a reward-less moment whose clear
    /// finishes a set produces EXACTLY TWO notifications — the moment's
    /// own bare-name line plus the set's — in the same transaction.
    #[sqlx::test(migrations = "../migrations")]
    async fn moment_path_completes_set_with_two_notifications(pool: PgPool) {
        let winner = user(&pool, 274_2103).await;
        let moment = MomentDef {
            slug: "fixture_moment_member",
            name: "Fixture Moment Member",
            description: "Test-only set-member moment.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 1 },
            },
            hard: None,
            release: Release::LIVE,
        };
        let set = fixture_set(
            "fixture_set",
            vec![SetMember {
                family: SetFamily::Moment,
                slug: "fixture_moment_member",
            }],
            Head::Frog,
            Release::LIVE,
        );
        let registry = [moment];

        // A 4-snake public ladder game: seat 0 (the winner) kills seat 1
        // (15 longer — any advantage clears min_advantage: 1) on turn 30.
        let game_id = game(&pool, "11x11", "Standard").await;
        let winner_snake = snake(&pool, winner, "moment set winner").await;
        let winner_seat = participant(&pool, game_id, winner_snake, 1).await;
        let mut seats = vec![winner_seat];
        for index in 0..3 {
            let opponent = user(&pool, 274_2110 + index).await;
            let opponent_snake = snake(&pool, opponent, &format!("moment set rival {index}")).await;
            seats.push(participant(&pool, game_id, opponent_snake, index as i32 + 2).await);
        }
        // The public-ladder marker (the moment eligibility rule).
        let leaderboard_id: Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboards (name) VALUES ('set fixture ladder') RETURNING leaderboard_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        crate::models::leaderboard::create_leaderboard_game(&pool, leaderboard_id, game_id)
            .await
            .unwrap();

        let winner_body: Vec<(i32, i32)> = (0..5).map(|i| (i, 0)).collect();
        let victim_body: Vec<(i32, i32)> = (0..20).map(|i| (i % 11, 1)).collect();
        let other_body: Vec<(i32, i32)> = (5..10).map(|i| (i, 5)).collect();
        let bodies: [(String, Vec<(i32, i32)>); 4] = [
            (seats[0].to_string(), winner_body),
            (seats[1].to_string(), victim_body),
            (seats[2].to_string(), other_body.clone()),
            (seats[3].to_string(), other_body),
        ];
        for turn in 0..=40 {
            let frame_bodies: Vec<(&str, Vec<(i32, i32)>)> = bodies
                .iter()
                .map(|(seat, body)| (seat.as_str(), body.clone()))
                .collect();
            let mut frame_data = frame(turn, &frame_bodies);
            if turn >= 30 {
                for snake in frame_data["Snakes"].as_array_mut().unwrap() {
                    if snake["ID"].as_str() == Some(seats[1].to_string().as_str()) {
                        snake["Death"] = serde_json::json!({
                            "Cause": "snake-collision",
                            "Turn": 30,
                            "EliminatedBy": seats[0].to_string(),
                        });
                        snake["StatusCode"] = if turn == 30 {
                            serde_json::json!(200)
                        } else {
                            serde_json::json!(0)
                        };
                    }
                }
            }
            turn_row(&pool, game_id, turn, frame_data).await;
        }

        let stats = crate::customizations::moments::score_game(
            &pool,
            &registry,
            &[set],
            game_id,
            "https://arena.example",
            "game",
            &crate::highlights::types::HouseSnakeConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(stats.clears, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM set_clears WHERE user_id = $1",
                winner
            )
            .await,
            1
        );
        let notifications: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM notifications WHERE user_id = $1",
            winner,
        )
        .await;
        assert_eq!(
            notifications, 2,
            "the moment's bare-name line plus the set's"
        );
        let bodies: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM notifications WHERE user_id = $1 ORDER BY created_at",
        )
        .bind(winner)
        .fetch_all(&pool)
        .await
        .unwrap();
        let all = bodies.join("\n---\n");
        assert!(all.contains("Fixture Moment Member"), "{all}");
        assert!(all.contains("Fixture set"), "{all}");
        assert!(all.contains("head frog"), "{all}");
    }
}
