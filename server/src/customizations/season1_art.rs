//! Season 1 (2027 Collection) head and tail art, vendored in the repo
//! (DEV-2742). Served by the release-gated route
//! `/media/customizations/{kind}/{slug}.svg` so a drop goes live with
//! no deploy and no release-day media-CDN upload. Placeholder art today
//! (copies of existing catalog art); real art lands via later PRs at
//! these same paths. Byte-identical copies live in
//! `tests/fixtures/design_kit/catalog` for the corpus test + shapes
//! regeneration — the drift test below enforces the equality.
//!
//! Never move this art into `server/static/`: the build's
//! `AssetsBuilder::static_dir("static")` embeds every file there into
//! the public, ungated, immutable asset manifest, which would leak
//! unreleased art. Prod art source is this directory (the Dockerfile
//! COPYs `server/src`; it does NOT copy `server/tests/`).

use arena::design_kit::AssetKind;

const STARTER_LADDER_HEAD: &str = include_str!("season1_art/heads/starter-ladder.svg");
const SURVIVE_BOX_HEAD: &str = include_str!("season1_art/heads/survive-box.svg");
const GIANT_SLAYER_HEAD: &str = include_str!("season1_art/heads/giant-slayer.svg");
const MAX_SNAKE_HEAD: &str = include_str!("season1_art/heads/max-snake.svg");
const CLEAN_SWEEP_HEAD: &str = include_str!("season1_art/heads/clean-sweep.svg");
const OCCUPY_CORNERS_HEAD: &str = include_str!("season1_art/heads/occupy-corners.svg");
const DOUBLE_KILL_HEAD: &str = include_str!("season1_art/heads/double-kill.svg");
const SEASON_ONE_HEAD: &str = include_str!("season1_art/heads/season-one.svg");
const SURVIVE_BOX_TAIL: &str = include_str!("season1_art/tails/survive-box.svg");
const GIANT_SLAYER_TAIL: &str = include_str!("season1_art/tails/giant-slayer.svg");
const MAX_SNAKE_TAIL: &str = include_str!("season1_art/tails/max-snake.svg");
const CLEAN_SWEEP_TAIL: &str = include_str!("season1_art/tails/clean-sweep.svg");
const PERFECT_FRAME_TAIL: &str = include_str!("season1_art/tails/perfect-frame.svg");
const DOUBLE_KILL_TAIL: &str = include_str!("season1_art/tails/double-kill.svg");

/// Every Season 1 item, `(kind, slug, art)` — also the drift test's
/// iteration set.
const ITEMS: &[(AssetKind, &str, &str)] = &[
    (AssetKind::Head, "starter-ladder", STARTER_LADDER_HEAD),
    (AssetKind::Head, "survive-box", SURVIVE_BOX_HEAD),
    (AssetKind::Head, "giant-slayer", GIANT_SLAYER_HEAD),
    (AssetKind::Head, "max-snake", MAX_SNAKE_HEAD),
    (AssetKind::Head, "clean-sweep", CLEAN_SWEEP_HEAD),
    (AssetKind::Head, "occupy-corners", OCCUPY_CORNERS_HEAD),
    (AssetKind::Head, "double-kill", DOUBLE_KILL_HEAD),
    (AssetKind::Head, "season-one", SEASON_ONE_HEAD),
    (AssetKind::Tail, "survive-box", SURVIVE_BOX_TAIL),
    (AssetKind::Tail, "giant-slayer", GIANT_SLAYER_TAIL),
    (AssetKind::Tail, "max-snake", MAX_SNAKE_TAIL),
    (AssetKind::Tail, "clean-sweep", CLEAN_SWEEP_TAIL),
    (AssetKind::Tail, "perfect-frame", PERFECT_FRAME_TAIL),
    (AssetKind::Tail, "double-kill", DOUBLE_KILL_TAIL),
];

/// The Season 1 art bytes for a catalog slug, or `None` when this
/// module does not host it (all other items stay on the media CDN).
pub fn svg(kind: AssetKind, slug: &str) -> Option<&'static str> {
    ITEMS
        .iter()
        .find(|(item_kind, item_slug, _)| *item_kind == kind && *item_slug == slug)
        .map(|(_, _, art)| *art)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unknown and non-Season-1 slugs resolve to `None`; every hosted
    /// value is real SVG.
    #[test]
    fn svg_resolves_only_season1_items() {
        assert!(svg(AssetKind::Head, "antelope").is_none());
        assert!(svg(AssetKind::Tail, "bolt").is_none());
        assert!(svg(AssetKind::Head, "not-a-slug").is_none());
        assert!(svg(AssetKind::Tail, "").is_none());
        for (kind, slug, art) in ITEMS {
            assert!(svg(*kind, slug).is_some(), "{slug}");
            assert!(
                art.trim_start().starts_with("<svg"),
                "{slug}: not SVG: {}",
                &art[..art.len().min(60)]
            );
        }
    }

    /// The repo copies and the design-kit fixture corpus copies must be
    /// byte-identical: the corpus test (fill%/edge%/IoU/lints) reads the
    /// fixtures, the route serves the repo copies — a drift makes the
    /// two disagree silently.
    #[test]
    fn static_art_matches_fixture_corpus() {
        for (kind, slug, art) in ITEMS {
            let dir = match kind {
                AssetKind::Head => "heads",
                AssetKind::Tail => "tails",
            };
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/design_kit/catalog")
                .join(dir)
                .join(format!("{slug}.svg"));
            let fixture =
                std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
            assert_eq!(
                *art,
                fixture.as_str(),
                "{dir}/{slug} drifted from the fixture copy"
            );
        }
    }

    /// No Season 1 art may be embedded in the public, ungated asset
    /// manifest: `server/static/` is served to everyone at immutable,
    /// content-hashed URLs with no release gate. Art lives only in this
    /// module (compiled into the gated route). Static companion check:
    /// `git ls-files server/static | grep -i season` must print nothing.
    #[test]
    fn season1_art_not_in_public_asset_manifest() {
        for asset in crate::arena_assets::MANIFEST.entries {
            assert!(
                !asset.logical_name.starts_with("season1"),
                "static asset {} would leak Season 1 art ungated",
                asset.logical_name
            );
            for (kind, slug, _) in ITEMS {
                let _ = kind;
                assert!(
                    !asset.logical_name.ends_with(&format!("/{slug}.svg")),
                    "static asset {} would leak Season 1 art ungated",
                    asset.logical_name
                );
            }
        }
    }

    /// No public asset's bytes may carry an unreleased name, slug,
    /// description, tier name, reward name or art URL — a CSS or JS
    /// comment counts. Everything in the manifest (`server/static/` and
    /// the frontend bundles) is served ungated to signed-out visitors
    /// at immutable URLs (DEV-3018: an `arena.css` comment named the
    /// Season One completion set before its release).
    #[test]
    fn public_asset_manifest_carries_no_unreleased_needles() {
        let before_first_drop =
            crate::customizations::season1::RELEASE_JAN_01 - chrono::Duration::hours(1);
        let needles = crate::routes::test_support::unreleased_needles(before_first_drop);
        // Positive controls: the sweep can't pass vacuously.
        assert!(needles.iter().any(|n| n == "Season One"), "{needles:?}");
        let mut scanned_arena_css = false;
        for asset in crate::arena_assets::MANIFEST.entries {
            let Ok(text) = std::str::from_utf8(asset.bytes) else {
                continue;
            };
            scanned_arena_css |= asset.logical_name == "arena.css";
            for needle in &needles {
                assert!(
                    !text.contains(needle.as_str()),
                    "public asset {} leaks unreleased needle {needle:?}",
                    asset.logical_name
                );
            }
        }
        assert!(scanned_arena_css, "arena.css was not scanned");
    }
}
