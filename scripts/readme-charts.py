#!/usr/bin/env python3
"""Draws the charts of the README and the heatmap of docs/HEVC_DECODER.md into docs/images, one file per theme.

The figures are those of docs/BENCHMARKS.md. After new measurements, change them here, in the README
tables and there, then run:
    ./scripts/readme-charts.py
"""
import math
import pathlib
from html import escape

OUT = pathlib.Path(__file__).resolve().parent.parent / "docs/images"
# name: (title, subtitle, unit, [(label, value)]), heifer first
CHARTS = {
    "read-heic": ("Reading an iPhone photo", "HEIC, 12 MP, milliseconds, all cores", " ms",
                  [("heifer", 13), ("heic-rs", 30), ("libheif", 62)]),
    "size-heic": ("Size of HEIC files", "same quality, heifer = 100", "",
                  [("heifer", 100), ("x265 medium", 110), ("heic-rs", 170)]),
    "read-js": ("Reading HEIC in JavaScript", "12 MP photo, Node.js, milliseconds", " ms",
                [("heifer-js", 117), ("heic-decode", 192), ("libheif-js", 353)]),
    "read-avif": ("Reading AVIF", "3,412 pictures of the web, all cores, heifer = 100", "",
                  [("heifer", 100), ("dav1d", 125)]),
}
THEMES = {  # surface, border, text, secondary text, heifer, others
    "light": ("#ffffff", "#e7e7e7", "#191919", "#666666", "#257de0", "#c2c2c2"),
    "dark": ("#191919", "#303030", "#efefef", "#9c9c9c", "#338ced", "#5c5c5c"),
}
W, LEFT, RIGHT, TOP, ROW, BAR = 440, 128, 84, 78, 30, 16


def bar(x, y, w, fill):
    r = min(4, w / 2)
    return (f'<path d="M{x} {y}h{w - r:.1f}a{r:.1f} {r:.1f} 0 0 1 {r:.1f} {r:.1f}v{BAR - 2 * r:.1f}'
            f'a{r:.1f} {r:.1f} 0 0 1 -{r:.1f} {r:.1f}h-{w - r:.1f}z" fill="{fill}"/>')


def svg(chart, theme):
    title, subtitle, unit, rows = chart
    surface, border, ink, soft, main, other = THEMES[theme]
    h = TOP + ROW * max(len(rows), 3) + 14  # cards of the same height
    top = max(v for _, v in rows)
    alt = f"{title}. {subtitle}. " + ", ".join(f"{n} {v:g}{unit}" for n, v in rows)
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{h}" viewBox="0 0 {W} {h}" role="img" '
           f'font-family="-apple-system,BlinkMacSystemFont,Segoe UI,Helvetica,Arial,sans-serif">',
           f"<title>{escape(alt)}</title>",
           f'<rect x=".5" y=".5" width="{W - 1}" height="{h - 1}" rx="8" fill="{surface}" stroke="{border}"/>',
           f'<text x="20" y="32" font-size="17" font-weight="600" fill="{ink}">{escape(title)}</text>',
           f'<text x="20" y="54" font-size="13" fill="{soft}">{escape(subtitle)}</text>']
    for i, (name, value) in enumerate(rows):
        y = TOP + ROW * i
        w = max(value / top * (W - LEFT - RIGHT), 2)
        ours = i == 0
        weight = ' font-weight="600"' if ours else ""
        out += [f'<text x="{LEFT - 10}" y="{y + 13}" font-size="14" text-anchor="end"{weight} '
                f'fill="{ink if ours else soft}">{escape(name)}</text>',
                bar(LEFT, y, w, main if ours else other),
                f'<text x="{LEFT + w + 8:.1f}" y="{y + 13}" font-size="14"{weight} '
                f'fill="{ink}">{value:g}{unit}</text>']
    return "\n".join([*out, "</svg>", ""])


# The heatmap of docs/HEVC_DECODER.md: time of the other decoder divided by heifer's, above 1 heifer is faster.
NA = None
SYSTEMS = ["M5, 1", "M5, 10", "AMD, 1", "AMD, 4", "Intel, 1", "Intel, 4"]
HEATMAP = [
    ("Every HEVC decoder, on 90 pictures (threads after the processor)", SYSTEMS, [
        ("hpvcd", "Rust", [1.28, 1.62, 1.43, 1.77, 1.62, 1.76]),
        ("ffmpeg", "C and assembly", [1.36, 1.53, 1.10, 1.31, 1.06, 1.19]),
        ("heic", "Rust", [1.65, NA, 1.74, NA, 1.83, NA]),
        ("dcmnorm-video", "Rust", [1.88, NA, 2.17, NA, 2.07, NA]),
        ("rust_h265", "Rust", [2.07, 2.80, 2.33, 2.93, 2.28, 2.97]),
        ("libhevc", "C, Android", [2.12, 4.88, 2.09, 3.28, 2.29, 3.64]),
        ("rusty_h265", "Rust", [2.24, NA, 1.48, NA, 1.58, NA]),
        ("heic-rs", "Rust", [2.58, NA, 2.63, NA, 2.78, NA]),
        ("libde265", "C++, in libheif", [2.88, 2.51, 2.25, 2.15, 2.15, 2.01]),
        ("oxideav-h265", "Rust", [3.09, 3.19, 3.23, 2.97, 3.17, 2.87]),
        ("gen2brain/h265", "Go and assembly", [4.14, 4.47, 5.47, 4.63, 3.93, 3.99]),
        ("go-avkit/h265", "Go", [7.30, NA, 6.70, NA, 6.87, NA]),
        ("hi265", "Go, 8-bit 4:2:0", [10.4, NA, 11.3, NA, 11.0, NA]),
    ]),
    ("ffmpeg by format, on 5,280 pictures (320 under Windows)",
     ["CRF 40", "CRF 25", "CRF 8", "10-bit", "4:4:4", "all"], [
        ("Apple M5", "1 thread", [1.14, 1.31, 1.72, 1.48, 1.26, 1.37]),
        ("Apple M5", "10 threads", [1.46, 1.55, 1.90, 1.64, 1.47, 1.60]),
        ("AMD EPYC", "1 thread", [1.07, 1.04, 1.20, 1.07, 1.05, 1.08]),
        ("AMD EPYC", "4 threads", [1.49, 1.32, 1.37, 1.32, 1.29, 1.36]),
        ("Intel Xeon", "1 thread", [1.06, 1.01, 1.18, 1.08, 1.01, 1.06]),
        ("Intel Xeon", "4 threads", [1.36, 1.19, 1.30, 1.24, 1.14, 1.25]),
        ("AMD EPYC, Windows", "1 thread", [1.08, 1.03, 1.17, 1.04, 1.04, 1.07]),
        ("AMD EPYC, Windows", "4 threads", [1.74, 1.39, 1.38, 1.40, 1.35, 1.44]),
    ]),
    ("Whole HEIC photos of phones and cameras, to RGBA", SYSTEMS, [
        ("heic-rs", "Rust", [2.05, 3.04, 2.01, 2.58, 2.04, 2.68]),
        ("libheif", "C++", [3.62, 5.44, 1.85, 2.90, 1.64, 2.61]),
    ]),
]


def mix(a, b, share):
    """The colour `share` of the way from a to b."""
    return "#" + "".join(f"{round(int(a[i:i + 2], 16) * (1 - share) + int(b[i:i + 2], 16) * share):02x}"
                         for i in (1, 3, 5))


def heatmap(theme):
    surface, border, ink, soft, _, _ = THEMES[theme]
    middle, blue, red = {"light": ("#efefef", "#6fb1f5", "#f0938b"), "dark": ("#262626", "#2a78d6", "#c23b31")}[theme]
    width, left, cell, row = 820, 250, 88, 30
    out, y = [], 34

    def text(x, y, s, size=13, fill=soft, anchor="middle", more=""):
        out.append(f'<text x="{x}" y="{y}" font-size="{size}" text-anchor="{anchor}" fill="{fill}"{more}>{escape(s)}</text>')

    text(20, y, "HEVC decoding: time of the others ÷ time of heifer", 17, ink, "start", ' font-weight="600"')
    x = 20
    y += 14
    for colour, label in ((blue, "above 1: heifer is faster"), (middle, "within 2%"), (red, "below 1: heifer is slower")):
        out.append(f'<rect x="{x}" y="{y}" width="12" height="12" rx="3" fill="{colour}"/>')
        text(x + 18, y + 11, label, 13, soft, "start")
        x += 34 + 7 * len(label)
    y += 12
    for title, columns, rows in HEATMAP:
        y += 36
        text(20, y, title, 14, ink, "start", ' font-weight="600"')
        y += 22
        for i, name in enumerate(columns):
            text(left + cell * i + cell // 2, y, name, 12)
        y += 8
        for name, note, values in rows:
            out.append(f'<text x="20" y="{y + 19}" font-size="13" fill="{ink}">{escape(name)}'
                       f'<tspan dx="6" font-size="11" fill="{soft}">{escape(note)}</tspan></text>')
            for i, v in enumerate(values):
                x = left + cell * i
                if v is NA:
                    text(x + cell // 2, y + 19, "–")
                    continue
                share = 0 if abs(v - 1) < .02 else min(1, .12 + abs(math.log2(v)) * .4)
                out.append(f'<rect x="{x}" y="{y}" width="{cell - 2}" height="{row - 2}" rx="4" '
                           f'fill="{mix(middle, blue if v > 1 else red, share)}"/>')
                text(x + cell // 2 - 1, y + 19, f"{v:.2f}" if v < 10 else f"{v:.0f}", 13, ink)
            y += row
    h = y + 16
    return "\n".join([
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{h}" viewBox="0 0 {width} {h}" role="img" '
        f'font-family="-apple-system,BlinkMacSystemFont,Segoe UI,Helvetica,Arial,sans-serif">',
        "<title>Time of 13 HEVC decoders divided by that of heifer: all are above 1</title>",
        f'<rect x=".5" y=".5" width="{width - 1}" height="{h - 1}" rx="8" fill="{surface}" stroke="{border}"/>',
        *out, "</svg>", ""])

for name, chart in CHARTS.items():
    for theme in THEMES:
        (OUT / f"chart-{name}-{theme}.svg").write_text(svg(chart, theme))
for theme in THEMES:
    (OUT / f"heatmap-hevc-decoder-{theme}.svg").write_text(heatmap(theme))
