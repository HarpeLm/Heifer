#!/usr/bin/env python3
"""Measures heifer against other HEIC decoders and encoders and writes docs/BENCHMARKS.md.

Runs on macOS (Apple's ImageIO, through `sips`, is the reference decoder and one of the
encoders), with ffmpeg (with libx265) and Python 3 with numpy:

    python3 benchmarks/run.py                 # everything
    python3 benchmarks/run.py --decode-only   # HEIC decoding only, in Rust and in Node
    python3 benchmarks/run.py --webp-only     # WebP only; the other results are those of the last run

The JavaScript part also needs Node and the heifer-js package built (scripts/build-npm.sh). The test images come from the system (the Portrait backgrounds of macOS) or are generated, so
the measurements can be reproduced on any Mac.
"""
import datetime, glob, json, os, platform, re, shutil, statistics, subprocess, sys
import numpy as np

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BENCH = os.path.join(ROOT, "benchmarks")
WORK = os.path.join(BENCH, "work")
HARNESS = os.path.join(BENCH, "target/release/heifer-benchmarks")
RELEASE = os.path.join(ROOT, "target/release")
PORTRAIT = "/System/Library/PrivateFrameworks/Portrait.framework/Versions/A/Resources/backgrounds/image"


def run(cmd, env=None, check=False, cwd=None):
    return subprocess.run(cmd, capture_output=True, text=True, env=env, check=check, cwd=cwd)


def build():
    run(["cargo", "build", "--release", "-q", "-p", "heifer-cli", "-p", "heifer",
         "-p", "heifer-hevc-enc", "--examples", "--bins"], check=True)
    run(["cargo", "build", "--release", "-q", "--manifest-path", os.path.join(BENCH, "Cargo.toml")],
        check=True)


def prepare():
    """Test files in WORK. Returns (heic files to decode, png images to encode)."""
    os.makedirs(WORK, exist_ok=True)
    w = lambda name: os.path.join(WORK, name)
    heifer = os.path.join(RELEASE, "heifer")
    photos = sorted(glob.glob(f"{PORTRAIT}/*.heic"))
    if not photos:
        sys.exit("macOS Portrait backgrounds not found")
    if not os.path.exists(w("photo.png")):
        run(["sips", "-s", "format", "png", photos[1], "--out", w("photo.png")], check=True)
        run(["sips", "-z", "3024", "4032", w("photo.png"), "--out", w("photo12.png")], check=True)
        run(["sips", "-s", "format", "heic", "-s", "formatOptions", "80", w("photo12.png"),
             "--out", w("apple12.heic")], check=True)
        run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=1280x720",
             "-frames:v", "1", w("graphics.png")], check=True)
        run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i",
             "testsrc2=size=1501x999,format=rgba,geq=r='r(X,Y)':g='g(X,Y)':b='b(X,Y)':"
             "a='if(lt(X,750),255,128*(1+sin(Y/40)))'", "-frames:v", "1", w("alpha.png")], check=True)
        run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i",
             "gradients=s=1600x900:c0=0x203050:c1=0xe0a070:n=2:seed=3", "-frames:v", "1",
             "-pix_fmt", "rgb48be", w("gradient16.png")], check=True)
        for src, out in [("photo12.png", "heifer12.heic"), ("alpha.png", "alpha.heic"),
                         ("gradient16.png", "gradient10.heic")]:
            run([heifer, w(src), w(out), "-f"], check=True)
    decode_set = photos + [w("apple12.heic"), w("heifer12.heic"), w("alpha.heic"), w("gradient10.heic")]
    encode_set = [w("photo.png"), w("graphics.png"), w("photo12.png")]
    return decode_set, encode_set


def apple_rgb(heic, size):
    png = os.path.join(WORK, os.path.basename(heic) + ".apple.png")  # the system folder is read-only
    run(["sips", "-s", "format", "png", heic, "--out", png])
    raw = run_bytes(["ffmpeg", "-loglevel", "error", "-i", png, "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
    a = np.frombuffer(raw, np.uint8)
    w, h = size
    return a.reshape(h, w, 3) if a.size == w * h * 3 else None


def run_bytes(cmd):
    return subprocess.run(cmd, capture_output=True).stdout


def psnr(a, b):
    mse = np.mean((a.astype(np.float64) - b.astype(np.float64)) ** 2)
    return 99.0 if mse == 0 else 10 * np.log10(255 ** 2 / mse)


def bench_decode(files, threads_all):
    """{decoder: {file: {"t1", "tall", "psnr", "err"}}}"""
    out_dir = os.path.join(WORK, "decoded")
    results = {}
    for f in files:
        per = {}
        for threads in (1, threads_all):
            env = dict(os.environ, RAYON_NUM_THREADS=str(threads))
            lines = run([HARNESS, "decode", f, str(threads), out_dir], env=env).stdout.splitlines()
            for line in lines:
                parts = line.split("\t")
                r = per.setdefault(parts[0], {})
                if parts[1] in ("ERR", "PANIC"):
                    r["err"] = parts[1] + (": " + parts[2] if len(parts) > 2 else "")
                else:
                    r["t1" if threads == 1 else "tall"] = float(parts[1])
                    r["size"] = tuple(map(int, parts[2].split("x")))
        sizes = [r["size"] for r in per.values() if "size" in r]
        ref = apple_rgb(f, sizes[0]) if sizes else None
        for name, r in per.items():
            if "size" in r and ref is not None and r["size"] == sizes[0]:
                px = np.fromfile(os.path.join(out_dir, f"{name}.rgba"), np.uint8)
                w, h = r["size"]
                if px.size == w * h * 4:
                    r["psnr"] = psnr(px.reshape(h, w, 4)[:, :, :3], ref)
            results.setdefault(name, {})[os.path.basename(f)] = r
    return results


# Decoders that always use every core, so have no one-thread time.
ALL_CORES = {"heif-oxide"}
JS_DIR = os.path.join(BENCH, "js")


def bench_js(files):
    """{decoder: {file: {"ms", "psnr"}}, "_versions": {...}}: heifer-js and the libheif-based
    decoders of npm, in Node. Fidelity against Apple's output converted to sRGB, what a web page
    shows: libheif leaves Display P3 colours unconverted."""
    if shutil.which("node") is None or not os.path.exists(os.path.join(ROOT, "npm/pkg/wasm.js")):
        return None
    if not os.path.isdir(os.path.join(JS_DIR, "node_modules")):
        run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], check=True, cwd=JS_DIR)
    out_dir = os.path.join(WORK, "js")
    os.makedirs(out_dir, exist_ok=True)
    lines = run(["node", os.path.join(JS_DIR, "bench.mjs"), out_dir, *files]).stdout.splitlines()
    srgb = "/System/Library/ColorSync/Profiles/sRGB Profile.icc"
    results = {}
    for line in lines:
        f, name, ms, size = line.split("\t")
        r = results.setdefault(name, {})[f] = {}
        if ms == "ERR":
            r["err"] = size
            continue
        r["ms"] = float(ms)
        w, h = map(int, size.split("x"))
        heic = next(p for p in files if os.path.basename(p) == f)
        png = os.path.join(out_dir, f + ".apple-srgb.png")
        run(["sips", "-s", "format", "png", "-m", srgb, heic, "--out", png])
        ref = np.frombuffer(run_bytes(["ffmpeg", "-loglevel", "error", "-i", png, "-f", "rawvideo",
                                       "-pix_fmt", "rgb24", "-"]), np.uint8)
        px = np.fromfile(os.path.join(out_dir, f"{f}.{name.split(' ')[0]}.rgba"), np.uint8)
        if ref.size == w * h * 3 and px.size == w * h * 4:
            r["psnr"] = psnr(px.reshape(h, w, 4)[:, :, :3], ref.reshape(h, w, 3))
    lock = json.load(open(os.path.join(JS_DIR, "package-lock.json")))["packages"]
    results["_versions"] = {
        "heifer-js": json.load(open(os.path.join(ROOT, "npm/package.json")))["version"],
        **{k.split("/")[-1]: v["version"] for k, v in lock.items() if k.startswith("node_modules/")},
    }
    return results


def bd_rate(ref, test):
    """Average size difference (%) of `test` against `ref` at equal PSNR (Bjøntegaard)."""
    ref, test = sorted(ref, key=lambda p: p[1]), sorted(test, key=lambda p: p[1])
    r1, p1 = np.log([p[0] for p in ref]), [p[1] for p in ref]
    r2, p2 = np.log([p[0] for p in test]), [p[1] for p in test]
    f1, f2 = np.polyfit(p1, r1, 3), np.polyfit(p2, r2, 3)
    lo, hi = max(min(p1), min(p2)), min(max(p1), max(p2))
    if hi <= lo:
        return None
    i1 = np.polyval(np.polyint(f1), hi) - np.polyval(np.polyint(f1), lo)
    i2 = np.polyval(np.polyint(f2), hi) - np.polyval(np.polyint(f2), lo)
    return (np.exp((i2 - i1) / (hi - lo)) - 1) * 100


def ssim_db(s):
    """Maps SSIM in [0, 1] to -10 * log10(1 - s) so Bjøntegaard interpolation is linear."""
    return -10.0 * float(np.log10(max(1.0 - s, 1e-6)))


def rgb_psnr(src, png):
    out = run(["ffmpeg", "-hide_banner", "-i", src, "-i", png, "-lavfi",
               "[0]format=rgb24[a];[1]format=rgb24[b];[a][b]psnr", "-f", "null", "-"]).stderr
    m = re.search(r"average:([\d.]+)", out)
    return float(m.group(1)) if m else None


def rgb_ssim(src, png):
    out = run(["ffmpeg", "-hide_banner", "-i", src, "-i", png, "-lavfi",
               "[0]format=rgb24[a];[1]format=rgb24[b];[a][b]ssim", "-f", "null", "-"]).stderr
    m = re.search(r"All:([\d.]+)", out)
    return float(m.group(1)) if m else None


def still265_one_thread(src, out_dir):
    """{(encoder, quality): ms} of still265 limited to one thread: by default it uses every core."""
    shutil.rmtree(out_dir, ignore_errors=True)
    env = dict(os.environ, BPG_ENC_THREADS="1")
    times = {}
    for line in run([HARNESS, "encode", src, out_dir], env=env).stdout.splitlines():
        parts = line.split("\t")
        if len(parts) == 6 and parts[0].startswith("still265"):
            times[(parts[0], parts[1])] = float(parts[3])
    shutil.rmtree(out_dir, ignore_errors=True)
    return times


def bench_encode(images):
    """{image: {encoder: {"points": [(size, psnr_heifer, psnr_apple)], "ms", "ms1"}}}"""
    heic2png = os.path.join(RELEASE, "examples/heic2png")
    results = {}
    for src in images:
        name = os.path.splitext(os.path.basename(src))[0]
        out_dir = os.path.join(WORK, "encoded", name)
        shutil.rmtree(out_dir, ignore_errors=True)
        os.makedirs(out_dir)
        files = []  # (encoder, path, ms, ms1)
        one_thread = still265_one_thread(src, out_dir + "-1t")
        for line in run([HARNESS, "encode", src, out_dir]).stdout.splitlines():
            parts = line.split("\t")
            if len(parts) == 6:
                ms1 = float(parts[4]) if parts[4] != "-" else one_thread.get((parts[0], parts[1]))
                files.append((parts[0], parts[5], float(parts[3]), ms1))
        for q in (30, 50, 70, 85, 95):
            path = os.path.join(out_dir, f"apple_q{q}.heic")
            t = datetime.datetime.now()
            run(["sips", "-s", "format", "heic", "-s", "formatOptions", str(q), src, "--out", path])
            files.append(("apple", path, (datetime.datetime.now() - t).total_seconds() * 1000, None))
        per = {}
        for enc, path, ms, ms1 in files:
            run([heic2png, path, path + ".heifer.png"])
            run(["sips", "-s", "format", "png", path, "--out", path + ".apple.png"])
            point = (os.path.getsize(path), rgb_psnr(src, path + ".heifer.png"),
                     rgb_psnr(src, path + ".apple.png"))
            e = per.setdefault(enc, {"points": [], "ms": [], "ms1": []})
            e["points"].append(point)
            e["ms"].append(ms)
            if ms1 is not None:
                e["ms1"].append(ms1)
        results[name] = per
    return results


def bench_x265(image):
    """BD-rate of heifer's HEVC encoder vs x265 presets, on YUV (PSNR 6:1:1 and SSIM), if available."""
    if "libx265" not in run(["ffmpeg", "-hide_banner", "-encoders"]).stdout:
        return None
    yuv = os.path.join(WORK, "x265.yuv")
    probe = run(["ffprobe", "-v", "error", "-show_entries", "stream=width,height", "-of", "csv=p=0", image])
    w, h = map(int, probe.stdout.strip().split(","))
    w, h = w - w % 2, h - h % 2
    run(["ffmpeg", "-loglevel", "error", "-y", "-i", image, "-vf", f"crop={w}:{h}:0:0",
         "-pix_fmt", "yuv420p", "-f", "rawvideo", yuv], check=True)

    def yuv_psnr(stream):
        out = run(["ffmpeg", "-hide_banner", "-f", "rawvideo", "-s", f"{w}x{h}", "-pix_fmt", "yuv420p",
                   "-i", yuv, "-i", stream, "-lavfi", "psnr", "-f", "null", "-"]).stderr
        y, u, v = map(float, re.search(r"y:([\d.]+) u:([\d.]+) v:([\d.]+)", out).groups())
        return (6 * y + u + v) / 8

    def yuv_ssim(stream):
        out = run(["ffmpeg", "-hide_banner", "-f", "rawvideo", "-s", f"{w}x{h}", "-pix_fmt", "yuv420p",
                   "-i", yuv, "-i", stream, "-lavfi", "ssim", "-f", "null", "-"]).stderr
        m = re.search(r"All:([\d.]+)", out)
        return float(m.group(1)) if m else None

    stream = os.path.join(WORK, "x.hevc")
    heifer = []
    for qp in (22, 27, 32, 37):
        run([os.path.join(RELEASE, "examples/encode_yuv"), yuv, str(w), str(h), str(qp), stream], check=True)
        size = os.path.getsize(stream)
        heifer.append((size, size * 8 / (w * h), yuv_psnr(stream), yuv_ssim(stream)))
    out = {}
    for preset in ("ultrafast", "medium", "slow"):
        pts = []
        for crf in (16, 20, 24, 28, 32, 36):
            run(["ffmpeg", "-loglevel", "error", "-y", "-f", "rawvideo", "-s", f"{w}x{h}", "-pix_fmt",
                 "yuv420p", "-i", yuv, "-c:v", "libx265", "-preset", preset, "-x265-params",
                 f"crf={crf}:keyint=1:log-level=0:info=0", "-frames:v", "1", stream], check=True)
            size = os.path.getsize(stream)
            pts.append((size, size * 8 / (w * h), yuv_psnr(stream), yuv_ssim(stream)))
        out[preset] = {
            "psnr_bd": bd_rate([(p[0], p[2]) for p in pts], [(p[0], p[2]) for p in heifer]),
            "ssim_bd": bd_rate(
                [(p[0], ssim_db(p[3])) for p in pts if p[3] is not None],
                [(p[0], ssim_db(p[3])) for p in heifer if p[3] is not None],
            ),
            "points": pts,
            "heifer": heifer,
        }
    return out


def versions():
    lock = open(os.path.join(BENCH, "Cargo.lock")).read()
    v = {}
    for name in ("heic-rs", "heic", "heic-decoder", "heif-oxide", "zune-heic", "still265", "imgalifier-heif",
                 "imgalifier-avif"):
        m = re.search(rf'name = "{name}"\nversion = "([^"]+)"', lock)
        v[name] = m.group(1) if m else "?"
    heifer = re.search(r'version = "([^"]+)"', open(os.path.join(ROOT, "Cargo.toml")).read()).group(1)
    ffmpeg = run(["ffmpeg", "-version"]).stdout.split("\n")[0].split(" ")[2]
    return heifer, v, ffmpeg


REAL_FILES = [
    ("Xiaomi, 5 MP", "heif_special__xiaomi.heic"),
    ("iPhone 13 Pro, 12 MP", "heif_other__pug.heic"),
    ("8000×6000, 48 MP", "benchmarks__image_large.heic"),
    ("Galaxy S24 Ultra, 200 MP", "heif_special__200MP.heic"),
]

BENCH_EX = os.path.join(RELEASE, "examples/bench")
HEIFER_CLI = os.path.join(RELEASE, "heifer")


def tool_version(args, pattern):
    out = run(args).stdout + run(args).stderr
    m = re.search(pattern, out)
    return m.group(1) if m else "?"


def median_time(cmd, out_path=None, runs=5):
    """Median wall time of `cmd`, removing `out_path` before each run."""
    times = []
    for _ in range(runs):
        if out_path and os.path.exists(out_path):
            os.remove(out_path)
        t = datetime.datetime.now()
        if run(cmd).returncode:
            return None
        times.append((datetime.datetime.now() - t).total_seconds() * 1000)
    return statistics.median(times)


def bench_libheif(image, threads):
    """heifer against libheif (heif-convert / heif-enc), on real photos and on `image`."""
    if not (shutil.which("heif-convert") and shutil.which("heif-enc")):
        return None
    out = os.path.join(WORK, "libheif")
    os.makedirs(out, exist_ok=True)
    version = {
        "libheif": tool_version(["heif-convert", "--version"], r"(\d+\.\d+\.\d+)"),
        "libde265": tool_version(["heif-convert", "--list-decoders"], r"libde265.*?version (\d+\.\d+\.\d+)"),
        "x265": tool_version(["heif-enc", "--list-encoders"], r"x265.*?\((\d+\.\d+)"),
    }
    decode = []
    for label, name in REAL_FILES:
        src = os.path.join(ROOT, "tests/fixtures/real", name)
        if not os.path.exists(src):
            return None
        apple = os.path.join(out, name + ".apple.png")
        run(["sips", "-s", "format", "png", src, "--out", apple])
        heifer_png = os.path.join(out, name + ".heifer.png")
        libheif_png = os.path.join(out, name + ".libheif.png")
        pure = run([BENCH_EX, src, "5", str(threads)]).stdout.strip()
        row = {
            "label": label,
            "heifer_ms": float(pure) if pure else None,
            "heifer_cli_ms": median_time([HEIFER_CLI, src, heifer_png, "-f"], heifer_png),
            "libheif_cli_ms": median_time(["heif-convert", "--png-compression-level", "1", src,
                                          libheif_png], libheif_png),
            "heifer_psnr": rgb_psnr(apple, heifer_png) if os.path.exists(heifer_png) else None,
            "libheif_psnr": rgb_psnr(apple, libheif_png) if os.path.exists(libheif_png) else None,
        }
        print(f"libheif decode {label:26} heifer {row['heifer_ms']} ms, "
              f"CLI {row['heifer_cli_ms']} / {row['libheif_cli_ms']} ms")
        decode.append(row)

    encode_dir = os.path.join(out, "encode")
    os.makedirs(encode_dir, exist_ok=True)
    probe = run(["ffprobe", "-v", "error", "-show_entries", "stream=width,height", "-of", "csv=p=0", image])
    img_w, img_h = map(int, probe.stdout.strip().split(","))

    def encode_point(encoder, q):
        heic = os.path.join(encode_dir, f"{encoder}_q{q}.heic")
        png = heic + ".png"
        if encoder == "heifer":
            ms = median_time([HEIFER_CLI, image, heic, "-q", str(q), "-f"], heic, 3)
        else:
            ms = median_time(["heif-enc", image, "-q", str(q), "-o", heic], heic, 3)
        if ms is None or not os.path.exists(heic):
            return None
        if os.path.exists(png):
            os.remove(png)
        run([HEIFER_CLI, heic, png, "-f"])
        size = os.path.getsize(heic)
        p = rgb_psnr(image, png) if os.path.exists(png) else None
        s = rgb_ssim(image, png) if os.path.exists(png) else None
        return {"q": q, "size": size, "bpp": size * 8 / (img_w * img_h), "psnr": p, "ssim": s, "ms": ms}

    heifer_points = [p for q in (40, 60, 75, 85, 95) if (p := encode_point("heifer", q))]
    libheif_points = [p for q in (30, 40, 50, 60, 70, 80) if (p := encode_point("libheif", q))]
    bd = None
    bd_ssim = None
    if len(heifer_points) >= 3 and len(libheif_points) >= 3:
        bd = bd_rate([(p["size"], p["psnr"]) for p in heifer_points if p["psnr"] is not None],
                     [(p["size"], p["psnr"]) for p in libheif_points if p["psnr"] is not None])
        bd_ssim = bd_rate(
            [(p["size"], ssim_db(p["ssim"])) for p in heifer_points if p["ssim"] is not None],
            [(p["size"], ssim_db(p["ssim"])) for p in libheif_points if p["ssim"] is not None],
        )
    print(f"libheif encode: BD-rate PSNR {bd:+.1f}%" if bd is not None else "libheif encode: no overlap")
    if bd_ssim is not None:
        print(f"libheif encode: BD-rate SSIM {bd_ssim:+.1f}%")
    return {"version": version, "decode": decode, "image": os.path.basename(image),
            "encode": {"heifer": heifer_points, "libheif": libheif_points,
                       "bd_rate": bd, "bd_rate_ssim": bd_ssim}}


def pan_frames(photo):
    """10 frames of 640x360, that pan over `photo`."""
    seq_dir = os.path.join(WORK, "pan")
    os.makedirs(seq_dir, exist_ok=True)
    frames = []
    for i in range(10):
        fp = os.path.join(seq_dir, f"f_{i:02d}.png")
        if not os.path.exists(fp):
            run(["ffmpeg", "-loglevel", "error", "-y", "-i", photo,
                 "-vf", f"crop=640:360:{i * 8}:{i * 4}", fp], check=True)
        frames.append(fp)
    return frames


def bench_avif(images, threads):
    """AVIF still & .avis sequence benchmarks against avifenc/avifdec, dav1d, ravif, SvtAv1EncApp."""
    tools = {
        "avifenc": shutil.which("avifenc"),
        "avifdec": shutil.which("avifdec"),
        "dav1d": shutil.which("dav1d"),
        "ravif": shutil.which("ravif"),
        "rav1e": shutil.which("rav1e"),
        "svt": shutil.which("SvtAv1EncApp"),
    }
    if not any(tools.values()):
        return None
    out = os.path.join(WORK, "avif")
    os.makedirs(out, exist_ok=True)
    versions_info = {}
    if tools["avifenc"]:
        versions_info["libavif"] = tool_version(["avifenc", "--version"], r"Version:\s*([^\s]+)")
        versions_info["aom"] = tool_version(["avifenc", "--version"], r"aom \[enc/dec\]:([^)\s]+)")
    if tools["dav1d"]:
        versions_info["dav1d"] = tool_version(["dav1d", "--version"], r"(\d+\.\d+\.\d+)")
    if tools["ravif"]:
        versions_info["ravif"] = tool_version(["ravif", "--version"], r"(\d+\.\d+\.\d+)")
    if tools["svt"]:
        versions_info["svt-av1"] = tool_version(["SvtAv1EncApp", "--version"], r"v(\d+\.\d+\.\d+)")

    # 1. Still AVIF decode across test images.
    decode_rows = []
    for src in images:
        name = os.path.splitext(os.path.basename(src))[0]
        avif = os.path.join(out, f"{name}_ref.avif")
        if tools["avifenc"]:
            run(["avifenc", "-s", "6", "-q", "80", src, avif], check=True)
        else:
            run([HEIFER_CLI, src, avif, "-q", "80", "-f"], check=True)
        heifer_png = os.path.join(out, f"{name}_heifer_dec.png")
        heifer_ms = median_time([HEIFER_CLI, avif, heifer_png, "-f"], heifer_png)
        avifdec_ms = None
        avifdec_psnr = None
        if tools["avifdec"]:
            ad_png = os.path.join(out, f"{name}_avifdec.png")
            avifdec_ms = median_time(["avifdec", avif, ad_png], ad_png)
            if os.path.exists(ad_png):
                avifdec_psnr = rgb_psnr(src, ad_png)
        dav1d_ms = None
        heifer_yuv_ms = None
        ivf = os.path.join(out, f"{name}_ref.ivf")
        if run(["ffmpeg", "-loglevel", "error", "-y", "-i", avif, "-c:v", "copy", "-f", "ivf", ivf]).returncode == 0:
            if tools["dav1d"]:
                dav1d_ms = median_time(["dav1d", "-i", ivf, "-o", "/dev/null", "--threads", str(threads), "-q"])
            out_yuv = run([HARNESS, "av1-yuv", ivf, str(threads), "15"], env=dict(os.environ, RAYON_NUM_THREADS=str(threads))).stdout
            m = re.search(r"median\s+([0-9.]+)\s+ms", out_yuv)
            if m:
                heifer_yuv_ms = float(m.group(1))
        heifer_psnr = rgb_psnr(src, heifer_png) if os.path.exists(heifer_png) else None
        # In-process decode to RGBA (no PNG), heifer against imgalifier-avif (vendored rav1d).
        lib = {}
        lib_dir = os.path.join(out, "lib")
        env = dict(os.environ, RAYON_NUM_THREADS=str(threads))
        for line in run([HARNESS, "decode", avif, str(threads), lib_dir, "heifer8,imgalifier-avif"],
                        env=env).stdout.splitlines():
            parts = line.split("\t")
            if parts[1] in ("ERR", "PANIC"):
                lib[parts[0]] = {"err": parts[1]}
                continue
            w, h = map(int, parts[2].split("x"))
            ref = np.frombuffer(run_bytes(["ffmpeg", "-loglevel", "error", "-i", src, "-f", "rawvideo",
                                           "-pix_fmt", "rgb24", "-"]), np.uint8)
            px = np.fromfile(os.path.join(lib_dir, f"{parts[0]}.rgba"), np.uint8)
            ok = ref.size == w * h * 3 and px.size == w * h * 4
            lib[parts[0]] = {"ms": float(parts[1]),
                             "psnr": psnr(px.reshape(h, w, 4)[:, :, :3], ref.reshape(h, w, 3)) if ok else None}
        print(f"avif decode {name:10} heifer {fmt_ms(heifer_ms)}, avifdec {fmt_ms(avifdec_ms)}, dav1d {fmt_ms(dav1d_ms)}, "
              f"heifer-av1-dec(yuv) {fmt_ms(heifer_yuv_ms)}, in-process heifer {lib.get('heifer8')}, imgalifier {lib.get('imgalifier-avif')}")
        decode_rows.append({
            "label": name,
            "size": os.path.getsize(avif),
            "heifer_ms": heifer_ms,
            "avifdec_ms": avifdec_ms,
            "dav1d_ms": dav1d_ms,
            "heifer_yuv_ms": heifer_yuv_ms,
            "heifer_psnr": heifer_psnr,
            "avifdec_psnr": avifdec_psnr,
            "heifer_lib_ms": lib.get("heifer8", {}).get("ms"),
            "imgalifier_ms": lib.get("imgalifier-avif", {}).get("ms"),
            "imgalifier_psnr": lib.get("imgalifier-avif", {}).get("psnr"),
        })

    # 2. Still AVIF encode on photo.png (1920x1080).
    photo = images[0]
    probe = run(["ffprobe", "-v", "error", "-show_entries", "stream=width,height", "-of", "csv=p=0", photo])
    img_w, img_h = map(int, probe.stdout.strip().split(","))
    enc_dir = os.path.join(out, "encode")
    os.makedirs(enc_dir, exist_ok=True)

    def eval_avif_point(tag, q, avif_path, ms):
        if ms is None or not os.path.exists(avif_path):
            return None
        png = avif_path + ".png"
        if os.path.exists(png):
            os.remove(png)
        run([HEIFER_CLI, avif_path, png, "-f"])
        size = os.path.getsize(avif_path)
        return {
            "q": q,
            "size": size,
            "bpp": size * 8 / (img_w * img_h),
            "psnr": rgb_psnr(photo, png) if os.path.exists(png) else None,
            "ssim": rgb_ssim(photo, png) if os.path.exists(png) else None,
            "ms": ms,
        }

    encode_series = {}
    for preset in ("medium", "fast"):
        pts = []
        for q in (40, 60, 75, 85, 95):
            p_out = os.path.join(enc_dir, f"heifer_{preset}_q{q}.avif")
            ms = median_time([HEIFER_CLI, photo, p_out, "-q", str(q), "--speed", preset, "-f"], p_out, 3)
            if pt := eval_avif_point(f"heifer-{preset}", q, p_out, ms):
                pts.append(pt)
        encode_series[f"heifer-{preset}"] = pts

    if tools["avifenc"]:
        pts = []
        for q in (30, 45, 60, 75, 90):
            p_out = os.path.join(enc_dir, f"avifenc_q{q}.avif")
            ms = median_time(["avifenc", "-s", "6", "-q", str(q), photo, p_out], p_out, 3)
            if pt := eval_avif_point("avifenc", q, p_out, ms):
                pts.append(pt)
        encode_series["avifenc (aom s6)"] = pts

    if tools["ravif"]:
        pts = []
        for q in (40, 60, 75, 85, 95):
            p_out = os.path.join(enc_dir, f"ravif_q{q}.avif")
            ms = median_time(["ravif", "-s", "6", "-q", str(q), "-o", p_out, photo], p_out, 3)
            if pt := eval_avif_point("ravif", q, p_out, ms):
                pts.append(pt)
        encode_series["ravif (rav1e s6)"] = pts

    if tools["svt"]:
        y4m = os.path.join(enc_dir, "photo.y4m")
        run(["ffmpeg", "-loglevel", "error", "-y", "-i", photo, "-pix_fmt", "yuv420p", y4m], check=True)
        pts = []
        for crf in (24, 30, 36, 42, 48):
            ivf = os.path.join(enc_dir, f"svt_crf{crf}.ivf")
            ms = median_time(["SvtAv1EncApp", "-i", y4m, "--preset", "6", "--crf", str(crf), "-b", ivf], ivf, 3)
            if ms is not None and os.path.exists(ivf):
                png = ivf + ".png"
                run(["ffmpeg", "-loglevel", "error", "-y", "-i", ivf, png], check=True)
                size = os.path.getsize(ivf)
                pts.append({
                    "q": f"crf {crf}",
                    "size": size,
                    "bpp": size * 8 / (img_w * img_h),
                    "psnr": rgb_psnr(photo, png) if os.path.exists(png) else None,
                    "ssim": rgb_ssim(photo, png) if os.path.exists(png) else None,
                    "ms": ms,
                })
        encode_series["svt-av1 (p6, ivf)"] = pts

    ref_pts = encode_series["heifer-medium"]
    ref_psnr = [(p["size"], p["psnr"]) for p in ref_pts if p["psnr"] is not None]
    ref_ssim = [(p["size"], ssim_db(p["ssim"])) for p in ref_pts if p["ssim"] is not None]
    encode_summary = []
    for name, pts in encode_series.items():
        if name == "heifer-medium":
            bd_p = bd_s = None
        else:
            bd_p = bd_rate(ref_psnr, [(p["size"], p["psnr"]) for p in pts if p["psnr"] is not None]) if len(pts) >= 3 else None
            bd_s = bd_rate(ref_ssim, [(p["size"], ssim_db(p["ssim"])) for p in pts if p["ssim"] is not None]) if len(pts) >= 3 else None
        avg_ms = statistics.mean([p["ms"] for p in pts]) if pts else None
        encode_summary.append({"name": name, "bd_psnr": bd_p, "bd_ssim": bd_s, "avg_ms": avg_ms, "points": pts})
        print(f"avif encode {name:18} avg {fmt_ms(avg_ms)} BD-PSNR={bd_p} BD-SSIM={bd_s}")

    # 3. .avis sequence encode & decode.
    seq_dir = os.path.join(out, "seq")
    os.makedirs(seq_dir, exist_ok=True)
    seq_frames = pan_frames(photo)

    avis_rows = []
    for q_val, label in [("60", "heifer (medium, q=60)"), ("85", "heifer (medium, q=85)")]:
        h_avis = os.path.join(seq_dir, f"heifer_q{q_val}.avis")
        h_enc_ms = median_time(
            [HEIFER_CLI, *seq_frames, h_avis, "-q", q_val, "--speed", "medium", "--fps", "25", "-f"],
            h_avis, 3,
        )
        h_dec_dir = os.path.join(seq_dir, f"heifer_dec_{q_val}")
        os.makedirs(h_dec_dir, exist_ok=True)
        h_dec_png = os.path.join(h_dec_dir, "out.png")
        h_dec_ms = median_time([HEIFER_CLI, h_avis, "--frames", h_dec_png, "-f"], None, 3)
        h_seq_psnrs = [rgb_psnr(seq_frames[i], os.path.join(h_dec_dir, f"out-{i + 1:03d}.png"))
                       for i in range(len(seq_frames))
                       if os.path.exists(os.path.join(h_dec_dir, f"out-{i + 1:03d}.png"))]
        avis_rows.append({
            "name": label,
            "size": os.path.getsize(h_avis) if os.path.exists(h_avis) else None,
            "enc_ms": h_enc_ms,
            "dec_ms": h_dec_ms,
            "psnr": statistics.mean(h_seq_psnrs) if h_seq_psnrs else None,
        })

    if tools["avifenc"]:
        a_avis = os.path.join(seq_dir, "avifenc.avis")
        a_enc_ms = median_time(["avifenc", "-s", "6", "-q", "60", "--fps", "25", *seq_frames, a_avis], a_avis, 3)
        a_dec_ms = None
        if os.path.exists(a_avis):
            a_dec_dir = os.path.join(seq_dir, "avif_dec")
            os.makedirs(a_dec_dir, exist_ok=True)
            a_dec_ms = median_time([HEIFER_CLI, a_avis, "--frames", os.path.join(a_dec_dir, "out.png"), "-f"], None, 3)
            a_seq_psnrs = [rgb_psnr(seq_frames[i], os.path.join(a_dec_dir, f"out-{i + 1:03d}.png"))
                           for i in range(len(seq_frames))
                           if os.path.exists(os.path.join(a_dec_dir, f"out-{i + 1:03d}.png"))]
        else:
            a_seq_psnrs = []
        avis_rows.append({
            "name": "avifenc (aom s6, q=60)",
            "size": os.path.getsize(a_avis) if os.path.exists(a_avis) else None,
            "enc_ms": a_enc_ms,
            "dec_ms": a_dec_ms,
            "psnr": statistics.mean(a_seq_psnrs) if a_seq_psnrs else None,
        })

    return {
        "versions": versions_info,
        "decode": decode_rows,
        "encode_image": os.path.basename(photo),
        "encode": encode_summary,
        "avis": avis_rows,
    }


def bench_webp(images, threads):
    """WebP decoding and encoding against libwebp (`cwebp`, `dwebp`). Its tools print the time of the
    codec alone (`-v`), which is compared with heifer's in-process time; `-mt` is their only thread
    setting."""
    if not all(shutil.which(tool) for tool in ("cwebp", "dwebp", "img2webp")):
        return None
    out = os.path.join(WORK, "webp")
    os.makedirs(out, exist_ok=True)
    photo, graphics, photo12, alpha = images
    stem = lambda path: os.path.splitext(os.path.basename(path))[0]

    def tool_ms(cmd, runs):
        times = []
        run(cmd, check=True)
        for _ in range(runs):
            r = run(cmd, check=True)
            times.append(float(re.search(r"Time to (?:en|de)code picture: ([\d.]+)s", r.stderr + r.stdout).group(1)) * 1000)
        return statistics.median(times)

    # 1. Decoding to RGBA, of files made by libwebp's tools.
    files = []
    for label, src, args in [("lossy, 2 MP", photo, ["-q", "80"]), ("lossy, 12 MP", photo12, ["-q", "80"]),
                             ("lossy with alpha", alpha, ["-q", "80"]), ("lossless photo", photo, ["-lossless"]),
                             ("lossless graphics", graphics, ["-lossless"])]:
        webp = os.path.join(out, label.replace(" ", "_").replace(",", "") + ".webp")
        run(["cwebp", "-quiet", *args, src, "-o", webp], check=True)
        files.append((label, webp, "heifer-webp"))
    for label, args in [("lossy animation, 10 frames", ["-lossy", "-q", "75"]),
                        ("lossless animation, 10 frames", ["-lossless"])]:
        webp = os.path.join(out, label.split(",")[0].replace(" ", "_") + ".webp")
        run(["img2webp", *args, "-d", "40", *pan_frames(photo), "-o", webp], check=True)
        files.append((label, webp, "heifer-webp-animation"))
    decode_rows = []
    for label, webp, decoder in files:
        row = {"label": label, "size": os.path.getsize(webp)}
        # The first decoding after a pause is slower: not measured, as for dwebp below.
        run([HARNESS, "decode", webp, "1", out, decoder])
        for key, n in (("t1", 1), ("tall", threads)):
            name, *rest = run([HARNESS, "decode", webp, str(n), out, decoder]).stdout.strip().split("\t")
            if rest[0] in ("ERR", "PANIC"):
                row["err"] = " ".join(rest)
            else:
                row[key] = float(rest[0])
        # dwebp does not read animations.
        if decoder == "heifer-webp" and "err" not in row:
            row["dwebp_t1"] = tool_ms(["dwebp", "-v", "-pam", webp], 5)
            row["dwebp_tall"] = tool_ms(["dwebp", "-v", "-mt", "-pam", webp], 5)
            pam = os.path.join(out, "dwebp.pam")
            run(["dwebp", "-quiet", "-pam", webp, "-o", pam], check=True)
            pixels = open(pam, "rb").read().split(b"ENDHDR\n", 1)[1]
            row["same"] = pixels == open(os.path.join(out, f"{decoder}.rgba"), "rb").read()
        print(f"webp decode {label:30} {row}")
        decode_rows.append(row)

    def encoded(src, mode, cwebp):
        """[(encoder, quality, path, ms on every core, ms on one)] for one image."""
        enc_dir = os.path.join(out, f"{stem(src)}-{mode}")
        points = []
        for line in run([HARNESS, "webp-encode", src, enc_dir, mode], check=True).stdout.splitlines():
            name, q, _, ms, ms1, path = line.split("\t")
            points.append((name, int(q), path, float(ms), float(ms1)))
        for name, q, args in cwebp:
            path = os.path.join(enc_dir, f"{name.replace(' ', '')}_q{q}.webp")
            cmd = ["cwebp", "-v", *args, src, "-o", path]
            points.append((name, q, path, tool_ms([*cmd, "-mt"], 3), tool_ms(cmd, 3)))
        return points

    # 2. Lossy encoding: size at equal quality.
    series = {}
    lossy = [(f"cwebp -m {m}", q, ["-m", m, "-q", str(q)]) for m in ("4", "6") for q in (40, 60, 75, 85, 95)]
    for name, q, path, ms, ms1 in encoded(photo, "lossy", lossy):
        png = path + ".png"
        run(["dwebp", "-quiet", path, "-o", png], check=True)
        series.setdefault(name, []).append({"q": q, "size": os.path.getsize(path), "psnr": rgb_psnr(photo, png),
                                            "ssim": rgb_ssim(photo, png), "ms": ms, "ms1": ms1})
    curve = lambda name, key: [(p["size"], ssim_db(p["ssim"]) if key == "ssim" else p["psnr"]) for p in series[name]]
    lossy_rows = []
    for name, points in series.items():
        row = {"name": name, "points": points, "ms": statistics.mean(p["ms"] for p in points),
               "ms1": statistics.mean(p["ms1"] for p in points)}
        if name != "heifer-medium":
            row["bd_psnr"] = bd_rate(curve("heifer-medium", "psnr"), curve(name, "psnr"))
            row["bd_ssim"] = bd_rate(curve("heifer-medium", "ssim"), curve(name, "ssim"))
        print(f"webp lossy {name:14} {row['ms']:.0f} / {row['ms1']:.0f} ms, "
              f"BD-PSNR={row.get('bd_psnr')} BD-SSIM={row.get('bd_ssim')}")
        lossy_rows.append(row)

    # 3. Lossless encoding. `-exact` keeps the colours of transparent pixels, as heifer does.
    lossless = {}
    levels = [("cwebp -z 6", 100, ["-z", "6", "-exact"]), ("cwebp -z 9", 100, ["-z", "9", "-exact"])]
    for src in (photo, graphics, alpha):
        for name, _, path, ms, ms1 in encoded(src, "lossless", levels):
            lossless.setdefault(name, {})[stem(src)] = {"size": os.path.getsize(path), "ms": ms, "ms1": ms1}
    for name, per in lossless.items():
        print(f"webp lossless {name:14} {per}")
    return {"version": tool_version(["cwebp", "-version"], r"(\d+\.\d+\.\d+)"), "decode": decode_rows,
            "encode_image": os.path.basename(photo), "lossy": lossy_rows, "lossless": lossless}


def machine():
    chip = run(["sysctl", "-n", "machdep.cpu.brand_string"]).stdout.strip()
    p = run(["sysctl", "-n", "hw.perflevel0.physicalcpu"]).stdout.strip()
    e = run(["sysctl", "-n", "hw.perflevel1.physicalcpu"]).stdout.strip()
    cores = f"{p} performance + {e} efficiency cores" if e else f"{p} cores"
    return f"{chip} ({cores}), macOS {platform.mac_ver()[0]}", int(p or 1) + int(e or 0)


def fmt_ms(v):
    return f"{v:.0f} ms" if v is not None else "—"


def write(decode, encode, x265, heifer_version, vers, ffmpeg_version, machine_desc, threads, n_files,
          libheif=None, avif=None, js=None, webp=None):
    L = []
    L.append("# Benchmarks\n")
    L.append(f"heifer {heifer_version} against the other HEIC decoders and encoders, measured "
             f"in {datetime.date.today():%B %Y}, on an {machine_desc}. Reproduce with "
             "`python3 benchmarks/run.py` (macOS, ffmpeg with libx265, numpy).\n")
    L.append("Competitors: " + ", ".join(f"`{k}` {v}" for k, v in vers.items()) +
             f", ffmpeg {ffmpeg_version}, and Apple's ImageIO (`sips`, hardware HEVC).\n")
    L.append("Test files: the 9 Portrait backgrounds of macOS (Apple photos, 1920×1080), a 12 MP "
             "image encoded by Apple and by heifer, an image with transparency and a 10-bit "
             "gradient (generated by the script).\n")

    L.append("## Decoding\n")
    L.append("Fidelity: PSNR of the 8-bit RGB output against Apple's decoder (what Apple's apps "
             f"show). Times: median of 5 runs, summed over the {n_files} files.\n")
    L.append(f"| Decoder | Files decoded | 1 thread | {threads} threads | Fidelity vs Apple (median / worst) |")
    L.append("|---|---|---|---|---|")
    for name, per in decode.items():
        ok = [r for r in per.values() if "t1" in r and "err" not in r]
        ps = sorted(r["psnr"] for r in ok if r.get("psnr") is not None)
        fid = f"{statistics.median(ps):.1f} / {ps[0]:.1f} dB" if ps else "—"
        t1 = sum(r["t1"] for r in ok)
        ta = sum(r.get("tall", r["t1"]) for r in ok)
        one = "every core" if name in ALL_CORES else fmt_ms(t1)
        L.append(f"| `{name}` | {len(ok)}/{n_files} | {one} | {fmt_ms(ta)} | {fid} |")
    L.append("")
    L.append("12 MP photo encoded by Apple (48 tiles):\n")
    L.append(f"| Decoder | 1 thread | {threads} threads | Fidelity vs Apple |")
    L.append("|---|---|---|---|")
    for name, per in decode.items():
        r = per.get("apple12.heic", {})
        if "err" in r or "t1" not in r:
            L.append(f"| `{name}` | fails | | |")
        else:
            p = f"{r['psnr']:.1f} dB" if "psnr" in r else "—"
            one = "every core" if name in ALL_CORES else fmt_ms(r["t1"])
            L.append(f"| `{name}` | {one} | {fmt_ms(r.get('tall'))} | {p} |")
    L.append("")
    failures = [(n, f, r["err"]) for n, per in decode.items() for f, r in per.items() if "err" in r]
    if failures:
        L.append("Failures: " + "; ".join(f"`{n}` on {f} ({e[:60]})" for n, f, e in failures) + ".\n")
    L.append("`zune-heic+hw` decodes with Apple's hardware decoder (VideoToolbox) and uses `unsafe` "
             "code; the others are software decoders. `imgalifier-heif` vendors the HEVC decoder of "
             "`heifer-hevc-dec` 0.3.26. `heif-oxide` always decodes on every core, with no thread "
             "setting.\n")
    if js:
        jv = js.get("_versions", {})
        L.append("## In JavaScript\n")
        L.append("Node " + run(["node", "--version"]).stdout.strip() + ", one thread for all: " +
                 ", ".join(f"`{k}` {v}" for k, v in jv.items()) + ". `heic2any` and `heic-to` run "
                 "only in browsers; like `heic-decode`, they decode with libheif. Fidelity: PSNR "
                 "against Apple's decoder with its output converted to sRGB, what a web page shows "
                 "correctly. libheif does not convert the Display P3 colours of iPhone photos.\n")
        L.append("| Decoder | Files decoded | Total | 12 MP Apple photo | Fidelity vs Apple in sRGB (median / worst) |")
        L.append("|---|---|---|---|---|")
        for name, per in js.items():
            if name == "_versions":
                continue
            ok = [r for r in per.values() if "ms" in r]
            # The transparent image: Apple's PNG flattens its alpha, which no decoder does.
            ps = sorted(r["psnr"] for f, r in per.items() if r.get("psnr") is not None and f != "alpha.heic")
            fid = f"{statistics.median(ps):.1f} / {ps[0]:.1f} dB" if ps else "—"
            a = per.get("apple12.heic", {})
            L.append(f"| `{name}` | {len(ok)}/{n_files} | {fmt_ms(sum(r['ms'] for r in ok))} | "
                     f"{fmt_ms(a.get('ms'))} | {fid} |")
        L.append("")

    L.append("## Encoding\n")
    L.append("All encoders produce 4:2:0, except `still265-slow-444` (4:4:4, which hardware "
             "decoders of phones usually do not support). BD-rate: average size difference at equal "
             "quality, against heifer (negative: smaller files than heifer). Quality is the PSNR of "
             "the decoded image against the source, decoded by heifer (which reads every file "
             "correctly) and by Apple (what Apple's apps show).\n")
    for image, per in encode.items():
        ref_h = [(s, ph) for s, ph, _ in per["heifer"]["points"]]
        ref_a = [(s, pa) for s, _, pa in per["heifer"]["points"]]
        L.append(f"### {image}\n")
        L.append("| Encoder | BD-rate (decoded by heifer) | BD-rate (decoded by Apple) | Time per file | 1 thread |")
        L.append("|---|---|---|---|---|")
        for enc, e in per.items():
            if enc == "heifer":
                bh = ba = "reference"
            else:
                vh = bd_rate(ref_h, [(s, ph) for s, ph, _ in e["points"] if ph])
                va = bd_rate(ref_a, [(s, pa) for s, _, pa in e["points"] if pa])
                # Files that Apple decodes much worse than heifer: colours misread by Apple.
                best_h = max(ph for _, ph, _ in e["points"] if ph)
                best_a = max((pa for _, _, pa in e["points"] if pa), default=0)
                bh = f"{vh:+.1f}%" if vh is not None else "no overlap"
                ba = ("wrong colours" if best_a < best_h - 3 else
                      f"{va:+.1f}%" if va is not None else "no overlap")
            one = fmt_ms(statistics.mean(e["ms1"])) if e["ms1"] else "—"
            note = " (hardware)" if enc == "apple" else ""
            L.append(f"| `{enc}`{note} | {bh} | {ba} | {fmt_ms(statistics.mean(e['ms']))} | {one} |")
        L.append("")
    L.append("still265 writes a `colr` box that Apple's decoder and ffmpeg do not honour: its files "
             "show wrong colours in Apple's apps (\"wrong colours\" above). By default both encoders "
             "use every core: still265 in rows of blocks (wavefront), heifer in tiles. The last "
             "column limits each to one thread (`BPG_ENC_THREADS=1` for still265).\n")
    if x265:
        L.append("### HEVC encoder vs x265\n")
        L.append("BD-rate of heifer's HEVC encoder against x265 (PSNR 6:1:1 and SSIM on YUV, photo):\n")
        L.append("| x265 preset | BD-rate (PSNR) | BD-rate (SSIM) |")
        L.append("|---|---|---|")
        for preset, v in x265.items():
            psnr_bd = f"{v['psnr_bd']:+.1f}%" if v.get("psnr_bd") is not None else "no overlap"
            ssim_bd = f"{v['ssim_bd']:+.1f}%" if v.get("ssim_bd") is not None else "no overlap"
            L.append(f"| `{preset}` | {psnr_bd} | {ssim_bd} |")
        L.append("")
    if libheif:
        v = libheif["version"]
        L.append("## Against libheif\n")
        L.append(f"libheif {v['libheif']}, with libde265 {v['libde265']} for decoding and x265 "
                 f"{v['x265']} for encoding, through `heif-convert` and `heif-enc` (Homebrew "
                 "builds). Same machine and files.\n")
        L.append("Decoding the four real photos of `tests/fixtures/real`: time of the whole "
                 "command, PNG output included, median of 5 runs. heifer uses the PNG encoder of "
                 "the `image` crate; libheif is given `--png-compression-level 1`, close to its "
                 "speed (its default level is about four times slower here). PSNR against "
                 "Apple's decoder.\n")
        L.append("| File | heifer decode | heifer → PNG | libheif → PNG | PSNR heifer | PSNR libheif |")
        L.append("|---|---|---|---|---|---|")
        for r in libheif["decode"]:
            psnr = lambda p: f"{p:.1f} dB" if p is not None else "—"
            L.append(f"| {r['label']} | {fmt_ms(r['heifer_ms'])} | {fmt_ms(r['heifer_cli_ms'])} | "
                     f"{fmt_ms(r['libheif_cli_ms'])} | {psnr(r['heifer_psnr'])} | {psnr(r['libheif_psnr'])} |")
        L.append("")
        enc = libheif["encode"]
        L.append(f"Encoding `{libheif['image']}`, median of 3 runs each. PSNR and SSIM against the "
                 "source, decoded by heifer.\n")
        L.append("| Encoder | Quality | Size | bpp | PSNR | SSIM | Time |")
        L.append("|---|---|---|---|---|---|---|")
        for name, points in (("heifer", enc["heifer"]), ("libheif x265", enc["libheif"])):
            for p in points:
                bpp = f"{p['bpp']:.3f}" if p.get("bpp") is not None else "—"
                psnr_s = f"{p['psnr']:.1f} dB" if p.get("psnr") is not None else "—"
                ssim_s = f"{p['ssim']:.4f}" if p.get("ssim") is not None else "—"
                L.append(f"| {name} | {p['q']} | {p['size'] / 1000:.0f} KB | {bpp} | {psnr_s} | "
                         f"{ssim_s} | {p['ms']:.0f} ms |")
        L.append("")
        if enc["bd_rate"] is not None:
            bigger = "larger" if enc["bd_rate"] >= 0 else "smaller"
            L.append(f"At equal PSNR, libheif's files are {abs(enc['bd_rate']):.1f}% {bigger} than "
                     "heifer's (Bjøntegaard, size difference at matched quality).\n")
        if enc.get("bd_rate_ssim") is not None:
            bigger = "larger" if enc["bd_rate_ssim"] >= 0 else "smaller"
            L.append(f"At equal SSIM, libheif's files are {abs(enc['bd_rate_ssim']):.1f}% {bigger} than "
                     "heifer's (Bjøntegaard, size difference at matched SSIM).\n")
    if avif:
        av = avif["versions"]
        L.append("## AVIF & `.avis` sequences\n")
        if av:
            L.append("Tools detected: " + ", ".join(f"`{k}` {v}" for k, v in av.items()) + ".\n")
        L.append("### Still AVIF decoding\n")
        L.append("Reference AVIFs encoded at quality 80 (`avifenc -s 6 -q 80`). CLI decode to PNG (median of 5 runs); `dav1d` and `heifer-av1-dec` (raw YUV) decode the raw AV1 IVF stream without PNG or RGBA conversion. "
                 "In-process columns decode to RGBA in memory, without PNG (median of 5 runs, all cores); `imgalifier-avif` wraps a vendored copy of rav1d.\n")
        L.append("| Image | Size | `heifer` → PNG | `avifdec` → PNG | `dav1d` (raw) | `heifer-av1-dec` (raw YUV) | `heifer` in-process | `imgalifier-avif` in-process | PSNR `heifer` | PSNR `avifdec` | PSNR `imgalifier-avif` |")
        L.append("|---|---|---|---|---|---|---|---|---|---|---|")
        for r in avif["decode"]:
            ps = lambda p: f"{p:.1f} dB" if p is not None else "—"
            L.append(f"| `{r['label']}` | {r['size'] / 1000:.0f} KB | {fmt_ms(r['heifer_ms'])} | "
                     f"{fmt_ms(r['avifdec_ms'])} | {fmt_ms(r['dav1d_ms'])} | {fmt_ms(r.get('heifer_yuv_ms'))} | {fmt_ms(r.get('heifer_lib_ms'))} | "
                     f"{fmt_ms(r.get('imgalifier_ms'))} | {ps(r['heifer_psnr'])} | {ps(r['avifdec_psnr'])} | "
                     f"{ps(r.get('imgalifier_psnr'))} |")
        L.append("")
        L.append(f"### Still AVIF encoding (`{avif['encode_image']}`)\n")
        L.append("BD-rate against `heifer-medium` (negative: smaller files at equal quality), median of 3 runs per point.\n")
        L.append("| Encoder | BD-rate (PSNR) | BD-rate (SSIM) | Mean encode time |")
        L.append("|---|---|---|---|")
        for e in avif["encode"]:
            if e["name"] == "heifer-medium":
                bp = bs = "reference"
            else:
                bp = f"{e['bd_psnr']:+.1f}%" if e["bd_psnr"] is not None else "no overlap"
                bs = f"{e['bd_ssim']:+.1f}%" if e["bd_ssim"] is not None else "no overlap"
            L.append(f"| `{e['name']}` | {bp} | {bs} | {fmt_ms(e['avg_ms'])} |")
        L.append("")
        if avif.get("avis"):
            L.append("### `.avis` animated sequence (10 frames, 640×360)\n")
            L.append("| Encoder | Size | Encode time | `heifer` decode | Mean PSNR |")
            L.append("|---|---|---|---|---|")
            for r in avif["avis"]:
                sz = f"{r['size'] / 1000:.1f} KB" if r.get("size") else "—"
                ps = f"{r['psnr']:.1f} dB" if r.get("psnr") is not None else "—"
                L.append(f"| `{r['name']}` | {sz} | {fmt_ms(r['enc_ms'])} | {fmt_ms(r['dec_ms'])} | {ps} |")
            L.append("")
    if webp:
        L.append("## WebP\n")
        L.append(f"Against libwebp {webp['version']}. Times are those of the codec alone, without PNG: in-process for "
                 "heifer, printed by `cwebp -v` and `dwebp -v` (in whole milliseconds) for libwebp, whose tools only "
                 "have `-mt` to use more threads.\n")
        L.append("### WebP decoding\n")
        L.append("To RGBA, median of 5 runs. Files made by `cwebp` and `img2webp`; `dwebp` does not read animations.\n")
        L.append(f"| File | Size | heifer, 1 thread | `dwebp` | heifer, {threads} threads | `dwebp -mt` | Same pixels |")
        L.append("|---|---|---|---|---|---|---|")
        ms = lambda v: f"{v:.1f} ms" if v is not None else "—"
        for r in webp["decode"]:
            same = "—" if "same" not in r else "yes" if r["same"] else "no"
            L.append(f"| {r['label']} | {r['size'] / 1000:.0f} KB | {r.get('err') or ms(r['t1'])} | {ms(r.get('dwebp_t1'))} | "
                     f"{ms(r.get('tall'))} | {ms(r.get('dwebp_tall'))} | {same} |")
        L.append("")
        L.append(f"### Lossy WebP encoding (`{webp['encode_image']}`)\n")
        L.append("Qualities 40 to 95. BD-rate against `heifer-medium` (negative: smaller files at equal quality), "
                 "mean of the median times of 3 runs. The times of `cwebp` leave out the conversion to YUV, which it "
                 "does while it reads the PNG.\n")
        L.append(f"| Encoder | BD-rate (PSNR) | BD-rate (SSIM) | 1 thread | {threads} threads (`-mt`) |")
        L.append("|---|---|---|---|---|")
        for r in webp["lossy"]:
            bd = lambda key: ("reference" if key not in r else
                              f"{r[key]:+.1f}%" if r[key] is not None else "no overlap")
            L.append(f"| `{r['name']}` | {bd('bd_psnr')} | {bd('bd_ssim')} | {fmt_ms(r['ms1'])} | {fmt_ms(r['ms'])} |")
        L.append("")
        L.append("### Lossless WebP encoding\n")
        images = list(next(iter(webp["lossless"].values())))
        L.append("Size of each image, and time for all of them (median of 3 runs).\n")
        L.append("| Encoder | " + " | ".join(f"`{i}`" for i in images) + f" | 1 thread | {threads} threads (`-mt`) |")
        L.append("|---" * (len(images) + 3) + "|")
        for name, per in webp["lossless"].items():
            L.append(f"| `{name}` | " + " | ".join(f"{per[i]['size'] / 1000:.1f} KB" for i in images) +
                     f" | {fmt_ms(sum(r['ms1'] for r in per.values()))} | {fmt_ms(sum(r['ms'] for r in per.values()))} |")
        L.append("")
    path = os.path.join(ROOT, "docs/BENCHMARKS.md")
    open(path, "w").write("\n".join(L))
    return path


def main():
    if sys.argv[1:] == ["--page-only"]:
        # Rewrite the page from the last measurements.
        r = json.load(open(os.path.join(WORK, "results.json")))
        decode_set, _ = prepare()
        machine_desc, threads = machine()
        heifer_version, vers, ffmpeg_version = versions()
        print(write(r["decode"], r["encode"], r["x265"], heifer_version, vers, ffmpeg_version,
                    machine_desc, threads, len(decode_set), r.get("libheif"), r.get("avif"), r.get("js"), r.get("webp")))
        return
    if sys.argv[1:] == ["--decode-only"]:
        # HEIC decoding, in Rust and in JavaScript, keeping the other measurements.
        build()
        decode_set, _ = prepare()
        machine_desc, threads = machine()
        res_path = os.path.join(WORK, "results.json")
        r = json.load(open(res_path))
        r["decode"] = bench_decode(decode_set, threads)
        r["js"] = bench_js(decode_set)
        json.dump(r, open(res_path, "w"), indent=1, default=str)
        heifer_version, vers, ffmpeg_version = versions()
        print(write(r["decode"], r["encode"], r["x265"], heifer_version, vers, ffmpeg_version,
                    machine_desc, threads, len(decode_set), r.get("libheif"), r.get("avif"), r.get("js"), r.get("webp")))
        return
    if sys.argv[1:] in (["--avif-only"], ["--webp-only"]):
        build()
        decode_set, encode_set = prepare()
        machine_desc, threads = machine()
        heifer_version, vers, ffmpeg_version = versions()
        res_path = os.path.join(WORK, "results.json")
        r = json.load(open(res_path)) if os.path.exists(res_path) else {}
        if sys.argv[1] == "--avif-only":
            r["avif"] = bench_avif(encode_set, threads)
        else:
            r["webp"] = bench_webp([*encode_set, os.path.join(WORK, "alpha.png")], threads)
        json.dump(r, open(res_path, "w"), indent=1, default=str)
        print(write(r["decode"], r["encode"], r["x265"], heifer_version, vers, ffmpeg_version,
                    machine_desc, threads, len(decode_set), r.get("libheif"), r.get("avif"), r.get("js"), r.get("webp")))
        return
    build()
    decode_set, encode_set = prepare()
    machine_desc, threads = machine()
    decode = bench_decode(decode_set, threads)
    encode = bench_encode(encode_set)
    x265 = bench_x265(encode_set[0])
    libheif = bench_libheif(encode_set[2], threads)
    avif = bench_avif(encode_set, threads)
    webp = bench_webp([*encode_set, os.path.join(WORK, "alpha.png")], threads)
    js = bench_js(decode_set)
    heifer_version, vers, ffmpeg_version = versions()
    json.dump({"decode": decode, "encode": encode, "x265": x265, "libheif": libheif, "avif": avif, "js": js,
               "webp": webp},
              open(os.path.join(WORK, "results.json"), "w"), indent=1, default=str)
    print(write(decode, encode, x265, heifer_version, vers, ffmpeg_version, machine_desc,
                threads, len(decode_set), libheif, avif, js, webp))


if __name__ == "__main__":
    main()
