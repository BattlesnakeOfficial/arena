//! Season 1 release instants (DEV-2742). Drops are Fridays 12:00 ET
//! (17:00Z); each teaser opens the Monday 17:00Z before it. Shared by
//! the challenge, moment, and set registries — one home because three
//! families reference the same instants (Jan 1 feeds four challenges
//! plus the starter set; Feb 5 feeds Double Kill plus the season set).

use super::release;
use chrono::{DateTime, Utc};

pub(crate) const TEASER_DEC_28: DateTime<Utc> = release::utc(1_798_477_200); // 2026-12-28T17:00Z
pub(crate) const RELEASE_JAN_01: DateTime<Utc> = release::utc(1_798_822_800); // 2027-01-01T17:00Z
pub(crate) const TEASER_JAN_04: DateTime<Utc> = release::utc(1_799_082_000); // 2027-01-04T17:00Z
pub(crate) const RELEASE_JAN_08: DateTime<Utc> = release::utc(1_799_427_600); // 2027-01-08T17:00Z
pub(crate) const TEASER_JAN_11: DateTime<Utc> = release::utc(1_799_686_800); // 2027-01-11T17:00Z
pub(crate) const RELEASE_JAN_15: DateTime<Utc> = release::utc(1_800_032_400); // 2027-01-15T17:00Z
pub(crate) const TEASER_JAN_18: DateTime<Utc> = release::utc(1_800_291_600); // 2027-01-18T17:00Z
pub(crate) const RELEASE_JAN_22: DateTime<Utc> = release::utc(1_800_637_200); // 2027-01-22T17:00Z
pub(crate) const TEASER_JAN_25: DateTime<Utc> = release::utc(1_800_896_400); // 2027-01-25T17:00Z
pub(crate) const RELEASE_JAN_29: DateTime<Utc> = release::utc(1_801_242_000); // 2027-01-29T17:00Z
pub(crate) const TEASER_FEB_01: DateTime<Utc> = release::utc(1_801_501_200); // 2027-02-01T17:00Z
pub(crate) const RELEASE_FEB_05: DateTime<Utc> = release::utc(1_801_846_800); // 2027-02-05T17:00Z

/// The pairs, in drop order: `(teaser, release)`.
pub(crate) const PAIRS: &[(DateTime<Utc>, DateTime<Utc>)] = &[
    (TEASER_DEC_28, RELEASE_JAN_01),
    (TEASER_JAN_04, RELEASE_JAN_08),
    (TEASER_JAN_11, RELEASE_JAN_15),
    (TEASER_JAN_18, RELEASE_JAN_22),
    (TEASER_JAN_25, RELEASE_JAN_29),
    (TEASER_FEB_01, RELEASE_FEB_05),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::customizations::release::Release;
    use chrono::TimeZone as _;

    /// Every const equals its RFC 3339 string (a wrong epoch fails
    /// loudly), every teaser precedes its release, and every release is
    /// a Friday at 17:00 UTC.
    #[test]
    fn season1_instants_round_trip() {
        let expected = [
            ("2026-12-28T17:00:00Z", TEASER_DEC_28),
            ("2027-01-01T17:00:00Z", RELEASE_JAN_01),
            ("2027-01-04T17:00:00Z", TEASER_JAN_04),
            ("2027-01-08T17:00:00Z", RELEASE_JAN_08),
            ("2027-01-11T17:00:00Z", TEASER_JAN_11),
            ("2027-01-15T17:00:00Z", RELEASE_JAN_15),
            ("2027-01-18T17:00:00Z", TEASER_JAN_18),
            ("2027-01-22T17:00:00Z", RELEASE_JAN_22),
            ("2027-01-25T17:00:00Z", TEASER_JAN_25),
            ("2027-01-29T17:00:00Z", RELEASE_JAN_29),
            ("2027-02-01T17:00:00Z", TEASER_FEB_01),
            ("2027-02-05T17:00:00Z", RELEASE_FEB_05),
        ];
        for (string, instant) in expected {
            assert_eq!(
                instant,
                DateTime::parse_from_rfc3339(string)
                    .unwrap()
                    .with_timezone(&Utc),
                "{string}"
            );
        }
        // Chronological, one week apart, six pairs.
        assert_eq!(PAIRS.len(), 6);
        for (index, &(teaser, release)) in PAIRS.iter().enumerate() {
            assert!(teaser < release, "pair {index}: teaser after release");
            assert_eq!(
                (release - teaser).num_days(),
                4,
                "pair {index}: teaser is not the Monday before"
            );
        }
        for index in 1..PAIRS.len() {
            assert!(
                PAIRS[index].0 > PAIRS[index - 1].0,
                "pair {index} is out of order"
            );
        }
        // Every release is a Friday at 17:00 UTC; every teaser a Monday.
        for &(teaser, release) in PAIRS {
            assert_eq!(release.format("%A").to_string(), "Friday");
            assert_eq!(release.format("%H:%M").to_string(), "17:00");
            assert_eq!(teaser.format("%A").to_string(), "Monday");
            assert_eq!(teaser.format("%H:%M").to_string(), "17:00");
        }
        // The consts slot into Release::scheduled with the ordering the
        // const fn asserts at compile time; pin the first pair's values.
        const FIRST: Release = Release::scheduled(Some(TEASER_DEC_28), RELEASE_JAN_01);
        assert_eq!(
            FIRST.schedule().and_then(|s| s.teaser_at),
            Some(Utc.with_ymd_and_hms(2026, 12, 28, 17, 0, 0).unwrap())
        );
        assert_eq!(
            FIRST.schedule().map(|s| s.release_at),
            Some(Utc.with_ymd_and_hms(2027, 1, 1, 17, 0, 0).unwrap())
        );
    }
}
