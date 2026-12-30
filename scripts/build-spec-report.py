#!/usr/bin/env python3
"""Build the public spec report: Tracey's static export, cleaned up.

Tracey 1.4.0's export has dead links between rules, doesn't link to the code,
and doesn't fit on a phone. This fixes those and fails if the export's HTML no
longer looks the way it expects, so a Tracey upgrade can't quietly break it.
"""

import argparse
import html
import json
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REPO_URL = "https://github.com/BattlesnakeOfficial/arena"
PAGES = {
    "spec.html": "Arena specs",
    "coverage.html": "Arena spec coverage",
}
# Tracey's daemon gives up if it isn't ready within 5 seconds, which a busy
# machine can miss.
EXPORT_ATTEMPTS = 5

STYLES = """
/* Tracey fades finished rules, because it is built for finding gaps. */
.req-covered, .req-covered :not(svg *), .sidebar-content :not(svg *) { opacity: 1 !important; }
/* Badges sit on the rule's top border, which only works when they fit on one line. */
.req-badges-left { background: none !important; position: static !important; transform: none !important; display: flex !important; flex-wrap: wrap !important; margin: 0 !important; padding: 8px 8px 0 !important; }
.req-badge { white-space: nowrap; }
.req-container { padding-top: 0 !important; scroll-margin-top: 16px; }
.report-intro { margin: 0 0 24px; }
.report-intro a { color: var(--accent); }
.padded-page .report-intro { padding: 0 16px; }
@media (max-width: 720px) {
  .sidebar, .header-pickers, .logo { display: none !important; }
  .content, .content-body { padding: 0 !important; min-width: 0 !important; }
  .spec-page { padding: 16px !important; min-width: 0 !important; }
  .rules-table { table-layout: fixed; width: 100%; font-size: 12px; }
  .rules-table td, .rules-table th { padding: 8px 6px !important; overflow-wrap: anywhere; }
  .rules-table .rule-id { white-space: normal !important; }
}
"""


def replace(pattern, replacement, text, what):
    """re.sub that fails when there is nothing to replace."""
    text, count = re.subn(pattern, replacement, text, flags=re.S)
    if count == 0:
        raise RuntimeError(f"Tracey's export has changed: no {what} found")
    return text


def export(directory):
    for attempt in range(EXPORT_ATTEMPTS):
        shutil.rmtree(directory, ignore_errors=True)
        result = subprocess.run(
            ["tracey", "export", str(directory)], cwd=ROOT, text=True, capture_output=True
        )
        if result.returncode == 0 and (directory / "index.html").exists():
            return
        time.sleep(attempt + 1)
    raise RuntimeError(f"tracey export failed:\n{result.stdout}{result.stderr}")


def code_url(commit, file, line):
    return f"{REPO_URL}/blob/{commit}/{file}#L{line}"


def rule_references(spec):
    """{rule: {"impl": [(file, line)], "test": [...]}}, from the spec page's badges."""
    references = {}
    for block in re.split(r'(?=<div class="req-container )', spec)[1:]:
        rule = re.search(r'data-rule="([^"]+)"', block)[1]
        found = references.setdefault(rule, {"impl": [], "test": []})
        for kind, refs in re.findall(
            r'<span class="req-badge req-(impl|test)"[^>]*?data-all-refs="([^"]*)"', block
        ):
            pairs = [(ref["file"], ref["line"]) for ref in json.loads(html.unescape(refs))]
            found[kind] += pairs
        # Test files match two globs, so Tracey lists each reference twice.
        for kind in found:
            found[kind] = list(dict.fromkeys(found[kind]))
    return references


def gap_reasons(text):
    lines = (line.strip() for line in text.splitlines())
    return dict(line.split(None, 1) for line in lines if line and not line.startswith("#"))


def link_badges(spec, references, commit):
    """Turn each code and test badge into links, one per reference."""

    def badge(match):
        rule = re.findall(r'data-rule="([^"]+)"', spec[: match.start()])[-1]
        kind = match["kind"]
        return "".join(
            f'<a class="req-badge req-{kind}" href="{code_url(commit, file, line)}" '
            f'title="{html.escape(file)}:{line}">{match["icon"]} {Path(file).name}:{line}</a>'
            for file, line in references[rule][kind]
        )

    return replace(
        r'<span class="req-badge req-(?P<kind>impl|test)"[^>]*>(?P<icon><i [^>]*></i>)[^<]*</span>',
        badge,
        spec,
        "code badges",
    )


def link_coverage(coverage, references, gaps, commit):
    """Rebuild each row's code and test cells with links, or the gap's reason."""

    def row(match):
        rule = match["rule"]
        cells = []
        for kind, css in (("impl", "impl"), ("test", "verify")):
            links = [
                f'<a class="rule-ref {css}" href="{code_url(commit, file, line)}">'
                f"{Path(file).name}:{line}</a>"
                for file, line in references[rule][kind]
            ]
            if not links and rule in gaps:
                links = [f"Known gap: {html.escape(gaps[rule])}"] if kind == "impl" else ["Known gap"]
            cells.append(f'<td class="rule-refs">{"<br>".join(links)}</td>')
        return match["head"] + "\n  ".join(cells)

    return replace(
        r'(?P<head><a class="rule-id"[^>]*>(?P<rule>[^<]+)</a></div></td>\s*)'
        r'<td class="rule-refs">.*?</td>\s*<td class="rule-refs">.*?</td>',
        row,
        coverage,
        "coverage rows",
    )


def intro(commit):
    return (
        '<p class="report-intro">How Arena is specified and tested. Each rule links to the code '
        "that follows it and the tests that check it. Built from "
        f'<a href="{REPO_URL}/commit/{commit}">{commit[:7]}</a>.</p>'
    )


def finish_page(page, title, base_path, commit):
    page = replace(r"<title>.*?</title>", f"<title>{title}</title>", page, "title")
    page = replace(
        r'(<div class="(?:spec-page markdown|padded-page)">)',
        lambda match: match[1] + intro(commit),
        page,
        "page body",
    )
    # Links to other docs come out as absolute paths on the build machine.
    page = re.sub(
        rf'href="{re.escape(str(ROOT))}/(docs/[^"#]*?)/(#[^"]*)?"',
        lambda m: f'href="{REPO_URL}/blob/{commit}/{m[1]}.md{m[2] or ""}"',
        page,
    )
    page = page.replace(f"{ROOT}/", "")
    page = re.sub(r'(href|src)="/(?!/)', rf'\1="{base_path}/', page)
    return page.replace("</head>", f"<style>{STYLES}</style>\n</head>", 1)


def link_problems(pages, base_path):
    """Internal links that go nowhere."""
    ids = {name: set(re.findall(r'\bid="([^"]+)"', page)) for name, page in pages.items()}
    problems = set()
    for name, page in pages.items():
        for href in re.findall(r'<a [^>]*href="([^"]*)"', page):
            if href.startswith("https://"):
                continue
            path, _, fragment = html.unescape(href).partition("#")
            target = path.removeprefix(f"{base_path}/arena/server/") if path else name
            if target not in pages or (fragment and fragment not in ids[target]):
                problems.add(f"{name}: {href}")
    return sorted(problems)


def build(output, base_path, commit):
    with tempfile.TemporaryDirectory() as directory:
        site = Path(directory) / "site"
        export(site)
        subprocess.run(["tracey", "kill"], cwd=ROOT, capture_output=True)
        source = site / "arena/server"
        spec = (source / "spec.html").read_text()
        coverage = (source / "coverage.html").read_text()

        references = rule_references(spec)
        gaps = gap_reasons((ROOT / "docs/spec/accepted-gaps.txt").read_text())
        # Links to a rule use `#r--rule.id`, but the rules' ids are `r-rule.id`.
        spec = replace(r'(<div class="req-container [^>]*?id=")r-(?!-)', r"\1r--", spec, "rule ids")
        pages = {
            "spec.html": link_badges(spec, references, commit),
            "coverage.html": link_coverage(coverage, references, gaps, commit),
        }
        for name, title in PAGES.items():
            pages[name] = finish_page(pages[name], title, base_path, commit)
            (source / name).write_text(pages[name])
        index = site / "index.html"
        index.write_text(index.read_text().replace("/arena/server/", f"{base_path}/arena/server/"))

        problems = link_problems(pages, base_path)
        if problems:
            raise RuntimeError("Broken links in the report:\n" + "\n".join(problems))
        if any(str(ROOT) in page for page in pages.values()):
            raise RuntimeError("The report contains paths from the build machine")
        shutil.copytree(site, output)
    return len(references)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("output", type=Path, help="directory to create")
    parser.add_argument("--base-path", default="", help="path the site is served under, like /arena")
    args = parser.parse_args()
    if not shutil.which("tracey"):
        sys.exit("tracey is not installed. See 'Specs' in README.md.")
    if args.output.exists():
        sys.exit(f"{args.output} already exists")
    commit = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, capture_output=True, check=True
    ).stdout.strip()
    rules = build(args.output, args.base_path.rstrip("/"), commit)
    print(f"Wrote a report on {rules} rules to {args.output}")


if __name__ == "__main__":
    main()
