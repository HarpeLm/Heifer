#!/usr/bin/env python3
"""Adds the fuzzing time of Fuzz workflow runs to docs/fuzz-stats.json and the README table.

The time of a target is the duration of the "Fuzz" step of its job, read from the GitHub API.
Each run is counted once (its id is kept in the stats file), so rerunning is harmless.

Usage (needs gh, authenticated):
    scripts/fuzz-hours.py <run-id>...           # what the Fuzz workflow does after each run
    scripts/fuzz-hours.py --reset <run-id>...   # recount from zero, e.g. every run:
    scripts/fuzz-hours.py --reset $(gh run list --workflow fuzz.yml --limit 1000 --json databaseId -q '.[].databaseId')
"""
import json, pathlib, re, subprocess, sys
from datetime import datetime

ROOT = pathlib.Path(__file__).resolve().parent.parent
STATS = ROOT / "docs/fuzz-stats.json"
README = ROOT / "README.md"
START, END = "<!-- fuzz-hours:start -->", "<!-- fuzz-hours:end -->"


def ts(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00"))


def run_hours(run_id):
    """Hours of the "Fuzz" step of each `fuzz (<target>)` job of one run."""
    out = subprocess.run(
        ["gh", "api", f"repos/{{owner}}/{{repo}}/actions/runs/{run_id}/jobs?per_page=100",
         "-q", ".jobs"],
        check=True, capture_output=True, text=True, cwd=ROOT).stdout
    hours = {}
    for job in json.loads(out):
        m = re.fullmatch(r"fuzz \((\w+)\)", job["name"])
        if not m:
            continue
        for step in job["steps"]:
            if step["name"] == "Fuzz" and step["started_at"] and step["completed_at"]:
                secs = (ts(step["completed_at"]) - ts(step["started_at"])).total_seconds()
                hours[m.group(1)] = hours.get(m.group(1), 0.0) + max(secs, 0) / 3600
    return hours


def table(targets, total):
    rows = [f"| `{t}` | {h:,.0f} |" for t, h in sorted(targets.items(), key=lambda kv: -kv[1])]
    return "\n".join(["| Fuzz target | Hours |", "|---|---:|", *rows, f"| **Total** | **{total:,.0f}** |"])


def main(args):
    reset = "--reset" in args
    ids = [int(a) for a in args if a != "--reset"]
    data = json.loads(STATS.read_text())
    if reset:
        data["targets"], data["runs"] = {}, []
    targets, done = data.setdefault("targets", {}), set(data.setdefault("runs", []))
    for run_id in ids:
        if run_id in done:
            continue
        for t, h in run_hours(run_id).items():
            targets[t] = round(targets.get(t, 0.0) + h, 2)
        done.add(run_id)
    total = round(sum(targets.values()), 2)
    data.update(hours=total, message=f"{int(total):,}+ hours", runs=sorted(done))
    STATS.write_text(json.dumps(data, indent=2) + "\n")

    text = README.read_text()
    text = re.sub(r"\*\*[\d,]+\+ hours\*\* accumulated so far",
                  f"**{int(total):,}+ hours** accumulated so far", text)
    text = re.sub(f"{START}.*?{END}", f"{START}\n{table(targets, total)}\n{END}", text, flags=re.S)
    README.write_text(text)
    print(f"{len(done)} runs, {total:.0f} hours")


if __name__ == "__main__":
    main(sys.argv[1:])
