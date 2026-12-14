"""Render the paired query medians from the first benchmark round."""
from pathlib import Path

import matplotlib as mpl
from matplotlib import font_manager, pyplot as plt

HERE = Path(__file__).resolve().parent
BLUE, BROWN = "#426784", "#925F40"
INK, MUTED = "#2F343B", "#5B6470"


def queries():
    report = (HERE.parent / "search-and-indexing.md").read_text()
    first_round = report.split("## 均衡轮换复测")[0]
    for repo in ("vLLM", "Chromium"):
        section = first_round.split(f"### {repo}\n")[1].split("\n#")[0]
        table = [[cell.strip() for cell in row.strip("|").split("|")]
                 for row in section.splitlines() if row.startswith("|")]
        header, _, *rows = table
        if len(rows) != 6:
            raise ValueError(f"Expected six queries for {repo}")
        for row in rows:
            data = dict(zip(header, row, strict=True))
            yield (repo, data["模式"].strip("`"),
                   float(data["新版 v7"].replace(",", "")),
                   float(data["rg"].replace(",", "")))


def render():
    chinese = next(name for name in ("PingFang SC", "Noto Sans CJK SC")
                   if name in font_manager.get_font_names())
    mpl.rcParams.update({"font.family": ["DejaVu Sans", chinese],
                         "font.size": 13, "text.color": INK,
                         "svg.hashsalt": "coderg"})
    fig = plt.figure(figsize=(8.4, 5.9), dpi=100)
    ax = fig.add_axes([0.28, 0.09, 0.435, 0.82])
    ax.set_xscale("log")
    ax.set_xlim(24, 14000)
    ax.set_ylim(13.6, -0.6)
    ax.spines[:].set_visible(False)
    ticks = [30, 100, 300, 1000, 3000, 10000]
    ax.set_xticks(ticks, [f"{t:,}" for t in ticks])
    ax.tick_params(which="both", length=0, colors=MUTED, pad=7, labelsize=11)
    ax.set_yticks([])
    ax.grid(axis="x", color="#E2E6EA")
    ax.set_axisbelow(True)

    # Positions in axes fractions horizontally and query rows vertically.
    def label(x, y, value, **style):
        ax.text(x, y, value, transform=ax.get_yaxis_transform(),
                va="center", **style)

    left, v7, rg = -0.59, 1.29, 1.60
    label(left, -1.15, "查询模式", color=MUTED)
    label(0.5, -1.15, "耗时中位数（毫秒，对数刻度）", ha="center", color=MUTED)
    for x, name, color, marker in [(v7, "coderg v7", BLUE, "o"),
                                    (rg, "rg", BROWN, "D")]:
        label(x, -1.15, name, color=color, ha="right", weight="bold", family="DejaVu Sans", fontsize=12)
        ax.plot(x - (0.29 if x == v7 else 0.095), -1.15, marker, color=color,
                transform=ax.get_yaxis_transform(), clip_on=False, markersize=8)

    for i, (repo, pattern, a, b) in enumerate(queries()):
        y = i + 1 + i // 6
        if i % 6 == 0:
            ax.axhspan(y - 1.47, y - 0.53, xmin=left - 0.02, xmax=rg + 0.02,
                       color="#F1F4F6", lw=0, clip_on=False)
            label(left, y - 1, repo, weight="bold", family="DejaVu Sans")
        label(left, y, pattern, family="DejaVu Sans Mono", fontsize=10.5)
        ax.plot([a, b], [y, y], lw=2, color="#B9C3CC")
        for x, time, color, marker in [(v7, a, BLUE, "o"), (rg, b, BROWN, "D")]:
            ax.plot(time, y, marker, markersize=8, color=color)
            label(x, y, f"{time:,.2f}", ha="right", color=color, fontsize=12)

    svg = HERE / "query.svg"
    fig.savefig(svg, metadata={"Date": None})
    # Match the article width in browsers while preserving the vector viewBox.
    source = svg.read_text()
    for attr, inches in zip(("width", "height"), fig.get_size_inches()):
        source = source.replace(f'{attr}="{72 * inches:g}pt"',
                                f'{attr}="{100 * inches:g}px"', 1)
    svg.write_text("".join(line.rstrip() + "\n" for line in source.splitlines()))
    fig.savefig(HERE / "query.png", dpi=200)


if __name__ == "__main__":
    render()
