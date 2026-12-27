#!/usr/bin/env python3
"""Draws the charts of the README into docs/images/chart-*.svg, one file per theme.

The figures are those of docs/BENCHMARKS.md. After new measurements, change them here, in the README
tables and there, then run:
    ./scripts/readme-charts.py
"""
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


for name, chart in CHARTS.items():
    for theme in THEMES:
        (OUT / f"chart-{name}-{theme}.svg").write_text(svg(chart, theme))
