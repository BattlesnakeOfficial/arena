//! Single source for release-gated SVGs and the design-kit corpus.
//! Never put art under server/static/ where the ungated manifest publishes it.

use super::{Head, Tail, challenges, release};
use arena::design_kit::AssetKind;
use chrono::{DateTime, Utc};

macro_rules! art {
    ($dir:literal, $($stem:literal),+ $(,)?) => {
        &[$(($stem, include_str!(concat!("catalog_art/", $dir, "/", $stem, ".svg")))),+]
    };
}
const HEADS: &[(&str, &str)] = art!(
    "heads",
    "all-seeing",
    "alligator",
    "antelope",
    "baseball",
    "beach-puffin",
    "beach-puffin-special",
    "bee",
    "beluga",
    "bendr",
    "bird",
    "bonhomme",
    "bull",
    "caffeine",
    "cat",
    "chef",
    "chicken",
    "chomp",
    "clean-sweep",
    "comet",
    "cosmic-horror",
    "cosmic-horror-special",
    "crystal-power",
    "cute-dragon",
    "dead",
    "default",
    "do-sammy",
    "double-kill",
    "dragon",
    "drill",
    "duck",
    "earmuffs",
    "eel",
    "egg",
    "evil",
    "fang",
    "ferret",
    "fish",
    "flytrap",
    "football",
    "frog",
    "gamer",
    "ghost",
    "giant-slayer",
    "glasses",
    "guitar",
    "happy",
    "horse",
    "hydra",
    "iguana",
    "jackolantern",
    "judge",
    "knight",
    "ladybug",
    "lantern-fish",
    "mask",
    "max-snake",
    "missile",
    "mlh-gene",
    "monkey",
    "moto-helmet",
    "moustache",
    "nr-rocket",
    "occupy-corners",
    "orca",
    "pig",
    "pirate",
    "pirate-special",
    "pixel",
    "pixel-round",
    "pop-star",
    "pumpkin",
    "queen",
    "rattler",
    "rbc-bowler",
    "replit-mark",
    "rocket-helmet",
    "rose",
    "rudolph",
    "safe",
    "sand-worm",
    "scarf",
    "season-one",
    "shades",
    "shark",
    "silly",
    "singer",
    "ski",
    "sleepy",
    "smart-caterpillar",
    "smile",
    "snail",
    "sneaky",
    "snow-worm",
    "snowman",
    "space-helmet",
    "starter-ladder",
    "submarine",
    "subway",
    "superhero",
    "survive-box",
    "tiger-king",
    "tongue",
    "top-hat",
    "train",
    "trans-rights-scarf",
    "turtle",
    "villain",
    "whale",
    "workout",
);
const TAILS: &[(&str, &str)] = art!(
    "tails",
    "alligator",
    "antelope",
    "beach-puffin",
    "beach-puffin-special",
    "bee",
    "block-bum",
    "bolt",
    "bonhomme",
    "bull",
    "cat",
    "chef",
    "chicken",
    "clean-sweep",
    "coffee",
    "comet",
    "cosmic-horror",
    "crystal-power",
    "curled",
    "default",
    "do-sammy",
    "double-kill",
    "dragon",
    "duck",
    "egg",
    "fat-rattle",
    "ferret",
    "fish",
    "flake",
    "flame",
    "flytrap",
    "football",
    "freckled",
    "gauge",
    "ghost",
    "giant-slayer",
    "goldfish",
    "guitar",
    "hook",
    "horse",
    "hydra",
    "ice-skate",
    "iguana",
    "ion",
    "judge",
    "ladybug",
    "leaf",
    "max-snake",
    "missile",
    "mlh-gene",
    "monkey",
    "mouse",
    "mystic-moon",
    "nightcap",
    "nr-booster",
    "offroad",
    "perfect-frame",
    "pig",
    "pirate",
    "pirate-special",
    "pixel",
    "pixel-round",
    "pop-star",
    "present",
    "pumpkin",
    "queen",
    "rattle",
    "rbc-necktie",
    "replit-notmark",
    "rocket",
    "rose",
    "round-bum",
    "sharp",
    "shiny",
    "skinny",
    "skinny-jeans",
    "small-rattle",
    "snail",
    "submarine",
    "subway",
    "survive-box",
    "swirl",
    "swoop",
    "tiger-tail",
    "tire",
    "train",
    "turtle",
    "virus",
    "wave",
    "weight",
);

// A known but hidden slug must never retry as a shared file.
fn slug_first<'a>(
    item: Option<Option<&'static str>>,
    file: impl FnOnce() -> &'a str,
) -> Option<&'a str> {
    match item {
        Some(stem) => stem,
        None => Some(file()),
    }
}

pub(crate) fn live_svg(
    kind: AssetKind,
    token: &str,
    now: DateTime<Utc>,
) -> Option<(&str, &'static str)> {
    let resolve = |key, slug, path| {
        if !release::item_live(challenges::production_registry(), key, slug, now) {
            return None;
        }
        art_stem(kind, slug, path)
    };
    let item =
        match kind {
            AssetKind::Head => Head::from_slug(token)
                .map(|h| resolve(Head::KIND, h.slug(), h.def().image_override)),
            AssetKind::Tail => Tail::from_slug(token)
                .map(|t| resolve(Tail::KIND, t.slug(), t.def().image_override)),
        };
    let stem = slug_first(item, || token)?;
    if !file_live(kind, stem, now) {
        return None;
    }
    Some((stem, svg(kind, stem)?))
}

fn files(kind: AssetKind) -> &'static [(&'static str, &'static str)] {
    match kind {
        AssetKind::Head => HEADS,
        AssetKind::Tail => TAILS,
    }
}

pub(crate) fn contains(kind: AssetKind, stem: &str) -> bool {
    files(kind).iter().any(|(key, _)| *key == stem)
}

pub fn svg(kind: AssetKind, file: &str) -> Option<&'static str> {
    files(kind)
        .iter()
        .find(|(stem, _)| *stem == file)
        .map(|(_, art)| *art)
}

fn art_stem(
    kind: AssetKind,
    slug: &'static str,
    image_override: Option<&'static str>,
) -> Option<&'static str> {
    let Some(path) = image_override else {
        return Some(slug);
    };
    let prefix = match kind {
        AssetKind::Head => "/media/customizations/heads/",
        AssetKind::Tail => "/media/customizations/tails/",
    };
    path.strip_prefix(prefix)?.strip_suffix(".svg")
}

/// A shared file is public when any referencing item is live.
/// Unreferenced stems must never reach the default-live item predicate.
pub(crate) fn file_live(kind: AssetKind, stem: &str, now: DateTime<Utc>) -> bool {
    let live = |item_kind, slug, path| {
        art_stem(kind, slug, path) == Some(stem)
            && release::item_live(challenges::production_registry(), item_kind, slug, now)
    };
    match kind {
        AssetKind::Head => Head::ALL
            .iter()
            .any(|h| live(Head::KIND, h.slug(), h.def().image_override)),
        AssetKind::Tail => Tail::ALL
            .iter()
            .any(|t| live(Tail::KIND, t.slug(), t.def().image_override)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn denied_item_never_tries_file() {
        assert!(super::slug_first(Some(None), || panic!("file fallback")).is_none());
    }
    use super::*;
    use AssetKind::{Head as H, Tail as T};

    #[test]
    fn embedded_files_match_disk_and_items() {
        for (kind, dir, files) in [(H, "heads", HEADS), (T, "tails", TAILS)] {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/customizations/catalog_art")
                .join(dir);
            let mut disk = std::fs::read_dir(root)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (
                        path.file_stem().unwrap().to_str().unwrap().to_owned(),
                        std::fs::read(path).unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            disk.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(disk.len(), files.len());
            for ((name, bytes), &(stem, art)) in disk.into_iter().zip(files) {
                assert_eq!(name, stem);
                assert_eq!(bytes, art.as_bytes(), "{dir}/{stem}");
                assert!(!references(kind, stem).is_empty(), "{dir}/{stem}");
            }
            assert!(!file_live(kind, "not-a-slug", Utc::now()));
            assert!(svg(kind, "not-a-slug").is_none());
            assert!(svg(kind, "antelope").is_some());
            assert!(svg(kind, "survive-box").is_some());
        }
        assert!(svg(T, "starter-ladder").is_none());
        assert!(svg(H, "perfect-frame").is_none());
        assert_eq!(
            art_stem(
                H,
                "antelope",
                Some("/media/customizations/tails/antelope.svg")
            ),
            None
        );
        assert_eq!(references(H, "rattler"), [Head::Viper.slug()]);
        assert_eq!(
            references(H, "pirate-special"),
            [Head::PirateSpecial.slug(), Head::PruzzeSpecial.slug()]
        );
        assert_eq!(
            references(T, "pirate-special"),
            [Tail::PirateSpecial.slug(), Tail::PruzzeSpecial.slug()]
        );
    }

    fn references(kind: AssetKind, file: &str) -> Vec<&'static str> {
        let matches = |slug, path| {
            let stem = art_stem(kind, slug, path).expect("valid art path");
            assert!(svg(kind, stem).is_some(), "{slug}");
            (stem == file).then_some(slug)
        };
        match kind {
            H => Head::ALL
                .iter()
                .filter_map(|h| matches(h.slug(), h.def().image_override))
                .collect(),
            T => Tail::ALL
                .iter()
                .filter_map(|t| matches(t.slug(), t.def().image_override))
                .collect(),
        }
    }

    #[test]
    fn catalog_art_not_in_public_asset_manifest() {
        for asset in crate::arena_assets::MANIFEST.entries {
            assert!(!asset.logical_name.starts_with("season1"));
            if let Some(stem) = asset
                .logical_name
                .rsplit('/')
                .next()
                .unwrap()
                .strip_suffix(".svg")
            {
                assert!(
                    svg(H, stem).is_none() && svg(T, stem).is_none(),
                    "public asset basename {stem}.svg collides with catalog art stem {}/{stem}; rename the static file",
                    if svg(H, stem).is_some() {
                        "heads"
                    } else {
                        "tails"
                    }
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
