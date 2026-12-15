//! `GET /api/customizations/art`: every released head and tail as vector
//! path data, so native clients (the Apple apps) can draw snakes the way the
//! board and social cards do without fetching and rasterising SVGs.
//!
//! Art resolves exactly like the social cards (`og::board::catalog_shape`):
//! slug -> image URL -> media file -> `design_kit::catalog_shapes`, plus the
//! fixed-colour layers of multi-colour art. Slugs with no catalog shape are
//! skipped; clients draw them as the default.
//!
//! Release gating: an item whose every rewarder is unreleased is absent until
//! its release instant ([`customizations::release::item_live`]), the same
//! rule the picker, catalog, and OG assets follow. Hidden-group (special
//! edition) items are included: their slugs already appear in public game
//! frames and are drawn on public game cards, so a viewer needs their art.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

use arena::design_kit::{AssetKind, FillRule};
use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::customizations::{self, Head, Tail, challenges::ChallengeDef};
use crate::og::board::{catalog_shape, layers};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ArtLayer {
    pub fill: &'static str,
    pub d: &'static str,
    pub fill_rule: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Art {
    pub d: &'static str,
    pub fill_rule: &'static str,
    pub layers: Vec<ArtLayer>,
}

#[derive(Debug, Serialize)]
pub struct ArtCatalog<'a> {
    pub version: String,
    pub heads: BTreeMap<&'static str, &'a Art>,
    pub tails: BTreeMap<&'static str, &'a Art>,
}

struct Entry {
    kind: &'static str,
    slug: &'static str,
    art: Art,
}

fn fill_rule(rule: FillRule) -> &'static str {
    rule.as_svg()
}

fn art(kind: AssetKind, slug: &str) -> Option<Art> {
    let shape = catalog_shape(kind, slug)?;
    Some(Art {
        d: shape.d,
        fill_rule: fill_rule(shape.fill_rule),
        layers: layers(shape)
            .iter()
            .map(|layer| ArtLayer {
                fill: layer.fill,
                d: layer.d,
                fill_rule: fill_rule(layer.fill_rule),
            })
            .collect(),
    })
}

/// Every catalog slug with art, regardless of release. Static data, built once.
static ENTRIES: LazyLock<Vec<Entry>> = LazyLock::new(|| {
    let heads = Head::ALL.iter().filter_map(|h| {
        art(AssetKind::Head, h.slug()).map(|art| Entry {
            kind: Head::KIND,
            slug: h.slug(),
            art,
        })
    });
    let tails = Tail::ALL.iter().filter_map(|t| {
        art(AssetKind::Tail, t.slug()).map(|art| Entry {
            kind: Tail::KIND,
            slug: t.slug(),
            art,
        })
    });
    heads.chain(tails).collect()
});

/// Which entries are released as of `now`.
fn live_mask(challenges: &[ChallengeDef], now: DateTime<Utc>) -> Vec<bool> {
    ENTRIES
        .iter()
        .map(|e| customizations::release::item_live(challenges, e.kind, e.slug, now))
        .collect()
}

/// The JSON body and content version for the entries `mask` marks live.
fn render(mask: &[bool]) -> Result<(Vec<u8>, String), serde_json::Error> {
    let mut heads = BTreeMap::new();
    let mut tails = BTreeMap::new();
    for (entry, _) in ENTRIES.iter().zip(mask).filter(|(_, live)| **live) {
        if entry.kind == Head::KIND {
            heads.insert(entry.slug, &entry.art);
        } else {
            tails.insert(entry.slug, &entry.art);
        }
    }
    // Version = hash of the art itself, so it changes exactly when a client
    // would draw something different.
    let content = serde_json::to_vec(&(&heads, &tails))?;
    let digest = Sha256::digest(&content);
    let version: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let body = serde_json::to_vec(&ArtCatalog {
        version: version.clone(),
        heads,
        tails,
    })?;
    Ok((body, version))
}

type Cached = (Vec<bool>, Arc<(Vec<u8>, String)>);

/// The last rendered payload, keyed by which entries were live. Only a
/// release instant passing changes the mask, so this re-renders a handful of
/// times a season, not per request.
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

fn cached(
    challenges: &[ChallengeDef],
    now: DateTime<Utc>,
) -> Result<Arc<(Vec<u8>, String)>, serde_json::Error> {
    let mask = live_mask(challenges, now);
    let mut guard = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_mask, payload)) = guard.as_ref()
        && *cached_mask == mask
    {
        return Ok(payload.clone());
    }
    let payload = Arc::new(render(&mask)?);
    *guard = Some((mask, payload.clone()));
    Ok(payload)
}

/// GET /api/customizations/art (public)
pub async fn show(headers: HeaderMap) -> Response {
    match cached(
        customizations::challenges::production_registry(),
        Utc::now(),
    ) {
        Ok(payload) => respond(&headers, &payload),
        Err(error) => {
            tracing::error!(%error, "Failed to serialize customization art");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn respond(headers: &HeaderMap, payload: &(Vec<u8>, String)) -> Response {
    let (body, version) = payload;
    let etag = format!("\"{version}\"");
    let cache = HeaderValue::from_static("public, max-age=3600");
    // The version is lowercase hex, always a valid header value.
    let Ok(etag_value) = HeaderValue::from_str(&etag) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|tag| tag.trim() == etag || tag.trim() == "*")
        });
    if matches {
        return (
            StatusCode::NOT_MODIFIED,
            [(header::ETAG, etag_value), (header::CACHE_CONTROL, cache)],
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::ETAG, etag_value),
            (header::CACHE_CONTROL, cache),
        ],
        Body::from(body.clone()),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::customizations::challenges::{
        ChallengeCheck, ChallengeDef, ChallengeReward, ChallengeTierDef, SoloSetup,
    };
    use crate::customizations::release::Release;
    use chrono::TimeZone as _;

    fn catalog(challenges: &[ChallengeDef], now: DateTime<Utc>) -> (Vec<u8>, String) {
        render(&live_mask(challenges, now)).unwrap()
    }

    fn parse(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).expect("valid JSON")
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    #[test]
    fn response_shape_and_known_slugs() {
        let (body, version) = catalog(customizations::challenges::production_registry(), now());
        let json = parse(&body);
        assert_eq!(json["version"], version);
        assert_eq!(version.len(), 16);
        let beluga = &json["heads"]["beluga"];
        assert!(beluga["d"].as_str().unwrap().starts_with('M'));
        assert!(matches!(
            beluga["fill_rule"].as_str(),
            Some("nonzero" | "evenodd")
        ));
        assert!(beluga["layers"].is_array());
        assert!(
            json["tails"]["swoop"]["d"]
                .as_str()
                .unwrap()
                .starts_with('M')
        );
        assert!(json["heads"]["default"].is_object());
        assert!(json["tails"]["default"].is_object());
    }

    #[test]
    fn multi_colour_art_carries_layers() {
        let (body, _) = catalog(customizations::challenges::production_registry(), now());
        let json = parse(&body);
        let heads = json["heads"].as_object().unwrap();
        let layered: Vec<_> = heads
            .iter()
            .filter(|(_, art)| !art["layers"].as_array().unwrap().is_empty())
            .collect();
        assert!(!layered.is_empty(), "some head art is multi-colour");
        for (slug, art) in layered {
            for layer in art["layers"].as_array().unwrap() {
                let fill = layer["fill"].as_str().unwrap();
                assert!(fill.starts_with('#') && fill.len() == 7, "{slug}: {fill}");
                assert!(layer["d"].as_str().unwrap().starts_with('M'));
            }
        }
    }

    #[test]
    fn override_slug_draws_the_overridden_file() {
        // `viper` reuses rattler's art via image_override.
        assert!(Head::Viper.image_url().ends_with("/rattler.svg"));
        let viper = art(AssetKind::Head, "viper").expect("viper has art");
        let rattler = arena::design_kit::catalog_shapes::find(AssetKind::Head, "rattler").unwrap();
        assert_eq!(viper.d, rattler.d);
    }

    fn antelope_registry(release_at: DateTime<Utc>) -> Vec<ChallengeDef> {
        vec![ChallengeDef {
            slug: "fixture",
            name: "Fixture",
            description: "Test-only fixture rewarding an antelope head.",
            reward: Some(ChallengeReward {
                head: Head::Antelope,
                tail: None,
            }),
            set: None,
            base: ChallengeTierDef {
                name: "Base",
                setup: SoloSetup { board: "7x7" },
                check: ChallengeCheck::SurviveTurns { turns: 10 },
            },
            hard: None,
            release: Release::scheduled(None, release_at),
        }]
    }

    #[test]
    fn unreleased_cosmetics_are_absent_until_release() {
        let release_at = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        let registry = antelope_registry(release_at);
        let before = parse(&catalog(&registry, release_at - chrono::Duration::seconds(1)).0);
        assert!(before["heads"].get("antelope").is_none());
        let after = parse(&catalog(&registry, release_at).0);
        assert!(after["heads"]["antelope"].is_object());
        assert_ne!(before["version"], after["version"]);
    }

    #[test]
    fn production_payload_has_only_live_items() {
        let now = now();
        let registry = customizations::challenges::production_registry();
        let json = parse(&catalog(registry, now).0);
        for (kind, key) in [(Head::KIND, "heads"), (Tail::KIND, "tails")] {
            for slug in json[key].as_object().unwrap().keys() {
                assert!(
                    customizations::release::item_live(registry, kind, slug, now),
                    "{kind} {slug} is not live but is in the payload"
                );
            }
        }
    }

    #[test]
    fn etag_round_trip_returns_304() {
        let payload = (b"{}".to_vec(), "abcd".to_string());
        let ok = respond(&HeaderMap::new(), &payload);
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers()[header::ETAG], "\"abcd\"");
        assert_eq!(ok.headers()[header::CACHE_CONTROL], "public, max-age=3600");
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"abcd\""));
        assert_eq!(
            respond(&headers, &payload).status(),
            StatusCode::NOT_MODIFIED
        );
    }
}
