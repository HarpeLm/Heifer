#!/usr/bin/env python3
"""Benchmarks heifer against ffmpeg for the README's performance table.

Run on an idle machine (no fuzzing, no build):
    ./scripts/fetch-real.sh
    cargo build --release -p heifer --example bench
    ./scripts/bench.py
Results are written to docs/benchmark.json.
"""
import json, pathlib, platform, re, statistics, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
BENCH = ROOT / "target/release/examples/bench"
REAL = ROOT / "tests/fixtures/real"
FILES = [
    ("Xiaomi, 5 MP", "heif_special__xiaomi.heic"),
    ("iPhone 13 Pro, 12 MP", "heif_other__pug.heic"),
    ("8000×6000, 48 MP", "benchmarks__image_large.heic"),
    ("Galaxy S24 Ultra, 200 MP", "heif_special__200MP.heic"),
]
RUNS = 5


def heifer_ms(path, threads=0, runs=RUNS):
    out = subprocess.run([str(BENCH), str(path), str(runs), str(threads)], capture_output=True, text=True, check=True)
    return float(out.stdout.strip())


def ffmpeg_ms(path, runs=RUNS):
    times = []
    for _ in range(runs):
        r = subprocess.run(["ffmpeg", "-hide_banner", "-benchmark", "-threads", "0", "-i", str(path),
                            "-frames:v", "1", "-f", "null", "-"], capture_output=True, text=True)
        m = re.search(r"rtime=([0-9.]+)s", r.stderr)
        if r.returncode or not m:
            return None
        times.append(float(m.group(1)) * 1000)
    return statistics.median(times)


THEMES = {
    "light": {"bg": "#ffffff", "fg": "#1f2328", "muted": "#59636e", "grid": "#d1d9e0",
              "series": ["#2f6fb3", "#9cbbe0", "#c2803a"]},
    "dark": {"bg": "#0d1117", "fg": "#e6edf3", "muted": "#9198a1", "grid": "#30363d",
             "series": ["#5b9be0", "#2f5784", "#d39a5a"]},
}


def benchmarks():
    if not BENCH.exists():
        sys.exit("build first: cargo build --release -p heifer --example bench")
    results = {}
    for label, f in FILES:
        p = REAL / f
        if not p.exists():
            sys.exit(f"missing {p}: run scripts/fetch-real.sh")
        h, h1, ff = heifer_ms(p), heifer_ms(p, 1, 3), ffmpeg_ms(p)
        print(f"{label:28} heifer {h:8.1f} ms   1 thread {h1:8.1f} ms   ffmpeg {ff if ff else 'fails'}")
        results[label] = {"heifer_ms": h, "heifer_1_thread_ms": h1, "ffmpeg_ms": ff}
    scaling = {n: heifer_ms(REAL / "heif_other__pug.heic", n) for n in [1, 2, 4, 6, 8, 10]}
    print("thread scaling (iPhone 12 MP):", {k: round(v) for k, v in scaling.items()})
    cpu = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip() or platform.processor()
    cores = subprocess.run(["sysctl", "-n", "hw.ncpu"], capture_output=True, text=True).stdout.strip()
    machine = f"{cpu}, {cores} cores"
    (ROOT / "docs/benchmark.json").write_text(json.dumps({"machine": machine, "files": results, "scaling": scaling}, indent=2))


if __name__ == "__main__":
    benchmarks()
