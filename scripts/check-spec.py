#!/usr/bin/env python3
"""Check that docs/spec, the code and the tests agree, using Tracey.

`tracey query validate` fails on unknown and outdated rule references, but not
on rules with no code or no test. This adds that check, less the rules listed
in docs/spec/accepted-gaps.txt.

With --base REF it also fails when a rule's text changed since REF without a
version bump. That needs a clean worktree at the commit being checked.
"""

import argparse
import json
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GAPS_FILE = ROOT / "docs/spec/accepted-gaps.txt"
# Tracey's daemon gives up if it isn't ready within 5 seconds, which a busy
# machine can miss.
START_ATTEMPTS = 5


def run(*command, cwd=ROOT):
    return subprocess.run(command, cwd=cwd, text=True, capture_output=True)


def query(name):
    result = run("tracey", "query", "--json", name)
    try:
        data = json.loads(result.stdout)
    except json.JSONDecodeError:
        data = None
    if result.returncode != 0 or data is None or "error" in data:
        raise RuntimeError(f"tracey query {name} failed:\n{result.stdout}{result.stderr}")
    return data


def start():
    """Start from a fresh daemon: a running one can miss replaced files."""
    run("tracey", "kill")
    for attempt in range(START_ATTEMPTS):
        try:
            return query("status")
        except RuntimeError as error:
            failure = error
            time.sleep(attempt + 1)
    raise failure


def rule_ids(data):
    """Every rule id in an `uncovered` or `untested` response."""
    return {
        rule["id"]["base"]
        for section in data["bySection"]
        for rule in section["rules"]
    }


def accepted_gaps(text):
    gaps = set()
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        rule, _, reason = line.partition(" ")
        if not reason.strip():
            raise ValueError(f"{rule} needs a reason in {GAPS_FILE.relative_to(ROOT)}")
        gaps.add(rule)
    return gaps


def gap_problems(uncovered, untested, accepted):
    problems = [f"{rule} has no code" for rule in sorted(uncovered - accepted)]
    problems += [f"{rule} has no test" for rule in sorted(untested - accepted)]
    problems += [
        f"{rule} is no longer a gap (or no longer a rule): remove it from accepted-gaps.txt"
        for rule in sorted(accepted - uncovered - untested)
    ]
    return problems


def version_problems(base):
    """Run `tracey pre-commit` as if everything since `base` were staged."""
    with tempfile.TemporaryDirectory() as directory:
        checkout = Path(directory) / "checkout"
        added = run("git", "worktree", "add", "--detach", str(checkout), "HEAD")
        if added.returncode != 0:
            raise RuntimeError(added.stderr)
        try:
            reset = run("git", "reset", "--soft", base, cwd=checkout)
            if reset.returncode != 0:
                raise RuntimeError(reset.stderr)
            result = run("tracey", "pre-commit", cwd=checkout)
        finally:
            run("git", "worktree", "remove", "--force", str(checkout))
    return [] if result.returncode == 0 else [(result.stdout + result.stderr).strip()]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", help="also check rule versions against this git ref")
    args = parser.parse_args()
    if not shutil.which("tracey"):
        sys.exit("tracey is not installed. See 'Specs' in README.md.")

    status = start()
    total = sum(impl["totalRules"] for impl in status["impls"])
    problems = [] if total else ["Tracey found no rules in docs/spec"]

    validate = run("tracey", "query", "validate")
    if validate.returncode != 0:
        problems.append((validate.stdout + validate.stderr).strip())
    accepted = accepted_gaps(GAPS_FILE.read_text())
    problems += gap_problems(
        rule_ids(query("uncovered")), rule_ids(query("untested")), accepted
    )
    if args.base:
        problems += version_problems(args.base)
    run("tracey", "kill")

    if problems:
        sys.exit("Spec check failed:\n\n" + "\n".join(problems))
    print(f"Spec check passed: {total} rules, {len(accepted)} accepted gaps.")


if __name__ == "__main__":
    main()
