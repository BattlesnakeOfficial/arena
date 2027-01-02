//! Which engine proxy serves each snake (DEV-3550).
//!
//! A snake's owner picks its [`EngineRegion`]; we pick which of that region's
//! proxy backends carries its calls. Operators move snakes between backends
//! with SQL (weights, swaps and pins, see `docs/engine-proxy.md`). The choice
//! is made once per game, at the start, and saved on `game_battlesnakes`.
//!
//! A pin can have an end time (DEV-3656). While it holds a snake on Cloud Run
//! that would otherwise be on AWS, it is *ending*: the owner is told and can
//! move the snake to AWS and back. [`ProxyRouting::ending_target`] decides.

use std::collections::HashMap;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use color_eyre::eyre::Context as _;
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::EngineProxyConfig;
use crate::models::battlesnake::{Battlesnake, EngineRegion};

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

    /// Exhaustive on purpose: a new backend has to say which side it is on.
    pub const fn is_aws(self) -> bool {
        match self {
            Self::AwsUsEast1 | Self::AwsEuCentral1 => true,
            Self::CloudRunUsEast4 | Self::CloudRunEuropeWest4 => false,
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

/// Saved in `game_battlesnakes.engine_proxy_backend` for a snake that this
/// game calls without a proxy.
pub const DIRECT: &str = "direct";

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

/// A pin that hasn't ended. Ended pins are never loaded.
#[derive(Debug, Clone, Copy)]
struct Pin {
    backend: ProxyBackend,
    ends_at: Option<DateTime<Utc>>,
    /// The owner moved the snake to AWS before the pin ends.
    on_aws: bool,
}

/// A snake we keep on Cloud Run until `ends_at` because it has trouble with
/// calls from AWS. Its owner sees a banner and gets an email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovingSnake {
    pub battlesnake_id: Uuid,
    pub name: String,
    pub ends_at: DateTime<Utc>,
    /// The owner already moved it to AWS and can move it back.
    pub on_aws: bool,
}

/// A live snake with a pin that has a future end time, before the backend
/// checks of [`ProxyRouting::moving`].
pub(crate) struct PinnedSnake {
    pub(crate) battlesnake_id: Uuid,
    pub(crate) name: String,
    pub(crate) engine_region: EngineRegion,
    pub(crate) backend: String,
    pub(crate) ends_at: DateTime<Utc>,
    pub(crate) owner_on_aws: bool,
}

/// Weights, swaps and pins as loaded from Postgres.
#[derive(Debug, Default)]
pub struct ProxyRouting {
    weights: Vec<(ProxyBackend, u32)>,
    swapped: Vec<EngineRegion>,
    pins: HashMap<Uuid, Pin>,
}

impl ProxyRouting {
    /// Pure. `None` means call the snake directly.
    fn assign(
        &self,
        config: &EngineProxyConfig,
        battlesnake_id: Uuid,
        region: EngineRegion,
    ) -> Option<ProxyBackend> {
        let unpinned = self.unpinned(config, battlesnake_id, region)?;
        // A pin for another region is stale: the owner moved the snake.
        let Some(pin) = self
            .pins
            .get(&battlesnake_id)
            .filter(|pin| pin.backend.region() == region)
        else {
            return Some(unpinned);
        };
        if pin.on_aws
            && let Some(target) = self.ending_target(config, battlesnake_id, region, pin)
        {
            return Some(target);
        }
        with_url(config, pin.backend)
    }

    /// Where the snake's calls go without a pin: the weights, then Cloud Run
    /// if the chosen backend has no URL. `None` means a direct call.
    fn unpinned(
        &self,
        config: &EngineProxyConfig,
        battlesnake_id: Uuid,
        region: EngineRegion,
    ) -> Option<ProxyBackend> {
        config.token.as_ref()?;
        let cloud_run = ProxyBackend::cloud_run(region)?;
        // Checked after the pick, so an unconfigured backend's share goes to
        // Cloud Run and no other snake moves.
        with_url(
            config,
            self.pick(battlesnake_id, region).unwrap_or(cloud_run),
        )
    }

    /// Where the snake goes when `pin` ends, if the pin is ending: it has an
    /// end time, holds the snake on its region's Cloud Run, and the snake
    /// would otherwise be on AWS. Ended pins are never loaded, and callers
    /// that know the snake also check that it isn't retired or deleted.
    fn ending_target(
        &self,
        config: &EngineProxyConfig,
        battlesnake_id: Uuid,
        region: EngineRegion,
        pin: &Pin,
    ) -> Option<ProxyBackend> {
        pin.ends_at?;
        if Some(pin.backend) != ProxyBackend::cloud_run(region) {
            return None;
        }
        self.unpinned(config, battlesnake_id, region)
            .filter(|backend| backend.is_aws())
    }

    /// The snakes among `rows` whose pin is ending, in the same order.
    pub(crate) fn moving(
        &self,
        config: &EngineProxyConfig,
        rows: Vec<PinnedSnake>,
    ) -> Vec<MovingSnake> {
        rows.into_iter()
            .filter_map(|row| {
                let pin = Pin {
                    backend: row.backend.parse().ok()?,
                    ends_at: Some(row.ends_at),
                    on_aws: row.owner_on_aws,
                };
                self.ending_target(config, row.battlesnake_id, row.engine_region, &pin)?;
                Some(MovingSnake {
                    battlesnake_id: row.battlesnake_id,
                    name: row.name,
                    ends_at: row.ends_at,
                    on_aws: row.owner_on_aws,
                })
            })
            .collect()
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

/// The backend, or its region's Cloud Run one if it has no URL.
fn with_url(config: &EngineProxyConfig, backend: ProxyBackend) -> Option<ProxyBackend> {
    if config.url_for(backend).is_some() {
        Some(backend)
    } else {
        ProxyBackend::cloud_run(backend.region())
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

/// Backend for an owner's test run. A snake with an ending pin is tested
/// without it, so the owner can check a fix before the pin ends. A retired
/// snake's pin isn't ending, so its test run uses the pin, also if the owner
/// switched the snake to AWS before retiring it.
pub async fn test_run_backend(
    pool: &PgPool,
    config: &EngineProxyConfig,
    snake: &Battlesnake,
) -> cja::Result<Option<ProxyBackend>> {
    test_run_backend_in(pool, config, snake, snake.engine_region).await
}

/// [`test_run_backend`], as if the snake were in `region`. A pin for another
/// region has no effect.
pub async fn test_run_backend_in(
    pool: &PgPool,
    config: &EngineProxyConfig,
    snake: &Battlesnake,
    region: EngineRegion,
) -> cja::Result<Option<ProxyBackend>> {
    let id = snake.battlesnake_id;
    if config.token.is_none() || ProxyBackend::cloud_run(region).is_none() {
        return Ok(None);
    }
    let mut routing = load_routing(pool, &[id]).await?;
    // Only in this copy: `assign` follows the switch only if the pin is ending.
    if let Some(pin) = routing.pins.get_mut(&id) {
        pin.on_aws = snake.retired_at.is_none();
    }
    Ok(routing.assign(config, id, region))
}

/// This owner's moving snakes, by name.
pub async fn moving_snakes(
    pool: &PgPool,
    config: &EngineProxyConfig,
    owner_id: Uuid,
) -> cja::Result<Vec<MovingSnake>> {
    let rows = sqlx::query_as!(
        PinnedSnake,
        r#"SELECT s.battlesnake_id, s.name, s.engine_region AS "engine_region: EngineRegion",
                  p.backend, p.ends_at AS "ends_at!", p.owner_on_aws
           FROM battlesnakes s JOIN engine_proxy_pins p ON p.battlesnake_id = s.battlesnake_id
           WHERE s.user_id = $1 AND s.deleted_at IS NULL AND s.retired_at IS NULL AND p.ends_at > now()
           ORDER BY s.name, s.battlesnake_id"#,
        owner_id
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load the owner's pinned snakes")?;
    // Nearly every page view ends here, after one query.
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    Ok(load_weights(pool).await?.moving(config, rows))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// `backend` is where new games go now. `changed` is false if the snake
    /// was already there.
    Switched {
        name: String,
        backend: ProxyBackend,
        changed: bool,
    },
    /// The owner's snake, but it has no ending pin (or no longer has one).
    NotEnding { name: String },
    /// No such snake, or it isn't this user's.
    NotFound,
}

/// The owner moves a snake with an ending pin to AWS, or back to the pin.
/// Never changes the end time.
pub async fn switch_snake(
    pool: &PgPool,
    config: &EngineProxyConfig,
    battlesnake_id: Uuid,
    owner_id: Uuid,
    to_aws: bool,
) -> cja::Result<SwitchOutcome> {
    let mut tx = pool.begin().await.wrap_err("Failed to start switch")?;
    // The lock keeps the snake from being retired or changing region meanwhile.
    let Some(snake) = sqlx::query!(
        r#"SELECT name, engine_region AS "engine_region: EngineRegion", retired_at
           FROM battlesnakes
           WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL
           FOR SHARE"#,
        battlesnake_id,
        owner_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to load the snake to switch")?
    else {
        return Ok(SwitchOutcome::NotFound);
    };
    let name = snake.name;

    let pin = sqlx::query!(
        "SELECT backend, ends_at, owner_on_aws FROM engine_proxy_pins
         WHERE battlesnake_id = $1 AND ends_at > now()
         FOR UPDATE",
        battlesnake_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to load the pin to switch")?;
    let pin = pin.filter(|_| snake.retired_at.is_none()).and_then(|row| {
        Some(Pin {
            backend: row.backend.parse().ok()?,
            ends_at: row.ends_at,
            on_aws: row.owner_on_aws,
        })
    });
    let Some(pin) = pin else {
        return Ok(SwitchOutcome::NotEnding { name });
    };
    let Some(target) = load_weights(&mut *tx).await?.ending_target(
        config,
        battlesnake_id,
        snake.engine_region,
        &pin,
    ) else {
        return Ok(SwitchOutcome::NotEnding { name });
    };

    let backend = if to_aws { target } else { pin.backend };
    if pin.on_aws == to_aws {
        return Ok(SwitchOutcome::Switched {
            name,
            backend,
            changed: false,
        });
    }
    // now() is the start of the transaction. The end may have passed while
    // this waited for a lock.
    let updated = sqlx::query!(
        "UPDATE engine_proxy_pins SET owner_on_aws = $2
         WHERE battlesnake_id = $1 AND ends_at > clock_timestamp()",
        battlesnake_id,
        to_aws
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to switch the snake")?
    .rows_affected();
    if updated == 0 {
        return Ok(SwitchOutcome::NotEnding { name });
    }
    tx.commit().await.wrap_err("Failed to commit switch")?;

    tracing::info!(
        battlesnake_id = %battlesnake_id,
        direction = if to_aws { "to_aws" } else { "to_google_cloud" },
        backend = backend.as_str(),
        "Owner switched snake's engine proxy"
    );
    Ok(SwitchOutcome::Switched {
        name,
        backend,
        changed: true,
    })
}

/// Weights and swaps, without any pins.
pub(crate) async fn load_weights<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
) -> cja::Result<ProxyRouting> {
    let mut routing = ProxyRouting::default();

    let backends = sqlx::query!(
        "SELECT b.backend, b.weight, r.region, r.swapped
         FROM engine_proxy_backends b JOIN engine_proxy_regions r ON r.region = b.region"
    )
    .fetch_all(executor)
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
    Ok(routing)
}

/// Two queries. A game start makes them once for all its snakes.
async fn load_routing(pool: &PgPool, battlesnake_ids: &[Uuid]) -> cja::Result<ProxyRouting> {
    let mut routing = load_weights(pool).await?;

    let pins = sqlx::query!(
        "SELECT battlesnake_id, backend, ends_at, owner_on_aws FROM engine_proxy_pins
         WHERE battlesnake_id = ANY($1) AND (ends_at IS NULL OR ends_at > now())",
        battlesnake_ids
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to load engine proxy pins")?;
    for row in pins {
        if let Ok(backend) = row.backend.parse() {
            let pin = Pin {
                backend,
                ends_at: row.ends_at,
                on_aws: row.owner_on_aws,
            };
            routing.pins.insert(row.battlesnake_id, pin);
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
    // A direct game stays direct, wherever the snake is now.
    if saved == Some(DIRECT) {
        return None;
    }
    // NULL is a row from before `direct` was saved (DEV-3693): either a direct
    // call or a row from before the column, and we can't tell which. Going by
    // the current region is right for both unless the owner moved the snake
    // out of us-west1 mid-game; then the rest of the game goes through Cloud
    // Run, as it did before backends existed.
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

    /// A pin without an end time.
    fn permanent(backend: ProxyBackend) -> Pin {
        Pin {
            backend,
            ends_at: None,
            on_aws: false,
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
            routing.pins.insert(id, permanent(pin));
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
                routing.pins.insert(id, permanent(pin));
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
                routing.pins.insert(id, permanent(aws_backend(region)));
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

        /// A leftover switch on a pin that never ends does nothing.
        #[test]
        fn the_switch_does_nothing_without_an_end_time(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
            to_aws: bool,
        ) {
            let backend = if to_aws {
                aws_backend(region)
            } else {
                ProxyBackend::cloud_run(region).unwrap()
            };
            for on_aws in [false, true] {
                let mut routing = split(aws, swapped);
                routing.pins.insert(id, Pin { on_aws, ..permanent(backend) });
                prop_assert_eq!(routing.assign(&configured(), id, region), Some(backend));
            }
        }

        #[test]
        fn a_pin_is_ending_only_if_it_keeps_the_snake_off_aws(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
            backend in proptest::sample::select(ProxyBackend::ALL.to_vec()),
            has_end: bool, on_aws: bool, has_aws_url: bool,
        ) {
            let config = if has_aws_url { configured() } else { cloud_run_only() };
            let routing = split(aws, swapped);
            let pin = Pin { backend, ends_at: has_end.then(Utc::now), on_aws };
            let unpinned = routing.unpinned(&config, id, region);
            let ending = has_end
                && ProxyBackend::cloud_run(region) == Some(backend)
                && unpinned == Some(aws_backend(region));
            prop_assert_eq!(
                routing.ending_target(&config, id, region, &pin),
                ending.then(|| aws_backend(region))
            );
        }

        #[test]
        fn a_switched_snake_goes_where_it_would_without_its_pin(
            id in snake_id(), region in proxied_region(), aws in 0u32..=100, swapped: bool,
        ) {
            let mut routing = split(aws, swapped);
            let unpinned = routing.assign(&configured(), id, region);
            let pin = Pin {
                backend: ProxyBackend::cloud_run(region).unwrap(),
                ends_at: Some(Utc::now()),
                on_aws: true,
            };
            routing.pins.insert(id, pin);
            prop_assert_eq!(routing.assign(&configured(), id, region), unpinned);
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
            // Saved as direct: direct wherever the snake is now.
            (&all, Some("direct"), WEST, None),
            (&all, Some("direct"), EAST, None),
            (&all, Some("direct"), EUROPE, None),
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

    // --- DEV-3656: pins that end ---

    const WEEK: Option<f64> = Some(7.0 * 24.0 * 3600.0);
    const ENDED: Option<f64> = Some(-1.0);
    const EAST_ON_AWS: &str =
        "UPDATE engine_proxy_backends SET weight = CASE WHEN backend LIKE 'aws-%' THEN 100 ELSE 0 END
         WHERE region = 'us-east4'";
    const EAST_ON_CLOUD_RUN: &str =
        "UPDATE engine_proxy_backends SET weight = CASE WHEN backend LIKE 'aws-%' THEN 0 ELSE 100 END
         WHERE region = 'us-east4'";

    async fn add_owner(pool: &PgPool, username: &str) -> Uuid {
        sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING user_id")
            .bind(username)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn add_snake(pool: &PgPool, owner: Uuid, name: &str, region: EngineRegion) -> Uuid {
        add_snake_with_id(pool, Uuid::new_v4(), owner, name, region).await
    }

    async fn add_snake_with_id(
        pool: &PgPool,
        id: Uuid,
        owner: Uuid,
        name: &str,
        region: EngineRegion,
    ) -> Uuid {
        sqlx::query(
            "INSERT INTO battlesnakes (battlesnake_id, user_id, name, url, engine_region)
             VALUES ($1, $2, $3, 'https://snake.example', $4)",
        )
        .bind(id)
        .bind(owner)
        .bind(name)
        .bind(region.as_str())
        .execute(pool)
        .await
        .unwrap();
        id
    }

    /// Pin a snake afresh. `ends_in` is in seconds from now; `None` never ends.
    async fn pin(pool: &PgPool, snake: Uuid, backend: ProxyBackend, ends_in: Option<f64>) {
        sqlx::query(
            "INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
             VALUES ($1, $2, date_trunc('second', now()) + make_interval(secs => $3))
             ON CONFLICT (battlesnake_id) DO UPDATE
             SET backend = EXCLUDED.backend, ends_at = EXCLUDED.ends_at, owner_on_aws = false",
        )
        .bind(snake)
        .bind(backend.as_str())
        .bind(ends_in)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn ends_at(pool: &PgPool, snake: Uuid) -> Option<DateTime<Utc>> {
        sqlx::query_scalar("SELECT ends_at FROM engine_proxy_pins WHERE battlesnake_id = $1")
            .bind(snake)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The whole pin row, to check that nothing in it changed.
    async fn pin_row(pool: &PgPool, snake: Uuid) -> Option<String> {
        sqlx::query_scalar(
            "SELECT to_jsonb(p)::text FROM engine_proxy_pins p WHERE battlesnake_id = $1",
        )
        .bind(snake)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    async fn retire(pool: &PgPool, snake: Uuid) {
        sqlx::query("UPDATE battlesnakes SET retired_at = now() WHERE battlesnake_id = $1")
            .bind(snake)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The backend of an east snake's next game or health probe.
    async fn next_call(pool: &PgPool, snake: Uuid) -> ProxyBackend {
        current_backends(pool, &configured(), &[(snake, EAST)])
            .await
            .unwrap()[&snake]
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_pin_applies_until_it_ends(pool: PgPool) {
        let owner = add_owner(&pool, "pin-owner").await;
        let snake = add_snake(&pool, owner, "pinned", EAST).await;
        execute(&pool, EAST_ON_AWS).await;
        assert_eq!(next_call(&pool, snake).await, AwsUsEast1);
        for (ends_in, expected) in [
            (None, CloudRunUsEast4),
            (WEEK, CloudRunUsEast4),
            (ENDED, AwsUsEast1),
        ] {
            pin(&pool, snake, CloudRunUsEast4, ends_in).await;
            assert_eq!(next_call(&pool, snake).await, expected, "{ends_in:?}");
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn moving_snakes_are_the_ones_with_an_ending_pin(pool: PgPool) {
        let config = configured();
        let owner = add_owner(&pool, "moving-owner").await;
        let other = add_owner(&pool, "moving-other").await;
        execute(&pool, EAST_ON_AWS).await;

        let ending = add_snake(&pool, owner, "ending", EAST).await;
        pin(&pool, ending, CloudRunUsEast4, WEEK).await;
        for (name, region, backend, ends_in) in [
            ("never ends", EAST, CloudRunUsEast4, None),
            ("ended", EAST, CloudRunUsEast4, ENDED),
            ("on aws", EAST, AwsUsEast1, WEEK),
            ("other region", EAST, CloudRunEuropeWest4, WEEK),
            ("called directly", WEST, CloudRunUsEast4, WEEK),
        ] {
            let snake = add_snake(&pool, owner, name, region).await;
            pin(&pool, snake, backend, ends_in).await;
        }
        let retired = add_snake(&pool, owner, "retired", EAST).await;
        pin(&pool, retired, CloudRunUsEast4, WEEK).await;
        retire(&pool, retired).await;
        let deleted = add_snake(&pool, owner, "deleted", EAST).await;
        pin(&pool, deleted, CloudRunUsEast4, WEEK).await;
        sqlx::query("UPDATE battlesnakes SET deleted_at = now() WHERE battlesnake_id = $1")
            .bind(deleted)
            .execute(&pool)
            .await
            .unwrap();
        let foreign = add_snake(&pool, other, "foreign", EAST).await;
        pin(&pool, foreign, CloudRunUsEast4, WEEK).await;

        let expected = [MovingSnake {
            battlesnake_id: ending,
            name: "ending".to_string(),
            ends_at: ends_at(&pool, ending).await.unwrap(),
            on_aws: false,
        }];
        assert_eq!(
            moving_snakes(&pool, &config, owner).await.unwrap(),
            expected
        );

        // Same rows, but the snake wouldn't be on AWS without its pin.
        let no_token = EngineProxyConfig {
            token: None,
            ..configured()
        };
        for config in [cloud_run_only(), no_token] {
            assert!(
                moving_snakes(&pool, &config, owner)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        execute(&pool, EAST_ON_CLOUD_RUN).await;
        assert!(
            moving_snakes(&pool, &config, owner)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// At 50/50 id 1 is on AWS and id 2 on Cloud Run (see the fixed values).
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn in_a_split_region_only_snakes_bound_for_aws_are_moving(pool: PgPool) {
        let owner = add_owner(&pool, "split-owner").await;
        for (id, name) in [(1, "one"), (2, "two")] {
            let id = add_snake_with_id(&pool, Uuid::from_u128(id), owner, name, EAST).await;
            pin(&pool, id, CloudRunUsEast4, WEEK).await;
        }
        execute(
            &pool,
            "UPDATE engine_proxy_backends SET weight = 50 WHERE region = 'us-east4'",
        )
        .await;
        let moving = moving_snakes(&pool, &configured(), owner).await.unwrap();
        let ids: Vec<_> = moving.iter().map(|snake| snake.battlesnake_id).collect();
        assert_eq!(ids, [Uuid::from_u128(1)]);
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn test_runs_skip_a_pin_with_an_end_time(pool: PgPool) {
        let owner = add_owner(&pool, "test-run-owner").await;
        let id = add_snake(&pool, owner, "tested", EAST).await;
        execute(&pool, EAST_ON_AWS).await;
        let test_run = async |config: &EngineProxyConfig| {
            let snake = crate::models::battlesnake::get_battlesnake_by_id(&pool, id)
                .await
                .unwrap()
                .unwrap();
            test_run_backend(&pool, config, &snake).await.unwrap()
        };

        pin(&pool, id, CloudRunUsEast4, None).await;
        assert_eq!(test_run(&configured()).await, Some(CloudRunUsEast4));

        pin(&pool, id, CloudRunUsEast4, WEEK).await;
        assert_eq!(test_run(&configured()).await, Some(AwsUsEast1));
        assert_eq!(next_call(&pool, id).await, CloudRunUsEast4);

        switch_snake(&pool, &configured(), id, owner, true)
            .await
            .unwrap();
        assert_eq!(test_run(&configured()).await, Some(AwsUsEast1));
        switch_snake(&pool, &configured(), id, owner, false)
            .await
            .unwrap();

        // The AWS backend has no URL.
        assert_eq!(test_run(&cloud_run_only()).await, Some(CloudRunUsEast4));
        let no_token = EngineProxyConfig {
            token: None,
            ..configured()
        };
        assert_eq!(test_run(&no_token).await, None);

        execute(&pool, EAST_ON_CLOUD_RUN).await;
        assert_eq!(test_run(&configured()).await, Some(CloudRunUsEast4));
        execute(&pool, EAST_ON_AWS).await;
        assert_eq!(test_run(&configured()).await, Some(AwsUsEast1));

        retire(&pool, id).await;
        assert_eq!(test_run(&configured()).await, Some(CloudRunUsEast4));
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retired_test_run_uses_the_pin_after_an_owner_switch(pool: PgPool) {
        let owner = add_owner(&pool, "retired-test-owner").await;
        let id = add_snake(&pool, owner, "tested", EAST).await;
        execute(&pool, EAST_ON_AWS).await;
        pin(&pool, id, CloudRunUsEast4, WEEK).await;
        let config = configured();
        assert!(matches!(
            switch_snake(&pool, &config, id, owner, true).await.unwrap(),
            SwitchOutcome::Switched { changed: true, .. }
        ));
        retire(&pool, id).await;
        let snake = crate::models::battlesnake::get_battlesnake_by_id(&pool, id)
            .await
            .unwrap()
            .unwrap();
        assert!(snake.retired_at.is_some());
        assert_eq!(next_call(&pool, id).await, AwsUsEast1);
        assert_eq!(
            test_run_backend(&pool, &config, &snake).await.unwrap(),
            Some(CloudRunUsEast4)
        );
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn switching_there_and_back(pool: PgPool) {
        let capture = crate::test_capture::Capture::shared();
        let owner = add_owner(&pool, "switch-owner").await;
        let snake = add_snake(&pool, owner, "switched", EAST).await;
        execute(&pool, EAST_ON_AWS).await;
        pin(&pool, snake, CloudRunUsEast4, WEEK).await;
        let end = ends_at(&pool, snake).await;
        assert!(end.is_some());

        for (to_aws, backend, changed) in [
            (false, CloudRunUsEast4, false),
            (true, AwsUsEast1, true),
            (true, AwsUsEast1, false),
            (false, CloudRunUsEast4, true),
            (true, AwsUsEast1, true),
        ] {
            assert_eq!(
                switch_snake(&pool, &configured(), snake, owner, to_aws)
                    .await
                    .unwrap(),
                SwitchOutcome::Switched {
                    name: "switched".to_string(),
                    backend,
                    changed
                }
            );
            assert_eq!(next_call(&pool, snake).await, backend);
            assert_eq!(ends_at(&pool, snake).await, end);
            let moving = moving_snakes(&pool, &configured(), owner).await.unwrap();
            assert_eq!(moving.len(), 1);
            assert_eq!(moving[0].on_aws, to_aws);
        }

        // One line per real switch, with the backend that games use now.
        let lines: Vec<_> = capture
            .log_lines_containing(&snake.to_string())
            .into_iter()
            .filter(|line| line["message"] == "Owner switched snake's engine proxy")
            .map(|line| (line["direction"].clone(), line["backend"].clone()))
            .collect();
        let line = |direction: &str, backend: ProxyBackend| {
            (direction.to_string(), backend.as_str().to_string())
        };
        assert_eq!(
            lines,
            [
                line("to_aws", AwsUsEast1),
                line("to_google_cloud", CloudRunUsEast4),
                line("to_aws", AwsUsEast1),
            ]
        );

        // Cleared without resetting the switch: the pin applies again.
        sqlx::query("UPDATE engine_proxy_pins SET ends_at = NULL WHERE battlesnake_id = $1")
            .bind(snake)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(next_call(&pool, snake).await, CloudRunUsEast4);

        // After the end the switch no longer matters.
        for on_aws in [true, false] {
            sqlx::query(
                "UPDATE engine_proxy_pins SET ends_at = now() - interval '1 second', owner_on_aws = $2
                 WHERE battlesnake_id = $1",
            )
            .bind(snake)
            .bind(on_aws)
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(next_call(&pool, snake).await, AwsUsEast1);
        }
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn a_refused_switch_changes_nothing(pool: PgPool) {
        let owner = add_owner(&pool, "refused-owner").await;
        let other = add_owner(&pool, "refused-other").await;
        execute(&pool, EAST_ON_AWS).await;
        let snake = add_snake(&pool, owner, "refused", EAST).await;
        let not_ending = SwitchOutcome::NotEnding {
            name: "refused".to_string(),
        };
        let refused = async |user: Uuid, expected: &SwitchOutcome, case: &str| {
            let before = pin_row(&pool, snake).await;
            for to_aws in [true, false] {
                let outcome = switch_snake(&pool, &configured(), snake, user, to_aws)
                    .await
                    .unwrap();
                assert_eq!(&outcome, expected, "{case}");
            }
            assert_eq!(pin_row(&pool, snake).await, before, "{case}");
        };

        refused(owner, &not_ending, "no pin").await;
        for (backend, ends_in, case) in [
            (CloudRunUsEast4, None, "never ends"),
            (CloudRunUsEast4, ENDED, "ended"),
            (AwsUsEast1, WEEK, "AWS pin"),
            (CloudRunEuropeWest4, WEEK, "other region"),
        ] {
            pin(&pool, snake, backend, ends_in).await;
            refused(owner, &not_ending, case).await;
        }

        pin(&pool, snake, CloudRunUsEast4, WEEK).await;
        refused(other, &SwitchOutcome::NotFound, "another player").await;
        execute(&pool, EAST_ON_CLOUD_RUN).await;
        refused(owner, &not_ending, "weights on Cloud Run").await;
        execute(&pool, EAST_ON_AWS).await;
        // The same pin can be switched, until the snake retires.
        assert!(matches!(
            switch_snake(&pool, &configured(), snake, owner, true)
                .await
                .unwrap(),
            SwitchOutcome::Switched { changed: true, .. }
        ));
        retire(&pool, snake).await;
        refused(owner, &not_ending, "retired").await;
    }
}
