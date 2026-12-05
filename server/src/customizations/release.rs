//! Shared release scheduling for achievements and challenges (DEV-2119).
//!
//! Battlesnake 2027 ships achievements and challenges in code weeks before
//! they go public: each definition carries a [`Release`] schedule
//! (`None` = live now, the original five achievements), every surface
//! compares the schedule against the current UTC time at request time, and
//! every earning path compares the game's start against the release
//! instant — so an item appears and starts working at its release time
//! with no deploy, no publish step, and no cron flip. Times are stored and
//! compared in UTC and displayed in the viewer's local time.
//!
//! The no-leak rule: before `teaser_at` a scheduled item has no
//! player-visible presence at all; between teaser and release the only
//! allowed presence is a silhouette plus a countdown carrying no name,
//! slug, rule, or art. [`crate::routes::admin::release_preview`] is the one
//! sanctioned exception. An item rewarded only by an unreleased
//! achievement, challenge, moment, or SET def is hidden everywhere — set
//! defs are item rewarders for release gating exactly like challenge and
//! moment defs (DEV-2742).

use chrono::{DateTime, Utc};

use super::{
    Head, Tail, achievements::Achievement, challenges::ChallengeDef, moments::MomentDef,
    sets::SetDef,
};

/// Release schedule for one achievement or challenge. `schedule: None`
/// means live now (the original five achievements). All times are stored
/// and compared in UTC and displayed in the viewer's local time.
/// Clone, not Copy: chrono's `DateTime` is Clone-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    schedule: Option<Schedule>,
}

/// A scheduled go-live. A teaser without a release time is
/// unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    /// Silhouette + countdown start. `None`: hidden until `release_at`.
    pub teaser_at: Option<DateTime<Utc>>,
    /// Go-live instant. A game that STARTED before this never earns.
    pub release_at: DateTime<Utc>,
}

/// Const-construct a UTC instant from epoch seconds, for code-defined
/// schedules in `PRODUCTION` (`DateTime::from_timestamp` is `const fn`).
pub const fn utc(secs: i64) -> DateTime<Utc> {
    match DateTime::from_timestamp(secs, 0) {
        Some(t) => t,
        None => panic!("release: epoch seconds out of range"),
    }
}

impl Schedule {
    /// The one shared rule: a teaser after release is meaningless.
    pub fn validate(&self) -> Result<(), String> {
        match self.teaser_at {
            Some(teaser_at) if teaser_at > self.release_at => Err(format!(
                "teaser_at {teaser_at} is after release_at {}",
                self.release_at
            )),
            _ => Ok(()),
        }
    }
}

impl Release {
    pub const LIVE: Self = Self { schedule: None };

    /// Construct a scheduled release. The teaser-vs-release ordering
    /// check uses full-instant precision — epoch seconds alone truncate
    /// nanoseconds, so a teaser within the same second *after* release
    /// would slip past a seconds-only comparison. Both `timestamp()` and
    /// `timestamp_subsec_nanos()` are `const fn` in the locked chrono
    /// (0.4.40), so the check panics at compile time for code-defined
    /// schedules — the same rule `Schedule::validate` enforces at runtime
    /// for runtime-built ones.
    pub const fn scheduled(teaser_at: Option<DateTime<Utc>>, release_at: DateTime<Utc>) -> Self {
        if let Some(teaser_at) = teaser_at {
            let teaser_secs = teaser_at.timestamp();
            let release_secs = release_at.timestamp();
            assert!(
                teaser_secs < release_secs
                    || (teaser_secs == release_secs
                        && teaser_at.timestamp_subsec_nanos()
                            <= release_at.timestamp_subsec_nanos()),
                "release: teaser_at must not be after release_at"
            );
        }
        Self {
            schedule: Some(Schedule {
                teaser_at,
                release_at,
            }),
        }
    }

    /// The schedule, when this item is not live-always (admin page).
    pub fn schedule(&self) -> Option<&Schedule> {
        self.schedule.as_ref()
    }

    /// Whether a countdown/teaser exists at all (admin page grouping).
    pub fn is_scheduled(&self) -> bool {
        self.schedule.is_some()
    }

    /// Live: earnable, wearable, listed, shareable.
    pub fn live(&self, now: DateTime<Utc>) -> bool {
        self.schedule.as_ref().is_none_or(|s| now >= s.release_at)
    }

    /// Teaser window: silhouette + countdown, nothing else.
    pub fn teaser(&self, now: DateTime<Utc>) -> bool {
        !self.live(now)
            && self
                .schedule
                .as_ref()
                .is_some_and(|s| s.teaser_at.is_some_and(|t| now >= t))
    }

    /// Hidden: no player-visible presence at all.
    pub fn hidden(&self, now: DateTime<Utc>) -> bool {
        !self.live(now) && !self.teaser(now)
    }

    /// Whether a game that STARTED at `started` can earn this item: a
    /// game that started before release never counts, even if it
    /// finishes after.
    pub fn earnable_by(&self, started: DateTime<Utc>) -> bool {
        self.schedule
            .as_ref()
            .is_none_or(|s| started >= s.release_at)
    }
}

/// Player-visible catalog item state at `now`: an item rewarded only by
/// unreleased defs (achievements, challenges, or moments) is hidden
/// everywhere (picker, catalog, achievements page, OG assets, wearing,
/// token unlock) — grant holders included; the admin preview page is
/// the exception. Items with no scheduled rewarder, or with at least
/// one live rewarder, are unaffected.
pub fn item_live(challenges: &[ChallengeDef], kind: &str, slug: &str, now: DateTime<Utc>) -> bool {
    item_live_families(
        challenges,
        crate::customizations::moments::production_registry(),
        crate::customizations::sets::production_registry(),
        kind,
        slug,
        now,
    )
}

/// The multi-family body of [`item_live`] — challenge defs plus moment
/// defs (DEV-2122) plus set defs (DEV-2742). The public signature stays
/// challenge-only so the ~19 call sites are untouched.
pub(crate) fn item_live_families(
    challenges: &[ChallengeDef],
    moments: &[MomentDef],
    sets: &[SetDef],
    kind: &str,
    slug: &str,
    now: DateTime<Utc>,
) -> bool {
    let mut any_rewarder = false;
    let mut any_live = false;
    for achievement in Achievement::ALL {
        let def = achievement.def();
        let rewards = (kind == Head::KIND && slug == def.head.slug())
            || (kind == Tail::KIND && def.tail.is_some_and(|tail| slug == tail.slug()));
        if rewards {
            any_rewarder = true;
            any_live |= def.release.live(now);
        }
    }
    for def in challenges {
        if let Some(reward) = def.reward {
            let rewards = (kind == Head::KIND && slug == reward.head.slug())
                || (kind == Tail::KIND && reward.tail.is_some_and(|tail| slug == tail.slug()));
            if rewards {
                any_rewarder = true;
                any_live |= def.release.live(now);
            }
        }
    }
    for def in moments {
        if let Some(reward) = def.reward {
            let rewards = (kind == Head::KIND && slug == reward.head.slug())
                || (kind == Tail::KIND && reward.tail.is_some_and(|tail| slug == tail.slug()));
            if rewards {
                any_rewarder = true;
                any_live |= def.release.live(now);
            }
        }
    }
    for def in sets {
        let rewards = (kind == Head::KIND && slug == def.reward.head.slug())
            || (kind == Tail::KIND && def.reward.tail.is_some_and(|tail| slug == tail.slug()));
        if rewards {
            any_rewarder = true;
            any_live |= def.release.live(now);
        }
    }
    !any_rewarder || any_live
}

/// The slug a player-facing renderer should draw for a STORED
/// `battlesnakes.head`/`battlesnakes.tail` value: the declared slug when
/// its item is live, else DEFAULT_SLUG. Stored slugs bypass the wearing
/// gate (claimed Play accounts insert Play's raw slugs), so every
/// renderer of a stored slug passes through here. Empty and unknown
/// slugs pass through unchanged (renderers already default them).
pub fn visible_slug(
    challenges: &[ChallengeDef],
    kind: &str,
    declared: &str,
    now: DateTime<Utc>,
) -> String {
    visible_slug_families(
        challenges,
        crate::customizations::moments::production_registry(),
        crate::customizations::sets::production_registry(),
        kind,
        declared,
        now,
    )
}

/// The multi-family body of [`visible_slug`] (DEV-2122, DEV-2742).
pub(crate) fn visible_slug_families(
    challenges: &[ChallengeDef],
    moments: &[MomentDef],
    sets: &[SetDef],
    kind: &str,
    declared: &str,
    now: DateTime<Utc>,
) -> String {
    if declared.is_empty() || item_live_families(challenges, moments, sets, kind, declared, now) {
        declared.to_string()
    } else {
        super::DEFAULT_SLUG.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    /// A registry rewarding `Head::Antelope` (no achievement rewards it —
    /// pinned below) with a runtime-constructible schedule.
    fn antelope_registry(
        teaser_at: Option<DateTime<Utc>>,
        release_at: DateTime<Utc>,
    ) -> Vec<ChallengeDef> {
        vec![ChallengeDef {
            slug: "fixture",
            name: "Fixture",
            description: "Test-only fixture rewarding an antelope head.",
            reward: Some(super::super::challenges::ChallengeReward {
                head: Head::Antelope,
                tail: None,
            }),
            set: None,
            base: super::super::challenges::ChallengeTierDef {
                name: "Base",
                setup: super::super::challenges::SoloSetup { board: "7x7" },
                check: super::super::challenges::ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::scheduled(teaser_at, release_at),
        }]
    }

    #[test]
    fn release_predicates() {
        let release_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        let teaser_at = release_at - chrono::Duration::seconds(3_600);
        let scheduled = Release::scheduled(Some(teaser_at), release_at);

        // A scheduled release: hidden before teaser, teaser until release,
        // live at and after it.
        assert!(scheduled.hidden(teaser_at - chrono::Duration::seconds(1)));
        assert!(!scheduled.teaser(teaser_at - chrono::Duration::seconds(1)));
        assert!(!scheduled.live(teaser_at - chrono::Duration::seconds(1)));
        assert!(scheduled.teaser(teaser_at));
        assert!(!scheduled.hidden(teaser_at));
        assert!(!scheduled.live(teaser_at));
        assert!(scheduled.teaser(teaser_at + chrono::Duration::seconds(1_800)));
        assert!(scheduled.teaser(release_at - chrono::Duration::seconds(1)));
        assert!(scheduled.live(release_at));
        assert!(!scheduled.teaser(release_at));
        assert!(!scheduled.hidden(release_at));
        assert!(scheduled.live(release_at + chrono::Duration::seconds(1)));

        // A teaser-less schedule is hidden until release.
        let no_teaser = Release::scheduled(None, release_at);
        assert!(no_teaser.hidden(release_at - chrono::Duration::seconds(1)));
        assert!(!no_teaser.teaser(release_at - chrono::Duration::seconds(1)));
        assert!(no_teaser.live(release_at));

        // The original five: live at every `now` — never teaser, never
        // hidden.
        for now in [
            Utc.timestamp_opt(0, 0).unwrap(),
            Utc.timestamp_opt(1_000_000_000_000, 0).unwrap(),
        ] {
            assert!(Release::LIVE.live(now));
            assert!(!Release::LIVE.teaser(now));
            assert!(!Release::LIVE.hidden(now));
        }
    }

    #[test]
    fn earnable_by_keys_on_game_start() {
        let release_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        let scheduled = Release::scheduled(None, release_at);
        assert!(!scheduled.earnable_by(release_at - chrono::Duration::seconds(1)));
        assert!(scheduled.earnable_by(release_at));
        assert!(scheduled.earnable_by(release_at + chrono::Duration::seconds(1)));
        // A live release is earnable by any game start.
        let started = Utc.timestamp_opt(0, 0).unwrap();
        assert!(Release::LIVE.earnable_by(started));
    }

    #[test]
    fn scheduled_rejects_teaser_after_release_within_same_second() {
        let release_at = utc(1_800_000_000);
        let teaser_at = release_at + chrono::Duration::nanoseconds(1);
        assert!(
            std::panic::catch_unwind(|| Release::scheduled(Some(teaser_at), release_at)).is_err(),
            "a teaser after release must be rejected even when both instants share one epoch second"
        );
    }

    #[test]
    fn item_live_rewarder_semantics() {
        // Pin the fixture assumption: no achievement rewards the antelope
        // head, so it starts unrewarded.
        assert!(super::super::achievements::for_item(Head::KIND, "antelope").is_none());

        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let future = now + chrono::Duration::hours(1);

        // (a) No rewarder: the item is live.
        assert!(item_live(&[], Head::KIND, "antelope", now));

        // (b) One unreleased rewarder: hidden.
        let unreleased = antelope_registry(None, future);
        assert!(!item_live(&unreleased, Head::KIND, "antelope", now));

        // (c) Unreleased challenge + released challenge both rewarding it:
        // the live rewarder keeps the item visible.
        let mut both = unreleased.clone();
        both.extend(antelope_registry(
            Some(now - chrono::Duration::hours(2)),
            now - chrono::Duration::hours(1),
        ));
        assert!(item_live(&both, Head::KIND, "antelope", now));

        // (d) An unreleased rewarder of the tail only leaves the head
        // (unrewarded) live.
        let tail_only = vec![ChallengeDef {
            slug: "tail_fixture",
            name: "Tail Fixture",
            description: "Rewards an antelope tail only.",
            reward: Some(super::super::challenges::ChallengeReward {
                head: Head::Rose,
                tail: Some(Tail::Antelope),
            }),
            set: None,
            base: super::super::challenges::ChallengeTierDef {
                name: "Base",
                setup: super::super::challenges::SoloSetup { board: "7x7" },
                check: super::super::challenges::ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::scheduled(None, future),
        }];
        assert!(item_live(&tail_only, Head::KIND, "antelope", now));
        assert!(!item_live(&tail_only, Tail::KIND, "antelope", now));

        // (e) Past release: the flip with no deploy.
        let past = antelope_registry(None, now - chrono::Duration::hours(1));
        assert!(item_live(&past, Head::KIND, "antelope", now));
    }

    #[test]
    fn visible_slug_defaults_unreleased_stored_slugs() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let future = now + chrono::Duration::hours(1);
        let unreleased = antelope_registry(None, future);
        assert_eq!(
            visible_slug(&unreleased, Head::KIND, "antelope", now),
            "default"
        );
        let released = antelope_registry(None, now - chrono::Duration::hours(1));
        assert_eq!(
            visible_slug(&released, Head::KIND, "antelope", now),
            "antelope"
        );
        // Empty declared passes through.
        assert_eq!(visible_slug(&unreleased, Head::KIND, "", now), "");
        // Unknown slugs pass through unchanged (renderers default unknowns).
        assert_eq!(
            visible_slug(&unreleased, Head::KIND, "not-a-slug", now),
            "not-a-slug"
        );
        // The default slug has no rewarder, so it stays itself.
        assert_eq!(
            visible_slug(&unreleased, Head::KIND, "default", now),
            "default"
        );
    }

    /// A moment registry rewarding `Head::Antelope` (no achievement or
    /// challenge fixture rewards it) with a runtime-constructible
    /// schedule — the moment twin of `antelope_registry`.
    fn antelope_moment_registry(
        teaser_at: Option<DateTime<Utc>>,
        release_at: DateTime<Utc>,
    ) -> Vec<super::super::moments::MomentDef> {
        use super::super::moments::{MomentCheck, MomentDef, MomentReward, MomentTierDef};
        vec![MomentDef {
            slug: "fixture_moment",
            name: "Fixture Moment",
            description: "Test-only moment fixture rewarding an antelope head.",
            reward: Some(MomentReward {
                head: Head::Antelope,
                tail: None,
            }),
            base: MomentTierDef {
                name: "Base",
                check: MomentCheck::GiantSlayer { min_advantage: 15 },
            },
            hard: None,
            release: Release::scheduled(teaser_at, release_at),
        }]
    }

    #[test]
    fn item_live_families_moment_rewarders() {
        // Pin the fixture assumption: no achievement rewards the antelope
        // head, so it starts unrewarded.
        assert!(super::super::achievements::for_item(Head::KIND, "antelope").is_none());

        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let future = now + chrono::Duration::hours(1);

        // (a) An unreleased MOMENT rewarder hides the item — no challenge
        // registry needed.
        let unreleased = antelope_moment_registry(None, future);
        assert!(!item_live_families(
            &[],
            &unreleased,
            &[],
            Head::KIND,
            "antelope",
            now
        ));

        // (b) A released moment rewarder keeps it visible.
        let released = antelope_moment_registry(None, now - chrono::Duration::hours(1));
        assert!(item_live_families(
            &[],
            &released,
            &[],
            Head::KIND,
            "antelope",
            now
        ));

        // (c) Mixed live + unreleased rewarders across FAMILIES: the live
        // challenge rewarder keeps the item visible despite the
        // unreleased moment one.
        let mixed_live_challenge = antelope_registry(
            Some(now - chrono::Duration::hours(2)),
            now - chrono::Duration::hours(1),
        );
        assert!(item_live_families(
            &mixed_live_challenge,
            &unreleased,
            &[],
            Head::KIND,
            "antelope",
            now
        ));

        // (d) Unreleased challenge + unreleased moment both rewarding it:
        // still hidden (no live rewarder in either family).
        let unreleased_challenge = antelope_registry(None, future);
        assert!(!item_live_families(
            &unreleased_challenge,
            &unreleased,
            &[],
            Head::KIND,
            "antelope",
            now
        ));
    }

    #[test]
    fn visible_slug_families_defaults_unreleased_stored_slugs() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let future = now + chrono::Duration::hours(1);
        let unreleased = antelope_moment_registry(None, future);
        assert_eq!(
            visible_slug_families(&[], &unreleased, &[], Head::KIND, "antelope", now),
            "default"
        );
        let released = antelope_moment_registry(None, now - chrono::Duration::hours(1));
        assert_eq!(
            visible_slug_families(&[], &released, &[], Head::KIND, "antelope", now),
            "antelope"
        );
        // Empty declared passes through; unknown slugs pass through.
        assert_eq!(
            visible_slug_families(&[], &unreleased, &[], Head::KIND, "", now),
            ""
        );
        assert_eq!(
            visible_slug_families(&[], &unreleased, &[], Head::KIND, "not-a-slug", now),
            "not-a-slug"
        );
    }

    /// A set registry rewarding `Head::Antelope` (no achievement,
    /// challenge, or moment fixture rewards it) with a
    /// runtime-constructible schedule — the set twin of
    /// `antelope_registry`.
    fn antelope_set_registry(
        teaser_at: Option<DateTime<Utc>>,
        release_at: DateTime<Utc>,
    ) -> Vec<super::super::sets::SetDef> {
        use super::super::sets::{SetDef, SetFamily, SetMember, SetReward};
        vec![SetDef {
            slug: "fixture_set",
            name: "Fixture Set",
            description: "Test-only set rewarding an antelope head.",
            members: Box::leak(
                vec![SetMember {
                    family: SetFamily::Challenge,
                    slug: "avoid_walls",
                }]
                .into_boxed_slice(),
            ),
            reward: SetReward {
                head: Head::Antelope,
                tail: None,
            },
            release: Release::scheduled(teaser_at, release_at),
            reveal_at: None,
        }]
    }

    #[test]
    fn item_live_set_rewarders() {
        // Pin the fixture assumption: no achievement, and neither of
        // the empty challenge/moment fixtures, reward the antelope head.
        assert!(super::super::achievements::for_item(Head::KIND, "antelope").is_none());

        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let future = now + chrono::Duration::hours(1);

        // (a) An unreleased SET rewarder hides the item — no challenge or
        // moment registry needed.
        let unreleased = antelope_set_registry(None, future);
        assert!(!item_live_families(
            &[],
            &[],
            &unreleased,
            Head::KIND,
            "antelope",
            now
        ));

        // (b) The public delegate reads the production set registry, so
        // an item rewarded only by an unreleased PRODUCTION set is
        // hidden: the starter-ladder head has no other rewarder.
        assert!(!item_live(
            crate::customizations::challenges::production_registry(),
            Head::KIND,
            "starter-ladder",
            now
        ));
        // ... and the same gate holds through visible_slug (a stored
        // slug scrubbed to default pre-release).
        assert_eq!(
            visible_slug(
                crate::customizations::challenges::production_registry(),
                Head::KIND,
                "starter-ladder",
                now
            ),
            "default"
        );

        // (c) A released set rewarder keeps the item visible.
        let released = antelope_set_registry(None, now - chrono::Duration::hours(1));
        assert!(item_live_families(
            &[],
            &[],
            &released,
            Head::KIND,
            "antelope",
            now
        ));
        assert_eq!(
            visible_slug_families(&[], &[], &released, Head::KIND, "antelope", now),
            "antelope"
        );

        // (d) A live challenge rewarder keeps the item visible despite
        // an unreleased set one.
        let live_challenge = antelope_registry(
            Some(now - chrono::Duration::hours(2)),
            now - chrono::Duration::hours(1),
        );
        assert!(item_live_families(
            &live_challenge,
            &[],
            &unreleased,
            Head::KIND,
            "antelope",
            now
        ));

        // (e) The tail half: a set tail rewarder gates the tail only.
        use super::super::sets::{SetDef, SetFamily, SetMember, SetReward};
        let tail_only = vec![SetDef {
            slug: "tail_fixture_set",
            name: "Tail Fixture Set",
            description: "Rewards an antelope tail only.",
            members: Box::leak(
                vec![SetMember {
                    family: SetFamily::Challenge,
                    slug: "avoid_walls",
                }]
                .into_boxed_slice(),
            ),
            reward: SetReward {
                head: Head::Rose,
                tail: Some(Tail::Antelope),
            },
            release: Release::scheduled(None, future),
            reveal_at: None,
        }];
        assert!(item_live_families(
            &[],
            &[],
            &tail_only,
            Head::KIND,
            "antelope",
            now
        ));
        assert!(!item_live_families(
            &[],
            &[],
            &tail_only,
            Tail::KIND,
            "antelope",
            now
        ));
    }

    #[test]
    fn const_schedule_round_trips() {
        // Season 1-shaped: teaser 2026-12-28T17:00:00Z, release
        // 2027-01-01T17:00:00Z. Compiling at all proves PRODUCTION entries
        // can carry schedules.
        const SCHEDULED: Release = Release::scheduled(Some(utc(1_798_477_200)), utc(1_798_822_800));
        let schedule = SCHEDULED.schedule().expect("scheduled");
        assert_eq!(
            schedule.release_at,
            DateTime::parse_from_rfc3339("2027-01-01T17:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            schedule.teaser_at,
            Some(
                DateTime::parse_from_rfc3339("2026-12-28T17:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );

        // Schedule::validate: a teaser after release is rejected;
        // teaser == release and no teaser are accepted.
        let release_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        let bad = Schedule {
            teaser_at: Some(release_at + chrono::Duration::seconds(1)),
            release_at,
        };
        assert!(bad.validate().is_err());
        assert_eq!(
            Schedule {
                teaser_at: Some(release_at),
                release_at,
            }
            .validate(),
            Ok(())
        );
        assert_eq!(
            Schedule {
                teaser_at: None,
                release_at,
            }
            .validate(),
            Ok(())
        );

        // Every achievement def's schedule validates, and all five are
        // Release::LIVE — the "existing five are unaffected" success
        // criterion.
        for achievement in Achievement::ALL {
            let release = achievement.def().release;
            assert_eq!(release, Release::LIVE);
            if let Some(schedule) = release.schedule() {
                assert_eq!(schedule.validate(), Ok(()));
            }
        }
    }
}
