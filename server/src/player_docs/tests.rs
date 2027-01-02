use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
};

use super::*;

/// Every markdown path in the docs repo at the copied commit, generated with
/// `git ls-tree` from that checkout, never from the table below.
const UPSTREAM_PAGES: &str = include_str!("upstream_pages.txt");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Disposition {
    /// Served at this slug.
    Served(&'static str),
    /// Not copied: this existing page covers the topic.
    Overlap(&'static str),
}
use Disposition::{Overlap, Served};

const CLASSIFIED: &[(&str, Disposition)] = &[
    ("docs/index.md", Served("")),
    ("docs/quickstart.md", Served("quickstart")),
    ("docs/starter-projects.md", Served("starter-projects")),
    ("docs/rules.md", Served("rules")),
    ("docs/faq.md", Served("faq")),
    ("docs/api/01-introduction.md", Served("api/introduction")),
    ("docs/api/02-webhooks.md", Served("api/webhooks")),
    ("docs/api/04-example-move.md", Served("api/example-move")),
    ("docs/api/03-objects/game.md", Served("api/objects/game")),
    (
        "docs/api/03-objects/ruleset.md",
        Served("api/objects/ruleset"),
    ),
    (
        "docs/api/03-objects/ruleset-settings.md",
        Served("api/objects/ruleset-settings"),
    ),
    ("docs/api/03-objects/board.md", Served("api/objects/board")),
    (
        "docs/api/03-objects/battlesnake.md",
        Served("api/objects/battlesnake"),
    ),
    ("docs/maps/01-standard.md", Served("maps/standard")),
    ("docs/maps/02-royale.md", Served("maps/royale")),
    ("docs/maps/03-constrictor.md", Served("maps/constrictor")),
    ("docs/maps/04-snail-mode.md", Served("maps/snail-mode")),
    ("docs/guides/season-1.md", Served("guides/season-1")),
    (
        "docs/guides/00-customizations.md",
        Served("guides/customizations"),
    ),
    (
        "docs/guides/01-leaderboards.md",
        Served("guides/leaderboards"),
    ),
    (
        "docs/guides/02-tournaments.md",
        Served("guides/tournaments"),
    ),
    (
        "docs/guides/03-engine-regions.md",
        Served("guides/engine-regions"),
    ),
    (
        "docs/guides/04-competitive-play.md",
        Served("guides/competitive-play"),
    ),
    (
        "docs/guides/05-hosting-suggestions.md",
        Served("guides/hosting-suggestions"),
    ),
    (
        "docs/guides/06-useful-algorithms.md",
        Served("guides/useful-algorithms"),
    ),
    ("docs/policies/01-mission.md", Served("policies/mission")),
    ("docs/policies/02-conduct.md", Overlap("/conduct")),
    (
        "docs/policies/03-diversity.md",
        Served("policies/diversity"),
    ),
    ("docs/policies/04-privacy.md", Overlap("/privacy")),
    ("docs/policies/05-terms.md", Overlap("/terms")),
];

/// Pages outside the docs that the docs link to on this site.
const EXISTING_PAGES: [&str; 4] = ["/docs/api", "/conduct", "/privacy", "/terms"];

fn test_asset_url(name: &str) -> String {
    format!("/assets/{name}")
}

fn rendered(page: &DocPage) -> RenderedDoc {
    render(page, &test_asset_url)
}

fn render_source(source: &'static str) -> RenderedDoc {
    rendered(&DocPage {
        slug: "synthetic",
        source,
    })
}

/// The slug the old docs site served a source path at.
fn upstream_slug(path: &str) -> String {
    let path = path.strip_prefix("docs/").unwrap_or(path);
    let path = path.strip_suffix(".md").unwrap_or(path);
    let slug = path
        .split('/')
        .map(|segment| match segment.split_once('-') {
            Some((number, rest)) if number.chars().all(|c| c.is_ascii_digit()) => rest,
            _ => segment,
        })
        .collect::<Vec<_>>()
        .join("/");
    if slug == "index" { String::new() } else { slug }
}

fn inventory_problems(classified: &[(&str, Disposition)]) -> Vec<String> {
    let mut problems = Vec::new();

    // Sorted lists, not sets: a duplicate must count.
    let mut paths: Vec<&str> = classified.iter().map(|(path, _)| *path).collect();
    paths.sort_unstable();
    let mut upstream: Vec<&str> = UPSTREAM_PAGES.lines().collect();
    upstream.sort_unstable();
    if upstream.len() != 30 {
        problems.push(format!("{} upstream pages, expected 30", upstream.len()));
    }
    if paths != upstream {
        for path in &upstream {
            if !paths.contains(path) {
                problems.push(format!("{path} is not accounted for"));
            }
        }
        for path in &paths {
            if !upstream.contains(path) {
                problems.push(format!("{path} is not an upstream page"));
            }
        }
        problems.push("the classified paths differ from the upstream paths".to_string());
    }

    let mut served = Vec::new();
    let mut overlaps = Vec::new();
    for (path, disposition) in classified {
        match disposition {
            Served(slug) => {
                if *slug != upstream_slug(path) {
                    problems.push(format!("{path} is served at {slug:?}"));
                }
                served.push(*slug);
            }
            Overlap(existing) => overlaps.push((*path, *existing)),
        }
    }

    served.sort_unstable();
    let distinct: BTreeSet<&str> = served.iter().copied().collect();
    if served.len() != 27 || distinct.len() != 27 {
        problems.push(format!(
            "{} served slugs, {} distinct, expected 27",
            served.len(),
            distinct.len()
        ));
    }
    let mut pages: Vec<&str> = DOC_PAGES.iter().map(|page| page.slug).collect();
    pages.sort_unstable();
    if served != pages {
        problems.push(format!("served {served:?} but DOC_PAGES has {pages:?}"));
    }

    overlaps.sort_unstable();
    if overlaps
        != [
            ("docs/policies/02-conduct.md", "/conduct"),
            ("docs/policies/04-privacy.md", "/privacy"),
            ("docs/policies/05-terms.md", "/terms"),
        ]
    {
        problems.push(format!("unexpected overlaps: {overlaps:?}"));
    }
    problems
}

#[test]
fn every_source_page_is_accounted_for() {
    assert_eq!(inventory_problems(CLASSIFIED), Vec::<String>::new());

    // One file wired to two slugs would pass every check above.
    let mut sources: HashMap<&str, &str> = HashMap::new();
    for page in DOC_PAGES {
        if let Some(other) = sources.insert(page.source, page.slug) {
            panic!("{:?} and {other:?} embed the same markdown", page.slug);
        }
    }
}

#[test]
fn inventory_problems_are_reported() {
    let mut classified = CLASSIFIED.to_vec();
    let royale = classified
        .iter_mut()
        .find(|(path, _)| *path == "docs/maps/02-royale.md")
        .expect("royale is classified");
    royale.0 = "docs/maps/01-standard.md";

    let problems = inventory_problems(&classified);
    assert!(
        problems
            .iter()
            .any(|problem| problem == "docs/maps/02-royale.md is not accounted for"),
        "{problems:?}"
    );
}

/// Values of an attribute in rendered HTML.
fn attribute_values(html: &str, name: &str) -> Vec<String> {
    let needle = format!(" {name}=\"");
    html.split(needle.as_str())
        .skip(1)
        .filter_map(|rest| rest.split_once('"'))
        .map(|(value, _)| value.replace("&amp;", "&"))
        .collect()
}

fn image_files() -> BTreeSet<String> {
    fn walk(dir: &Path, prefix: &str, files: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).expect("read static/docs") {
            let entry = entry.expect("read entry");
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.path().is_dir() {
                walk(&entry.path(), &format!("{name}/"), files);
            } else {
                files.insert(name);
            }
        }
    }
    let mut files = BTreeSet::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/docs");
    walk(&dir, "docs/", &mut files);
    files
}

struct Scan {
    problems: Vec<String>,
    links: usize,
    images: BTreeSet<String>,
}

fn scan(pages: &[DocPage]) -> Scan {
    let mut ids: HashMap<String, HashSet<String>> = SECTIONS
        .iter()
        .filter_map(|section| section.listing)
        .map(|slug| (href(slug), HashSet::new()))
        .collect();
    for page in DOC_PAGES.iter().chain(pages) {
        let page_ids = attribute_values(&rendered(page).html, "id");
        ids.insert(href(page.slug), page_ids.into_iter().collect());
    }
    let files = image_files();

    let mut scan = Scan {
        problems: Vec::new(),
        links: 0,
        images: BTreeSet::new(),
    };
    for page in pages {
        let path = href(page.slug);
        let html = rendered(page).html;
        for target in attribute_values(&html, "href") {
            scan.links += 1;
            if let Some(reason) = link_problem(&path, &target, &ids) {
                scan.problems.push(format!("{path}: {target}: {reason}"));
            }
        }
        for src in attribute_values(&html, "src") {
            if src.starts_with("https://www.youtube.com/embed/") {
                continue;
            }
            match src.strip_prefix("/assets/") {
                Some(name) if files.contains(name) => {
                    scan.images.insert(name.to_string());
                }
                _ => scan.problems.push(format!("{path}: {src}: missing image")),
            }
        }
    }
    scan
}

fn link_problem(
    page_path: &str,
    target: &str,
    ids: &HashMap<String, HashSet<String>>,
) -> Option<&'static str> {
    if target.contains(":://") {
        return Some("malformed scheme");
    }
    if target.contains("docs.battlesnake.com") {
        return Some("still on the old docs site");
    }
    if let Some(fragment) = target.strip_prefix('#') {
        return (!ids[page_path].contains(fragment)).then_some("no such heading on this page");
    }
    if EXISTING_PAGES.contains(&target) {
        return None;
    }
    if target.starts_with('/') {
        let (path, fragment) = match target.split_once('#') {
            Some((path, fragment)) => (path, Some(fragment)),
            None => (target, None),
        };
        let Some(page_ids) = ids.get(path) else {
            return Some("no such page");
        };
        return fragment
            .is_some_and(|fragment| !page_ids.contains(fragment))
            .then_some("no such heading");
    }
    (!target.starts_with("https://") && !target.starts_with("http://")).then_some("relative link")
}

#[test]
fn internal_links_anchors_and_images_resolve() {
    let scan = scan(DOC_PAGES);
    assert_eq!(scan.problems, Vec::<String>::new());
    // An empty scan must not pass.
    assert!(scan.links >= 100, "only {} links scanned", scan.links);
    assert_eq!(scan.images.len(), 24);

    let nav_links: Vec<&str> = SECTIONS
        .iter()
        .flat_map(|section| section.entries)
        .filter_map(|entry| match entry {
            NavEntry::Link { href, .. } => Some(*href),
            NavEntry::Page(_) => None,
        })
        .collect();
    assert_eq!(nav_links, EXISTING_PAGES);
}

#[test]
fn broken_links_are_reported() {
    let page = DocPage {
        slug: "synthetic",
        source: "# Synthetic\n\n## Here\n\n\
                 [good](#here) [good](/docs/rules#hazards) [good](/docs/maps) [good](/docs/api)\n\n\
                 [bad](/docs/no-such-page) [bad](/docs/rules#no-such-heading) [bad](quickstart)\n\n\
                 ![good](/img/royale_game.png) ![bad](/img/no-such-image.png)\n",
    };
    let problems = scan(&[page]).problems;
    assert_eq!(problems.len(), 4, "{problems:?}");
    for target in [
        "/docs/no-such-page",
        "/docs/rules#no-such-heading",
        "quickstart",
        "/assets/docs/no-such-image.png",
    ] {
        let needle = format!(" {target}: ");
        assert_eq!(
            problems.iter().filter(|p| p.contains(&needle)).count(),
            1,
            "{target} in {problems:?}"
        );
    }
}

#[test]
fn other_bad_targets_are_reported() {
    let ids = HashMap::from([("/docs/x".to_string(), HashSet::from(["here".to_string()]))]);
    for bad in [
        "#gone",
        "/rules",
        "/docs/api#errors",
        "https:://aws.amazon.com",
        "https://docs.battlesnake.com/conduct/",
    ] {
        assert!(link_problem("/docs/x", bad, &ids).is_some(), "{bad}");
    }
    for good in ["#here", "/docs/x#here", "/terms", "https://example.com"] {
        assert_eq!(link_problem("/docs/x", good, &ids), None, "{good}");
    }
}

#[test]
fn no_unused_images() {
    assert_eq!(scan(DOC_PAGES).images, image_files());
}

#[test]
fn headings_match_docusaurus_ids() {
    let ids: BTreeMap<&str, Vec<String>> = DOC_PAGES
        .iter()
        .map(|page| (page.slug, attribute_values(&rendered(page).html, "id")))
        .collect();
    for (slug, id) in [
        ("api/introduction", "latency--timeouts"),
        ("api/introduction", "content-type"),
        ("api/introduction", "content-type-1"),
        ("guides/useful-algorithms", "a-pathfinding"),
        (
            "quickstart",
            "3-create-your-battlesnake-on-arenabattlesnakecom",
        ),
    ] {
        assert!(
            ids[slug].iter().any(|found| found == id),
            "{slug} has no #{id}"
        );
    }

    let doc = render_source("# Same\n\n## Same\n\n## Same\n\n### Same\n");
    assert_eq!(
        attribute_values(&doc.html, "id"),
        ["same", "same-1", "same-2"]
    );
}

#[test]
fn no_docusaurus_syntax_left() {
    for page in DOC_PAGES {
        let html = rendered(page).html;
        for syntax in [":::", "$\\", "require(", "style={{", "[!"] {
            assert!(!html.contains(syntax), "{:?} contains {syntax}", page.slug);
        }
        assert!(
            !html.lines().any(|line| line.starts_with("import ")),
            "{:?} has an import",
            page.slug
        );
    }
}

#[test]
fn navigation_lists_every_page_once() {
    let mut listed: Vec<&str> = SECTIONS
        .iter()
        .flat_map(|section| section.entries)
        .filter_map(|entry| match entry {
            NavEntry::Page(slug) => Some(*slug),
            NavEntry::Link { .. } => None,
        })
        .collect();
    listed.sort_unstable();
    let mut pages: Vec<&str> = DOC_PAGES
        .iter()
        .map(|page| page.slug)
        .filter(|slug| !slug.is_empty())
        .collect();
    pages.sort_unstable();
    assert_eq!(listed, pages);

    // `/docs/api` belongs to the REST API reference.
    let listings: Vec<&str> = SECTIONS.iter().filter_map(|s| s.listing).collect();
    assert_eq!(listings, ["getting-started", "maps"]);
    assert!(!pages.contains(&"api"));
}

#[test]
fn every_page_has_one_h1() {
    for page in DOC_PAGES {
        let html = rendered(page).html;
        assert_eq!(html.matches("<h1>").count(), 1, "{:?}", page.slug);
    }
    for (slug, title) in [
        ("policies/mission", "Mission, Vision, and Values"),
        ("starter-projects", "Starter Projects"),
    ] {
        let page = DOC_PAGES.iter().find(|page| page.slug == slug).unwrap();
        let doc = rendered(page);
        assert!(
            doc.html.starts_with(&format!("<h1>{title}</h1>")),
            "{slug}: {}",
            &doc.html[..60]
        );
        assert_eq!(doc.title, title);
    }

    let doc = render_source("---\ntitle: 'Food & <Health>'\n---\n\nText.\n");
    assert_eq!(doc.title, "Food & <Health>");
    assert!(
        doc.html
            .starts_with("<h1>Food &amp; &lt;Health&gt;</h1>\n<p>Text.</p>")
    );
}

#[test]
fn titles_and_descriptions_come_from_frontmatter() {
    let doc = render_source("---\ntitle: Short\ndescription: \"One: two.\"\n---\n\n# Long title\n");
    assert_eq!(doc.title, "Short");
    assert_eq!(doc.description.as_deref(), Some("One: two."));
    assert_eq!(doc.html, "<h1>Long title</h1>\n");

    let doc = render_source("# Only a heading\n\n---\n\nAfter a rule.\n");
    assert_eq!(doc.title, "Only a heading");
    assert_eq!(doc.description, None);
    assert!(doc.html.contains("<hr />"));
}

#[test]
fn notes_render_as_labelled_asides() {
    for (kind, label) in [("TIP", "tip"), ("NOTE", "info"), ("CAUTION", "caution")] {
        let source = format!("# T\n\n> [!{kind}]\n> Be **careful**.\n");
        let doc = render_source(source.leak());
        assert!(
            doc.html.contains(&format!(
                "<aside class=\"docs-note docs-note-{label}\">\
                 <p class=\"docs-note-label\">{label}</p>\n\
                 <p>Be <strong>careful</strong>.</p>\n</aside>"
            )),
            "{}",
            doc.html
        );
        assert!(!doc.html.contains("blockquote"));
    }

    let quote = render_source("# T\n\n> Just a quote.\n").html;
    assert!(quote.contains("<blockquote>"));
    assert!(!quote.contains("docs-note"));
}

#[test]
fn code_titles_render_above_their_block() {
    let titled = render_source("# T\n\n```json title=\"A & B\"\n{}\n```\n").html;
    assert!(
        titled.contains(
            "<div class=\"docs-code-title\">A &amp; B</div>\n\
             <pre><code class=\"language-json\">{}"
        ),
        "{titled}"
    );

    let plain = render_source("# T\n\n```json\n{}\n```\n").html;
    assert!(plain.contains("<pre><code class=\"language-json\">{}"));
    assert!(!plain.contains("docs-code-title"));
}

#[test]
fn tables_scroll_in_their_own_box() {
    let html = render_source("# T\n\n| A |\n| - |\n| b |\n\nAfter.\n").html;
    assert!(
        html.contains("<div class=\"table-scroll\" tabindex=\"0\"><table><thead>"),
        "{html}"
    );
    assert!(html.contains("<tbody>\n<tr><td>b</td></tr>\n</tbody></table>\n</div>\n<p>After.</p>"));
}

/// Same whole-word rule as `assert_no_arena` in the server's branding tests.
fn says_arena(text: &str) -> bool {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    text.match_indices("Arena").any(|(at, word)| {
        !is_word(text[..at].chars().next_back()) && !is_word(text[at + word.len()..].chars().next())
    })
}

#[test]
fn docs_never_say_the_internal_product_name() {
    assert!(says_arena("the Arena."));
    assert!(!says_arena("League Arenas, arena.battlesnake.com"));

    for page in DOC_PAGES {
        let doc = rendered(page);
        let description = doc.description.unwrap_or_default();
        for text in [&doc.title, &description, &doc.html] {
            assert!(!says_arena(text), "{:?}", page.slug);
        }
    }
    for section in SECTIONS {
        assert!(!says_arena(section.label));
        for entry in section.entries {
            if let NavEntry::Link { label, .. } = entry {
                assert!(!says_arena(label));
            }
        }
    }
}
