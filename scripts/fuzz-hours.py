#!/usr/bin/env python3
"""Adds the fuzzing time of Fuzz workflow runs to docs/fuzz-stats.json and docs/FUZZING.md.

The time of a target is the duration of the "Fuzz" step of its job, read from the GitHub API.
Each run is counted once (its id is kept in the stats file), so rerunning is harmless.

Usage (needs gh, authenticated):
    scripts/fuzz-hours.py <run-id>...           # what the Fuzz workflow does after each run
    scripts/fuzz-hours.py --reset <run-id>...   # recount from zero, e.g. every run:
    scripts/fuzz-hours.py --reset $(gh run list --workflow fuzz.yml --limit 1000 --json databaseId -q '.[].databaseId')

Fuzzing done elsewhere (your machine, a VPS) is declared, not measured, and kept apart from CI:
    scripts/fuzz-hours.py --add <target> <hours>   # e.g. --add hevc 8 after ./scripts/fuzz.sh 8h hevc
The sentences (README and docs/FUZZING.md) and the badge count CI hours only; the table of
docs/FUZZING.md shows CI, local and total.
"""
import json, pathlib, re, subprocess, sys
from datetime import datetime

ROOT = pathlib.Path(__file__).resolve().parent.parent
STATS = ROOT / "docs/fuzz-stats.json"
PAGES = [ROOT / "README.md", ROOT / "docs/FUZZING.md"]
START, END = "<!-- fuzz-hours:start -->", "<!-- fuzz-hours:end -->"


def ts(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00"))


def run_hours(run_id):
    """Hours of the "Fuzz" step of each `fuzz (<target>)` or `fuzz (<target>, <shard>)` job of one run."""
    out = subprocess.run(
        ["gh", "api", f"repos/{{owner}}/{{repo}}/actions/runs/{run_id}/jobs?per_page=100",
         "-q", ".jobs"],
        check=True, capture_output=True, text=True, cwd=ROOT).stdout
    hours = {}
    for job in json.loads(out):
        m = re.fullmatch(r"fuzz \((\w+)(?:,\s*\d+)?\)", job["name"])
        if not m:
            continue
        for step in job["steps"]:
            if step["name"] == "Fuzz" and step["started_at"] and step["completed_at"]:
                secs = (ts(step["completed_at"]) - ts(step["started_at"])).total_seconds()
                hours[m.group(1)] = hours.get(m.group(1), 0.0) + max(secs, 0) / 3600
    return hours


def table(ci, local):
    names = sorted(set(ci) | set(local), key=lambda t: -(ci.get(t, 0) + local.get(t, 0)))
    row = lambda name, c, l: f"| {name} | {c:,.0f} | {l:,.0f} | {c + l:,.0f} |"
    rows = [row(f"`{t}`", ci.get(t, 0), local.get(t, 0)) for t in names]
    c, l = sum(ci.values()), sum(local.values())
    return "\n".join(["| Fuzz target | CI | Local | Total |", "|---|---:|---:|---:|", *rows,
                      f"| **Total** | **{c:,.0f}** | **{l:,.0f}** | **{c + l:,.0f}** |"])


def main(args):
    data = json.loads(STATS.read_text())
    local = data.setdefault("local", {})
    if args[:1] == ["--add"]:
        if len(args) != 3:
            sys.exit("usage: fuzz-hours.py --add <target> <hours>")
        target, hours = args[1], float(args[2])
        known = set(data.get("targets", {})) | {p.stem for p in (ROOT / "fuzz/fuzz_targets").glob("*.rs")}
        if target not in known or not 0 < hours <= 24 * 30:
            sys.exit(f"unknown target or hours out of range (0, 720]: {target} {hours}")
        local[target] = round(local.get(target, 0.0) + hours, 2)
        args = []
    reset = "--reset" in args
    ids = [int(a) for a in args if a != "--reset"]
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

    for page in PAGES:
        text = page.read_text()
        text = re.sub(r"\*\*[\d,]+\+ hours\*\* accumulated so far",
                      f"**{int(total):,}+ hours** accumulated so far", text)
        text = re.sub(f"{START}.*?{END}", f"{START}\n{table(targets, local)}\n{END}", text, flags=re.S)
        page.write_text(text)
    print(f"{len(done)} runs, {total:.0f} hours")


if __name__ == "__main__":
    main(sys.argv[1:])
