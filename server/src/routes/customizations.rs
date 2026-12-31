use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use chrono::Timelike as _;
use color_eyre::eyre::Context as _;
use maud::{Markup, html};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

use crate::{
    components::{count_progress::count_progress, page::Page, page_factory::PageFactory},
    customizations::{
        self, Availability, CustomizationDef, Group, Head, Tail, UnlockOutcome, achievements,
        achievements::{Achievement, AchievementDef},
        moments::{MomentDef, MomentTier},
        sets::{SetDef, SetFamily},
    },
    errors::{ServerResult, WithStatus},
    flasher::Flasher,
    models::{
        customization_unlock_code::{self as codes, RedeemOutcome},
        user::User,
    },
    routes::auth::{CurrentUser, OptionalUser},
    state::AppState,
};

fn item_unlocked(
    def: &CustomizationDef,
    kind: &str,
    slug: &str,
    granted: &HashSet<(String, String)>,
) -> bool {
    def.is_free() || granted.contains(&(kind.to_string(), slug.to_string()))
}

fn customization_tabs(achievements_active: bool) -> Markup {
    html! {
        nav class="modes cz-modes" aria-label="Customizations" {
            a class=(if achievements_active { "mode" } else { "mode on" })
                href="/customizations" aria-current=[(!achievements_active).then_some("page")] { "Catalog" }
            a class=(if achievements_active { "mode on" } else { "mode" })
                href="/customizations/achievements" aria-current=[achievements_active.then_some("page")] { "Achievements" }
        }
    }
}

fn guest_sign_in_note() -> Markup {
    html! {
        p class="cz-note" {
            "Browsing as a guest — "
            a href="/login" { "sign in" }
            " to see which cosmetics your account has unlocked."
        }
    }
}

fn root_endpoint_note() -> Markup {
    html! { "snake declares its customizations from its root endpoint" }
}

fn ladder_reward(kind: &str, slug: &str, image_url: &str, def: &CustomizationDef) -> Markup {
    html! {
        div class="cz-step-reward" {
            div class="cz-swatch" { img src=(image_url) alt=(def.display_name) loading="lazy"; }
            div class="cz-step-reward-copy" {
                span class="cz-step-reward-name" { (def.display_name) }
                code { (kind) ": " (slug) }
            }
        }
    }
}

fn achievement_unlocked(achievement: Achievement, granted: &HashSet<(String, String)>) -> bool {
    def_unlocked(&achievement.def(), granted)
}

fn def_unlocked(def: &AchievementDef, granted: &HashSet<(String, String)>) -> bool {
    item_unlocked(&def.head.def(), Head::KIND, def.head.slug(), granted)
        && def
            .tail
            .is_none_or(|tail| item_unlocked(&tail.def(), Tail::KIND, tail.slug(), granted))
}

/// The progress slot shared by both achievement cards. `None` unless the card
/// is locked, count-based, and has a loaded count. A scheduled achievement
/// shows nothing even after release: its count includes pre-release games,
/// which the award does not honor.
fn achievement_progress(
    def: &AchievementDef,
    unlocked: bool,
    current: Option<i64>,
) -> Option<Markup> {
    if unlocked || def.release.is_scheduled() {
        return None;
    }
    let rule = def.count?;
    let current = current?;
    Some(html! {
        div class="cz-progress" { (count_progress(current, rule.target, rule.unit)) }
    })
}

fn ladder_step(
    achievement: Achievement,
    index: usize,
    granted: &HashSet<(String, String)>,
    counts: &HashMap<Achievement, i64>,
    next_up: bool,
    share_href: Option<&str>,
) -> Markup {
    let def = achievement.def();
    let unlocked = def_unlocked(&def, granted);
    let progress = achievement_progress(&def, unlocked, counts.get(&achievement).copied());
    html! {
        li class=(if next_up { "cz-step next-up" } else { "cz-step" }) {
            div class="cz-step-marker" {
                span class="sr-only" { "Step " (index + 1) }
                span aria-hidden="true" { @if unlocked { "✓" } @else { (index + 1) } }
            }
            div class="cz-step-card" {
                div class="cz-step-heading" {
                    h3 { (def.name) }
                    span class=(if unlocked { "cz-step-state badge ok" } else { "cz-step-state badge" }) {
                        @if unlocked { "Unlocked" } @else { "Locked" }
                    }
                    @if let Some(href) = share_href {
                        a class="cz-share-link" href=(href) { "Share" }
                    }
                }
                @if next_up { span class="cz-next-up" { "Next up" } }
                p class="cz-step-description" { (def.description) }
                @if let Some(progress) = progress { (progress) }
                div class="cz-step-rewards" {
                    (ladder_reward(Head::KIND, def.head.slug(), &def.head.image_url(), &def.head.def()))
                    @if let Some(tail) = def.tail {
                        (ladder_reward(Tail::KIND, tail.slug(), &tail.image_url(), &tail.def()))
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn catalog_item(
    kind: &str,
    slug: &str,
    image_url: &str,
    def: &CustomizationDef,
    granted: &HashSet<(String, String)>,
    signed_in: bool,
    balance: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Markup {
    let unlocked = item_unlocked(def, kind, slug, granted);
    // DEV-2119: a visible item's card must never print an unreleased
    // achievement's name or rule.
    let achievement = achievements::for_item_live(kind, slug, now);

    html! {
        div .cz-item .locked[!unlocked] {
            div class="cz-swatch" {
                img src=(image_url) alt="" loading="lazy";
            }
            div class="cz-name" title=(def.display_name) { (def.display_name) }
            code class="cz-slug" { (kind) ": " (slug) }
            @if let Some(achievement) = achievement {
                p class="cz-description" { (achievement.name) ": " (achievement.description) }
            } @else if !def.description.is_empty() {
                p class="cz-description" { (def.description) }
            }
            @if unlocked {
                span class="badge ok" { "Unlocked" }
            } @else {
                span class="badge" { "Locked" }
            }
            @if signed_in && !unlocked && def.is_token_unlockable() && balance > 0 {
                form class="cz-unlock-form" method="post" action="/customizations/unlock" {
                    input type="hidden" name="kind" value=(kind);
                    input type="hidden" name="slug" value=(slug);
                    button type="submit" class="btn solid cz-unlock" { "Unlock" }
                }
            }
        }
    }
}

/// GET /customizations — browse the head/tail cosmetic catalog
pub async fn list_customizations(
    State(state): State<AppState>,
    OptionalUser(user): OptionalUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(render_customizations_page(&state, user.as_ref(), page_factory, None).await?)
}

/// A released non-ladder achievement's card for the "More achievements"
/// grid (DEV-2119): `ladder_step`'s card without the step marker/rail.
fn released_card(
    def: &AchievementDef,
    granted: &HashSet<(String, String)>,
    current: Option<i64>,
    share_href: Option<&str>,
) -> Markup {
    let unlocked = def_unlocked(def, granted);
    let progress = achievement_progress(def, unlocked, current);
    html! {
        div class="cz-item" {
            div class="cz-step-heading" {
                h3 { (def.name) }
                span class=(if unlocked { "cz-step-state badge ok" } else { "cz-step-state badge" }) {
                    @if unlocked { "Unlocked" } @else { "Locked" }
                }
                @if let Some(href) = share_href {
                    a class="cz-share-link" href=(href) { "Share" }
                }
            }
            p class="cz-step-description" { (def.description) }
            @if let Some(progress) = progress { (progress) }
            div class="cz-step-rewards" {
                (ladder_reward(Head::KIND, def.head.slug(), &def.head.image_url(), &def.head.def()))
                @if let Some(tail) = def.tail {
                    (ladder_reward(Tail::KIND, tail.slug(), &tail.image_url(), &tail.def()))
                }
            }
        }
    }
}

/// The "More achievements" section: a card per candidate that is live at
/// `now`, or nothing when none are. An unreleased candidate leaves no trace.
fn more_achievements_section(
    candidates: &[(Achievement, AchievementDef)],
    user: Option<&User>,
    granted: &HashSet<(String, String)>,
    earned: &HashSet<String>,
    counts: &HashMap<Achievement, i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> Markup {
    let live: Vec<&(Achievement, AchievementDef)> = candidates
        .iter()
        .filter(|(_, def)| def.release.live(now))
        .collect();
    html! {
        @if !live.is_empty() {
            section class="cz-ladder-section" {
                h2 { "More achievements" }
                div class="cz-grid cz-more-grid" {
                    @for (achievement, def) in live {
                        @let share_href = user.and_then(|u| {
                            earned.contains(achievement.slug()).then(|| {
                                format!("/achievements/{}/{}", achievement.slug(), u.user_id)
                            })
                        });
                        (released_card(def, granted, counts.get(achievement).copied(), share_href.as_deref()))
                    }
                }
            }
        }
    }
}

/// A Moment card for the Moments section (DEV-2819): the moment's name
/// and rule, then one row per defined tier — the tier's name, its
/// Unlocked/Locked state from the player's `moment_clears` rows, and
/// that tier's reward art (base clears grant the head, hard clears the
/// tail — the same split `moments::clear_and_grant` awards by). No
/// share link: moments never write `achievement_earns`, so
/// `/achievements/{slug}/{user_id}` would 404.
fn moment_card(def: &MomentDef, cleared: &HashSet<(String, String)>) -> Markup {
    let base_reward = def.reward.map(|reward| {
        ladder_reward(
            Head::KIND,
            reward.head.slug(),
            &reward.head.image_url(),
            &reward.head.def(),
        )
    });
    let hard_reward = def.reward.and_then(|reward| {
        reward
            .tail
            .map(|tail| ladder_reward(Tail::KIND, tail.slug(), &tail.image_url(), &tail.def()))
    });
    let base_unlocked =
        cleared.contains(&(def.slug.to_string(), MomentTier::Base.key().to_string()));
    let hard_unlocked =
        cleared.contains(&(def.slug.to_string(), MomentTier::Hard.key().to_string()));
    html! {
        div class="cz-item cz-moment" {
            div class="cz-step-heading" {
                h3 { (def.name) }
            }
            p class="cz-step-description" { (def.description) }
            div class="cz-moment-tiers" {
                (moment_tier_row(&def.base, base_unlocked, base_reward))
                @if let Some(hard) = &def.hard {
                    (moment_tier_row(hard, hard_unlocked, hard_reward))
                }
            }
        }
    }
}

/// One tier row inside a Moment card: tier name (the def's threshold
/// label, e.g. "15+"), the tier's Unlocked/Locked badge, and the item a
/// clear of this tier grants (`ladder_reward` markup). Guests always
/// see Locked — badges render for everyone on this page, exactly like
/// the ladder's step states. State is rendered literally per tier: a
/// base row is never inferred Unlocked from a hard clear.
fn moment_tier_row(
    tier: &customizations::moments::MomentTierDef,
    unlocked: bool,
    reward: Option<Markup>,
) -> Markup {
    html! {
        div class="cz-moment-tier" {
            div class="cz-moment-tier-head" {
                span class="cz-moment-tier-name" { (tier.name) }
                span class=(if unlocked { "badge ok" } else { "badge" }) {
                    @if unlocked { "Unlocked" } @else { "Locked" }
                }
            }
            @if let Some(reward) = reward {
                (reward)
            }
        }
    }
}

/// A set is FULLY live at `now` (DEV-2126): the set's release has
/// passed AND every member def is live AND every member resolves in
/// the passed registries — fail-closed. This is the predicate for
/// real-reward rendering and the award-open arm of `set_card_visible`
/// (the card VISIBILITY gate, DEV-2864); it is NOT the card gate
/// itself anymore. `sets::validate_registry` already rejects a live
/// set with scheduled members, but that check is CI-enforced, not
/// boot-enforced, so this is the renderer's own gate: a drifted or
/// invalid registry shape renders NO card (no partial rows, no
/// partial count) rather than leaking a hidden member's name or
/// inflating the "N of M" count. Neither predicate is a teaser
/// predicate — a set's teaser instant deliberately reveals nothing.
fn set_fully_live(
    def: &SetDef,
    challenges: &[customizations::challenges::ChallengeDef],
    moments: &[MomentDef],
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    def.release.live(now)
        && def.members.iter().all(|member| match member.family {
            SetFamily::Challenge => challenges
                .iter()
                .find(|challenge| challenge.slug == member.slug)
                .is_some_and(|challenge| challenge.release.live(now)),
            SetFamily::Moment => moments
                .iter()
                .find(|moment| moment.slug == member.slug)
                .is_some_and(|moment| moment.release.live(now)),
        })
}

/// A set's achievements card is VISIBLE at `now` (DEV-2864): the
/// reveal instant has passed (`SetDef::card_visible_from`), and —
/// the renderer's twin of `validate_registry`'s rule — a set whose
/// release is live must have every member live too (award-open:
/// today's exact gate, `set_fully_live`). For an award-closed
/// (scheduled, not yet released) set: every member must resolve in
/// the passed registries — fail-closed: drift renders NO card (no
/// partial rows, no partial count, no slug fallback). Unreleased
/// members of a visible scheduled set render teaser silhouettes or
/// dated placeholders inside the card (see `set_card`).
fn set_card_visible(
    def: &SetDef,
    challenges: &[customizations::challenges::ChallengeDef],
    moments: &[MomentDef],
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    // The reveal check is redundant for award-open sets with
    // reveal_at: None — kept deliberately, not an oversight to
    // "simplify" away: one entry condition for both arms.
    if !def.card_visible_from().is_none_or(|from| now >= from) {
        return false;
    }
    if def.release.live(now) {
        // Award-open: today's exact gate.
        return set_fully_live(def, challenges, moments, now);
    }
    // Award-closed: placeholders allowed, drift is not.
    def.members.iter().all(|member| match member.family {
        SetFamily::Challenge => challenges.iter().any(|c| c.slug == member.slug),
        SetFamily::Moment => moments.iter().any(|m| m.slug == member.slug),
    })
}

/// The reward items of a set are all owned (grant-based, the page-wide
/// convention: `achievement_unlocked`/`moment_card`'s rows) — the
/// set-level Unlocked/Locked badge.
fn set_reward_unlocked(def: &SetDef, granted: &HashSet<(String, String)>) -> bool {
    item_unlocked(
        &def.reward.head.def(),
        Head::KIND,
        def.reward.head.slug(),
        granted,
    ) && def
        .reward
        .tail
        .is_none_or(|tail| item_unlocked(&tail.def(), Tail::KIND, tail.slug(), granted))
}

/// One resolved member of a visible set card: its display name and
/// its release schedule. `sets::validate_registry` guarantees
/// resolution in production, and the `set_card_visible` gate requires
/// it before any card renders, so the `None` arm is unreachable
/// belt-and-braces — the caller renders nothing for it, never a slug.
pub(crate) fn member_def<'a>(
    member: &customizations::sets::SetMember,
    challenges: &'a [customizations::challenges::ChallengeDef],
    moments: &'a [MomentDef],
) -> Option<(&'static str, &'a customizations::release::Release)> {
    match member.family {
        SetFamily::Challenge => challenges
            .iter()
            .find(|def| def.slug == member.slug)
            .map(|def| (def.name, &def.release)),
        SetFamily::Moment => moments
            .iter()
            .find(|def| def.slug == member.slug)
            .map(|def| (def.name, &def.release)),
    }
}

/// Whether a member's BASE tier is cleared — the exact predicate
/// `award_completed_sets_in_tx` uses (sets.rs:437-452), so display and
/// awarding cannot disagree. Hard-only clears render Locked (literal
/// state).
fn member_cleared(
    member: &customizations::sets::SetMember,
    challenge_clears: &HashSet<String>,
    moment_clears: &HashSet<(String, String)>,
) -> bool {
    match member.family {
        SetFamily::Challenge => challenge_clears.contains(member.slug),
        SetFamily::Moment => {
            moment_clears.contains(&(member.slug.to_string(), MomentTier::Base.key().to_string()))
        }
    }
}

/// One member row: member name + Unlocked/Locked badge. Plain text, no
/// links (set completions have their own share page since DEV-2868; this
/// row is reused there, always Unlocked — a completed set cleared every
/// member).
pub(crate) fn set_member_row(name: &str, unlocked: bool) -> Markup {
    html! {
        div class="cz-set-member" {
            span class="cz-set-member-name" { (name) }
            span class=(if unlocked { "badge ok" } else { "badge" }) {
                @if unlocked { "Unlocked" } @else { "Locked" }
            }
        }
    }
}

/// One member slot of a visible set card (DEV-2864): the real row once
/// the member is live; inside its teaser window, the Coming-soon
/// silhouette + countdown; before that, a locked placeholder with the
/// drop date only. None of the latter two ever carries a name, slug,
/// description, tier name, or art.
fn set_member_slot(
    name: &str,
    release: &customizations::release::Release,
    cleared: bool,
    signed_in: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Markup {
    if release.live(now) {
        return set_member_row(name, signed_in && cleared);
    }
    let Some(schedule) = release.schedule() else {
        return html! {}; // unreachable: not live implies a schedule
    };
    if release.teaser(now) {
        set_member_teaser_row(schedule.release_at)
    } else {
        set_member_placeholder_row(schedule.release_at)
    }
}

/// DEV-2887: the shared Coming-soon copy. Season drops are Fridays
/// 12:00 ET, so the server fallback is dated in America/New_York —
/// "Fri, Jan 22 · 12pm ET" — one verb, one format, never a raw UTC
/// stamp. Carries a date and time only (no-leak rule): no name, slug,
/// rule, or art. achievement-teaser.js upgrades this to the viewer's
/// local time client-side.
fn unlock_label(release_at: chrono::DateTime<chrono::Utc>) -> String {
    let eastern = release_at.with_timezone(&chrono_tz::America::New_York);
    let time = if eastern.minute() == 0 {
        eastern.format("%-I%P")
    } else {
        eastern.format("%-I:%M%P")
    };
    format!("{} · {time} ET", unlock_date(release_at))
}

/// DEV-2887: the ET-dated date-only half of the Coming-soon copy —
/// "Fri, Jan 29" — what the pre-teaser placeholder row prints (no
/// time; the row must stay short at 375px). ET-dated, not UTC-dated:
/// a 2027-01-23T03:30:00Z release prints Fri, Jan 22.
fn unlock_date(release_at: chrono::DateTime<chrono::Utc>) -> String {
    release_at
        .with_timezone(&chrono_tz::America::New_York)
        .format("%a, %b %-d")
        .to_string()
}

/// The teaser-window slot: the exact "Coming soon" silhouette markup
/// (cz-coming-art, aria-hidden, sr-only generic text) plus the
/// countdown <time>, an ET-dated "Unlocks Fri, Jan 22 · 12pm ET"
/// fallback. achievement-teaser.js upgrades it to the viewer's local
/// time client-side (it queries the whole document).
fn set_member_teaser_row(release_at: chrono::DateTime<chrono::Utc>) -> Markup {
    html! {
        div class="cz-set-member cz-set-member-coming" {
            div class="cz-coming-art" aria-hidden="true" { }
            span class="sr-only" { "A new unlock is coming to Battlesnake" }
            time class="cz-coming-countdown"
                datetime=(release_at.to_rfc3339())
                data-countdown-until=(release_at.timestamp()) {
                "Unlocks " (unlock_label(release_at))
            }
        }
    }
}

/// The pre-teaser slot: a locked placeholder carrying the ET-dated
/// unlock date only. No name, slug, description, tier name, or art.
/// The "???" glyph is aria-hidden with an sr-only "Unannounced" so
/// screen readers hear "Unannounced · unlocks Fri, Jan 29", not the
/// literal question marks.
fn set_member_placeholder_row(release_at: chrono::DateTime<chrono::Utc>) -> Markup {
    html! {
        div class="cz-set-member" {
            span class="cz-set-member-name" {
                span aria-hidden="true" { "???" }
                span class="sr-only" { "Unannounced" }
                " · unlocks " (unlock_date(release_at))
            }
            span class="badge" { "Locked" }
        }
    }
}

/// The completion-reward slot while the set's release (the award gate)
/// hasn't passed: the Coming-soon silhouette plus a generic line saying
/// a prize waits for finishing the set. No reward name, slug, code
/// line, or art URL.
fn set_reward_locked() -> Markup {
    html! {
        div class="cz-set-reward-locked" {
            div class="cz-coming-art" aria-hidden="true" { }
            span class="cz-set-reward-note" { "Finish the set to earn a hidden reward." }
        }
    }
}

/// A visible set's card (DEV-2126, DEV-2864): name + set-reward badge,
/// the set's description, the progress line — "N of M cleared · K
/// still to come" for signed-in players (K = members not yet live;
/// plain "N of M" once K = 0), "K still to come" for guests while
/// K > 0 — one member slot per member in DROP order (member
/// `release_at` ascending; ties keep registry order): a real
/// Unlocked/Locked row once live, the Coming-soon silhouette inside
/// the member's teaser window, a dated locked placeholder before it
/// (Unlocked only for a signed-in player with a base clear). The
/// reward: real swatches via `ladder_reward` while fully live, else
/// the locked silhouette (`set_reward_locked`).
/// Eight parameters — one over clippy's `too_many_arguments`
/// threshold, like `achievements_body`.
#[allow(clippy::too_many_arguments)] // registry + per-user facts + now threaded for test injection
fn set_card(
    def: &SetDef,
    challenges: &[customizations::challenges::ChallengeDef],
    moments: &[MomentDef],
    challenge_clears: &HashSet<String>,
    moment_clears: &HashSet<(String, String)>,
    granted: &HashSet<(String, String)>,
    signed_in: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Markup {
    // Resolve members (the visible gate guarantees resolution;
    // belt-and-braces: an unresolved row renders nothing).
    let mut members: Vec<(&'static str, &customizations::release::Release, bool)> = def
        .members
        .iter()
        .filter_map(|member| {
            let (name, release) = member_def(member, challenges, moments)?;
            Some((
                name,
                release,
                member_cleared(member, challenge_clears, moment_clears),
            ))
        })
        .collect();
    // Drop order: member release_at ascending; a LIVE member (no
    // schedule) is already out and sorts first; ties keep member
    // order (sort_by_key is stable).
    members.sort_by_key(|(_, release, _)| release.schedule().map(|s| s.release_at));

    let total = def.members.len();
    let cleared = members.iter().filter(|(.., cleared)| *cleared).count();
    let still_to_come = members
        .iter()
        .filter(|(_, release, _)| !release.live(now))
        .count();
    let reward_real = set_fully_live(def, challenges, moments, now);
    let unlocked = reward_real && set_reward_unlocked(def, granted);
    html! {
        div class="cz-item cz-set" {
            div class="cz-step-heading" {
                h3 { (def.name) }
                span class=(if unlocked { "cz-step-state badge ok" } else { "cz-step-state badge" }) {
                    @if unlocked { "Unlocked" } @else { "Locked" }
                }
            }
            p class="cz-step-description" { (def.description) }
            @if signed_in {
                p class="cz-set-progress" {
                    (cleared) " of " (total) " cleared"
                    @if still_to_come > 0 { " · " (still_to_come) " still to come" }
                }
            } @else if still_to_come > 0 {
                p class="cz-set-progress" { (still_to_come) " still to come" }
            }
            div class="cz-set-members" {
                // Destructure through the reference: the tuple
                // (&'static str, &Release, bool) is Copy, so
                // `&(name, release, cleared)` binds values directly.
                @for &(name, release, cleared) in &members {
                    (set_member_slot(name, release, cleared, signed_in, now))
                }
            }
            div class="cz-step-rewards" {
                @if reward_real {
                    (ladder_reward(Head::KIND, def.reward.head.slug(), &def.reward.head.image_url(), &def.reward.head.def()))
                    @if let Some(tail) = def.reward.tail {
                        (ladder_reward(Tail::KIND, tail.slug(), &tail.image_url(), &tail.def()))
                    }
                } @else {
                    (set_reward_locked())
                }
            }
        }
    }
}

/// The achievements page body (DEV-2119: extracted from the handler so
/// tests can drive it with fixture registries and an injectable `now`).
/// Order: head + tabs + guest note, the Getting Started ladder
/// (byte-identical), a "More achievements" grid for released non-ladder
/// achievements, a Moments section for released moment definitions
/// (DEV-2819; per-tier Unlocked/Locked from `moment_clears`), a Sets
/// section for visible set definitions (DEV-2126; visible from the set's
/// reveal instant, DEV-2864, with placeholders for unreleased members),
/// then the "Coming soon" teaser section — the ONLY player-facing pre-release
/// presence, carrying no name, slug, rule, or art: a CSS silhouette
/// plus a countdown (server-rendered ET fallback;
/// achievement-teaser.js renders local time + remaining).
#[allow(clippy::too_many_arguments)] // registry + per-user facts threaded for test injection
fn achievements_body(
    user: Option<&User>,
    granted: &HashSet<(String, String)>,
    earned: &HashSet<String>,
    counts: &HashMap<Achievement, i64>,
    challenges: &[customizations::challenges::ChallengeDef],
    moments: &[MomentDef],
    sets: &[SetDef],
    challenge_clears: &HashSet<String>,
    moment_clears: &HashSet<(String, String)>,
    now: chrono::DateTime<chrono::Utc>,
) -> Markup {
    let next_up = user.and_then(|_| {
        Achievement::GETTING_STARTED
            .iter()
            .position(|achievement| !achievement_unlocked(*achievement, granted))
    });
    // Non-ladder achievements (DEV-2742 fills this; empty today). The
    // section itself drops the unreleased ones.
    let more: Vec<(Achievement, AchievementDef)> = Achievement::ALL
        .into_iter()
        .filter(|achievement| !Achievement::GETTING_STARTED.contains(achievement))
        .map(|achievement| (achievement, achievement.def()))
        .collect();
    // Released moments (DEV-2819; DEV-2742 fills the registry — this list
    // is registry-driven, so new definitions need no change here).
    let live_moments: Vec<&MomentDef> =
        moments.iter().filter(|def| def.release.live(now)).collect();
    // Visible sets (DEV-2126, DEV-2864): one card per set whose reveal
    // instant has passed — registry order; a season opts in via
    // `SetDef::reveal_at` (default: the set's own release). Fail-closed on
    // drift (`set_card_visible`); unreleased members render teaser
    // silhouettes or dated placeholders inside the card. A set's own
    // teaser instant still reveals nothing here (sets never join the
    // teaser list).
    let visible_sets: Vec<&SetDef> = sets
        .iter()
        .filter(|def| set_card_visible(def, challenges, moments, now))
        .collect();
    // Teaser windows: release instants only — no names, no slugs.
    let mut teaser_items: Vec<chrono::DateTime<chrono::Utc>> = Vec::new();
    for achievement in Achievement::ALL {
        let release = achievement.def().release;
        if release.teaser(now)
            && let Some(schedule) = release.schedule()
        {
            teaser_items.push(schedule.release_at);
        }
    }
    for def in challenges {
        if def.release.teaser(now)
            && let Some(schedule) = def.release.schedule()
        {
            teaser_items.push(schedule.release_at);
        }
    }
    for def in moments {
        if def.release.teaser(now)
            && let Some(schedule) = def.release.schedule()
        {
            teaser_items.push(schedule.release_at);
        }
    }
    // Countdowns render chronologically across families (achievements,
    // challenges, moments); push order is family order.
    teaser_items.sort_unstable();
    html! {
        div class="page-head" { h1 { "Achievements" } }
        (customization_tabs(true))
        @if user.is_none() { (guest_sign_in_note()) }
        section class="cz-ladder-section" {
            h2 { "Getting Started" }
            ol class="cz-ladder" {
                @for (index, achievement) in Achievement::GETTING_STARTED.into_iter().enumerate() {
                    @let share_href = user.and_then(|u| {
                        earned.contains(achievement.slug()).then(|| {
                            format!("/achievements/{}/{}", achievement.slug(), u.user_id)
                        })
                    });
                    (ladder_step(achievement, index, granted, counts, next_up == Some(index), share_href.as_deref()))
                }
            }
            div class="cz-ladder-foot" {
                p { "To wear these rewards, have your snake declare them from its root endpoint." }
                a class="cz-catalog-link" href="/customizations" { "Browse the full catalog" }
            }
        }
        (more_achievements_section(&more, user, granted, earned, counts, now))
        @if !live_moments.is_empty() {
            section class="cz-ladder-section" {
                h2 { "Moments" }
                p class="cz-moments-note" {
                    "Earned in normal games — no run to start. Your snake just has to pull it off."
                }
                div class="cz-grid cz-moments-grid" {
                    @for def in &live_moments {
                        (moment_card(def, moment_clears))
                    }
                }
            }
        }
        @if !visible_sets.is_empty() {
            section class="cz-ladder-section" {
                h2 { "Sets" }
                div class="cz-grid cz-sets-grid" {
                    @for def in &visible_sets {
                        (set_card(def, challenges, moments, challenge_clears, moment_clears, granted, user.is_some(), now))
                    }
                }
            }
        }
        @if !teaser_items.is_empty() {
            section class="cz-coming-section" {
                h2 { "Coming soon" }
                ul class="cz-coming-list" {
                    @for release_at in teaser_items {
                        li class="cz-coming-card" {
                            div class="cz-coming-art" aria-hidden="true" { }
                            span class="sr-only" { "A new unlock is coming to Battlesnake" }
                            time class="cz-coming-countdown"
                                datetime=(release_at.to_rfc3339())
                                data-countdown-until=(release_at.timestamp()) {
                                "Unlocks " (unlock_label(release_at))
                            }
                        }
                    }
                }
                // Rides inside the section so it loads only when a teaser
                // exists. External script tag only — no inline JS.
                script src=(crate::arena_assets::asset_url("achievement-teaser.js")) { }
            }
        }
    }
}

/// Tiers the player has cleared, as `(moment slug, tier key)` pairs —
/// the Moments section's per-tier state (DEV-2819). Rows for defs no
/// longer in the registry are harmless: only registry defs render.
async fn cleared_moment_tiers(
    pool: &sqlx::PgPool,
    user_id: uuid::Uuid,
) -> cja::Result<HashSet<(String, String)>> {
    let rows = sqlx::query!(
        "SELECT moment, tier FROM moment_clears WHERE user_id = $1",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load cleared moments")?;
    Ok(rows.into_iter().map(|row| (row.moment, row.tier)).collect())
}

/// Base-tier challenge clears as slugs — the Sets section's member
/// state (DEV-2126), the challenge-family twin of
/// `cleared_moment_tiers`. Rows for defs no longer in the registry are
/// harmless: only registry defs render.
async fn cleared_challenge_bases(
    pool: &sqlx::PgPool,
    user_id: uuid::Uuid,
) -> cja::Result<HashSet<String>> {
    let rows = sqlx::query!(
        "SELECT challenge FROM challenge_clears WHERE user_id = $1 AND tier = 'base'",
        user_id,
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load cleared challenges")?;
    Ok(rows.into_iter().map(|row| row.challenge).collect())
}

/// The viewer's owned items and the progress counts they decide.
///
/// Ownership is loaded and applied here, with only the counter passed in,
/// so a test can see exactly which counts the page runs for a viewer.
async fn owned_items_and_progress<Fut>(
    pool: &sqlx::PgPool,
    user_id: Option<uuid::Uuid>,
    count: impl Fn(uuid::Uuid, achievements::CountRule, tokio::time::Instant) -> Fut,
) -> cja::Result<(HashSet<(String, String)>, HashMap<Achievement, i64>)>
where
    Fut: Future<Output = cja::Result<i64>>,
{
    let granted = match user_id {
        Some(user_id) => customizations::get_granted_slugs(pool, user_id)
            .await
            .wrap_err("Failed to fetch customization grants")?,
        None => HashSet::new(),
    };
    // Never fails the page: a count that errors is logged and left out.
    let counts = achievements::collect_progress_counts(
        user_id,
        |achievement| achievement_unlocked(achievement, &granted),
        achievements::def_release,
        achievements::PROGRESS_DB_BUDGET,
        count,
    )
    .await;
    Ok((granted, counts))
}

/// The achievements page response (DEV-2126: extracted so tests can
/// drive it with fixture registries and an injectable `now` — the
/// DEV-2841 `listing_response` pattern).
pub(crate) async fn achievements_page_response(
    state: &AppState,
    user: Option<User>,
    challenges: &[customizations::challenges::ChallengeDef],
    moments: &[MomentDef],
    sets: &[SetDef],
    now: chrono::DateTime<chrono::Utc>,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    let counter = achievements::ProgressCounter::new(&state.db);
    let (granted, counts) = owned_items_and_progress(
        &state.db,
        user.as_ref().map(|user| user.user_id),
        |user_id, rule, deadline| counter.count(user_id, rule, deadline),
    )
    .await?;
    // Gives its connection back: the loads below take their own, and a page
    // holding one while waiting for another could drain the pool.
    drop(counter);
    // Share links key off earn rows, not grants: a token or code holder can
    // own the items without a shareable earned achievement.
    let earned: HashSet<String> = match &user {
        Some(user) => achievements::earned_slugs(&state.db, user.user_id)
            .await
            .wrap_err("Failed to fetch earned achievements")?,
        None => HashSet::new(),
    };
    let moment_clears: HashSet<(String, String)> = match &user {
        Some(user) => cleared_moment_tiers(&state.db, user.user_id)
            .await
            .wrap_err("Failed to fetch cleared moments")?,
        None => HashSet::new(),
    };
    let challenge_clears: HashSet<String> = match &user {
        Some(user) => cleared_challenge_bases(&state.db, user.user_id)
            .await
            .wrap_err("Failed to fetch cleared challenges")?,
        None => HashSet::new(),
    };
    Ok(page_factory
        .create_page(
            "Achievements".to_string(),
            Box::new(achievements_body(
                user.as_ref(),
                &granted,
                &earned,
                &counts,
                challenges,
                moments,
                sets,
                &challenge_clears,
                &moment_clears,
                now,
            )),
        )
        .into_response())
}

/// GET /customizations/achievements — browse the Getting Started ladder.
pub async fn achievements_page(
    State(state): State<AppState>,
    OptionalUser(user): OptionalUser,
    page_factory: PageFactory,
) -> ServerResult<Response, StatusCode> {
    achievements_page_response(
        &state,
        user,
        customizations::challenges::production_registry(),
        customizations::moments::production_registry(),
        customizations::sets::production_registry(),
        chrono::Utc::now(),
        page_factory,
    )
    .await
}

/// The catalog page body (DEV-2119: extracted from the handler so tests
/// can drive it with fixture registries and an injectable `now`).
fn catalog_body(
    user: Option<&User>,
    granted: &HashSet<(String, String)>,
    balance: i64,
    legacy_tokens: i64,
    redeem_error: Option<&str>,
    challenges: &[customizations::challenges::ChallengeDef],
    now: chrono::DateTime<chrono::Utc>,
) -> Markup {
    html! {
        div class="page-head" {
            h1 { "Customizations" }
            div class="sub" {
                "Heads and tails your snakes can wear. A " (root_endpoint_note())
                "; locked customizations fall back to the default."
            }
        }
        (customization_tabs(false))

        @if user.is_some() {
            @if let Some(message) = redeem_error {
                p role="alert" { (message) }
            }
            form class="form-stack cz-redeem" method="post" action="/customizations/redeem" {
                div class="field" {
                    label for="redeem-code" { "Redeem a code" }
                    input id="redeem-code" type="text" name="code" required autocomplete="off" autocapitalize="characters" spellcheck="false";
                }
                button type="submit" class="btn solid" { "Redeem" }
            }
            div class="cz-token-panel" aria-label="Token unlocks" {
                h2 { "Token unlocks" }
                p class="cz-note" { (balance) " unlock token(s) available" }
                @if legacy_tokens > 0 {
                    p class="cz-note" { "includes " (legacy_tokens) " token" @if legacy_tokens != 1 { "s" } " from your play points" }
                }
                p class="cz-note" { "1 token for every week your snakes play a game; each unlock uses 1 token." }
                @if balance == 0 {
                    p class="cz-note" { "To earn a token, one of your snakes needs to play a game this week." }
                }
            }
        }

        @if user.is_none() {
            (guest_sign_in_note())
        }

        @for group in Group::ALL {
            {
                // DEV-2119: an item rewarded only by unreleased defs must
                // not appear in the catalog, grant holders included.
                @let heads: Vec<_> = Head::ALL.iter().filter(|h| h.def().group == *group && (group.availability() != Availability::Hidden || granted.contains(&(Head::KIND.to_string(), h.slug().to_string()))) && customizations::release::item_live(challenges, Head::KIND, h.slug(), now)).collect();
                @let tails: Vec<_> = Tail::ALL.iter().filter(|t| t.def().group == *group && (group.availability() != Availability::Hidden || granted.contains(&(Tail::KIND.to_string(), t.slug().to_string()))) && customizations::release::item_live(challenges, Tail::KIND, t.slug(), now)).collect();
                @if !heads.is_empty() || !tails.is_empty() {
                    section class="cz-group" {
                        div class="cz-group-head" {
                            h2 { (group.title()) }
                            span class="cz-count" {
                                (heads.len() + tails.len()) " items"
                            }
                            @if *group == Group::GettingStarted {
                                a class="cz-ladder-link" href="/customizations/achievements" { "See the achievement ladder" }
                            }
                        }
                        @if !heads.is_empty() {
                            h3 class="cz-kind" { "Heads" }
                            div class="cz-grid" {
                                @for head in &heads {
                                    (catalog_item(Head::KIND, head.slug(), &head.image_url(), &head.def(), granted, user.is_some(), balance, now))
                                }
                            }
                        }
                        @if !tails.is_empty() {
                            h3 class="cz-kind" { "Tails" }
                            div class="cz-grid" {
                                @for tail in &tails {
                                    (catalog_item(Tail::KIND, tail.slug(), &tail.image_url(), &tail.def(), granted, user.is_some(), balance, now))
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn render_customizations_page(
    state: &AppState,
    user: Option<&User>,
    page_factory: PageFactory,
    redeem_error: Option<&str>,
) -> cja::Result<Page> {
    let granted = match user {
        Some(user) => customizations::get_granted_slugs(&state.db, user.user_id)
            .await
            .wrap_err("Failed to fetch customization grants")?,
        None => HashSet::new(),
    };
    let balance = match user {
        Some(user) => customizations::token_balance(&state.db, user.user_id).await?,
        None => 0,
    };
    let legacy_tokens = match user {
        Some(user) => customizations::legacy_token_total(&state.db, user.user_id).await?,
        None => 0,
    };

    Ok(page_factory.create_page(
        "Customizations".to_string(),
        Box::new(catalog_body(
            user,
            &granted,
            balance,
            legacy_tokens,
            redeem_error,
            customizations::challenges::production_registry(),
            chrono::Utc::now(),
        )),
    ))
}

#[derive(Deserialize)]
pub struct RedeemCodeForm {
    code: String,
}

pub async fn redeem_code(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    page_factory: PageFactory,
    flasher: Flasher,
    Form(form): Form<RedeemCodeForm>,
) -> ServerResult<axum::response::Response, StatusCode> {
    let outcome = codes::redeem(
        &state.db,
        user.user_id,
        &form.code,
        customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?;
    let (status, message) = match outcome {
        RedeemOutcome::Granted { name, kind, slug } => {
            if let Err(error) = flasher
                .success(format!("Unlocked {name} ({kind}: {slug})"))
                .await
            {
                tracing::error!(error = %format!("{error:#}"), "Failed to flash code redemption");
            }
            return Ok(Redirect::to("/customizations").into_response());
        }
        RedeemOutcome::Unknown => (StatusCode::NOT_FOUND, "Unknown code"),
        RedeemOutcome::Expired => (StatusCode::GONE, "This code has expired"),
        RedeemOutcome::Disabled => (StatusCode::FORBIDDEN, "This code is disabled"),
        RedeemOutcome::FullyRedeemed => (StatusCode::CONFLICT, "This code has been fully redeemed"),
        RedeemOutcome::AlreadyRedeemed => (StatusCode::CONFLICT, "You already redeemed this code"),
        RedeemOutcome::AlreadyOwned => (
            StatusCode::CONFLICT,
            "You already unlocked this item. The code wasn't used.",
        ),
        // DEV-2119: generic on purpose — the item is not released yet, so
        // the message must not name what the code unlocks.
        RedeemOutcome::NotYetAvailable => (StatusCode::CONFLICT, "This code is not available yet"),
        RedeemOutcome::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many failed redemptions. Try again later",
        ),
    };
    Ok((
        status,
        render_customizations_page(&state, Some(&user), page_factory, Some(message)).await?,
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct UnlockForm {
    kind: String,
    slug: String,
}

pub async fn unlock_customization(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    flasher: Flasher,
    Form(form): Form<UnlockForm>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    match customizations::unlock_with_token(
        &state.db,
        user.user_id,
        &form.kind,
        &form.slug,
        customizations::challenges::production_registry(),
        chrono::Utc::now(),
    )
    .await?
    {
        UnlockOutcome::Unlocked(name) => {
            if let Err(error) = flasher.add_flash(format!("Unlocked {name}")).await {
                tracing::error!(error = %format!("{error:#}"), "Failed to flash customization unlock");
            }
            Ok(Redirect::to("/customizations"))
        }
        UnlockOutcome::UnknownItem => {
            Err("Unknown customization".to_string()).with_status(StatusCode::NOT_FOUND)
        }
        UnlockOutcome::NotTokenUnlockable => {
            Err("Customization cannot be unlocked with a token".to_string())
                .with_status(StatusCode::UNPROCESSABLE_ENTITY)
        }
        UnlockOutcome::AlreadyOwned => {
            Err("Customization already unlocked".to_string()).with_status(StatusCode::CONFLICT)
        }
        UnlockOutcome::InsufficientTokens => {
            Err("No unlock tokens available".to_string()).with_status(StatusCode::CONFLICT)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::test_support::{
        create_user, create_user_session, session_user_id, signed_session_cookie,
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, header},
    };
    use tower::ServiceExt as _;

    async fn request(
        app: &axum::Router,
        method: Method,
        cookie: Option<&str>,
        body: &str,
    ) -> axum::response::Response {
        let uri = if body.is_empty() {
            "/customizations"
        } else {
            "/customizations/unlock"
        };
        request_at(app, method, uri, cookie, body).await
    }

    async fn request_at(
        app: &axum::Router,
        method: Method,
        uri: &str,
        cookie: Option<&str>,
        body: &str,
    ) -> axum::response::Response {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header(
                header::COOKIE,
                format!("{}={cookie}", crate::models::session::SESSION_COOKIE_NAME),
            );
        }
        if !body.is_empty() {
            builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        app.clone()
            .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn html(response: axum::response::Response) -> String {
        String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    fn ladder_steps(page: &str) -> Vec<&str> {
        let ladder = page
            .split("<ol class=\"cz-ladder\">")
            .nth(1)
            .expect("ladder")
            .split("</ol>")
            .next()
            .expect("ladder end");
        ladder
            .split("<li class=\"cz-step")
            .skip(1)
            .map(|step| step.split("</li>").next().expect("step end"))
            .collect()
    }

    fn main_content(page: &str) -> &str {
        page.split_once("<main>")
            .expect("main start")
            .1
            .split_once("</main>")
            .expect("main end")
            .0
    }

    fn assert_tabs(page: &str, active: &str) {
        let nav = page
            .split("<nav class=\"modes cz-modes\" aria-label=\"Customizations\">")
            .nth(1)
            .expect("customization tabs")
            .split("</nav>")
            .next()
            .expect("tabs end");
        assert_eq!(nav.matches("class=\"mode").count(), 2);
        assert_eq!(nav.matches("aria-current=\"page\"").count(), 1);
        assert!(nav.contains("href=\"/customizations\""));
        assert!(nav.contains("href=\"/customizations/achievements\""));
        assert!(nav.contains(active));
        assert!(!nav.contains("/customizations/studio"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn guest_achievement_ladder_and_catalog_tabs(db: sqlx::PgPool) {
        let app = crate::routes::routes(AppState::test_from_pool(db))
            .expect("asset router")
            .into_router();
        let response =
            request_at(&app, Method::GET, "/customizations/achievements", None, "").await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = html(response).await;
        assert!(page.contains("Getting Started"));
        assert!(page.contains("<a href=\"/login\">sign in</a>"));
        assert!(page.contains(
            "To wear these rewards, have your snake declare them from its root endpoint."
        ));
        assert!(page.contains(
            "class=\"cz-catalog-link\" href=\"/customizations\">Browse the full catalog</a>"
        ));
        assert!(!main_content(&page).contains("2024"));
        assert_tabs(
            &page,
            "class=\"mode on\" href=\"/customizations/achievements\" aria-current=\"page\"",
        );
        assert!(page.contains("class=\"active\" href=\"/customizations\""));
        let steps = ladder_steps(&page);
        assert_eq!(steps.len(), 5);
        let mut previous_name_offset = 0;
        for (index, achievement) in Achievement::GETTING_STARTED.into_iter().enumerate() {
            let offset = page
                .find(&format!("<h3>{}</h3>", achievement.def().name))
                .expect("achievement heading");
            assert!(offset > previous_name_offset);
            previous_name_offset = offset;
            assert!(steps[index].contains(achievement.def().name));
            assert!(steps[index].contains(achievement.def().description));
            assert_eq!(steps[index].matches("cz-step-state badge").count(), 1);
            assert!(steps[index].contains("Locked"));
            assert!(!steps[index].contains("Unlocked"));
            assert!(!steps[index].contains("Next up"));
        }
        for slug in [
            "head: frog",
            "head: monkey",
            "tail: monkey",
            "head: subway",
            "tail: subway",
            "head: turtle",
            "tail: turtle",
            "head: judge",
            "tail: judge",
        ] {
            assert_eq!(steps.iter().filter(|step| step.contains(slug)).count(), 1);
        }
        let catalog = html(request_at(&app, Method::GET, "/customizations", None, "").await).await;
        assert_tabs(
            &catalog,
            "class=\"mode on\" href=\"/customizations\" aria-current=\"page\"",
        );
        assert!(!main_content(&catalog).contains("2024"));
        assert!(catalog.contains("See the achievement ladder"));
        let group = catalog
            .split("<section class=\"cz-group\">")
            .find(|section| section.contains("<h2>Getting Started</h2>"))
            .expect("Getting Started group")
            .split("</section>")
            .next()
            .expect("group end");
        assert_eq!(group.matches("class=\"cz-item").count(), 9);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievement_ladder_uses_all_rewards_and_marks_next_step(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let frog_session = create_user_session(&db, 169201, false).await;
        let frog_user = session_user_id(&db, frog_session).await;
        let frog_cookie = signed_session_cookie(&state, frog_session);
        sqlx::query!("INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'achievement') ON CONFLICT (user_id, customization_type, slug) DO NOTHING", frog_user, "head", "frog").execute(&db).await.unwrap();
        let frog_page = html(
            request_at(
                &app,
                Method::GET,
                "/customizations/achievements",
                Some(&frog_cookie),
                "",
            )
            .await,
        )
        .await;
        let steps = ladder_steps(&frog_page);
        assert!(steps[0].contains("cz-step-state badge ok\">Unlocked"));
        for step in &steps[1..] {
            assert!(step.contains("cz-step-state badge\">Locked"));
        }
        assert!(steps[1].starts_with(" next-up\""));
        assert!(steps[1].contains("class=\"cz-next-up\">Next up"));
        assert_eq!(
            steps.iter().filter(|step| step.contains("Next up")).count(),
            1
        );

        let turtle_session = create_user_session(&db, 169202, false).await;
        let turtle_user = session_user_id(&db, turtle_session).await;
        let turtle_cookie = signed_session_cookie(&state, turtle_session);
        for (kind, slug) in [("head", "turtle"), ("tail", "turtle")] {
            sqlx::query!("INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'achievement') ON CONFLICT (user_id, customization_type, slug) DO NOTHING", turtle_user, kind, slug).execute(&db).await.unwrap();
            let page = html(
                request_at(
                    &app,
                    Method::GET,
                    "/customizations/achievements",
                    Some(&turtle_cookie),
                    "",
                )
                .await,
            )
            .await;
            let step = ladder_steps(&page)[3];
            if kind == "head" {
                assert!(step.contains("cz-step-state badge\">Locked"));
            } else {
                assert!(step.contains("cz-step-state badge ok\">Unlocked"));
            }
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn legacy_only_owner_sees_source_note_and_unlock_form(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let guest = html(request(&app, Method::GET, None, "").await).await;
        assert!(!guest.contains("tokens from your play points"));
        let session = create_user_session(&db, 164699, false).await;
        let user = session_user_id(&db, session).await;
        let cookie = signed_session_cookie(&state, session);
        let empty = html(request(&app, Method::GET, Some(&cookie), "").await).await;
        assert!(!empty.contains("tokens from your play points"));
        let account = sqlx::query_scalar!(
            "INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, claimed_by_user_id) VALUES ('route-legacy', 'route-legacy-account', 'route@example.com', 'route', $1) RETURNING imported_account_id",
            user,
        ).fetch_one(&db).await.unwrap();
        sqlx::query!("INSERT INTO customization_legacy_tokens (imported_account_id, play_points, token_count) VALUES ($1, 200, 1)", account)
            .execute(&db).await.unwrap();
        let page = html(request(&app, Method::GET, Some(&cookie), "").await).await;
        let panel = page
            .split("class=\"cz-token-panel\"")
            .nth(1)
            .expect("token panel")
            .split("</div>")
            .next()
            .expect("panel end");
        let balance = panel.find("1 unlock token(s) available").expect("balance");
        let note = panel
            .find("includes 1 token from your play points")
            .expect("source note");
        let rule = panel.find("1 token for every week").expect("weekly rule");
        assert!(balance < note && note < rule);
        assert!(page.contains("action=\"/customizations/unlock\""));
        assert!(!page.contains("one of your snakes needs to play a game this week"));
        sqlx::query!(
            "UPDATE customization_legacy_tokens SET play_points = 201, token_count = 2 WHERE imported_account_id = $1",
            account,
        )
        .execute(&db)
        .await
        .unwrap();
        let plural = html(request(&app, Method::GET, Some(&cookie), "").await).await;
        assert!(plural.contains("includes 2 tokens from your play points"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn redeem_route_messages_and_hidden_catalog(db: sqlx::PgPool) {
        use crate::models::customization_unlock_code::{CreateCode, create};
        use sha2::Digest as _;
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let guest = html(request_at(&app, Method::GET, "/customizations", None, "").await).await;
        assert!(!guest.contains("action=\"/customizations/redeem\""));
        assert!(!guest.contains("head: hydra"));
        assert!(guest.contains("Getting Started"));
        assert_eq!(
            request_at(
                &app,
                Method::POST,
                "/customizations/redeem",
                None,
                "code=bad"
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        let session = create_user_session(&db, 164561, false).await;
        let player = session_user_id(&db, session).await;
        let cookie = signed_session_cookie(&state, session);
        let signed =
            html(request_at(&app, Method::GET, "/customizations", Some(&cookie), "").await).await;
        assert!(signed.contains("action=\"/customizations/redeem\""));
        let redeem_form = signed
            .split("<form class=\"form-stack cz-redeem\"")
            .nth(1)
            .expect("redeem form")
            .split("</form>")
            .next()
            .expect("redeem form end");
        assert!(redeem_form.contains("class=\"btn solid\""));
        assert!(redeem_form.contains("id=\"redeem-code\""));
        assert!(!signed.contains("head: hydra"));
        let input = CreateCode {
            customization_type: "head".into(),
            slug: "hydra".into(),
            max_redemptions: 2,
            expires_at: None,
            note: None,
        };
        let code = create(&db, player, &input).await.unwrap();
        let before = customizations::token_balance(&db, player).await.unwrap();
        let response = request_at(
            &app,
            Method::POST,
            "/customizations/redeem",
            Some(&cookie),
            &format!("code={code}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/customizations");
        let page =
            html(request_at(&app, Method::GET, "/customizations", Some(&cookie), "").await).await;
        assert!(page.contains("Unlocked Community Hydra (head: hydra)"));
        assert!(page.contains("head: hydra"));
        assert!(!page.contains("tail: hydra"));
        let slug_position = page.rfind("head: hydra").expect("hydra head slug");
        let card_start = page[..slug_position]
            .rfind("<div class=\"cz-item")
            .expect("hydra head card");
        let card_tail = &page[card_start..];
        let card_end = card_tail.find("</section>").expect("end of hydra group");
        let hydra_card = &card_tail[..card_end];
        assert!(hydra_card.contains("badge ok"));
        assert!(hydra_card.contains("Unlocked"));
        assert!(!hydra_card.contains("cz-unlock-form"));
        assert_eq!(
            customizations::token_balance(&db, player).await.unwrap(),
            before
        );
        let expired = create(&db, player, &input).await.unwrap();
        sqlx::query("UPDATE customization_unlock_codes SET expires_at = NOW() - INTERVAL '1 second' WHERE code_hash = $1")
            .bind(hex::encode(sha2::Sha256::digest(expired.as_bytes()))).execute(&db).await.unwrap();
        let disabled = create(&db, player, &input).await.unwrap();
        let disabled_id: uuid::Uuid = sqlx::query_scalar(
            "SELECT code_id FROM customization_unlock_codes WHERE code_hash = $1",
        )
        .bind(hex::encode(sha2::Sha256::digest(disabled.as_bytes())))
        .fetch_one(&db)
        .await
        .unwrap();
        codes::disable(&db, disabled_id).await.unwrap();
        let owned = create(&db, player, &input).await.unwrap();
        let full = create(
            &db,
            player,
            &CreateCode {
                customization_type: "head".into(),
                slug: "turtle".into(),
                max_redemptions: 1,
                expires_at: None,
                note: None,
            },
        )
        .await
        .unwrap();
        let other_session = create_user_session(&db, 164562, false).await;
        let other_cookie = signed_session_cookie(&state, other_session);
        assert_eq!(
            request_at(
                &app,
                Method::POST,
                "/customizations/redeem",
                Some(&other_cookie),
                &format!("code={full}")
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        for (code, status, message) in [
            ("bad".to_string(), StatusCode::NOT_FOUND, "Unknown code"),
            (
                code.clone(),
                StatusCode::CONFLICT,
                "You already redeemed this code",
            ),
            (expired, StatusCode::GONE, "This code has expired"),
            (disabled, StatusCode::FORBIDDEN, "This code is disabled"),
            (
                owned,
                StatusCode::CONFLICT,
                "You already unlocked this item. The code wasn't used.",
            ),
            (
                full,
                StatusCode::CONFLICT,
                "This code has been fully redeemed",
            ),
        ] {
            let response = request_at(
                &app,
                Method::POST,
                "/customizations/redeem",
                Some(&cookie),
                &format!("code={code}"),
            )
            .await;
            assert_eq!(response.status(), status);
            let body = html(response).await;
            assert!(body.contains(message));
            assert!(body.contains("Getting Started"));
            assert!(body.contains("Token unlocks"));
            assert!(body.contains(achievements::Achievement::ALL[0].def().description));
            for word in message
                .to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphabetic())
            {
                assert!(
                    !["buy", "price", "paid", "owned", "free", "cost", "costs"].contains(&word)
                );
            }
        }
        let limited_session = create_user_session(&db, 164563, false).await;
        let limited_cookie = signed_session_cookie(&state, limited_session);
        for _ in 0..10 {
            assert_eq!(
                request_at(
                    &app,
                    Method::POST,
                    "/customizations/redeem",
                    Some(&limited_cookie),
                    "code=bad"
                )
                .await
                .status(),
                StatusCode::NOT_FOUND
            );
        }
        let limited = request_at(
            &app,
            Method::POST,
            "/customizations/redeem",
            Some(&limited_cookie),
            "code=bad",
        )
        .await;
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            html(limited)
                .await
                .contains("Too many failed redemptions. Try again later")
        );
    }

    #[test]
    fn achievement_cards_explain_rewards_without_token_actions() {
        let mut owned = HashSet::new();
        for (kind, slug, url, def) in Head::ALL
            .iter()
            .filter(|item| item.def().group == Group::GettingStarted)
            .map(|item| (Head::KIND, item.slug(), item.image_url(), item.def()))
            .chain(
                Tail::ALL
                    .iter()
                    .filter(|item| item.def().group == Group::GettingStarted)
                    .map(|item| (Tail::KIND, item.slug(), item.image_url(), item.def())),
            )
        {
            let achievement = achievements::for_item(kind, slug).unwrap();
            let guest = catalog_item(kind, slug, &url, &def, &owned, false, 0, chrono::Utc::now())
                .into_string();
            let locked = catalog_item(kind, slug, &url, &def, &owned, true, 4, chrono::Utc::now())
                .into_string();
            for card in [&guest, &locked] {
                assert!(card.contains(achievement.name));
                assert!(card.contains(achievement.description));
                assert!(card.contains("Locked"));
                assert!(!card.contains("cz-unlock-form"));
                for word in card
                    .to_ascii_lowercase()
                    .split(|c: char| !c.is_ascii_alphabetic())
                {
                    assert!(
                        !["buy", "price", "paid", "owned", "free", "cost", "costs"].contains(&word)
                    );
                }
            }
            owned.insert((kind.to_string(), slug.to_string()));
            let unlocked =
                catalog_item(kind, slug, &url, &def, &owned, true, 4, chrono::Utc::now())
                    .into_string();
            assert!(unlocked.contains("Unlocked"));
            assert!(!unlocked.contains("cz-unlock-form"));
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn guest_zero_balance_and_unlock_form(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let guest = html(request(&app, Method::GET, None, "").await).await;
        assert!(guest.contains("sign in"));
        assert!(!guest.contains("action=\"/customizations/unlock\""));
        assert!(guest.contains("head: default"));
        assert!(guest.contains("Getting Started"));
        for achievement in achievements::Achievement::ALL {
            assert!(guest.contains(achievement.def().description));
        }
        assert_eq!(
            request(&app, Method::POST, None, "kind=head&slug=alligator")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let session = create_user_session(&db, 164701, false).await;
        let user = session_user_id(&db, session).await;
        let cookie = signed_session_cookie(&state, session);
        let empty = html(request(&app, Method::GET, Some(&cookie), "").await).await;
        assert!(
            empty.contains(
                "1 token for every week your snakes play a game; each unlock uses 1 token."
            )
        );
        assert!(empty.contains("one of your snakes needs to play a game this week"));
        assert!(!empty.contains("action=\"/customizations/unlock\""));

        sqlx::query!("INSERT INTO customization_active_weeks (user_id, week_start) VALUES ($1, '2026-10-05')", user).execute(&db).await.unwrap();
        let funded = html(request(&app, Method::GET, Some(&cookie), "").await).await;
        assert!(funded.contains("1 unlock token(s) available"));
        assert!(funded.contains("head: alligator"));
        assert!(funded.contains("tail: alligator"));
        assert!(funded.contains("action=\"/customizations/unlock\""));
        let intro = funded
            .split("<h1>Customizations</h1>")
            .nth(1)
            .expect("customization heading")
            .split("<section class=\"cz-group\">")
            .next()
            .expect("intro before catalog");
        for word in intro
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphabetic())
        {
            assert!(
                !["buy", "price", "paid", "owned", "free", "cost", "costs"].contains(&word),
                "purchase vocabulary in customization page intro: {word}"
            );
        }

        for (body, expected) in [
            ("kind=head&slug=not-real", StatusCode::NOT_FOUND),
            ("kind=unknown&slug=alligator", StatusCode::NOT_FOUND),
            ("kind=head&slug=default", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=head&slug=fish", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=head&slug=turtle", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=tail&slug=turtle", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=head&slug=frog", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=head&slug=judge", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=tail&slug=judge", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=head&slug=monkey", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=tail&slug=monkey", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=head&slug=subway", StatusCode::UNPROCESSABLE_ENTITY),
            ("kind=tail&slug=subway", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            assert_eq!(
                request(&app, Method::POST, Some(&cookie), body)
                    .await
                    .status(),
                expected
            );
            assert_eq!(customizations::token_balance(&db, user).await.unwrap(), 1);
        }
        let unlocked = request(
            &app,
            Method::POST,
            Some(&cookie),
            "kind=head&slug=alligator",
        )
        .await;
        assert_eq!(unlocked.status(), StatusCode::SEE_OTHER);
        assert_eq!(unlocked.headers()[header::LOCATION], "/customizations");
        assert_eq!(customizations::token_balance(&db, user).await.unwrap(), 0);
        assert_eq!(
            request(
                &app,
                Method::POST,
                Some(&cookie),
                "kind=tail&slug=alligator"
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let page = html(request(&app, Method::GET, Some(&cookie), "").await).await;
        assert!(page.contains(&format!("Unlocked {}", Head::Alligator.def().display_name)));
        assert!(!page.contains("action=\"/customizations/unlock\""));
        assert_eq!(
            request(
                &app,
                Method::POST,
                Some(&cookie),
                "kind=head&slug=alligator"
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
    }

    // --- DEV-2119: release-gated rendering ---------------------------------

    /// A test-only registry rewarding the antelope head with a schedule.
    fn antelope_challenge(
        teaser_at: Option<chrono::DateTime<chrono::Utc>>,
        release_at: chrono::DateTime<chrono::Utc>,
    ) -> Vec<customizations::challenges::ChallengeDef> {
        vec![customizations::challenges::ChallengeDef {
            slug: "fixture_antelope",
            name: "Fixture Antelope",
            description: "Test-only fixture rewarding an antelope head.",
            reward: Some(customizations::challenges::ChallengeReward {
                head: Head::Antelope,
                tail: None,
            }),
            set: None,
            base: customizations::challenges::ChallengeTierDef {
                name: "Base",
                setup: customizations::challenges::SoloSetup { board: "7x7" },
                check: customizations::challenges::ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: customizations::release::Release::scheduled(teaser_at, release_at),
        }]
    }

    /// A test-only two-tier moment rewarding the antelope head (base) and
    /// antelope tail (hard). Nothing live on the achievements page renders
    /// antelope items, so its names/slugs/art are leak-detectable there.
    /// (Do NOT reuse the turtle pair the DEV-2122 fixtures use: the ladder
    /// legitimately renders turtle art.)
    fn antelope_moment(
        teaser_at: Option<chrono::DateTime<chrono::Utc>>,
        release_at: chrono::DateTime<chrono::Utc>,
    ) -> Vec<customizations::moments::MomentDef> {
        use crate::customizations::moments::{MomentCheck, MomentDef, MomentReward, MomentTierDef};
        vec![MomentDef {
            slug: "fixture_moment",
            name: "Fixture Moment",
            description: "Test-only moment fixture rewarding antelope items.",
            reward: Some(MomentReward {
                head: Head::Antelope,
                tail: Some(Tail::Antelope),
            }),
            base: MomentTierDef {
                name: "15+",
                check: MomentCheck::GiantSlayer { min_advantage: 15 },
            },
            hard: Some(MomentTierDef {
                name: "20+",
                check: MomentCheck::GiantSlayer { min_advantage: 20 },
            }),
            release: customizations::release::Release::scheduled(teaser_at, release_at),
        }]
    }

    /// A set-member challenge fixture (DEV-2126): starter shape — no
    /// reward of its own, tagged with the `fixture_set` set. Release-
    /// parameterized (the `antelope_challenge` convention): LIVE in
    /// every Sets test except the member-unreleased one, which passes
    /// a scheduled release.
    fn set_member_challenge(
        release: crate::customizations::release::Release,
    ) -> customizations::challenges::ChallengeDef {
        use crate::customizations::challenges::{ChallengeCheck, ChallengeTierDef, SoloSetup};
        customizations::challenges::ChallengeDef {
            slug: "fixture_set_member",
            name: "Fixture Set Member",
            description: "Set-member challenge fixture.",
            reward: None,
            set: Some("fixture_set"),
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release,
        }
    }

    /// A set-member moment fixture (DEV-2126): reward-less, so its own
    /// Moments card renders its name but no art — the set card's
    /// antelope needles stay unique to the set card. Release-
    /// parameterized (the `set_member_challenge` convention): LIVE in
    /// every Sets test except the moment-member-unreleased one, which
    /// passes a scheduled release.
    fn set_member_moment(release: crate::customizations::release::Release) -> MomentDef {
        use crate::customizations::moments::{MomentCheck, MomentTierDef};
        MomentDef {
            slug: "fixture_set_moment",
            name: "Fixture Set Moment",
            description: "Set-member moment fixture.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 15 },
            },
            hard: None,
            release,
        }
    }

    /// A runtime-constructible two-member set (DEV-2126) over the
    /// member fixtures, rewarding the antelope head (optionally the
    /// tail) — the file's established achievements-page leak needle
    /// (no ladder achievement or live surface renders it there). The
    /// name "Fixture Season" never substring-collides with the member
    /// names "Fixture Set Member"/"Fixture Set Moment".
    fn fixture_set(release: crate::customizations::release::Release, tail: Option<Tail>) -> SetDef {
        use crate::customizations::sets::{SetMember, SetReward};
        SetDef {
            slug: "fixture_set",
            name: "Fixture Season",
            description: "Fixture season description.",
            members: Box::leak(
                vec![
                    SetMember {
                        family: SetFamily::Challenge,
                        slug: "fixture_set_member",
                    },
                    SetMember {
                        family: SetFamily::Moment,
                        slug: "fixture_set_moment",
                    },
                ]
                .into_boxed_slice(),
            ),
            reward: SetReward {
                head: Head::Antelope,
                tail,
            },
            release,
            reveal_at: None,
        }
    }

    /// A minimal in-memory user for signed-in body renders (the body only
    /// reads `user_id` for share hrefs; every other field is inert here).
    fn test_user() -> crate::models::user::User {
        crate::models::user::User {
            user_id: uuid::Uuid::new_v4(),
            username: "fixture".to_string(),
            avatar_url: None,
            display_name: None,
            pronouns: String::new(),
            country: String::new(),
            backstory: String::new(),
            is_admin: false,
            site_theme: String::new(),
            theater_theme: String::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn unreleased_reward_items_are_invisible() {
        let now = chrono::Utc::now();
        let future = now + chrono::Duration::hours(1);
        let past = now - chrono::Duration::hours(1);

        // Unreleased: the antelope HEAD (the fixture's reward) vanishes
        // from the catalog — grant holders included. The antelope TAIL is
        // unrewarded, so it stays visible (no over-hiding).
        let hidden = catalog_body(
            None,
            &HashSet::new(),
            0,
            0,
            None,
            &antelope_challenge(None, future),
            now,
        )
        .into_string();
        assert!(!hidden.contains("head: antelope"), "unreleased head leaked");
        assert!(!hidden.contains("/media/customizations/heads/antelope.svg"));
        assert!(
            hidden.contains("tail: antelope"),
            "the unrewarded tail stays visible"
        );
        // Sanity: the page itself still renders.
        assert!(hidden.contains("<h1>Customizations</h1>"));
        assert!(hidden.contains("head: default"));

        // A grant holder sees the same hidden catalog (round-2 review):
        // imported and admin-granted holders are in scope, and a
        // regression like `item_live(...) || granted.contains(...)` would
        // leak the head's slug, name, and art to them while the
        // empty-granted render above still passes.
        let mut holder = HashSet::new();
        holder.insert((Head::KIND.to_string(), "antelope".to_string()));
        let holder_hidden = catalog_body(
            None,
            &holder,
            0,
            0,
            None,
            &antelope_challenge(None, future),
            now,
        )
        .into_string();
        assert!(
            !holder_hidden.contains("head: antelope"),
            "unreleased head leaked to a grant holder"
        );
        assert!(!holder_hidden.contains("/media/customizations/heads/antelope.svg"));
        // The display name "Antelope" belongs to both the hidden head and
        // the visible unrewarded tail; only the tail's card may print it
        // (its title attribute and text node — two occurrences).
        assert_eq!(hidden.matches("Antelope").count(), 2);
        assert_eq!(holder_hidden.matches("Antelope").count(), 2);

        // Released: it reappears, and a granted user sees the Unlocked
        // badge on the now-visible card.
        let mut granted = HashSet::new();
        granted.insert((Head::KIND.to_string(), "antelope".to_string()));
        let shown = catalog_body(
            None,
            &granted,
            0,
            0,
            None,
            &antelope_challenge(None, past),
            now,
        )
        .into_string();
        assert!(shown.contains("head: antelope"));
        assert!(!shown.contains("media.battlesnake.com"));
        assert!(shown.contains("/media/customizations/heads/antelope.svg"));
        let antelope_card = shown
            .split("head: antelope")
            .next()
            .and_then(|before| before.rfind("<div class=\"cz-item"))
            .map(|start| &shown[start..])
            .expect("antelope card");
        assert!(antelope_card.contains("badge ok"));
        assert!(antelope_card.contains("Unlocked"));

        // Mirror for the achievements page's catalog-side sections: the
        // unrewarded tail is absent there regardless (only ladder rewards
        // render, and all five are live) — the ladder is untouched.
        let achievements_hidden = achievements_body(
            None,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &antelope_challenge(None, future),
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert!(!achievements_hidden.contains("head: antelope"));
        assert!(!achievements_hidden.contains("/media/customizations/heads/antelope.svg"));
    }

    /// DEV-2887: the shared Coming-soon label — exact strings, one per
    /// timezone arm: EST, EDT (after the 2027-03-14 switch), and the
    /// ET-vs-UTC date boundary (UTC says Jan 23, ET says Fri Jan 22).
    #[test]
    fn unlock_labels_are_friendly_eastern_time() {
        let at = |rfc3339: &str| {
            chrono::DateTime::parse_from_rfc3339(rfc3339)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        // EST: a Season 1 Friday drop (RELEASE_JAN_22).
        assert_eq!(
            unlock_label(at("2027-01-22T17:00:00Z")),
            "Fri, Jan 22 · 12pm ET"
        );
        // EDT: same noon-ET drop shape after the 2027-03-14 DST switch.
        assert_eq!(
            unlock_label(at("2027-03-19T16:00:00Z")),
            "Fri, Mar 19 · 12pm ET"
        );
        // The ET-vs-UTC date boundary: 03:30Z is still Friday evening ET.
        assert_eq!(
            unlock_label(at("2027-01-23T03:30:00Z")),
            "Fri, Jan 22 · 10:30pm ET"
        );
        // The placeholder row's date-only half (RELEASE_JAN_29).
        assert_eq!(unlock_date(at("2027-01-29T17:00:00Z")), "Fri, Jan 29");
    }

    #[test]
    fn teaser_window_renders_silhouette_and_countdown_only() {
        let now = chrono::Utc::now();
        let release_at = now + chrono::Duration::hours(24);
        let teaser_at = now - chrono::Duration::hours(1);
        let registry = antelope_challenge(Some(teaser_at), release_at);

        let page = achievements_body(
            None,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &registry,
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert!(page.contains("Coming soon"));
        assert!(page.contains(&format!("datetime=\"{}\"", release_at.to_rfc3339())));
        assert!(page.contains(&format!(
            "data-countdown-until=\"{}\"",
            release_at.timestamp()
        )));
        assert!(page.contains("A new unlock is coming to Battlesnake"));
        assert!(page.contains(&crate::arena_assets::asset_url("achievement-teaser.js")));
        // The no-leak rule, scoped to the teaser section: nothing there
        // names, rules, or depicts the item. (The LIVE ladder's swatches
        // carry live Arena art URLs, so the
        // forbidden-media assertion runs against the teaser section
        // only.) The teaser item's identifiers are also absent from the
        // whole page — nothing else on it names them.
        let teaser_section = page
            .split("cz-coming-section")
            .nth(1)
            .expect("teaser section")
            .split("</section>")
            .next()
            .expect("teaser section end");
        assert!(!teaser_section.contains("<img"));
        assert!(!teaser_section.contains("/media/customizations/"));
        assert!(!page.contains("media.battlesnake.com"));
        for forbidden in [
            "Fixture Antelope",
            "fixture_antelope",
            "Test-only fixture rewarding an antelope head",
            "antelope",
            "/og/customizations/",
        ] {
            assert!(!page.contains(forbidden), "leaked {forbidden:?}");
        }

        // Before teaser_at: nothing at all.
        let before = achievements_body(
            None,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &registry,
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            teaser_at - chrono::Duration::hours(1),
        )
        .into_string();
        assert!(!before.contains("Coming soon"));
        assert!(!before.contains("cz-coming"));
        assert!(!before.contains("data-countdown-until"));
        assert!(!before.contains(&crate::arena_assets::asset_url("achievement-teaser.js")));
        assert!(!before.contains("Fixture Antelope"));

        // After release: no silhouette; released challenges leave this
        // page entirely (their home is DEV-2118's surface).
        let after = achievements_body(
            None,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &registry,
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            release_at + chrono::Duration::hours(1),
        )
        .into_string();
        assert!(!after.contains("Coming soon"));
        assert!(!after.contains("cz-coming"));
        assert!(!after.contains("Fixture Antelope"));
        assert!(!after.contains("head: antelope"));
        // The Getting Started ladder is untouched throughout.
        for body in [&page, &before, &after] {
            for achievement in Achievement::GETTING_STARTED {
                assert!(body.contains(achievement.def().name));
            }
        }
    }

    // --- DEV-2819: Moments section ------------------------------------------

    /// Render the achievements body for the Moments tests: empty
    /// `granted`/`earned` and no challenge registry, so only the moment
    /// fixture and the viewer's clears vary.
    fn render_moments_page(
        user: Option<&crate::models::user::User>,
        moments: &[MomentDef],
        moment_clears: &HashSet<(String, String)>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> String {
        achievements_body(
            user,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &[],
            moments,
            &[],
            &HashSet::new(),
            moment_clears,
            now,
        )
        .into_string()
    }

    /// The Moments section's HTML, sliced from its heading to the
    /// section close.
    fn moments_section(page: &str) -> &str {
        page.split("<h2>Moments</h2>")
            .nth(1)
            .expect("moments section")
            .split("</section>")
            .next()
            .expect("moments section end")
    }

    /// One tier row's HTML, sliced from its threshold label to the next
    /// tier's label (or the section end): the tier's name, badge, and
    /// reward art.
    fn tier_slice<'a>(section: &'a str, from: &str, to: Option<&str>) -> &'a str {
        let start = section
            .find(from)
            .unwrap_or_else(|| panic!("{from:?} missing"));
        let end = to.and_then(|to| section.find(to)).unwrap_or(section.len());
        assert!(start < end, "{from:?} must come before {to:?}");
        &section[start..end]
    }

    /// Teaser-phase assertions shared by the signed-out and signed-in
    /// renders: the moment joined the "Coming soon" list (its countdown
    /// instant is present) and the teaser section itself carries no art.
    fn assert_moment_teaser_only(page: &str, release_at: chrono::DateTime<chrono::Utc>) {
        assert!(page.contains("Coming soon"));
        assert!(page.contains(&format!(
            "data-countdown-until=\"{}\"",
            release_at.timestamp()
        )));
        let teaser_section = page
            .split("cz-coming-section")
            .nth(1)
            .expect("teaser section")
            .split("</section>")
            .next()
            .expect("teaser section end");
        assert!(!teaser_section.contains("<img"));
    }

    /// Page-wide no-leak assertions for pre-release renders: none of the
    /// fixture moment's name, slug, rule, art, or the Moments section
    /// itself may appear anywhere on the page (matching the route-level
    /// `NEW_CONTENT` contract, which is also page-wide).
    fn assert_no_moment_content(page: &str) {
        for forbidden in [
            "Fixture Moment",
            "fixture_moment",
            "Test-only moment fixture rewarding antelope items.",
            "Antelope",
            "antelope",
            "/media/customizations/heads/antelope.svg",
            "/media/customizations/tails/antelope.svg",
            "head: antelope",
            "tail: antelope",
            "Moments",
            "cz-moment",
        ] {
            assert!(!page.contains(forbidden), "leaked {forbidden:?}");
        }
    }

    /// Teaser window, signed out: a countdown card exists and nothing
    /// else — no name, slug, rule, art, or Moments section. The ladder
    /// still renders.
    #[test]
    fn moment_teaser_no_leak_signed_out() {
        let now = chrono::Utc::now();
        let teaser_at = now - chrono::Duration::hours(1);
        let release_at = now + chrono::Duration::hours(24);
        let moments = antelope_moment(Some(teaser_at), release_at);
        let page = render_moments_page(None, &moments, &HashSet::new(), now);
        assert_moment_teaser_only(&page, release_at);
        assert_no_moment_content(&page);
        for achievement in Achievement::GETTING_STARTED {
            assert!(page.contains(achievement.def().name));
        }
    }

    /// Teaser window, signed in, base tier already cleared: a cleared
    /// player still sees nothing pre-release — the clear must not leak
    /// the moment early.
    #[test]
    fn moment_teaser_no_leak_signed_in_with_clear() {
        let now = chrono::Utc::now();
        let teaser_at = now - chrono::Duration::hours(1);
        let release_at = now + chrono::Duration::hours(24);
        let moments = antelope_moment(Some(teaser_at), release_at);
        let clears: HashSet<(String, String)> =
            [("fixture_moment".to_string(), "base".to_string())].into();
        let page = render_moments_page(Some(&test_user()), &moments, &clears, now);
        assert_moment_teaser_only(&page, release_at);
        assert_no_moment_content(&page);
    }

    /// Before `teaser_at`: nothing at all — no teaser card, no section.
    #[test]
    fn moment_hidden_before_teaser_window() {
        let now = chrono::Utc::now();
        let teaser_at = now + chrono::Duration::hours(1);
        let release_at = now + chrono::Duration::hours(25);
        let moments = antelope_moment(Some(teaser_at), release_at);
        let page = render_moments_page(None, &moments, &HashSet::new(), now);
        assert!(!page.contains("Coming soon"));
        assert!(!page.contains("cz-coming"));
        assert_no_moment_content(&page);
    }

    /// After release, signed in with the base tier cleared: the Moments
    /// section shows the moment's name, rule, and both tiers' art; the
    /// base tier reads Unlocked and the hard tier Locked, in that order.
    #[test]
    fn moment_released_renders_name_rule_art_and_tier_states() {
        let now = chrono::Utc::now();
        let teaser_at = now - chrono::Duration::hours(25);
        let release_at = now - chrono::Duration::hours(1);
        let moments = antelope_moment(Some(teaser_at), release_at);
        let clears: HashSet<(String, String)> =
            [("fixture_moment".to_string(), "base".to_string())].into();
        let page = render_moments_page(Some(&test_user()), &moments, &clears, now);
        assert!(!page.contains("Coming soon"));
        assert!(page.contains("<h2>Moments</h2>"));
        let section = moments_section(&page);
        assert!(section.contains("Fixture Moment"));
        assert!(section.contains("Test-only moment fixture rewarding antelope items."));
        assert!(section.contains("/media/customizations/heads/antelope.svg"));
        assert!(section.contains("/media/customizations/tails/antelope.svg"));
        assert_eq!(
            section
                .matches("<span class=\"badge ok\">Unlocked</span>")
                .count(),
            1
        );
        assert_eq!(
            section
                .matches("<span class=\"badge\">Locked</span>")
                .count(),
            1
        );
        let base_at = section.find("15+").expect("base tier name");
        let unlocked_at = section.find("Unlocked").expect("unlocked badge");
        let hard_at = section.find("20+").expect("hard tier name");
        assert!(base_at < unlocked_at && unlocked_at < hard_at);
    }

    /// A released moment renders both tiers' rewards and states: guests
    /// see all Locked; both cleared reads all Unlocked; neither cleared
    /// reads all Locked; hard-only reads the hard row Unlocked while the
    /// base row stays Locked — rows render literally, never inferred
    /// from a harder tier's clear (a hard clear grants the head item,
    /// but the base tier row reports its own truth). No share links
    /// anywhere in the section: moments never write `achievement_earns`.
    #[test]
    fn moments_section_released_renders_tiers_rewards_and_states() {
        let now = chrono::Utc::now();
        let moments = antelope_moment(None, now - chrono::Duration::hours(1));

        // Guest: the list renders with every tier Locked and each tier's
        // own reward art.
        let guest = render_moments_page(None, &moments, &HashSet::new(), now);
        let section = moments_section(&guest);
        assert_eq!(section.matches("<div class=\"cz-moment-tier\">").count(), 2);
        let base = tier_slice(section, "15+", Some("20+"));
        let hard = tier_slice(section, "20+", None);
        assert!(base.contains("head: antelope"));
        assert!(base.contains("/media/customizations/heads/antelope.svg"));
        assert!(base.contains("<span class=\"badge\">Locked</span>"));
        assert!(!base.contains("Unlocked"));
        assert!(hard.contains("tail: antelope"));
        assert!(hard.contains("/media/customizations/tails/antelope.svg"));
        assert!(hard.contains("<span class=\"badge\">Locked</span>"));
        assert!(!hard.contains("Unlocked"));
        assert!(!section.contains("/achievements/"));

        // Signed in with both tiers cleared: everything Unlocked.
        let both: HashSet<(String, String)> = [
            ("fixture_moment".to_string(), "base".to_string()),
            ("fixture_moment".to_string(), "hard".to_string()),
        ]
        .into();
        let signed = render_moments_page(Some(&test_user()), &moments, &both, now);
        let section = moments_section(&signed);
        assert_eq!(
            section
                .matches("<span class=\"badge ok\">Unlocked</span>")
                .count(),
            2
        );
        assert_eq!(
            section
                .matches("<span class=\"badge\">Locked</span>")
                .count(),
            0
        );

        // Signed in with neither tier cleared: same as the guest render.
        let neither = render_moments_page(Some(&test_user()), &moments, &HashSet::new(), now);
        let section = moments_section(&neither);
        assert_eq!(
            section
                .matches("<span class=\"badge\">Locked</span>")
                .count(),
            2
        );
        assert_eq!(
            section
                .matches("<span class=\"badge ok\">Unlocked</span>")
                .count(),
            0
        );

        // Hard tier only: the hard row reads Unlocked and the base row
        // still reads Locked.
        let hard_only: HashSet<(String, String)> =
            [("fixture_moment".to_string(), "hard".to_string())].into();
        let literal = render_moments_page(Some(&test_user()), &moments, &hard_only, now);
        let section = moments_section(&literal);
        let base = tier_slice(section, "15+", Some("20+"));
        let hard = tier_slice(section, "20+", None);
        assert!(base.contains("<span class=\"badge\">Locked</span>"));
        assert!(!base.contains("Unlocked"));
        assert!(hard.contains("<span class=\"badge ok\">Unlocked</span>"));
    }

    /// With an empty moment registry the page renders no Moments section
    /// at all, while the ladder names still render.
    #[test]
    fn empty_moment_registry_renders_no_moments_section() {
        let page = render_moments_page(None, &[], &HashSet::new(), chrono::Utc::now());
        assert!(!page.contains("Moments"));
        assert!(!page.contains("cz-moment"));
        for achievement in Achievement::GETTING_STARTED {
            assert!(page.contains(achievement.def().name));
        }
    }

    /// `cleared_moment_tiers` reads the viewer's `moment_clears` rows as
    /// `(moment slug, tier key)` pairs.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn cleared_moment_tiers_reads_pairs(db: sqlx::PgPool) {
        let session = create_user_session(&db, 169301, false).await;
        let user = session_user_id(&db, session).await;
        for tier in ["base", "hard"] {
            sqlx::query!(
                "INSERT INTO moment_clears (user_id, moment, tier) VALUES ($1, 'fixture_moment', $2)",
                user,
                tier,
            )
            .execute(&db)
            .await
            .unwrap();
        }
        let cleared = cleared_moment_tiers(&db, user).await.unwrap();
        let expected: HashSet<(String, String)> = [
            ("fixture_moment".to_string(), "base".to_string()),
            ("fixture_moment".to_string(), "hard".to_string()),
        ]
        .into();
        assert_eq!(cleared, expected);
    }

    // --- DEV-2742: Season 1 real-registry visibility --------------------------

    /// 2026-12-15 — any pre-teaser instant, before everything.
    const PRE_SEASON: chrono::DateTime<chrono::Utc> =
        crate::customizations::release::utc(1_797_000_000);

    fn season1_challenges() -> &'static [crate::customizations::challenges::ChallengeDef] {
        crate::customizations::challenges::production_registry()
    }

    fn season1_moments() -> &'static [MomentDef] {
        crate::customizations::moments::production_registry()
    }

    /// Every Season 1 catalog item with its release instant and card
    /// needles: the `(kind, slug)` the catalog prints in its `code`
    /// line, the art URL `image_url()` resolves to (the gated route),
    /// and the description (the how-to-earn line).
    fn season1_items() -> Vec<(
        &'static str,
        &'static str,
        chrono::DateTime<chrono::Utc>,
        &'static str,
        &'static str,
    )> {
        use crate::customizations::season1;
        vec![
            (
                "head",
                "survive-box",
                season1::RELEASE_JAN_01,
                "/media/customizations/heads/survive-box.svg",
                "Clear Survive the Box (500 turns; 2,000 for the tail).",
            ),
            (
                "tail",
                "survive-box",
                season1::RELEASE_JAN_01,
                "/media/customizations/tails/survive-box.svg",
                "Clear Survive the Box's hard tier (2,000 turns).",
            ),
            (
                "head",
                "starter-ladder",
                season1::RELEASE_JAN_01,
                "/media/customizations/heads/starter-ladder.svg",
                "Finish the three starter challenges.",
            ),
            (
                "head",
                "giant-slayer",
                season1::RELEASE_JAN_08,
                "/media/customizations/heads/giant-slayer.svg",
                "Earn Giant Slayer in a ladder game (a snake 15+ longer dies into you; 20+ for the tail).",
            ),
            (
                "tail",
                "giant-slayer",
                season1::RELEASE_JAN_08,
                "/media/customizations/tails/giant-slayer.svg",
                "Slay a snake 20+ longer than you.",
            ),
            (
                "head",
                "max-snake",
                season1::RELEASE_JAN_15,
                "/media/customizations/heads/max-snake.svg",
                "Clear Maximum Snake (length 48; 50 for the tail).",
            ),
            (
                "tail",
                "max-snake",
                season1::RELEASE_JAN_15,
                "/media/customizations/tails/max-snake.svg",
                "Reach body length 50.",
            ),
            (
                "head",
                "clean-sweep",
                season1::RELEASE_JAN_22,
                "/media/customizations/heads/clean-sweep.svg",
                "Earn Clean Sweep in a ladder game (kill all three opponents of a 4-snake win).",
            ),
            (
                "tail",
                "clean-sweep",
                season1::RELEASE_JAN_22,
                "/media/customizations/tails/clean-sweep.svg",
                "Your 10th Clean Sweep.",
            ),
            (
                "head",
                "occupy-corners",
                season1::RELEASE_JAN_29,
                "/media/customizations/heads/occupy-corners.svg",
                "Clear Occupy 4 Corners on a 19x19 board.",
            ),
            (
                "tail",
                "perfect-frame",
                season1::RELEASE_JAN_29,
                "/media/customizations/tails/perfect-frame.svg",
                "Fill every edge cell of an 11x11 board with your body.",
            ),
            (
                "head",
                "double-kill",
                season1::RELEASE_FEB_05,
                "/media/customizations/heads/double-kill.svg",
                "Earn Double Kill in a ladder game (two snakes die into you on one turn).",
            ),
            (
                "tail",
                "double-kill",
                season1::RELEASE_FEB_05,
                "/media/customizations/tails/double-kill.svg",
                "Your 3rd Double Kill.",
            ),
            (
                "head",
                "season-one",
                season1::RELEASE_FEB_05,
                "/media/customizations/heads/season-one.svg",
                "Clear the base tier of all six Season 1 drops.",
            ),
        ]
    }

    /// The item's catalog display name, resolved by `(kind, slug)` the
    /// way wearing surfaces do — the string a live catalog card prints
    /// in `.cz-name` and a released moment's reward swatch prints as
    /// its name. Panics on a slug that no longer resolves, which would
    /// mean `season1_items` drifted from the catalog.
    fn season1_display_name(kind: &str, slug: &str) -> &'static str {
        match kind {
            "head" => {
                Head::from_slug(slug)
                    .unwrap_or_else(|| panic!("unresolved head slug {slug:?}"))
                    .def()
                    .display_name
            }
            "tail" => {
                Tail::from_slug(slug)
                    .unwrap_or_else(|| panic!("unresolved tail slug {slug:?}"))
                    .def()
                    .display_name
            }
            other => panic!("unknown kind {other:?}"),
        }
    }

    /// The real-registry pre/post-release matrix, per item: hidden at
    /// `release - 1h` (grant holders included), visible with its art
    /// URL, Locked badge, description, and display name at
    /// `release + 1h`. Plus the staged check: on Jan 2 the four Jan-1
    /// items are live while every later drop is still hidden.
    #[test]
    fn season1_items_hidden_until_release_and_visible_after() {
        let challenges = season1_challenges();

        // Pre-season, anonymous: no 2027 Collection group, and none of
        // the 14 items' slugs, art URLs, or descriptions anywhere.
        let hidden =
            catalog_body(None, &HashSet::new(), 0, 0, None, challenges, PRE_SEASON).into_string();
        assert!(hidden.contains("<h1>Customizations</h1>"), "page renders");
        assert!(!hidden.contains("2027 Collection"), "group hidden");
        for (kind, slug, _, art, description) in season1_items() {
            assert!(
                !hidden.contains(&format!("{kind}: {slug}")),
                "{slug} code line leaked"
            );
            assert!(!hidden.contains(art), "{slug} art URL leaked");
            assert!(!hidden.contains(description), "{slug} description leaked");
            assert!(
                !hidden.contains(season1_display_name(kind, slug)),
                "{slug} display name leaked"
            );
        }

        // Pre-season, grant holder: the same absence for EVERY item
        // (the item_live gate, not ownership, decides).
        let mut holder = HashSet::new();
        holder.insert((Head::KIND.to_string(), "survive-box".to_string()));
        let holder_hidden =
            catalog_body(None, &holder, 0, 0, None, challenges, PRE_SEASON).into_string();
        assert!(!holder_hidden.contains("2027 Collection"));
        for (kind, slug, _, art, description) in season1_items() {
            assert!(
                !holder_hidden.contains(&format!("{kind}: {slug}")),
                "{slug} code line leaked to grant holder"
            );
            assert!(
                !holder_hidden.contains(art),
                "{slug} art leaked to grant holder"
            );
            assert!(
                !holder_hidden.contains(description),
                "{slug} description leaked to grant holder"
            );
            assert!(
                !holder_hidden.contains(season1_display_name(kind, slug)),
                "{slug} display name leaked to grant holder"
            );
        }

        // Jan 2: the four Jan-1 items are live; every later drop is not.
        let jan_2 = crate::customizations::release::utc(1_798_900_000);
        let staged =
            catalog_body(None, &HashSet::new(), 0, 0, None, challenges, jan_2).into_string();
        assert!(staged.contains("2027 Collection"), "group live");
        assert!(staged.contains("head: survive-box"));
        assert!(staged.contains("tail: survive-box"));
        assert!(staged.contains("head: starter-ladder"));
        assert!(staged.contains("Locked"), "a locked badge renders");
        for (kind, slug, release, art, _description) in season1_items() {
            let live = release == crate::customizations::season1::RELEASE_JAN_01;
            assert_eq!(
                staged.contains(&format!("{kind}: {slug}")),
                live,
                "{slug} visibility on Jan 2"
            );
            assert_eq!(
                staged.contains(season1_display_name(kind, slug)),
                live,
                "{slug} display-name visibility on Jan 2"
            );
            if !live {
                assert!(!staged.contains(art), "{slug} art leaked on Jan 2");
            }
        }

        // Per item at its own release ± 1h: the card appears with its
        // art URL, Locked badge, and description.
        for (kind, slug, release, art, description) in season1_items() {
            let before = catalog_body(
                None,
                &HashSet::new(),
                0,
                0,
                None,
                challenges,
                release - chrono::Duration::hours(1),
            )
            .into_string();
            assert!(
                !before.contains(&format!("{kind}: {slug}")),
                "{slug} visible before release"
            );
            assert!(!before.contains(art), "{slug} art before release");
            assert!(
                !before.contains(season1_display_name(kind, slug)),
                "{slug} display name before release"
            );

            let after = catalog_body(
                None,
                &HashSet::new(),
                0,
                0,
                None,
                challenges,
                release + chrono::Duration::hours(1),
            )
            .into_string();
            assert!(
                after.contains(&format!("{kind}: {slug}")),
                "{slug} hidden after release"
            );
            assert!(after.contains(art), "{slug} art after release");
            assert!(
                after.contains(description),
                "{slug} description after release"
            );
            assert!(
                after.contains(season1_display_name(kind, slug)),
                "{slug} display name after release"
            );
            // The visible card carries a Locked badge for a grant-less
            // viewer (2027 Collection items are grant-only).
            let card_start = after
                .find(&format!("{kind}: {slug}"))
                .and_then(|code_line| after[..code_line].rfind("<div class=\"cz-item"))
                .unwrap_or_else(|| panic!("{slug} card not found"));
            let card = &after[card_start..(card_start + 2_000).min(after.len())];
            assert!(card.contains(">Locked<"), "{slug} card Locked badge");
            assert!(
                !card.contains(">Unlocked<"),
                "{slug} card must not be Unlocked"
            );
        }
    }

    /// The achievements page's teaser windows, with the REAL registries:
    /// 4 countdown cards in the Dec 28 → Jan 1 window (the four Jan-1
    /// challenge defs), 1 each in the Jan 15 / Jan 29 / Jan 8 / Jan 22 /
    /// Feb 5 windows — sets never join the teaser list. Forbidden
    /// strings are PER WINDOW (CI round 1): challenges render on this
    /// page only as member rows of CARD-VISIBLE sets (DEV-2864 — names
    /// only once the challenge's own release is live too); everything
    /// else challenge-related stays off this page (DEV-2118's surface),
    /// and a moment not yet live at `now` is hidden everywhere — but a
    /// RELEASED moment legitimately renders in DEV-2819's Moments
    /// section (name, description, tiers, reward art via the gated
    /// route), so only the unreleased ones are forbidden. Review round 2
    /// extended the per-window list to each UNRELEASED Season 1 item's
    /// art path, code line, hyphenated slug, and display name, and to
    /// each not-yet-card-visible set's name, slug, and description, so
    /// the art-path leak checks survive the first moment going live
    /// (Jan 8). The sweep
    /// runs against BOTH auth states at every instant (DEV-2864): the
    /// signed-in player carries base clears on members still unreleased
    /// at the early instants — a clear must never turn a placeholder or
    /// teaser slot into a named row. No "Coming soon" outside a window
    /// (the Season One card's in-card teaser slots are `cz-set-member`
    /// rows, never the section). The pure body excludes the nav shell,
    /// so this is also where the no-"Challenges"-heading and
    /// no-"Moments"-heading absence checks live (moved off the route
    /// level, which the nav link made wall-clock-dependent).
    #[test]
    fn season1_teasers_render_countdowns_only() {
        let challenges = season1_challenges();
        let moments = season1_moments();
        let sets = crate::customizations::sets::production_registry();
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let no_earns: HashSet<String> = HashSet::new();
        let no_clears: HashSet<(String, String)> = HashSet::new();
        let no_challenge_clears: HashSet<String> = HashSet::new();

        // The sweep runs against BOTH auth states at every instant the
        // test checks. The signed-in player carries base clears on
        // members still unreleased at the early instants (max_snake Jan
        // 15, giant_slayer Jan 8) — impossible in production, deliberate
        // here: a clear must never turn a placeholder or teaser slot
        // into a named row.
        let signed_user = test_user();
        let signed_challenge_clears: HashSet<String> = ["survive_box", "max_snake"]
            .into_iter()
            .map(String::from)
            .collect();
        let signed_moment_clears: HashSet<(String, String)> =
            [("giant_slayer".to_string(), "base".to_string())].into();
        // (auth_states' element type is inferred — an explicit
        // annotation here trips clippy::type_complexity.)
        let auth_states = [
            (None, &no_challenge_clears, &no_clears, "guest"),
            (
                Some(&signed_user),
                &signed_challenge_clears,
                &signed_moment_clears,
                "signed-in",
            ),
        ];

        // Forbidden strings computed per `now` from the REAL registries:
        // every challenge unless it renders as a REAL member row — a
        // member of a CARD-VISIBLE set at `now` whose own release is
        // also live (DEV-2864: e.g. survive_box is allowed from Jan 1
        // inside the visible Season One card, while max_snake stays
        // forbidden until Jan 15) — every moment not yet live at `now`,
        // and every SET that is not card-visible (a visible set's
        // name/slug/description are the card's own copy from its
        // reveal). Live ladder swatches share the same route, so check
        // each item individually. Every Season 1 item still
        // unreleased at `now` (`release > now`) forbids its art path,
        // its `"{kind}: {slug}"` code line, its bare hyphenated slug
        // (moment def slugs are snake_case, so the moment-name needles
        // never cover the hyphenated art-file names), and its catalog
        // display name — unless a card-visible set's name equals it
        // (Head::SeasonOne's display name "Season One" is the same
        // string the set card legitimately prints from Jan 1; the
        // per-item sweep never pushed descriptions). Released items
        // are NOT forbidden — a live moment's reward swatch legitimately
        // renders all of these for its own items. Derived from the
        // registries so future defs are covered automatically.
        let forbidden_at = |now: chrono::DateTime<chrono::Utc>| -> Vec<String> {
            let mut forbidden: Vec<String> = Vec::new();
            for def in challenges {
                let in_visible_set = sets.iter().any(|set| {
                    set_card_visible(set, challenges, moments, now)
                        && set.members.iter().any(|member| {
                            member.family == SetFamily::Challenge && member.slug == def.slug
                        })
                });
                if !(in_visible_set && def.release.live(now)) {
                    forbidden.extend([def.name, def.slug, def.description].map(String::from));
                }
            }
            for def in moments {
                if !def.release.live(now) {
                    forbidden.extend([def.name, def.slug, def.description].map(String::from));
                }
            }
            // Sets join the page once their CARD is visible (DEV-2864):
            // a set that is not card-visible must not leak its name,
            // slug, or description.
            for def in sets {
                if !set_card_visible(def, challenges, moments, now) {
                    forbidden.extend([def.name, def.slug, def.description].map(String::from));
                }
            }
            for (kind, slug, release, art, _description) in season1_items() {
                if release > now {
                    forbidden.push(art.to_string());
                    forbidden.push(format!("{kind}: {slug}"));
                    forbidden.push(slug.to_string());
                    // The display name collides with a card-visible
                    // set's name (Head::SeasonOne "Season One" == the
                    // Season One set's name): push it only when no
                    // card-visible set prints that string.
                    let printed_by_visible_set = sets.iter().any(|set| {
                        set_card_visible(set, challenges, moments, now)
                            && set.name == season1_display_name(kind, slug)
                    });
                    if !printed_by_visible_set {
                        forbidden.push(season1_display_name(kind, slug).to_string());
                    }
                }
            }
            forbidden
        };

        // Pre-teaser (Dec 15): nothing at all — no teaser, no Moments —
        // for both auth states (a clear on an unreleased member must not
        // summon anything).
        for (user, challenge_clears, moment_clears, auth) in auth_states {
            let before = achievements_body(
                user,
                &no_grants,
                &no_earns,
                &HashMap::new(),
                challenges,
                moments,
                sets,
                challenge_clears,
                moment_clears,
                PRE_SEASON,
            )
            .into_string();
            if user.is_none() {
                // Structural assertions, guest-only:
                assert!(!before.contains("Coming soon"));
                assert!(!before.contains("cz-coming"));
                assert!(!before.contains("data-countdown-until"));
                assert!(
                    !before.contains("Moments"),
                    "no Moments section pre-release"
                );
                assert!(
                    !before.contains("Challenges"),
                    "no Challenges heading (pure body)"
                );
            }
            for needle in &forbidden_at(PRE_SEASON) {
                assert!(
                    !before.contains(needle),
                    "pre-teaser leaked {needle:?} ({auth})"
                );
            }
        }

        // Dec 29 (inside the first teaser window): exactly 4 cards —
        // the four Jan-1 challenge defs — for both auth states. Sets
        // never join the list (the starter set's teaser is its
        // members').
        let dec_29 = crate::customizations::release::utc(1_798_500_000);
        for (user, challenge_clears, moment_clears, auth) in auth_states {
            let window = achievements_body(
                user,
                &no_grants,
                &no_earns,
                &HashMap::new(),
                challenges,
                moments,
                sets,
                challenge_clears,
                moment_clears,
                dec_29,
            )
            .into_string();
            if user.is_none() {
                assert!(window.contains("Coming soon"));
                assert_eq!(
                    window.matches("cz-coming-card").count(),
                    4,
                    "four Jan-1 defs"
                );
                assert_eq!(
                    window
                        .matches("data-countdown-until=\"1798822800\"")
                        .count(),
                    4,
                    "all four count down to Jan 1 17:00Z"
                );
                assert!(window.contains(&crate::arena_assets::asset_url("achievement-teaser.js")));
                let teaser_section = window
                    .split("cz-coming-section")
                    .nth(1)
                    .expect("teaser section")
                    .split("</section>")
                    .next()
                    .expect("teaser section end");
                assert!(!teaser_section.contains("<img"));
            }
            for needle in &forbidden_at(dec_29) {
                assert!(
                    !window.contains(needle),
                    "teaser window leaked {needle:?} ({auth})"
                );
            }
        }

        // The moment windows: exactly 1 card each (the DEV-2819 cross-family
        // teaser list picks the moment defs up too) — the in-card teaser
        // slot is a `cz-set-member`, not a `cz-coming-card`, so the count
        // is unaffected by the visible Season One card. Both auth states.
        let one_day = chrono::Duration::hours(24);
        for (now, label) in [
            (
                crate::customizations::season1::TEASER_JAN_11 + one_day,
                "max_snake",
            ),
            (
                crate::customizations::season1::TEASER_JAN_25 + one_day,
                "corners_frame",
            ),
            (
                crate::customizations::season1::TEASER_JAN_04 + one_day,
                "giant_slayer",
            ),
            (
                crate::customizations::season1::TEASER_JAN_18 + one_day,
                "clean_sweep",
            ),
            (
                crate::customizations::season1::TEASER_FEB_01 + one_day,
                "double_kill",
            ),
        ] {
            for (user, challenge_clears, moment_clears, auth) in auth_states {
                let page = achievements_body(
                    user,
                    &no_grants,
                    &no_earns,
                    &HashMap::new(),
                    challenges,
                    moments,
                    sets,
                    challenge_clears,
                    moment_clears,
                    now,
                )
                .into_string();
                if user.is_none() {
                    assert_eq!(
                        page.matches("cz-coming-card").count(),
                        1,
                        "one card in the {label} window"
                    );
                }
                // Per-window: a moment released before this window (e.g.
                // Giant Slayer from Jan 8, inside the Jan 11-15 window)
                // legitimately shows in the Moments section — only the
                // still-unreleased defs are forbidden here.
                for needle in &forbidden_at(now) {
                    assert!(
                        !page.contains(needle),
                        "{label} window leaked {needle:?} ({auth})"
                    );
                }
            }
        }

        // Review round 2, non-vacuity: at Jan 12 (the max_snake window)
        // Giant Slayer is LIVE (released Jan 8) and its Moments card
        // genuinely renders the gated art route and the reward code
        // line — `moment_card` passes `reward.head.image_url()` (the
        // image_override) into `ladder_reward`'s `img src`, so the URL
        // form is exactly `/media/customizations/heads/giant-slayer.svg`.
        // The per-item needles above therefore run against a page that
        // really prints released items' art, while every
        // still-unreleased drop's art file stays absent.
        let jan_12 = crate::customizations::season1::TEASER_JAN_11 + one_day;
        let giant_slayer_live = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            challenges,
            moments,
            sets,
            &no_challenge_clears,
            &no_clears,
            jan_12,
        )
        .into_string();
        assert!(
            giant_slayer_live.contains("/media/customizations/heads/giant-slayer.svg"),
            "released Giant Slayer renders its gated head art"
        );
        assert!(
            giant_slayer_live.contains("/media/customizations/tails/giant-slayer.svg"),
            "released Giant Slayer renders its gated tail art"
        );
        assert!(
            giant_slayer_live.contains("head: giant-slayer"),
            "released Giant Slayer renders its reward code line"
        );
        for unreleased_art in [
            "double-kill.svg",
            "clean-sweep.svg",
            "season-one.svg",
            "perfect-frame.svg",
            "occupy-corners.svg",
            "max-snake.svg",
        ] {
            assert!(
                !giant_slayer_live.contains(unreleased_art),
                "{unreleased_art} leaked at Jan 12"
            );
        }

        // Jan 2: no teaser SECTION (the next one opens Monday Jan 4 — the
        // Season One card's locked-reward silhouette legitimately prints
        // `cz-coming-art` from Jan 1, so only the section's own markers
        // assert absence), still no "Challenges" heading, and the ladder
        // is intact. survive_box's name legitimately renders from Jan 1
        // (a real member row of the visible Season One card); the
        // retargeted sweep covers the rest. No moment is live yet (first
        // release Jan 8). The sweep loops both auth states like every
        // other swept instant.
        let jan_2 = crate::customizations::release::utc(1_798_900_000);
        for (user, challenge_clears, moment_clears, auth) in auth_states {
            let after = achievements_body(
                user,
                &no_grants,
                &no_earns,
                &HashMap::new(),
                challenges,
                moments,
                sets,
                challenge_clears,
                moment_clears,
                jan_2,
            )
            .into_string();
            if user.is_none() {
                assert!(!after.contains("Coming soon"));
                assert!(!after.contains("cz-coming-section"));
                assert!(
                    !after.contains("Challenges"),
                    "no Challenges heading (pure body)"
                );
                // Non-vacuity pins: the card is really there, with its
                // placeholder row carrying the max_snake drop date.
                assert!(after.contains("Season One"), "Season One card at Jan 2");
                assert!(after.contains("???"), "a placeholder row at Jan 2");
                assert!(
                    after.contains("unlocks Fri, Jan 15"),
                    "max_snake unlock date"
                );
                for achievement in Achievement::GETTING_STARTED {
                    assert!(after.contains(achievement.def().name));
                }
                // The Starter Ladder set went fully live Jan 1 17:00Z (all
                // three starter members release with it), so Jan 2 renders
                // its Sets card: the set's name, its three member names,
                // its description, its code line, and its gated reward art
                // (the head's `image_override`). Season One's card is
                // covered by the non-vacuity pins above plus the sweep.
                assert!(after.contains("<h2>Sets</h2>"), "Sets section at Jan 2");
                assert!(after.contains("Starter Ladder"));
                for member_name in ["Avoid Walls", "Avoid Yourself", "Find Food"] {
                    assert!(after.contains(member_name), "{member_name} member row");
                }
                assert!(after.contains("Finish the three starter challenges."));
                assert!(after.contains("head: starter-ladder"));
                assert!(after.contains("/media/customizations/heads/starter-ladder.svg"));
            }
            for needle in &forbidden_at(jan_2) {
                assert!(
                    !after.contains(needle),
                    "post-release page leaked {needle:?} ({auth})"
                );
            }
        }
    }

    /// DEV-2819's teaser list is family-ordered before its
    /// `sort_unstable()`; DEV-2742 is the first card with defs in more
    /// than one family. Pin the CHRONOLOGICAL rendering across families
    /// with fixture registries: a challenge and a moment both inside
    /// their teaser window, the moment releasing EARLIER — its card
    /// renders first, and neither card carries names, slugs, rules, or
    /// art.
    #[test]
    fn teaser_countdowns_sort_chronologically_across_families() {
        use crate::customizations::challenges::{
            ChallengeCheck, ChallengeDef, ChallengeTierDef, SoloSetup,
        };
        use crate::customizations::moments::{MomentCheck, MomentDef, MomentTierDef};

        let now = chrono::Utc::now();
        let moment_release = now + chrono::Duration::hours(48);
        let challenge_release = now + chrono::Duration::hours(72);
        use crate::customizations::release::Release;
        let challenge = ChallengeDef {
            slug: "fixture_later_challenge",
            name: "Fixture Later Challenge",
            description: "Releases after the moment.",
            reward: None,
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::scheduled(Some(now - chrono::Duration::hours(1)), challenge_release),
        };
        let moment = MomentDef {
            slug: "fixture_earlier_moment",
            name: "Fixture Earlier Moment",
            description: "Releases before the challenge.",
            reward: None,
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 15 },
            },
            hard: None,
            release: Release::scheduled(Some(now - chrono::Duration::hours(1)), moment_release),
        };
        // Push order is family order (challenges before moments) — the
        // sort must reorder them.
        let challenges = [challenge];
        let moments = [moment];
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let no_earns: HashSet<String> = HashSet::new();
        let no_clears: HashSet<(String, String)> = HashSet::new();

        let page = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &[],
            &HashSet::new(),
            &no_clears,
            now,
        )
        .into_string();
        assert_eq!(page.matches("cz-coming-card").count(), 2);
        let moment_card = page
            .find(&format!(
                "data-countdown-until=\"{}\"",
                moment_release.timestamp()
            ))
            .expect("moment countdown");
        let challenge_card = page
            .find(&format!(
                "data-countdown-until=\"{}\"",
                challenge_release.timestamp()
            ))
            .expect("challenge countdown");
        assert!(
            moment_card < challenge_card,
            "the earlier-releasing moment renders first"
        );
        // Neither card (nor the page) carries the fixture identifiers.
        for forbidden in [
            "Fixture Later Challenge",
            "fixture_later_challenge",
            "Releases after the moment.",
            "Fixture Earlier Moment",
            "fixture_earlier_moment",
            "Releases before the challenge.",
        ] {
            assert!(!page.contains(forbidden), "leaked {forbidden:?}");
        }
    }

    // --- DEV-2126: Sets section -----------------------------------------------

    /// The Sets section's HTML, sliced from its heading to the section
    /// close (the `moments_section` pattern).
    fn sets_section(page: &str) -> &str {
        page.split("<h2>Sets</h2>")
            .nth(1)
            .expect("sets section")
            .split("</section>")
            .next()
            .expect("sets section end")
    }

    /// The set-card needles that must be absent whenever a set is not
    /// fully live (per test: member names vary — the scheduled
    /// member's name is absent everywhere, while a live member may
    /// render its own family card).
    fn assert_no_set_content(page: &str) {
        for forbidden in [
            "<h2>Sets</h2>",
            "cz-set",
            "Fixture Season",
            "Fixture season description.",
            "Antelope",
            "head: antelope",
            "/media/customizations/heads/antelope.svg",
            "cz-set-progress",
            " cleared",
        ] {
            assert!(!page.contains(forbidden), "leaked {forbidden:?}");
        }
    }

    /// One member row's HTML, sliced from the member's name to the next
    /// `cz-set-member` boundary or the reward grid — structural
    /// markers, not byte counts, so a later member's (or the set's own)
    /// badge can never satisfy an earlier row's assertion.
    fn member_row_html<'a>(section: &'a str, name: &str) -> &'a str {
        let name_at = section
            .find(name)
            .unwrap_or_else(|| panic!("{name:?} member row missing"));
        let row_at = section[..name_at]
            .rfind("cz-set-member")
            .expect("member row open");
        let after = &section[name_at..];
        let end = ["cz-set-member", "cz-step-rewards"]
            .iter()
            .filter_map(|marker| after.find(marker))
            .min()
            .map(|offset| name_at + offset)
            .unwrap_or(section.len());
        &section[row_at..end]
    }

    /// One set card's HTML, sliced from the card open before the set's
    /// name to the next card open (or the section end) — structural
    /// markers, so one card's count or member row can never satisfy
    /// another card's assertion.
    fn set_card_html<'a>(section: &'a str, name: &str) -> &'a str {
        let name_at = section
            .find(name)
            .unwrap_or_else(|| panic!("{name:?} set card missing"));
        let card_at = section[..name_at]
            .rfind("cz-item cz-set")
            .expect("set card open");
        let end = section[name_at..]
            .find("cz-item cz-set")
            .map(|offset| name_at + offset)
            .unwrap_or(section.len());
        &section[card_at..end]
    }

    /// Render the achievements body over the set-member fixtures with a
    /// LIVE set (the DEV-2841 `render_moments_page` pattern): only the
    /// viewer facts vary.
    fn render_sets_body(
        user: Option<&crate::models::user::User>,
        granted: &HashSet<(String, String)>,
        sets: &[SetDef],
        challenge_clears: &HashSet<String>,
        moment_clears: &HashSet<(String, String)>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> String {
        let challenges = [set_member_challenge(
            crate::customizations::release::Release::LIVE,
        )];
        let moments = [set_member_moment(
            crate::customizations::release::Release::LIVE,
        )];
        achievements_body(
            user,
            granted,
            &HashSet::new(),
            &HashMap::new(),
            &challenges,
            &moments,
            sets,
            challenge_clears,
            moment_clears,
            now,
        )
        .into_string()
    }

    /// Before a set's own release, NOTHING about it renders — for
    /// guests AND for a player who already cleared both members (the
    /// strict hide-until-release hard rule). The member moment's own
    /// Moments card and the ladder still render: member surfaces are
    /// their own business; the set card is what must not exist.
    #[test]
    fn sets_section_hidden_before_set_release_guest_and_signed_in() {
        use crate::customizations::release::Release;
        let now = chrono::Utc::now();
        let challenges = [set_member_challenge(Release::LIVE)];
        let moments = [set_member_moment(Release::LIVE)];
        let sets = [fixture_set(
            Release::scheduled(None, now + chrono::Duration::hours(24)),
            None,
        )];
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let no_earns: HashSet<String> = HashSet::new();
        // A player who already cleared BOTH members must not leak the
        // set early.
        let mut challenge_clears = HashSet::new();
        challenge_clears.insert("fixture_set_member".to_string());
        let mut moment_clears = HashSet::new();
        moment_clears.insert(("fixture_set_moment".to_string(), "base".to_string()));

        let guest = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &sets,
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        let signed = achievements_body(
            Some(&test_user()),
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &sets,
            &challenge_clears,
            &moment_clears,
            now,
        )
        .into_string();
        for page in [&guest, &signed] {
            assert_no_set_content(page);
            // The member challenge's name has no surface on this page
            // outside the set card.
            assert!(!page.contains("Fixture Set Member"), "leaked member name");
            for achievement in Achievement::GETTING_STARTED {
                assert!(page.contains(achievement.def().name));
            }
            assert!(page.contains("Fixture Set Moment"), "own Moments card");
        }
    }

    /// The fail-closed gate: a LIVE set whose challenge member is
    /// scheduled — the registry shape `sets::validate_registry` now
    /// rejects, rendered anyway to prove the renderer hides it on its
    /// own. No card, no partial rows, no partial count — even for a
    /// player with a base clear on the LIVE member.
    #[test]
    fn sets_section_hidden_while_any_member_unreleased() {
        use crate::customizations::release::Release;
        let now = chrono::Utc::now();
        let challenges = [set_member_challenge(Release::scheduled(
            None,
            now + chrono::Duration::hours(24),
        ))];
        let moments = [set_member_moment(Release::LIVE)];
        let sets = [fixture_set(Release::LIVE, None)];
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let no_earns: HashSet<String> = HashSet::new();
        // A base clear on the LIVE member must not drag the card out.
        let mut moment_clears = HashSet::new();
        moment_clears.insert(("fixture_set_moment".to_string(), "base".to_string()));

        let guest = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &sets,
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        let signed = achievements_body(
            Some(&test_user()),
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &sets,
            &HashSet::new(),
            &moment_clears,
            now,
        )
        .into_string();
        for page in [&guest, &signed] {
            assert_no_set_content(page);
            // The scheduled challenge member's name is absent everywhere
            // here: no teaser, no Moments card, no set card.
            assert!(!page.contains("Fixture Set Member"), "leaked member name");
            for achievement in Achievement::GETTING_STARTED {
                assert!(page.contains(achievement.def().name));
            }
            assert!(page.contains("Fixture Set Moment"), "own Moments card");
        }
    }

    /// The fail-closed gate's moment arm (the mirror of the
    /// challenge-member case): a LIVE set whose MOMENT member is
    /// scheduled — a registry shape `validate_registry` likewise
    /// rejects — renders nothing, even for a player with a base clear
    /// on the LIVE challenge member. The scheduled moment has no
    /// teaser, so its name is absent everywhere.
    #[test]
    fn sets_section_hidden_while_moment_member_unreleased() {
        use crate::customizations::release::Release;
        let now = chrono::Utc::now();
        let challenges = [set_member_challenge(Release::LIVE)];
        let moments = [set_member_moment(Release::scheduled(
            None,
            now + chrono::Duration::hours(24),
        ))];
        let sets = [fixture_set(Release::LIVE, None)];
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let no_earns: HashSet<String> = HashSet::new();
        // A base clear on the LIVE challenge member must not drag the
        // card out.
        let mut challenge_clears = HashSet::new();
        challenge_clears.insert("fixture_set_member".to_string());

        let guest = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &sets,
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        let signed = achievements_body(
            Some(&test_user()),
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &sets,
            &challenge_clears,
            &HashSet::new(),
            now,
        )
        .into_string();
        for page in [&guest, &signed] {
            assert_no_set_content(page);
            // Neither member name renders: the scheduled moment has no
            // teaser and no Moments card, and a LIVE challenge has no
            // surface on this page outside the set card.
            assert!(!page.contains("Fixture Set Member"), "leaked member name");
            assert!(!page.contains("Fixture Set Moment"), "leaked member name");
            for achievement in Achievement::GETTING_STARTED {
                assert!(page.contains(achievement.def().name));
            }
        }
    }

    /// The fail-closed gate's resolution clauses (registry drift): a
    /// member whose slug is absent from its family's registry fails the
    /// whole card — the challenge arm and the moment arm each — with
    /// no partial rows or count. `validate_registry` rejects the shape
    /// in production; the renderer hides it regardless.
    #[test]
    fn sets_section_hidden_while_member_unresolved() {
        use crate::customizations::release::Release;
        let now = chrono::Utc::now();
        let sets = [fixture_set(Release::LIVE, None)];
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let no_earns: HashSet<String> = HashSet::new();

        // Challenge arm: the moment member resolves and is live, the
        // challenge member's slug is absent from the challenge registry.
        // The live moment still renders its own Moments card.
        let moments = [set_member_moment(Release::LIVE)];
        let challenge_drift = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &[],
            &moments,
            &sets,
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert_no_set_content(&challenge_drift);
        assert!(
            !challenge_drift.contains("Fixture Set Member"),
            "member row"
        );
        assert!(
            challenge_drift.contains("Fixture Set Moment"),
            "own Moments card"
        );

        // Moment arm: the challenge member resolves and is live, the
        // moment member's slug is absent from the moment registry. The
        // live challenge has no surface of its own on this page.
        let challenges = [set_member_challenge(Release::LIVE)];
        let moment_drift = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &[],
            &sets,
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert_no_set_content(&moment_drift);
        assert!(
            !moment_drift.contains("Fixture Set Member"),
            "no other surface"
        );
        assert!(
            !moment_drift.contains("Fixture Set Moment"),
            "no registry entry"
        );

        for page in [&challenge_drift, &moment_drift] {
            for achievement in Achievement::GETTING_STARTED {
                assert!(page.contains(achievement.def().name));
            }
        }
    }

    /// The DEV-2864 card gate's award-closed arm (a revealed, scheduled
    /// set) — never reached by the LIVE-set fixture tests: the card is
    /// VISIBLE from `reveal_at` (an hour ago) while the award gate is
    /// still a day out, with one released member (a real row), one
    /// still-to-come member (a dated placeholder, no name), the locked
    /// reward silhouette, and the "still to come" progress line — for
    /// guests and signed-in alike. Registry-driven (not Season One's
    /// data): any set definition gets this treatment. Drift (a member
    /// missing from a registry) fails the whole card closed, and
    /// `reveal_at: None` still means "follow the set's own release".
    #[test]
    fn sets_section_visible_from_reveal_at() {
        use crate::customizations::release::Release;
        let now = chrono::Utc::now();
        // One member already released — SCHEDULED IN THE PAST, not
        // Release::LIVE, so the registry shape stays validator-legal
        // (reveal >= the first member release; a LIVE member
        // contributes no release_at to that minimum) — one member still
        // to come, the set releasing with its last member, the card
        // revealed an hour ago.
        let challenges = [set_member_challenge(Release::scheduled(
            None,
            now - chrono::Duration::hours(2),
        ))];
        let moments = [set_member_moment(Release::scheduled(
            None,
            now + chrono::Duration::hours(24),
        ))];
        let revealed = SetDef {
            reveal_at: Some(now - chrono::Duration::hours(1)),
            ..fixture_set(
                Release::scheduled(None, now + chrono::Duration::hours(24)),
                None,
            )
        };
        // The shape is a legal future-season registry — the
        // registry-driven claim, pinned: any set definition, not
        // Season One's data.
        assert_eq!(
            crate::customizations::sets::validate_registry(
                std::slice::from_ref(&revealed),
                &challenges,
                &moments
            ),
            Ok(())
        );
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let no_earns: HashSet<String> = HashSet::new();

        // Positive, guest: the card renders with one real row, one
        // dated placeholder, the locked reward, and the guest count
        // line.
        let guest = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            std::slice::from_ref(&revealed),
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert!(guest.contains("<h2>Sets</h2>"), "Sets section renders");
        let section = sets_section(&guest);
        assert!(section.contains("Fixture Season"));
        assert!(section.contains("Fixture season description."));
        let card = set_card_html(section, "Fixture Season");
        // The released challenge: a REAL row, Locked (no clears).
        assert!(member_row_html(card, "Fixture Set Member").contains("badge\">Locked"));
        // The still-to-come moment: a placeholder carrying the drop
        // date only — no name, no teaser (teaser_at is None).
        assert_eq!(card.matches("???").count(), 1, "one placeholder glyph");
        assert!(card.contains(&format!(
            "unlocks {}",
            unlock_date(now + chrono::Duration::hours(24))
        )));
        assert!(!guest.contains("Fixture Set Moment"), "moment name hidden");
        // The reward: the locked silhouette — no art, no code line.
        assert!(card.contains("Finish the set to earn a hidden reward."));
        assert!(!card.contains("head: antelope"));
        assert!(!card.contains("/media/customizations/heads/antelope.svg"));
        // Guest count line: "still to come", no cleared count.
        assert!(card.contains("1 still to come"));
        assert!(!card.contains("of 2 cleared"));
        for achievement in Achievement::GETTING_STARTED {
            assert!(guest.contains(achievement.def().name));
        }

        // Signed-in, no clears: the full count line.
        let signed = achievements_body(
            Some(&test_user()),
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            std::slice::from_ref(&revealed),
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        let signed_card = set_card_html(sets_section(&signed), "Fixture Season");
        assert!(signed_card.contains("0 of 2 cleared · 1 still to come"));

        // Drift, challenge arm: the challenge registry is empty — the
        // card fails closed (no partial rows, no inflated count). This
        // is what keeps Season One drift-safe Jan 1 → Feb 5: with the
        // resolution check dropped, `set_card`'s filter_map would
        // silently skip the unresolved row while `total` still counts
        // it — a partial card with an inflated "N of M".
        let challenge_drift = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &[],
            &moments,
            std::slice::from_ref(&revealed),
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert_no_set_content(&challenge_drift);
        assert!(!challenge_drift.contains("Fixture Set Member"));

        // Drift, moment arm: the moment registry is empty.
        let moment_drift = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &[],
            std::slice::from_ref(&revealed),
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert_no_set_content(&moment_drift);
        assert!(!moment_drift.contains("Fixture Set Member"));

        // `reveal_at: None` control: the card follows the set's own
        // release (a day out) — nothing renders.
        let control = achievements_body(
            None,
            &no_grants,
            &no_earns,
            &HashMap::new(),
            &challenges,
            &moments,
            &[fixture_set(
                Release::scheduled(None, now + chrono::Duration::hours(24)),
                None,
            )],
            &HashSet::new(),
            &HashSet::new(),
            now,
        )
        .into_string();
        assert_no_set_content(&control);
    }

    /// A fully-live set's card (DEV-2126): the set's name/description,
    /// the signed-in "{n} of {total} cleared" line, per-member
    /// Unlocked/Locked badges from base-tier clears (the award
    /// predicate), the reward swatch + code line, and the grant-based
    /// set-level badge. The guest, grant, and tail sub-cases re-render
    /// through `render_sets_body` helpers to stay under
    /// `clippy::too_many_lines`.
    #[test]
    fn sets_section_released_renders_progress_members_and_reward() {
        use crate::customizations::release::Release;
        let now = chrono::Utc::now();
        let user = test_user();
        let no_grants: HashSet<(String, String)> = HashSet::new();
        let mut challenge_clears = HashSet::new();
        challenge_clears.insert("fixture_set_member".to_string());
        let moment_clears: HashSet<(String, String)> = HashSet::new();
        let sets = [fixture_set(Release::LIVE, None)];

        // Signed-in, no grants: one member cleared, the other not.
        let page = render_sets_body(
            Some(&user),
            &no_grants,
            &sets,
            &challenge_clears,
            &moment_clears,
            now,
        );
        assert!(page.contains("<h2>Sets</h2>"));
        let section = sets_section(&page);
        assert!(section.contains("Fixture Season"));
        assert!(section.contains("Fixture season description."));
        assert!(section.contains("1 of 2 cleared"));
        let challenge_row = member_row_html(section, "Fixture Set Member");
        assert!(challenge_row.contains("badge ok\">Unlocked"));
        let moment_row = member_row_html(section, "Fixture Set Moment");
        assert!(moment_row.contains("badge\">Locked"));
        assert!(
            section.find("Fixture Set Member") < section.find("Fixture Set Moment"),
            "members render in registry order"
        );
        assert!(section.contains("Antelope"));
        assert!(section.contains("/media/customizations/heads/antelope.svg"));
        assert!(section.contains("head: antelope"));
        // Set-level badge: grant-based, so Locked without grants (the
        // `cz-step-state` prefix distinguishes it from member badges).
        assert!(section.contains("cz-step-state badge\">Locked"));

        // A grant flips ONLY the set-level badge: the count and the
        // member rows are unchanged (grant ≠ progress, honest display).
        let mut granted = HashSet::new();
        granted.insert((Head::KIND.to_string(), "antelope".to_string()));
        let granted_page = render_sets_body(
            Some(&user),
            &granted,
            &sets,
            &challenge_clears,
            &moment_clears,
            now,
        );
        let granted_section = sets_section(&granted_page);
        assert!(granted_section.contains("cz-step-state badge ok\">Unlocked"));
        assert!(granted_section.contains("1 of 2 cleared"));
        assert!(
            member_row_html(granted_section, "Fixture Set Member").contains("badge ok\">Unlocked")
        );
        assert!(member_row_html(granted_section, "Fixture Set Moment").contains("badge\">Locked"));

        // Guest: the card renders with both member rows Locked and NO
        // progress count (a guest's "0 of 6" is noise).
        let guest_page = render_sets_body(
            None,
            &no_grants,
            &sets,
            &challenge_clears,
            &moment_clears,
            now,
        );
        let guest_section = sets_section(&guest_page);
        assert!(guest_section.contains("Fixture Season"));
        assert!(!guest_section.contains("cz-set-progress"));
        assert!(!guest_section.contains(" cleared"));
        assert!(member_row_html(guest_section, "Fixture Set Member").contains("badge\">Locked"));
        assert!(member_row_html(guest_section, "Fixture Set Moment").contains("badge\">Locked"));

        // A tail reward: the tail swatch, code line, and art render too.
        let tail_sets = [fixture_set(Release::LIVE, Some(Tail::Antelope))];
        let tail_page = render_sets_body(
            Some(&user),
            &no_grants,
            &tail_sets,
            &challenge_clears,
            &moment_clears,
            now,
        );
        let tail_section = sets_section(&tail_page);
        assert!(tail_section.contains("tail: antelope"));
        assert!(tail_section.contains("/media/customizations/tails/antelope.svg"));
    }

    /// Multiple seasons coexist: two live sets render independently (in
    /// registry order, each counting only its own members) while a
    /// scheduled-future third stays entirely absent. The moment member
    /// is base-cleared, so the moment-only set proves a cleared moment
    /// advances its set, and every count and member badge is asserted
    /// inside its own card boundary.
    #[test]
    fn multiple_sets_render_independently() {
        use crate::customizations::release::Release;
        use crate::customizations::sets::{SetMember, SetReward};
        let now = chrono::Utc::now();
        let user = test_user();
        let mut challenge_clears = HashSet::new();
        challenge_clears.insert("fixture_set_member".to_string());
        // A base-cleared moment member: the moment family's progress
        // must advance its set (a renderer that always treats moment
        // members as Locked fails here).
        let mut moment_clears = HashSet::new();
        moment_clears.insert(("fixture_set_moment".to_string(), "base".to_string()));
        let set_two = SetDef {
            slug: "fixture_set_two",
            name: "Fixture Season Two",
            description: "Fixture season two description.",
            members: Box::leak(
                vec![SetMember {
                    family: SetFamily::Moment,
                    slug: "fixture_set_moment",
                }]
                .into_boxed_slice(),
            ),
            reward: SetReward {
                head: Head::Antelope,
                tail: None,
            },
            release: Release::LIVE,
            reveal_at: None,
        };
        let set_three = SetDef {
            slug: "fixture_set_three",
            name: "Fixture Season Three",
            description: "Fixture season three description.",
            members: Box::leak(
                vec![SetMember {
                    family: SetFamily::Moment,
                    slug: "fixture_set_moment",
                }]
                .into_boxed_slice(),
            ),
            reward: SetReward {
                head: Head::Antelope,
                tail: None,
            },
            release: Release::scheduled(None, now + chrono::Duration::hours(24)),
            reveal_at: None,
        };
        let sets = [fixture_set(Release::LIVE, None), set_two, set_three];

        let page = render_sets_body(
            Some(&user),
            &HashSet::new(),
            &sets,
            &challenge_clears,
            &moment_clears,
            now,
        );
        let section = sets_section(&page);
        assert_eq!(
            section.matches("cz-item cz-set").count(),
            2,
            "exactly two live set cards"
        );
        assert!(
            section.find("Fixture Season") < section.find("Fixture Season Two"),
            "cards render in registry order"
        );
        // Each card counts only its own members, inside its own card
        // boundary: set A has both members cleared (challenge +
        // moment), the moment-only set B its one member.
        let set_a = set_card_html(section, "Fixture Season");
        assert!(set_a.contains("2 of 2 cleared"));
        assert!(member_row_html(set_a, "Fixture Set Member").contains("badge ok\">Unlocked"));
        assert!(member_row_html(set_a, "Fixture Set Moment").contains("badge ok\">Unlocked"));
        let set_b = set_card_html(section, "Fixture Season Two");
        assert!(set_b.contains("1 of 1 cleared"));
        assert!(member_row_html(set_b, "Fixture Set Moment").contains("badge ok\">Unlocked"));
        // The scheduled-future third set leaks nothing.
        assert!(!page.contains("Fixture Season Three"));
        assert!(!page.contains("Fixture season three description."));
    }

    /// The real registries at the real release instants, BOTH auth
    /// states (DEV-2864): the Season One card is VISIBLE from its first
    /// drop (Jan 1 17:00Z) — set name and description, one real member
    /// row (the Jan 1 drop), dated locked placeholders for the five
    /// later drops, the locked reward silhouette, and the "still to
    /// come" count — while every still-unreleased member's name, slug,
    /// description, tier names, art path, and code line stays absent at
    /// every instant, for guests AND for a signed-in player carrying
    /// base clears on unreleased members (impossible in production; a
    /// clear must never turn a placeholder or teaser slot into a named
    /// row — only the numeric count line may reflect it). Before the
    /// reveal: nothing at all. From Feb 5 (the award gate): all six
    /// real rows, the real reward swatch, no "still to come".
    #[test]
    fn season1_sets_section_visible_from_first_drop() {
        use crate::customizations::season1;
        let challenges = season1_challenges();
        let moments = season1_moments();
        let sets = crate::customizations::sets::production_registry();
        let no_challenge_clears: HashSet<String> = HashSet::new();
        let no_clears: HashSet<(String, String)> = HashSet::new();
        // The same signed-in facts as the teaser test: base clears on
        // survive_box + max_snake (challenges) and giant_slayer (moment)
        // — the latter two unreleased at the early instants, which is
        // impossible in production and exactly the point.
        let signed_user = test_user();
        let signed_challenge_clears: HashSet<String> = ["survive_box", "max_snake"]
            .into_iter()
            .map(String::from)
            .collect();
        let signed_moment_clears: HashSet<(String, String)> =
            [("giant_slayer".to_string(), "base".to_string())].into();
        // (auth_states' element type is inferred — an explicit
        // annotation here trips clippy::type_complexity.)
        let auth_states = [
            (None, &no_challenge_clears, &no_clears, "guest"),
            (
                Some(&signed_user),
                &signed_challenge_clears,
                &signed_moment_clears,
                "signed-in",
            ),
        ];

        let render_season1_page =
            |user: Option<&crate::models::user::User>,
             challenge_clears: &HashSet<String>,
             moment_clears: &HashSet<(String, String)>,
             now: chrono::DateTime<chrono::Utc>| {
                achievements_body(
                    user,
                    &HashSet::new(),
                    &HashSet::new(),
                    &HashMap::new(),
                    challenges,
                    moments,
                    sets,
                    challenge_clears,
                    moment_clears,
                    now,
                )
                .into_string()
            };

        // The no-leak needles at `now`, derived from the REAL registries
        // so future defs are covered automatically: every Season One
        // member still unreleased at `now` contributes its name,
        // snake_case slug, description, and tier names (base + hard when
        // defined); every Season 1 catalog item still unreleased at
        // `now` (`release > now`) contributes its kebab-case slug, its
        // art path (and bare filename), and its "{kind}: {slug}" code
        // line — the season-one item's code line and art path are
        // exactly the "head: season-one" / season-one.svg needles, and
        // its release (Feb 5) is the reward's. Member needles key on
        // the member's OWN release, so each drops the instant its
        // member goes live. The SET's name/slug/description are NOT
        // needles (the card prints them from Jan 1 by design; the
        // before-reveal block asserts them explicitly), and item
        // display names are NOT needles (the season-one display name
        // collides with the set name). Empty at RELEASE_FEB_05 by
        // construction — the Feb 5 block's real-row/art assertions
        // carry the positive side there.
        let needles_at = |now: chrono::DateTime<chrono::Utc>| -> Vec<String> {
            let season_one = sets
                .iter()
                .find(|def| def.slug == "season_1")
                .expect("season_1 set in the production registry");
            let mut needles: Vec<String> = Vec::new();
            for member in season_one.members {
                // (name, description, tier names, release), resolved
                // from the member's family registry — tier names are
                // the base tier's plus the hard tier's when defined.
                let (name, description, tiers, release) =
                    match member.family {
                        SetFamily::Challenge => challenges
                            .iter()
                            .find(|def| def.slug == member.slug)
                            .map(|def| {
                                let mut tiers = vec![def.base.name];
                                tiers.extend(def.hard.iter().map(|tier| tier.name));
                                (def.name, def.description, tiers, &def.release)
                            }),
                        SetFamily::Moment => moments
                            .iter()
                            .find(|def| def.slug == member.slug)
                            .map(|def| {
                                let mut tiers = vec![def.base.name];
                                tiers.extend(def.hard.as_ref().map(|tier| tier.name));
                                (def.name, def.description, tiers, &def.release)
                            }),
                    }
                    .unwrap_or_else(|| panic!("member {} unresolved", member.slug));
                if !release.live(now) {
                    needles.push(name.to_string());
                    needles.push(member.slug.to_string());
                    needles.push(description.to_string());
                    needles.extend(tiers.into_iter().map(String::from));
                }
            }
            for (kind, slug, release, art, _description) in season1_items() {
                if release > now {
                    needles.push(art.to_string());
                    // The bare filename too (a substring of the path, so
                    // it keeps the bare-filename assertions honest).
                    needles.push(art.rsplit('/').next().expect("art filename").to_string());
                    needles.push(format!("{kind}: {slug}"));
                    needles.push(slug.to_string());
                }
            }
            needles
        };

        // 1. Before the reveal — nothing at all, both auth states: no
        // Season One card (no set card at all: Starter Ladder isn't
        // visible before Jan 1 17:00Z either), no set copy, and the
        // full needle sweep (all six members unreleased).
        for now in [
            crate::customizations::release::utc(1_798_718_400), // 2026-12-31T12:00Z
            crate::customizations::release::utc(1_798_822_799), // 2027-01-01T16:59:59Z
        ] {
            for (user, challenge_clears, moment_clears, auth) in auth_states {
                let page = render_season1_page(user, challenge_clears, moment_clears, now);
                assert!(
                    !page.contains("Season One"),
                    "no card before reveal ({auth})"
                );
                assert!(
                    !page.contains("season_1"),
                    "no set slug before reveal ({auth})"
                );
                assert!(
                    !page.contains("Clear the base tier of all six Season 1 drops."),
                    "no set description before reveal ({auth})"
                );
                assert!(
                    !page.contains("cz-set"),
                    "no set card before reveal ({auth})"
                );
                assert!(
                    !page.contains("cz-set-progress"),
                    "no count line before reveal ({auth})"
                );
                for needle in &needles_at(now) {
                    assert!(
                        !page.contains(needle),
                        "pre-reveal leaked {needle:?} ({auth})"
                    );
                }
            }
        }

        // 2. RELEASE_JAN_01 exactly: the card is there with both cards
        // in registry order (Starter Ladder first); Survive the Box (the
        // Jan 1 drop) is a real row and the other five are dated
        // placeholders; the reward is the locked silhouette; the count
        // line is right for both viewers.
        for (user, challenge_clears, moment_clears, auth) in auth_states {
            let page = render_season1_page(
                user,
                challenge_clears,
                moment_clears,
                season1::RELEASE_JAN_01,
            );
            assert!(
                page.contains("<h2>Sets</h2>"),
                "Sets section at Jan 1 ({auth})"
            );
            let section = sets_section(&page);
            assert!(
                section.find("Starter Ladder").expect("starter card")
                    < section.find("Season One").expect("season one card"),
                "cards render in registry order"
            );
            assert!(section.contains("Starter Ladder"));
            for member_name in ["Avoid Walls", "Avoid Yourself", "Find Food"] {
                assert!(section.contains(member_name), "{member_name} member row");
            }
            assert!(section.contains("Finish the three starter challenges."));
            assert!(section.contains("head: starter-ladder"));
            assert!(section.contains("/media/customizations/heads/starter-ladder.svg"));
            let card = set_card_html(section, "Season One");
            assert!(
                card.contains("Clear the base tier of all six Season 1 drops."),
                "set description ({auth})"
            );
            if user.is_none() {
                // Survive the Box: a REAL row, Locked.
                assert!(
                    member_row_html(card, "Survive the Box").contains("badge\">Locked"),
                    "Survive the Box real row ({auth})"
                );
                // The other five: dated placeholders, no names.
                assert_eq!(card.matches("???").count(), 5, "five placeholders");
                for date in [
                    "unlocks Fri, Jan 8",
                    "unlocks Fri, Jan 15",
                    "unlocks Fri, Jan 22",
                    "unlocks Fri, Jan 29",
                    "unlocks Fri, Feb 5",
                ] {
                    assert_eq!(card.matches(date).count(), 1, "one {date} placeholder");
                }
                // The reward: the locked silhouette — no name, no code
                // line, no art.
                assert!(card.contains("Finish the set to earn a hidden reward."));
                assert!(!card.contains("head: season-one"));
                assert!(!card.contains("season-one"));
                assert!(!card.contains("season-one.svg"));
                // Guest count line: "still to come", no cleared count.
                assert!(card.contains("5 still to come"));
                assert!(!card.contains("of 6 cleared"));
                // Nothing is in a teaser window at Jan 1 17:00Z (the
                // next teaser opens Jan 4).
                assert!(
                    !page.contains("data-countdown-until"),
                    "no teaser windows at Jan 1"
                );
            } else {
                // 3 base clears (survive_box + max_snake + giant_slayer),
                // 5 still to come; the Survive the Box row is Unlocked;
                // the max_snake slot is STILL the dated placeholder
                // despite its clear.
                assert!(card.contains("3 of 6 cleared · 5 still to come"));
                assert!(member_row_html(card, "Survive the Box").contains("badge ok\">Unlocked"));
                assert!(
                    card.contains("unlocks Fri, Jan 15"),
                    "max_snake stays a placeholder"
                );
            }
            // The sweep for BOTH viewers: the five unreleased members'
            // names, slugs, descriptions, tier names, art, and code
            // lines absent.
            for needle in &needles_at(season1::RELEASE_JAN_01) {
                assert!(!page.contains(needle), "Jan 1 leaked {needle:?} ({auth})");
            }
        }

        // 3. TEASER_JAN_04 exactly: the giant_slayer slot is the teaser
        // silhouette with a countdown to Jan 8 — and still no "Giant
        // Slayer" anywhere, guest or signed-in (the base clear must not
        // turn the teaser slot into a named row).
        for (user, challenge_clears, moment_clears, auth) in auth_states {
            let page = render_season1_page(
                user,
                challenge_clears,
                moment_clears,
                season1::TEASER_JAN_04,
            );
            let section = sets_section(&page);
            let card = set_card_html(section, "Season One");
            // Exactly one countdown inside the Season One card — to
            // Jan 8 17:00Z.
            assert_eq!(
                card.matches("data-countdown-until=\"1799427600\"").count(),
                1,
                "one giant_slayer countdown in the card ({auth})"
            );
            assert!(card.contains("Unlocks Fri, Jan 8 · 12pm ET"));
            // 4 remaining placeholders.
            assert_eq!(card.matches("???").count(), 4, "four placeholders");
            if user.is_none() {
                // The count line is unchanged: giant_slayer isn't live
                // until Jan 8.
                assert!(card.contains("5 still to come"));
                // The Coming soon section also renders (1 card) — the
                // page-wide countdown count is 2.
                assert!(page.contains("Coming soon"));
                assert_eq!(
                    page.matches("data-countdown-until").count(),
                    2,
                    "card slot + teaser section"
                );
                assert!(!page.contains(" UTC"), "no raw UTC stamp ({auth})");
            } else {
                assert!(card.contains("3 of 6 cleared · 5 still to come"));
            }
            for needle in &needles_at(season1::TEASER_JAN_04) {
                assert!(!page.contains(needle), "Jan 4 leaked {needle:?} ({auth})");
            }
        }

        // 4. RELEASE_JAN_08 exactly: Giant Slayer is a real row (and its
        // own Moments card renders, DEV-2819); the count updates; the
        // max_snake slot is still a dated placeholder even for the
        // player holding a max_snake base clear.
        for (user, challenge_clears, moment_clears, auth) in auth_states {
            let page = render_season1_page(
                user,
                challenge_clears,
                moment_clears,
                season1::RELEASE_JAN_08,
            );
            let section = sets_section(&page);
            let card = set_card_html(section, "Season One");
            if user.is_none() {
                assert!(
                    member_row_html(card, "Giant Slayer").contains("badge\">Locked"),
                    "Giant Slayer real row"
                );
                assert!(
                    page.contains("<h2>Moments</h2>"),
                    "Giant Slayer's own Moments card"
                );
                assert_eq!(card.matches("???").count(), 4, "four placeholders");
                assert!(card.contains("4 still to come"));
                // The next teaser is Jan 11: no countdowns anywhere.
                assert!(!page.contains("data-countdown-until"));
            } else {
                assert!(
                    member_row_html(card, "Giant Slayer").contains("badge ok\">Unlocked"),
                    "cleared + live => Unlocked"
                );
                assert!(card.contains("3 of 6 cleared · 4 still to come"));
                // The max_snake clear must not turn its placeholder into
                // a named row.
                assert!(
                    card.contains("unlocks Fri, Jan 15"),
                    "max_snake stays a placeholder"
                );
            }
            // giant_slayer's needles have dropped with its release; the
            // Moments card legitimately prints its name, description,
            // tier names, art, and code lines for both viewers.
            for needle in &needles_at(season1::RELEASE_JAN_08) {
                assert!(!page.contains(needle), "Jan 8 leaked {needle:?} ({auth})");
            }
        }

        // 5. RELEASE_FEB_05 exactly (the award gate): all six real rows
        // in drop order, the real reward swatch, no placeholders, no
        // "still to come", no silhouettes.
        for (user, challenge_clears, moment_clears, auth) in auth_states {
            let page = render_season1_page(
                user,
                challenge_clears,
                moment_clears,
                season1::RELEASE_FEB_05,
            );
            assert!(!page.contains("Coming soon"));
            let section = sets_section(&page);
            assert!(section.contains("Starter Ladder"));
            let card = set_card_html(section, "Season One");
            // All six real rows, in drop order (release_at ascending).
            let drop_order = [
                "Survive the Box",
                "Giant Slayer",
                "Maximum Snake",
                "Clean Sweep",
                "Occupy 4 Corners",
                "Double Kill",
            ];
            let mut last = 0;
            for name in drop_order {
                let at = card
                    .find(name)
                    .unwrap_or_else(|| panic!("{name} row missing ({auth})"));
                assert!(at > last, "{name} out of drop order");
                last = at;
                assert!(
                    card[..at].rfind("cz-set-member").is_some(),
                    "{name} has a member row"
                );
            }
            assert!(!card.contains("??"), "no placeholders remain");
            assert!(!page.contains("still to come"));
            assert!(!page.contains("cz-coming"), "no silhouettes remain");
            // The real reward.
            assert!(card.contains("head: season-one"));
            assert!(card.contains("/media/customizations/heads/season-one.svg"));
            if user.is_none() {
                // No count line for guests once K = 0.
                assert!(!card.contains("cz-set-progress"));
            } else {
                assert!(card.contains("3 of 6 cleared"));
            }
            // Empty by construction — the sweep still genuinely runs at
            // this instant.
            for needle in &needles_at(season1::RELEASE_FEB_05) {
                assert!(!page.contains(needle), "Feb 5 leaked {needle:?} ({auth})");
            }
        }
    }

    /// The Season One card's progress line timeline (DEV-2864),
    /// signed-in with its own clears (distinct from the timeline test's
    /// facts): the count follows base-tier clears; a hard-only moment
    /// clear never counts (the award predicate is base-only); guests
    /// see only "K still to come" while K > 0 and no line at all once
    /// K = 0.
    #[test]
    fn season1_set_card_progress_line() {
        use crate::customizations::season1;
        let user = test_user();
        let no_clears: HashSet<(String, String)> = HashSet::new();
        let no_challenge_clears: HashSet<String> = HashSet::new();
        let render = |challenge_clears: &HashSet<String>,
                      moment_clears: &HashSet<(String, String)>,
                      now: chrono::DateTime<chrono::Utc>| {
            achievements_body(
                Some(&user),
                &HashSet::new(),
                &HashSet::new(),
                &HashMap::new(),
                season1_challenges(),
                season1_moments(),
                crate::customizations::sets::production_registry(),
                challenge_clears,
                moment_clears,
                now,
            )
            .into_string()
        };
        fn card_of(page: &str) -> &str {
            set_card_html(sets_section(page), "Season One")
        }

        // Jan 1, no clears: 0 of 6, the released member Locked.
        let page = render(&no_challenge_clears, &no_clears, season1::RELEASE_JAN_01);
        let card = card_of(&page);
        assert!(card.contains("0 of 6 cleared · 5 still to come"));
        assert!(member_row_html(card, "Survive the Box").contains("badge\">Locked"));

        // Jan 1, one clear: the count and the row badge both move.
        let one: HashSet<String> = ["survive_box".to_string()].into();
        let page = render(&one, &no_clears, season1::RELEASE_JAN_01);
        let card = card_of(&page);
        assert!(card.contains("1 of 6 cleared · 5 still to come"));
        assert!(member_row_html(card, "Survive the Box").contains("badge ok\">Unlocked"));

        // Jan 8, the challenge clear + the giant_slayer BASE clear: 2 of
        // 6. A HARD-only variant keeps the row Locked and the count at
        // 1 (the award predicate is base-only).
        let base_moment: HashSet<(String, String)> =
            [("giant_slayer".to_string(), "base".to_string())].into();
        let page = render(&one, &base_moment, season1::RELEASE_JAN_08);
        let card = card_of(&page);
        assert!(card.contains("2 of 6 cleared · 4 still to come"));
        assert!(member_row_html(card, "Giant Slayer").contains("badge ok\">Unlocked"));

        let hard_moment: HashSet<(String, String)> =
            [("giant_slayer".to_string(), "hard".to_string())].into();
        let page = render(&one, &hard_moment, season1::RELEASE_JAN_08);
        let card = card_of(&page);
        assert!(card.contains("1 of 6 cleared · 4 still to come"));
        assert!(member_row_html(card, "Giant Slayer").contains("badge\">Locked"));

        // Feb 5, all six base clears: 6 of 6, no "still to come".
        let all: HashSet<String> = ["survive_box", "max_snake", "corners_frame"]
            .into_iter()
            .map(String::from)
            .collect();
        let all_moments: HashSet<(String, String)> = [
            ("giant_slayer", "base"),
            ("clean_sweep", "base"),
            ("double_kill", "base"),
        ]
        .into_iter()
        .map(|(slug, tier)| (slug.to_string(), tier.to_string()))
        .collect();
        let page = render(&all, &all_moments, season1::RELEASE_FEB_05);
        let card = card_of(&page);
        assert!(card.contains("6 of 6 cleared"));
        assert!(!card.contains("still to come"));

        // Guests: "K still to come" while K > 0, no cleared count; no
        // line at all once K = 0 (today's behavior).
        let guest = |now: chrono::DateTime<chrono::Utc>| {
            achievements_body(
                None,
                &HashSet::new(),
                &HashSet::new(),
                &HashMap::new(),
                season1_challenges(),
                season1_moments(),
                crate::customizations::sets::production_registry(),
                &no_challenge_clears,
                &no_clears,
                now,
            )
            .into_string()
        };
        let guest_jan_1 = guest(season1::RELEASE_JAN_01);
        let guest_card = card_of(&guest_jan_1);
        assert!(guest_card.contains("5 still to come"));
        assert!(!guest_card.contains("of 6 cleared"));
        let guest_feb_5 = guest(season1::RELEASE_FEB_05);
        let guest_card = card_of(&guest_feb_5);
        assert!(!guest_card.contains("cz-set-progress"));
    }

    /// Base-tier challenge clears only — the exact predicate the award
    /// path reads. A hard-only row never counts: the both-tier rows on
    /// one challenge collapse to a single slug in the `HashSet`, so a
    /// hard-only row on a distinct challenge is what detects a dropped
    /// tier filter.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn cleared_challenge_bases_reads_base_only(db: sqlx::PgPool) {
        let session = create_user_session(&db, 169311, false).await;
        let user = session_user_id(&db, session).await;
        let rows = [
            ("fixture_set_member", "base"),
            ("fixture_set_member", "hard"),
            ("fixture_hard_only", "hard"),
        ];
        for (challenge, tier) in rows {
            sqlx::query(
                "INSERT INTO challenge_clears (user_id, challenge, tier) VALUES ($1, $2, $3)",
            )
            .bind(user)
            .bind(challenge)
            .bind(tier)
            .execute(&db)
            .await
            .unwrap();
        }
        let cleared = cleared_challenge_bases(&db, user).await.unwrap();
        let expected: HashSet<String> = ["fixture_set_member".to_string()].into();
        assert_eq!(cleared, expected);
    }

    /// A page factory for the response-level tests (the
    /// `routes/challenges.rs` pattern).
    fn test_page_factory() -> PageFactory {
        PageFactory {
            flash: crate::components::flash::Flash {
                message: None,
                flash_type: None,
            },
            user: None,
            path: "/customizations/achievements".to_string(),
            base_url: "http://localhost:3000".to_string(),
            unread_count: None,
        }
    }

    /// The response seam (fixture registries + injectable `now`, guest
    /// and a signed-in player with a seeded base clear): an unreleased
    /// set leaks nothing through the full response path either.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievements_page_response_hides_unreleased_set(db: sqlx::PgPool) {
        use crate::customizations::release::Release;
        let state = AppState::test_from_pool(db.clone());
        let now = chrono::Utc::now();
        let challenges = [set_member_challenge(Release::LIVE)];
        let moments = [set_member_moment(Release::LIVE)];
        let sets = [fixture_set(
            Release::scheduled(None, now + chrono::Duration::hours(24)),
            None,
        )];

        let guest = achievements_page_response(
            &state,
            None,
            &challenges,
            &moments,
            &sets,
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(guest.status(), StatusCode::OK);
        let guest_page = html(guest).await;

        // A seeded base challenge clear does not leak the set early.
        let user = create_user(&db, 169321, false).await;
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier) VALUES ($1, 'fixture_set_member', 'base')",
        )
        .bind(user)
        .execute(&db)
        .await
        .unwrap();
        let user_model = crate::models::user::get_user_by_id(&state.db, user)
            .await
            .unwrap()
            .expect("user");
        let signed = achievements_page_response(
            &state,
            Some(user_model),
            &challenges,
            &moments,
            &sets,
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(signed.status(), StatusCode::OK);
        let signed_page = html(signed).await;

        for page in [&guest_page, &signed_page] {
            for forbidden in [
                "Fixture Season",
                "Fixture season description.",
                "Fixture Set Member",
                "cz-set",
                "Antelope",
                "head: antelope",
                "/media/customizations/heads/antelope.svg",
            ] {
                assert!(!page.contains(forbidden), "leaked {forbidden:?}");
            }
            // The page still works otherwise.
            assert!(page.contains("Getting Started"));
            assert!(page.contains("Fixture Set Moment"), "own Moments card");
        }
    }

    /// The response seam with a live set: the DB-loaded per-user facts
    /// (base-only clear counting, hard-only moments staying Locked, the
    /// grant-based set badge) all flow into the rendered page. Guests
    /// get the card without the count line.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievements_page_response_renders_set_progress(db: sqlx::PgPool) {
        use crate::customizations::release::Release;
        let state = AppState::test_from_pool(db.clone());
        let now = chrono::Utc::now();
        let challenges = [set_member_challenge(Release::LIVE)];
        let moments = [set_member_moment(Release::LIVE)];
        let sets = [fixture_set(Release::LIVE, None)];

        let user = create_user(&db, 169331, false).await;
        sqlx::query(
            "INSERT INTO challenge_clears (user_id, challenge, tier) VALUES ($1, 'fixture_set_member', 'base')",
        )
        .bind(user)
        .execute(&db)
        .await
        .unwrap();
        // A HARD-only moment clear: literal state — never Unlocked,
        // never counted.
        sqlx::query(
            "INSERT INTO moment_clears (user_id, moment, tier) VALUES ($1, 'fixture_set_moment', 'hard')",
        )
        .bind(user)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'antelope', 'set')",
        )
        .bind(user)
        .execute(&db)
        .await
        .unwrap();
        let user_model = crate::models::user::get_user_by_id(&state.db, user)
            .await
            .unwrap()
            .expect("user");
        let signed = achievements_page_response(
            &state,
            Some(user_model),
            &challenges,
            &moments,
            &sets,
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(signed.status(), StatusCode::OK);
        let signed_page = html(signed).await;
        assert!(signed_page.contains("Fixture Season"));
        let section = sets_section(&signed_page);
        assert!(section.contains("1 of 2 cleared"));
        assert!(member_row_html(section, "Fixture Set Member").contains("badge ok\">Unlocked"));
        assert!(member_row_html(section, "Fixture Set Moment").contains("badge\">Locked"));
        assert!(section.contains("head: antelope"));
        assert!(section.contains("/media/customizations/heads/antelope.svg"));
        assert!(section.contains("cz-step-state badge ok\">Unlocked"));

        // Guest: no count line, both member rows Locked, card present.
        let guest = achievements_page_response(
            &state,
            None,
            &challenges,
            &moments,
            &sets,
            now,
            test_page_factory(),
        )
        .await
        .unwrap();
        assert_eq!(guest.status(), StatusCode::OK);
        let guest_page = html(guest).await;
        let guest_section = sets_section(&guest_page);
        assert!(guest_section.contains("Fixture Season"));
        assert!(!guest_section.contains("cz-set-progress"));
        assert!(member_row_html(guest_section, "Fixture Set Member").contains("badge\">Locked"));
        assert!(member_row_html(guest_section, "Fixture Set Moment").contains("badge\">Locked"));
    }

    fn render_ladder(
        user: Option<&User>,
        granted: &HashSet<(String, String)>,
        counts: &HashMap<Achievement, i64>,
    ) -> String {
        achievements_body(
            user,
            granted,
            &HashSet::new(),
            counts,
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            chrono::Utc::now(),
        )
        .into_string()
    }

    fn progress_counts(games: i64, wins: i64) -> HashMap<Achievement, i64> {
        HashMap::from([
            (Achievement::SlowAndSteady, games),
            (Achievement::LadderRegular, wins),
        ])
    }

    fn items(owned: &[(&str, &str)]) -> HashSet<(String, String)> {
        owned
            .iter()
            .map(|(kind, slug)| ((*kind).to_string(), (*slug).to_string()))
            .collect()
    }

    #[test]
    fn locked_count_achievements_show_progress() {
        let user = test_user();
        for (games, wins, games_text, wins_text) in [
            (0, 0, "0 / 3,000 ladder games", "0 / 1,000 ladder wins"),
            (
                1_240,
                310,
                "1,240 / 3,000 ladder games",
                "310 / 1,000 ladder wins",
            ),
            (
                2_999,
                999,
                "2,999 / 3,000 ladder games",
                "999 / 1,000 ladder wins",
            ),
            (
                3_001,
                1_001,
                "3,000 / 3,000 ladder games",
                "1,000 / 1,000 ladder wins",
            ),
        ] {
            let page = render_ladder(Some(&user), &HashSet::new(), &progress_counts(games, wins));
            let steps = ladder_steps(&page);
            for step in &steps[..3] {
                assert!(!step.contains("count-progress"), "{step}");
            }
            for (step, text, value, max) in [
                (steps[3], games_text, games.min(3_000), 3_000),
                (steps[4], wins_text, wins.min(1_000), 1_000),
            ] {
                assert!(step.contains(&format!(">{text}<")), "{step}");
                assert!(
                    step.contains(&format!("max=\"{max}\" value=\"{value}\"")),
                    "{step}"
                );
                assert_eq!(step.matches("<progress").count(), 1);
                // Full progress alone never unlocks the card.
                assert!(step.contains("badge\">Locked"), "{step}");
            }
        }
    }

    #[test]
    fn unlocked_cards_show_no_progress_and_half_owned_ones_do() {
        let user = test_user();
        let counts = progress_counts(1_240, 310);
        let page = render_ladder(Some(&user), &items(&[("head", "turtle")]), &counts);
        assert!(ladder_steps(&page)[3].contains("1,240 / 3,000 ladder games"));

        let both = items(&[("head", "turtle"), ("tail", "turtle")]);
        let page = render_ladder(Some(&user), &both, &counts);
        let steps = ladder_steps(&page);
        assert!(steps[3].contains("badge ok\">Unlocked"));
        assert!(!steps[3].contains("count-progress"));
        assert!(steps[4].contains("310 / 1,000 ladder wins"));
    }

    #[test]
    fn a_missing_count_leaves_out_only_that_progress() {
        let page = render_ladder(
            Some(&test_user()),
            &HashSet::new(),
            &HashMap::from([(Achievement::LadderRegular, 310)]),
        );
        let steps = ladder_steps(&page);
        assert!(steps[3].contains("Slow and Steady"));
        assert!(!steps[3].contains("count-progress"));
        assert!(steps[4].contains("310 / 1,000 ladder wins"));
    }

    #[test]
    fn released_card_and_ladder_step_share_the_progress_markup() {
        let achievement = Achievement::SlowAndSteady;
        let def = achievement.def();
        let none = HashSet::new();
        let slot = format!(
            "<div class=\"cz-progress\">{}</div>",
            count_progress(12, 3_000, "ladder games").into_string()
        );
        let step = ladder_step(
            achievement,
            3,
            &none,
            &HashMap::from([(achievement, 12)]),
            false,
            None,
        )
        .into_string();
        assert!(step.contains(&slot), "{step}");
        let card = released_card(&def, &none, Some(12), None).into_string();
        assert!(card.contains(&slot), "{card}");

        let uncounted = released_card(&def, &none, None, None).into_string();
        assert!(uncounted.contains("badge\">Locked"));
        assert!(!uncounted.contains("cz-progress"));
        let owned = items(&[("head", "turtle"), ("tail", "turtle")]);
        let unlocked = released_card(&def, &owned, Some(12), None).into_string();
        assert!(unlocked.contains("badge ok\">Unlocked"));
        assert!(!unlocked.contains("cz-progress"));
    }

    /// A count achievement added later: only its def says anything about
    /// counting.
    fn fixture_marathon(release: crate::customizations::release::Release) -> AchievementDef {
        AchievementDef {
            name: "Fixture Marathon",
            description: "Play 4,321 fixture rounds.",
            head: Head::Turtle,
            tail: Some(Tail::Turtle),
            release,
            count: Some(achievements::CountRule {
                target: 4_321,
                unit: "fixture rounds",
                source: achievements::CountSource::FinishedLadderGames,
            }),
        }
    }

    fn render_marathon(
        release: crate::customizations::release::Release,
        now: chrono::DateTime<chrono::Utc>,
    ) -> String {
        more_achievements_section(
            &[(Achievement::SlowAndSteady, fixture_marathon(release))],
            Some(&test_user()),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::from([(Achievement::SlowAndSteady, 12)]),
            now,
        )
        .into_string()
    }

    #[test]
    fn a_future_count_achievement_gets_progress_from_its_def() {
        use crate::customizations::release::Release;
        let section = render_marathon(Release::LIVE, chrono::Utc::now());
        assert!(section.contains("<h2>More achievements</h2>"));
        assert!(section.contains(&count_progress(12, 4_321, "fixture rounds").into_string()));
        assert!(section.contains("12 / 4,321 fixture rounds"));
    }

    /// Before release nothing about it renders. After release the card
    /// shows without progress: the shared count includes pre-release games,
    /// which its award does not honor.
    #[test]
    fn a_scheduled_count_achievement_never_shows_progress() {
        use crate::customizations::release::Release;
        let release_at = chrono::Utc::now();
        let release = || Release::scheduled(None, release_at);
        let before = render_marathon(release(), release_at - chrono::Duration::seconds(1));
        for forbidden in ["Fixture Marathon", "4,321", "fixture rounds"] {
            assert!(!before.contains(forbidden), "leaked {forbidden:?}");
        }
        assert_eq!(before, "");

        let after = render_marathon(release(), release_at);
        assert!(after.contains("Fixture Marathon"));
        assert!(!after.contains("count-progress"));
        assert!(!after.contains("12 / 4,321"));
    }

    /// The counts the page runs for this viewer, through the page's own
    /// ownership load. Asserted on the calls because the renderer hides
    /// unlocked progress by itself.
    async fn counted(
        db: &sqlx::PgPool,
        user_id: Option<uuid::Uuid>,
    ) -> Vec<achievements::CountSource> {
        let calls = std::cell::RefCell::new(Vec::new());
        owned_items_and_progress(db, user_id, |counted_user, rule, _| {
            assert_eq!(Some(counted_user), user_id);
            calls.borrow_mut().push(rule.source);
            async { Ok(1) }
        })
        .await
        .unwrap();
        calls.into_inner()
    }

    async fn grant_items(db: &sqlx::PgPool, user: uuid::Uuid, owned: &[(&str, &str)]) {
        for (kind, slug) in owned {
            sqlx::query(
                "INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, $2, $3, 'code')",
            )
            .bind(user)
            .bind(*kind)
            .bind(*slug)
            .execute(db)
            .await
            .unwrap();
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn only_locked_count_achievements_are_counted(db: sqlx::PgPool) {
        use achievements::CountSource::{FinishedLadderGames, FinishedLadderWins};
        assert!(counted(&db, None).await.is_empty());

        let turtle = [("head", "turtle"), ("tail", "turtle")];
        let judge = [("head", "judge"), ("tail", "judge")];
        for (github_id, owned, expected) in [
            (363_501, [turtle, judge].concat(), vec![]),
            (363_502, turtle.to_vec(), vec![FinishedLadderWins]),
            (
                363_503,
                vec![("head", "turtle")],
                vec![FinishedLadderGames, FinishedLadderWins],
            ),
        ] {
            let user = create_user(&db, github_id, false).await;
            grant_items(&db, user, &owned).await;
            assert_eq!(counted(&db, Some(user)).await, expected, "{owned:?}");
        }

        // An earn row without the items is not ownership: still locked.
        let earner = create_user(&db, 363_504, false).await;
        sqlx::query(
            "INSERT INTO achievement_earns (user_id, achievement, live) VALUES ($1, 'slow_and_steady', false)",
        )
        .bind(earner)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(
            counted(&db, Some(earner)).await,
            [FinishedLadderGames, FinishedLadderWins]
        );
    }

    /// Finished ladder games for `owner`: `wins` outright wins, then
    /// `losses` losses, each against one rival.
    async fn seed_ladder_games(db: &sqlx::PgPool, owner: uuid::Uuid, wins: i32, losses: i32) {
        let rival_owner = create_user(db, 363_599, false).await;
        let mut snakes = Vec::new();
        for user in [owner, rival_owner] {
            let snake: uuid::Uuid = sqlx::query_scalar(
                "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, 'progress', 'https://example.com') RETURNING battlesnake_id",
            )
            .bind(user)
            .fetch_one(db)
            .await
            .unwrap();
            snakes.push(snake);
        }
        let entry: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id) SELECT leaderboard_id, season_id, $1 FROM leaderboard_seasons LIMIT 1 RETURNING leaderboard_entry_id",
        )
        .bind(snakes[0])
        .fetch_one(db)
        .await
        .unwrap();
        for index in 0..wins + losses {
            let (placement, rival_placement) = if index < wins { (1, 2) } else { (2, 1) };
            sqlx::query(
                "WITH g AS (INSERT INTO games (board_size, game_type, status, finished_at) VALUES ('11x11', 'Standard', 'finished', NOW() - INTERVAL '3 hours') RETURNING game_id) \
                 INSERT INTO game_battlesnakes (game_id, battlesnake_id, leaderboard_entry_id, placement) \
                 SELECT game_id, $1::uuid, $2::uuid, $3::int FROM g UNION ALL SELECT game_id, $4::uuid, NULL::uuid, $5::int FROM g",
            )
            .bind(snakes[0])
            .bind(entry)
            .bind(placement)
            .bind(snakes[1])
            .bind(rival_placement)
            .execute(db)
            .await
            .unwrap();
        }
    }

    async fn get_achievements(app: &axum::Router, cookie: Option<&str>) -> (StatusCode, String) {
        let response =
            request_at(app, Method::GET, "/customizations/achievements", cookie, "").await;
        (response.status(), html(response).await)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievements_page_loads_progress_for_locked_cards(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let session = create_user_session(&db, 363_511, false).await;
        let user = session_user_id(&db, session).await;
        let cookie = signed_session_cookie(&state, session);
        seed_ladder_games(&db, user, 2, 3).await;

        let (status, page) = get_achievements(&app, Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK);
        let steps = ladder_steps(&page);
        assert!(steps[3].contains("5 / 3,000 ladder games"), "{}", steps[3]);
        assert!(steps[4].contains("2 / 1,000 ladder wins"), "{}", steps[4]);

        let (status, guest) = get_achievements(&app, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ladder_steps(&guest).len(), 5);
        assert!(!guest.contains("count-progress"));

        grant_items(&db, user, &[("head", "turtle"), ("tail", "turtle")]).await;
        let (_, owned) = get_achievements(&app, Some(&cookie)).await;
        let steps = ladder_steps(&owned);
        assert!(steps[3].contains("badge ok\">Unlocked"));
        assert!(!steps[3].contains("count-progress"));
        assert!(steps[4].contains("2 / 1,000 ladder wins"), "{}", steps[4]);
    }

    /// The page never holds the count connection while it waits for another.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievements_page_needs_only_one_connection(db: sqlx::PgPool) {
        let single = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(db.connect_options().as_ref().clone())
            .await
            .unwrap();
        let session = create_user_session(&db, 363_531, false).await;
        let state = AppState::test_from_pool(single);
        let cookie = signed_session_cookie(&state, session);
        let app = crate::routes::routes(state)
            .expect("asset router")
            .into_router();
        let (status, page) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            get_achievements(&app, Some(&cookie)),
        )
        .await
        .expect("the page finishes on a one-connection pool");
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("0 / 3,000 ladder games"));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn achievements_page_survives_a_failed_count(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router();
        let session = create_user_session(&db, 363_521, false).await;
        let cookie = signed_session_cookie(&state, session);
        let (_, before) = get_achievements(&app, Some(&cookie)).await;
        assert_eq!(before.matches("class=\"count-progress\"").count(), 2);

        // Only the counts read this table.
        sqlx::query("ALTER TABLE leaderboard_entries RENAME TO unavailable_entries")
            .execute(&db)
            .await
            .unwrap();
        let (status, page) = get_achievements(&app, Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK);
        let steps = ladder_steps(&page);
        assert!(steps[3].contains("Slow and Steady"));
        assert!(steps[4].contains("Ladder Regular"));
        assert!(!page.contains("count-progress"));
    }
}
