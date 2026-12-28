//! Which engine proxy serves each snake (DEV-3550).
//!
//! A snake's owner picks its [`EngineRegion`]; we pick which of that region's
//! proxy backends carries its calls. Operators move snakes between backends
//! with SQL (weights, swaps and pins, see `docs/engine-proxy.md`). The choice
//! is made once per game, at the start, and saved on `game_battlesnakes`.

use std::collections::HashMap;
use std::str::FromStr;

use color_eyre::eyre::Context as _;
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::EngineProxyConfig;
use crate::models::battlesnake::EngineRegion;

/// One deployed engine proxy. Its URL comes from [`EngineProxyConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProxyBackend {
    CloudRunUsEast4,
    AwsUsEast1,
    CloudRunEuropeWest4,
    AwsEuCentral1,
}

impl ProxyBackend {
    pub const ALL: [Self; 4] = [
        Self::CloudRunUsEast4,
        Self::AwsUsEast1,
        Self::CloudRunEuropeWest4,
        Self::AwsEuCentral1,
    ];

    /// The name in the database and logs. It is also hash input: renaming a
    /// backend reshuffles its region's snakes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CloudRunUsEast4 => "cloud-run-us-east4",
            Self::AwsUsEast1 => "aws-us-east-1",
            Self::CloudRunEuropeWest4 => "cloud-run-europe-west4",
            Self::AwsEuCentral1 => "aws-eu-central-1",
        }
    }

    /// The region this backend serves.
    pub const fn region(self) -> EngineRegion {
        match self {
            Self::CloudRunUsEast4 | Self::AwsUsEast1 => EngineRegion::UsEast4,
            Self::CloudRunEuropeWest4 | Self::AwsEuCentral1 => EngineRegion::EuropeWest4,
        }
    }

    /// The region's Cloud Run backend, which always has a URL. `None` for
    /// us-west1, which is called directly.
    pub const fn cloud_run(region: EngineRegion) -> Option<Self> {
        match region {
            EngineRegion::UsWest1 => None,
            EngineRegion::UsEast4 => Some(Self::CloudRunUsEast4),
            EngineRegion::EuropeWest4 => Some(Self::CloudRunEuropeWest4),
        }
    }
}

impl FromStr for ProxyBackend {
    type Err = color_eyre::eyre::Report;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|backend| backend.as_str() == s)
            .ok_or_else(|| color_eyre::eyre::eyre!("Unknown engine proxy backend: {s}"))
    }
}

const HASH_BITS: u32 = 52;

/// The top 52 bits of SHA-256 over `"{name}:{battlesnake_id}"`. An `f64`
/// holds 52 bits plus the half added in [`pick_weighted`] exactly.
fn hash52(name: &str, battlesnake_id: Uuid) -> u64 {
    let digest = Sha256::digest(format!("{name}:{battlesnake_id}"));
    let high = digest
        .iter()
        .take(8)
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte));
    high >> (u64::BITS - HASH_BITS)
}

/// Pure weighted pick over any number of named candidates (weighted
/// rendezvous hashing). `None` if every weight is 0.
///
/// Each candidate scores `-ln(u) / weight` for its own uniform `u`, and the
/// lowest score wins. Raising one weight only lowers that candidate's score,
/// so snakes only ever move onto it. `swapped` turns `u` into `1 - u`: at two
/// equal weights that is the exact complement, and at any other weights every
/// candidate keeps its share.
fn pick_weighted<'a>(
    battlesnake_id: Uuid,
    candidates: &[(&'a str, u32)],
    swapped: bool,
) -> Option<&'a str> {
    let mut best: Option<(f64, &'a str)> = None;
    for &(name, weight) in candidates {
        if weight == 0 {
            continue;
        }
        let mut k = hash52(name, battlesnake_id);
        if swapped {
            k = (1 << HASH_BITS) - 1 - k;
        }
        // Never 0 or 1, so the logarithm is finite and nonzero.
        let u = (k as f64 + 0.5) / (1u64 << HASH_BITS) as f64;
        let score = -u.ln() / f64::from(weight);
        if best.is_none_or(|(lowest, _)| score < lowest) {
            best = Some((score, name));
        }
    }
    best.map(|(_, name)| name)
}

/// Weights, swaps and pins as loaded from Postgres.
#[derive(Debug, Default)]
pub struct ProxyRouting {
    weights: Vec<(ProxyBackend, u32)>,
    swapped: Vec<EngineRegion>,
    pins: HashMap<Uuid, ProxyBackend>,
}

impl ProxyRouting {
    /// Pure. `None` means call the snake directly.
    fn assign(
        &self,
        config: &EngineProxyConfig,
        battlesnake_id: Uuid,
        region: EngineRegion,
    ) -> Option<ProxyBackend> {
        config.token.as_ref()?;
        let cloud_run = ProxyBackend::cloud_run(region)?;

        // A pin for another region is stale: the owner moved the snake.
        let pinned = self
            .pins
            .get(&battlesnake_id)
            .copied()
            .filter(|backend| backend.region() == region);
        let chosen = pinned
            .or_else(|| self.pick(battlesnake_id, region))
            .unwrap_or(cloud_run);

        // Checked after the pick, so an unconfigured backend's share goes to
        // Cloud Run and no other snake moves.
        if config.url_for(chosen).is_some() {
            Some(chosen)
        } else {
            Some(cloud_run)
        }
    }

    fn pick(&self, battlesnake_id: Uuid, region: EngineRegion) -> Option<ProxyBackend> {
        let candidates: Vec<(&str, u32)> = ProxyBackend::ALL
            .into_iter()
            .filter(|backend| backend.region() == region)
            .filter_map(|backend| {
                let (_, weight) = self.weights.iter().find(|(b, _)| *b == backend)?;
                Some((backend.as_str(), *weight))
            })
            .collect();
        pick_weighted(battlesnake_id, &candidates, self.swapped.contains(&region))?
            .parse()
            .ok()
    }
}

/// Current backend for each snake. A snake that is called directly has no
/// entry. Reads Postgres every time, so SQL changes apply to the next call.
pub async fn current_backends(
    pool: &PgPool,
    config: &EngineProxyConfig,
    snakes: &[(Uuid, EngineRegion)],
) -> cja::Result<HashMap<Uuid, ProxyBackend>> {
    let proxied: Vec<Uuid> = snakes
        .iter()
        .filter(|(_, region)| ProxyBackend::cloud_run(*region).is_some())
        .map(|(id, _)| *id)
        .collect();
    if config.token.is_none() || proxied.is_empty() {
        return Ok(HashMap::new());
    }
    let routing = load_routing(pool, &proxied).await?;
    Ok(snakes
        .iter()
        .filter_map(|&(id, region)| Some((id, routing.assign(config, id, region)?)))
        .collect())
}

async fn load_routing(pool: &PgPool, battlesnake_ids: &[Uuid]) -> cja::Result<ProxyRouting> {
    let mut routing = ProxyRouting::default();

    let backends = sqlx::query!(
        "SELECT b.backend, b.weight, r.region, r.swapped
         FROM engine_proxy_backends b JOIN engine_proxy_regions r ON r.region = b.region"
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load engine proxy weights")?;
    for row in backends {
        let Ok(backend) = row.backend.parse::<ProxyBackend>() else {
            tracing::warn!(backend = %row.backend, "Unknown engine proxy backend in database, skipping");
            continue;
        };
        let region = backend.region();
        if region.as_str() != row.region {
            tracing::warn!(
                backend = %row.backend,
                region = %row.region,
                "Engine proxy backend is in the wrong region in database, skipping"
            );
            continue;
        }
        let weight = u32::try_from(row.weight).wrap_err("Invalid engine proxy weight")?;
        routing.weights.push((backend, weight));
        if row.swapped && !routing.swapped.contains(&region) {
            routing.swapped.push(region);
        }
    }

    let pins = sqlx::query!(
        "SELECT battlesnake_id, backend FROM engine_proxy_pins WHERE battlesnake_id = ANY($1)",
        battlesnake_ids
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load engine proxy pins")?;
    for row in pins {
        if let Ok(backend) = row.backend.parse() {
            routing.pins.insert(row.battlesnake_id, backend);
        } else {
            tracing::warn!(
                battlesnake_id = %row.battlesnake_id,
                backend = %row.backend,
                "Snake is pinned to an unknown engine proxy backend, ignoring the pin"
            );
        }
    }
    Ok(routing)
}

/// Backend for a resumed game, from the saved column.
pub fn resumed_backend(
    config: &EngineProxyConfig,
    saved: Option<&str>,
    current_region: EngineRegion,
) -> Option<ProxyBackend> {
    // NULL is either a direct call or a row from before the column, and we
    // can't tell which. Going by the current region is right for both unless
    // the owner moved the snake out of us-west1 mid-game; then the rest of
    // the game goes through Cloud Run, as it did before backends existed.
    let Some(saved) = saved else {
        return ProxyBackend::cloud_run(current_region);
    };
    let Ok(backend) = saved.parse::<ProxyBackend>() else {
        tracing::warn!(
            backend = saved,
            "Resumed game saved an unknown engine proxy backend, using Cloud Run"
        );
        return ProxyBackend::cloud_run(current_region);
    };
    if config.url_for(backend).is_none() {
        tracing::warn!(
            backend = saved,
            "Resumed game's engine proxy backend has no URL, using Cloud Run"
        );
        return ProxyBackend::cloud_run(backend.region());
    }
    Some(backend)
}

#[cfg(test)]
mod tests {
    use super::ProxyBackend::{AwsEuCentral1, AwsUsEast1, CloudRunEuropeWest4, CloudRunUsEast4};
    use super::*;
    use proptest::prelude::*;

    const EAST: EngineRegion = EngineRegion::UsEast4;
    const EUROPE: EngineRegion = EngineRegion::EuropeWest4;
    const WEST: EngineRegion = EngineRegion::UsWest1;
    const NAMES: [&str; 5] = ["alpha", "bravo", "charlie", "delta", "echo"];

    /// Every backend has a URL.
    fn configured() -> EngineProxyConfig {
        EngineProxyConfig {
            token: Some("test-token".to_string()),
            aws_us_east_1_url: Some("https://aws-east.example".to_string()),
            aws_eu_central_1_url: Some("https://aws-europe.example".to_string()),
            ..Default::default()
        }
    }

    /// Only the Cloud Run backends have a URL.
    fn cloud_run_only() -> EngineProxyConfig {
        EngineProxyConfig {
            token: Some("test-token".to_string()),
            ..Default::default()
        }
    }

    /// `aws` percent on AWS and the rest on Cloud Run, in both regions.
    fn split(aws: u32, swapped: bool) -> ProxyRouting {
        ProxyRouting {
            weights: vec![
                (CloudRunUsEast4, 100 - aws),
                (AwsUsEast1, aws),
                (CloudRunEuropeWest4, 100 - aws),
                (AwsEuCentral1, aws),
            ],
            swapped: if swapped { vec![EAST, EUROPE] } else { vec![] },
            pins: HashMap::new(),
        }
    }

    fn aws_backend(region: EngineRegion) -> ProxyBackend {
        if region == EAST {
            AwsUsEast1
        } else {
            AwsEuCentral1
        }
    }

    fn snake_id() -> impl Strategy<Value = Uuid> {
        any::<u128>().prop_map(Uuid::from_u128)
    }

    fn proxied_region() -> impl Strategy<Value = EngineRegion> {
        prop_oneof![Just(EAST), Just(EUROPE)]
    }

    proptest! {
        #[test]
        fn same_input_same_output(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
        ) {
            prop_assert_eq!(
                split(aws, swapped).assign(&configured(), id, region),
                split(aws, swapped).assign(&configured(), id, region)
            );
        }

        /// Raising one weight never moves a snake anywhere but onto it.
        #[test]
        fn raising_a_weight_only_moves_snakes_onto_it(
            id in snake_id(),
            weights in proptest::collection::vec(0u32..=100, 2..=5),
            raised in any::<proptest::sample::Index>(),
            by in 1u32..=100,
            swapped: bool,
        ) {
            let raised = raised.index(weights.len());
            let mut candidates: Vec<_> = NAMES.into_iter().zip(weights).collect();
            let before = pick_weighted(id, &candidates, swapped);
            candidates[raised].1 += by;
            let after = pick_weighted(id, &candidates, swapped);
            prop_assert!(
                after == before || after == Some(NAMES[raised]),
                "moved from {before:?} to {after:?}"
            );
        }

        #[test]
        fn zero_weight_is_never_picked(
            id in snake_id(),
            weights in proptest::collection::vec(0u32..=2, 2..=5),
            swapped: bool,
        ) {
            let candidates: Vec<_> = NAMES.into_iter().zip(weights).collect();
            match pick_weighted(id, &candidates, swapped) {
                Some(name) => prop_assert!(candidates.iter().any(|(n, w)| *n == name && *w > 0)),
                None => prop_assert!(candidates.iter().all(|(_, w)| *w == 0)),
            }
        }

        #[test]
        fn swapping_an_even_split_always_flips_the_backend(
            id in snake_id(), region in proxied_region(),
        ) {
            let normal = split(50, false).assign(&configured(), id, region);
            let swapped = split(50, true).assign(&configured(), id, region);
            prop_assert_ne!(normal, swapped);
            for backend in [normal, swapped] {
                prop_assert_eq!(backend.map(ProxyBackend::region), Some(region));
            }
        }

        #[test]
        fn a_pin_in_the_snakes_region_wins(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
            to_aws: bool,
        ) {
            let pin = if to_aws {
                aws_backend(region)
            } else {
                ProxyBackend::cloud_run(region).unwrap()
            };
            let mut routing = split(aws, swapped);
            routing.pins.insert(id, pin);
            prop_assert_eq!(routing.assign(&configured(), id, region), Some(pin));
        }

        #[test]
        fn a_pin_for_another_region_has_no_effect(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
        ) {
            let other = if region == EAST { EUROPE } else { EAST };
            let unpinned = split(aws, swapped).assign(&configured(), id, region);
            for pin in [aws_backend(other), ProxyBackend::cloud_run(other).unwrap()] {
                let mut routing = split(aws, swapped);
                routing.pins.insert(id, pin);
                prop_assert_eq!(routing.assign(&configured(), id, region), unpinned);
                prop_assert_eq!(routing.assign(&configured(), id, WEST), None);
            }
        }

        /// An unconfigured backend's snakes go to Cloud Run. With two
        /// backends that also means nobody else moved.
        #[test]
        fn an_unconfigured_backend_is_never_picked(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
            pinned: bool,
        ) {
            let mut routing = split(aws, swapped);
            if pinned {
                routing.pins.insert(id, aws_backend(region));
            }
            prop_assert_eq!(
                routing.assign(&cloud_run_only(), id, region),
                ProxyBackend::cloud_run(region)
            );
        }

        /// One region losing its AWS URL leaves the other region alone.
        #[test]
        fn an_unconfigured_backend_does_not_affect_the_other_region(
            id in snake_id(), aws in 0u32..=100, swapped: bool,
        ) {
            let east_only = EngineProxyConfig { aws_eu_central_1_url: None, ..configured() };
            let routing = split(aws, swapped);
            prop_assert_eq!(
                routing.assign(&east_only, id, EAST),
                routing.assign(&configured(), id, EAST)
            );
            prop_assert_eq!(
                routing.assign(&east_only, id, EUROPE),
                Some(CloudRunEuropeWest4)
            );
        }

        #[test]
        fn seeded_weights_always_give_cloud_run(
            id in snake_id(), region in proxied_region(), swapped: bool,
        ) {
            prop_assert_eq!(
                split(0, swapped).assign(&configured(), id, region),
                ProxyBackend::cloud_run(region)
            );
        }

        #[test]
        fn west_and_a_missing_token_are_always_direct(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
        ) {
            let routing = split(aws, swapped);
            prop_assert_eq!(routing.assign(&configured(), id, WEST), None);
            let no_token = EngineProxyConfig { token: None, ..configured() };
            prop_assert_eq!(routing.assign(&no_token, id, region), None);
        }
    }

    #[test]
    fn missing_or_zero_weights_use_cloud_run() {
        let id = Uuid::from_u128(1);
        let zeroed = ProxyRouting {
            weights: ProxyBackend::ALL.map(|b| (b, 0)).to_vec(),
            ..Default::default()
        };
        for routing in [ProxyRouting::default(), zeroed] {
            for region in [EAST, EUROPE] {
                assert_eq!(
                    routing.assign(&configured(), id, region),
                    ProxyBackend::cloud_run(region)
                );
            }
        }
    }

    /// Fixed ids, so this can't flake.
    #[test]
    fn observed_share_is_close_to_the_weight() {
        const SNAKES: u32 = 20_000;
        for region in [EAST, EUROPE] {
            for swapped in [false, true] {
                for aws in [1, 10, 50, 90] {
                    let routing = split(aws, swapped);
                    let on_aws = (0..SNAKES)
                        .filter(|i| {
                            let id = Uuid::from_u128(u128::from(*i));
                            routing.assign(&configured(), id, region) == Some(aws_backend(region))
                        })
                        .count();
                    let share = 100.0 * on_aws as f64 / f64::from(SNAKES);
                    assert!(
                        (share - f64::from(aws)).abs() < 1.5,
                        "{region:?} at {aws}% (swapped: {swapped}) got {share}%"
                    );
                }
            }
        }
    }

    /// Computed outside Rust from the definition of the hash. If this fails,
    /// deploying the change would reshuffle live snakes.
    #[test]
    fn hash_and_assignments_match_fixed_values() {
        const RUN: ProxyBackend = CloudRunUsEast4;
        const AWS: ProxyBackend = AwsUsEast1;
        for (id, run_hash, aws_hash, at_10, at_50, at_50_swapped, at_90) in [
            (
                1,
                1_600_192_996_582_280,
                2_865_402_633_502_422,
                RUN,
                AWS,
                RUN,
                AWS,
            ),
            (
                2,
                2_063_097_509_358_693,
                2_001_828_334_785_201,
                RUN,
                RUN,
                AWS,
                AWS,
            ),
            (
                5,
                705_146_161_902_122,
                2_110_515_299_305_991,
                RUN,
                AWS,
                RUN,
                AWS,
            ),
        ] {
            let id = Uuid::from_u128(id);
            assert_eq!(hash52(RUN.as_str(), id), run_hash, "{id}");
            assert_eq!(hash52(AWS.as_str(), id), aws_hash, "{id}");
            for (aws, swapped, expected) in [
                (10, false, at_10),
                (50, false, at_50),
                (50, true, at_50_swapped),
                (90, false, at_90),
            ] {
                assert_eq!(
                    split(aws, swapped).assign(&configured(), id, EAST),
                    Some(expected),
                    "{id} at {aws}% (swapped: {swapped})"
                );
            }
        }
    }

    #[test]
    fn names_round_trip_and_unknown_names_are_rejected() {
        for backend in ProxyBackend::ALL {
            assert_eq!(backend.as_str().parse::<ProxyBackend>().unwrap(), backend);
        }
        assert!("aws-us-east-2".parse::<ProxyBackend>().is_err());
    }

    #[test]
    fn resumed_games_keep_the_saved_backend() {
        let (all, run_only) = (configured(), cloud_run_only());
        for (config, saved, region, expected) in [
            // Saved and still configured, even if the snake has moved.
            (&all, Some("aws-us-east-1"), EAST, Some(AwsUsEast1)),
            (&all, Some("aws-us-east-1"), EUROPE, Some(AwsUsEast1)),
            (&all, Some("aws-us-east-1"), WEST, Some(AwsUsEast1)),
            // Saved but its URL is gone: Cloud Run in the backend's region.
            (
                &run_only,
                Some("aws-us-east-1"),
                EAST,
                Some(CloudRunUsEast4),
            ),
            (
                &run_only,
                Some("aws-us-east-1"),
                EUROPE,
                Some(CloudRunUsEast4),
            ),
            // Unknown name or NULL: go by the snake's region.
            (&all, Some("gcp-moon-1"), EUROPE, Some(CloudRunEuropeWest4)),
            (&all, Some("gcp-moon-1"), WEST, None),
            (&all, None, EAST, Some(CloudRunUsEast4)),
            (&all, None, WEST, None),
        ] {
            assert_eq!(
                resumed_backend(config, saved, region),
                expected,
                "{saved:?} in {region:?}"
            );
        }
    }

    async fn insert_snake(pool: &PgPool) -> Uuid {
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username) VALUES ('proxy-backend-owner') RETURNING user_id",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query_scalar(
            "INSERT INTO battlesnakes (user_id, name, url)
             VALUES ($1, 'pinned', 'https://snake.example') RETURNING battlesnake_id",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn execute(pool: &PgPool, sql: &'static str) {
        sqlx::raw_sql(sql).execute(pool).await.unwrap();
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn fresh_database_keeps_everyone_on_cloud_run(pool: PgPool) {
        let snakes: Vec<_> = (0..60u128)
            .map(|i| (Uuid::from_u128(i), EngineRegion::ALL[i as usize % 3]))
            .collect();
        let backends = current_backends(&pool, &configured(), &snakes)
            .await
            .unwrap();
        for (id, region) in &snakes {
            assert_eq!(
                backends.get(id).copied(),
                ProxyBackend::cloud_run(*region),
                "{region:?}"
            );
        }
        assert_eq!(backends.len(), 40, "us-west1 snakes have no entry");
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn fresh_database_has_the_seeded_backends(pool: PgPool) {
        // The collation keeps the order the same on every Postgres.
        let rows: Vec<(String, String, i32)> = sqlx::query_as(
            r#"SELECT backend, region, weight FROM engine_proxy_backends
               ORDER BY backend COLLATE "C""#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let expected = [
            ("aws-eu-central-1", "europe-west4", 0),
            ("aws-us-east-1", "us-east4", 0),
            ("cloud-run-europe-west4", "europe-west4", 100),
            ("cloud-run-us-east4", "us-east4", 100),
        ]
        .map(|(backend, region, weight)| (backend.to_string(), region.to_string(), weight));
        assert_eq!(rows, expected);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn sql_changes_apply_to_the_next_call(pool: PgPool) {
        let config = configured();
        let pinned = insert_snake(&pool).await;
        // At 50/50 id 1 is on AWS and id 2 on Cloud Run (see the fixed values).
        let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let snakes = [(pinned, EAST), (one, EAST), (two, EAST)];
        let assigned = async || {
            let backends = current_backends(&pool, &config, &snakes).await.unwrap();
            [pinned, one, two].map(|id| backends[&id])
        };

        sqlx::query("INSERT INTO engine_proxy_pins (battlesnake_id, backend) VALUES ($1, $2)")
            .bind(pinned)
            .bind(AwsUsEast1.as_str())
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            assigned().await,
            [AwsUsEast1, CloudRunUsEast4, CloudRunUsEast4]
        );

        execute(
            &pool,
            "UPDATE engine_proxy_backends SET weight = 50 WHERE region = 'us-east4'",
        )
        .await;
        assert_eq!(assigned().await, [AwsUsEast1, AwsUsEast1, CloudRunUsEast4]);

        execute(
            &pool,
            "UPDATE engine_proxy_regions SET swapped = NOT swapped WHERE region = 'us-east4'",
        )
        .await;
        assert_eq!(assigned().await, [AwsUsEast1, CloudRunUsEast4, AwsUsEast1]);

        // Without a token nothing is proxied, whatever the tables say.
        let no_token = EngineProxyConfig {
            token: None,
            ..config.clone()
        };
        let direct = current_backends(&pool, &no_token, &snakes).await.unwrap();
        assert!(direct.is_empty());
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn unusable_backend_rows_are_skipped(pool: PgPool) {
        let snake = insert_snake(&pool).await;
        // A name this binary doesn't know, with a snake pinned to it.
        execute(
            &pool,
            "INSERT INTO engine_proxy_backends (backend, region, weight)
                 VALUES ('gcp-moon-1', 'us-east4', 100)",
        )
        .await;
        sqlx::query("INSERT INTO engine_proxy_pins (battlesnake_id, backend) VALUES ($1, $2)")
            .bind(snake)
            .bind("gcp-moon-1")
            .execute(&pool)
            .await
            .unwrap();

        let mut snakes = vec![(snake, EAST)];
        snakes.extend((0..50).map(|i| (Uuid::from_u128(i), EAST)));
        let backends = current_backends(&pool, &configured(), &snakes)
            .await
            .unwrap();
        assert_eq!(backends.len(), 51);
        assert!(backends.values().all(|b| *b == CloudRunUsEast4));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_backend_filed_under_the_wrong_region_is_skipped(pool: PgPool) {
        let config = configured();
        let (east, europe) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let snakes = [(east, EAST), (europe, EUROPE)];
        let assigned = async || {
            let backends = current_backends(&pool, &config, &snakes).await.unwrap();
            [east, europe].map(|id| backends[&id])
        };

        // Filed correctly, it has all of Europe's weight.
        execute(
            &pool,
            "UPDATE engine_proxy_backends SET weight = 100 - weight
                 WHERE region = 'europe-west4'",
        )
        .await;
        assert_eq!(assigned().await, [CloudRunUsEast4, AwsEuCentral1]);

        // Misfiled, its weight counts in neither region.
        execute(
            &pool,
            "UPDATE engine_proxy_backends SET region = 'us-east4'
                 WHERE backend = 'aws-eu-central-1'",
        )
        .await;
        assert_eq!(assigned().await, [CloudRunUsEast4, CloudRunEuropeWest4]);
    }
}
