#!/usr/bin/env python3
"""Generate Phase 3 verification charts and live PrintWindow parallel evidence.

Outputs (written into `--out-dir`, default `docs/assets`):
  1. `phase3-latency-before-after.png` — P50 & P95 latency comparison
     (Before baseline vs After Phase 3) for Snapshot (Light/Heavy Full & Delta,
     plus optional WinUI3 Notepad) and Layer-1 Act (Direct Rust, Warm MCP, Cold CLI)
     with exact values and `Nx faster` speedup badges derived from JSON.
  2. `phase3-parallel-scaling.png` — Two-panel concurrency scaling across
     N = 1, 2, 4, 8 agents (Throughput in ops/s for S1, S2, S5 on the left;
     Parallel Speedup S(N) vs linear ideal reference on the right).
  3. `phase3-parallel-verification.png` (`--capture-verification --bin <exe>`) —
     Spawns 4 isolated non-activating Win32 test windows (`SW_SHOWNOACTIVATE`),
     starts a headless `MultiCursorHub` (`enable_overlay: false`), registers
     4 independent color-coded agents, runs 4 concurrent Layer-1 `cu_hybrid_act`
     writes (`allow_physical_fallback=false`), captures ONLY each individual
     test window via Win32 `PrintWindow(..., PW_RENDERFULLCONTENT)` (never
     capturing the desktop), and composes a 2x2 verification grid with live Hub
     and JSON telemetry readback. Cleans up 100% of windows, child processes,
     and Hub pipes in `try...finally`.

Privacy contract:
  - Never captures full-screen/desktop pixels (`GetDC(0)` / `BitBlt` is forbidden).
  - Never renders personal filesystem paths (`C:\\Users\\...`, `/Users/...`, `/home/...`)
    or OS usernames onto any image or PNG metadata chunk.
"""

from __future__ import annotations

import argparse
import ctypes
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import matplotlib

matplotlib.use("Agg")
import matplotlib.patches as mpatches  # noqa: E402
import matplotlib.pyplot as plt  # noqa: E402
from PIL import Image, ImageDraw, ImageFont  # noqa: E402

MIN_CHART_DPI = 180
DEFAULT_CHART_DPI = 200

AGENT_SPECS: list[tuple[str, str, str, str]] = [
    ("agent-1", "Agent-1", "#2563EB", "Worker Window 1 (Alpha)"),
    ("agent-2", "Agent-2", "#EA580C", "Worker Window 2 (Beta)"),
    ("agent-3", "Agent-3", "#16A34A", "Worker Window 3 (Gamma)"),
    ("agent-4", "Agent-4", "#9333EA", "Worker Window 4 (Delta)"),
]

GREEK_TAGS = ["Alpha", "Beta", "Gamma", "Delta"]

_USER_PATH_RE = re.compile(
    r"(?:[A-Za-z]:[\\/]+Users[\\/]+[^\\/\s\"',;)]+|/(?:Users|home)/[^/\s\"',;)]+)",
    re.IGNORECASE,
)


def _sensitive_tokens() -> list[str]:
    tokens: set[str] = set()
    for env_key in ("USERNAME", "USER"):
        val = (os.environ.get(env_key) or "").strip()
        if len(val) >= 3:
            tokens.add(val)
    try:
        home_name = Path.home().name.strip()
        if len(home_name) >= 3:
            tokens.add(home_name)
    except Exception:
        pass
    return sorted(tokens, key=len, reverse=True)


def sanitize_public_text(text: str) -> str:
    """Strip any personal filesystem path or local account name from rendered labels."""
    cleaned = _USER_PATH_RE.sub("<redacted-path>", str(text))
    for tok in _sensitive_tokens():
        cleaned = re.sub(
            rf"(?<![A-Za-z0-9]){re.escape(tok)}(?![A-Za-z0-9])",
            "user",
            cleaned,
            flags=re.IGNORECASE,
        )
    return cleaned


def assert_privacy_clean_text(text: str, context: str) -> None:
    if _USER_PATH_RE.search(text):
        raise RuntimeError(f"Privacy check failed ({context}): user path detected")
    lower = text.lower()
    if "c:\\users" in lower or "c:/users" in lower or "/users/" in lower or "/home/" in lower:
        raise RuntimeError(f"Privacy check failed ({context}): home path prefix detected")


def assert_png_privacy_clean(png_path: Path) -> None:
    raw = png_path.read_bytes()
    lower = raw.lower()
    for forbidden in (b"c:\\users", b"c:/users", b"/users/", b"/home/"):
        if forbidden in lower:
            raise RuntimeError(
                f"Privacy check failed on generated PNG {png_path.name}: found {forbidden!r}"
            )


def short_commit_label(raw: Any, fallback: str) -> str:
    if isinstance(raw, str):
        candidate = raw.strip()
        if re.fullmatch(r"[0-9a-fA-F]{7,40}", candidate):
            return candidate[:7].lower()
    return fallback


# ---------------------------------------------------------------------------
# JSON Metric Extraction
# ---------------------------------------------------------------------------


@dataclass
class LatencyPair:
    category: str
    before_p50: float
    before_p95: float
    after_p50: float
    after_p95: float

    @property
    def speedup_p50(self) -> float:
        if self.after_p50 <= 0.0:
            return 1.0
        return self.before_p50 / self.after_p50


def _read_p50_p95(metric_obj: dict[str, Any]) -> tuple[float, float]:
    p50_val = metric_obj.get("p50")
    if p50_val is None:
        p50_val = metric_obj.get("p50_median")
    if p50_val is None:
        p50_val = metric_obj.get("p50_nearest")
    p95_val = metric_obj.get("p95")
    if p50_val is None or p95_val is None:
        raise KeyError(f"Missing p50/p95 in metric summary keys={list(metric_obj.keys())}")
    return float(p50_val), float(p95_val)


def _find_s1_run(
    s14: dict[str, Any],
    n_agents: int,
    profile: str,
    mode: str,
) -> dict[str, Any]:
    runs = s14.get("s1_observe", {}).get("runs", [])
    for r in runs:
        if (
            int(r.get("n_agents", -1)) == n_agents
            and str(r.get("profile", "")).lower() == profile.lower()
            and str(r.get("mode", "")).lower() == mode.lower()
        ):
            return r
    raise KeyError(f"S1 run not found for (n_agents={n_agents}, profile={profile}, mode={mode})")


def _extract_notepad_full_delta(doc: dict[str, Any]) -> tuple[tuple[float, float], tuple[float, float], int | None]:
    # Schema 1: Wave 1D real-app probe (`tier_comparison.tier2_winui3_notepad_1tab`)
    tier_comp = doc.get("tier_comparison")
    if isinstance(tier_comp, dict):
        tier2 = tier_comp.get("tier2_winui3_notepad_1tab") or next(
            (v for k, v in tier_comp.items() if "notepad" in k.lower() and isinstance(v, dict)),
            None,
        )
        if isinstance(tier2, dict):
            full_obj = tier2.get("mcp_full_rtt_ms") or tier2.get("mcp_full_elapsed_ms") or tier2.get("cli_full_rtt_ms")
            delta_obj = tier2.get("mcp_delta_rtt_ms") or tier2.get("mcp_delta_elapsed_ms") or tier2.get("cli_delta_rtt_ms")
            if isinstance(full_obj, dict) and isinstance(delta_obj, dict):
                ctrls = int(tier2["control_count"]) if "control_count" in tier2 else None
                return _read_p50_p95(full_obj), _read_p50_p95(delta_obj), ctrls

    # Schema 2: QA Notepad summary (`summary.snapshot_full_rtt_ms` & `snapshot_delta_idle_rtt_ms`)
    summ = doc.get("summary")
    if isinstance(summ, dict):
        full_obj = summ.get("snapshot_full_rtt_ms") or summ.get("snapshot_full_server_elapsed_ms")
        delta_obj = (
            summ.get("snapshot_delta_idle_rtt_ms")
            or summ.get("snapshot_delta_post_act_rtt_ms")
            or summ.get("snapshot_delta_idle_server_elapsed_ms")
        )
        if isinstance(full_obj, dict) and isinstance(delta_obj, dict):
            return _read_p50_p95(full_obj), _read_p50_p95(delta_obj), None

    # Schema 3: Generic direct keys (`full`/`snapshot_full_ms` and `delta`/`snapshot_delta_ms`)
    full_obj = doc.get("full") or doc.get("snapshot_full_ms") or doc.get("observe_full_ms")
    delta_obj = doc.get("delta") or doc.get("snapshot_delta_ms") or doc.get("observe_delta_ms")
    if isinstance(full_obj, dict) and isinstance(delta_obj, dict):
        return _read_p50_p95(full_obj), _read_p50_p95(delta_obj), None

    raise KeyError("Unsupported Notepad JSON schema: expected tier_comparison, summary, or full/delta latency objects")


def extract_snapshot_pairs(
    before_s14: dict[str, Any],
    after_s14: dict[str, Any],
    before_notepad: dict[str, Any] | None = None,
    after_notepad: dict[str, Any] | None = None,
) -> list[LatencyPair]:
    pairs: list[LatencyPair] = []

    specs = [
        ("light", "full", "Light Full"),
        ("light", "incremental_delta", "Light Delta"),
        ("heavy", "full", "Heavy Full"),
        ("heavy", "incremental_delta", "Heavy Delta"),
    ]
    for profile, mode, title in specs:
        b_run = _find_s1_run(before_s14, 1, profile, mode)
        a_run = _find_s1_run(after_s14, 1, profile, mode)
        b_p50, b_p95 = _read_p50_p95(b_run["snapshot_latency_ms"])
        a_p50, a_p95 = _read_p50_p95(a_run["snapshot_latency_ms"])
        ctrls = int(round(float(a_run.get("avg_controls") or b_run.get("avg_controls") or 0)))
        ctrl_note = f"\n(~{ctrls} ctrls)" if ctrls > 0 else ""
        pairs.append(
            LatencyPair(
                category=f"{title}{ctrl_note}",
                before_p50=b_p50,
                before_p95=b_p95,
                after_p50=a_p50,
                after_p95=a_p95,
            )
        )

    if before_notepad is not None and after_notepad is not None:
        (bf_p50, bf_p95), (bd_p50, bd_p95), b_ctrls = _extract_notepad_full_delta(before_notepad)
        (af_p50, af_p95), (ad_p50, ad_p95), a_ctrls = _extract_notepad_full_delta(after_notepad)
        n_ctrls = a_ctrls or b_ctrls
        ctrl_suffix = f"\n(~{n_ctrls} ctrls)" if n_ctrls else "\n(Real XAML)"
        pairs.append(
            LatencyPair(
                category=f"WinUI3 Notepad\nFull{ctrl_suffix if not n_ctrls else f' (~{n_ctrls} ctrls)'}",
                before_p50=bf_p50,
                before_p95=bf_p95,
                after_p50=af_p50,
                after_p95=af_p95,
            )
        )
        pairs.append(
            LatencyPair(
                category=f"WinUI3 Notepad\nDelta{ctrl_suffix if not n_ctrls else f' (~{n_ctrls} ctrls)'}",
                before_p50=bd_p50,
                before_p95=bd_p95,
                after_p50=ad_p50,
                after_p95=ad_p95,
            )
        )

    return pairs


def _find_s5_n1_run(s5: dict[str, Any], iface_key: str) -> dict[str, Any]:
    iface = s5.get("interfaces", {}).get(iface_key, {})
    runs = iface.get("runs", [])
    if not runs:
        raise KeyError(f"Missing runs in s5.interfaces.{iface_key}")
    for r in runs:
        if int(r.get("n_agents", -1)) == 1:
            return r
    return sorted(runs, key=lambda item: int(item.get("n_agents", 999)))[0]


def extract_act_pairs(
    before_s5: dict[str, Any],
    after_s5: dict[str, Any],
) -> list[LatencyPair]:
    specs = [
        ("direct_rust_executor", "Direct Rust\nExecutor"),
        ("warm_mcp_stdio", "Warm MCP\n(cu_hybrid_act)"),
        ("cold_cli_processes", "Cold CLI\n(cu act)"),
    ]
    pairs: list[LatencyPair] = []
    for iface_key, label in specs:
        b_run = _find_s5_n1_run(before_s5, iface_key)
        a_run = _find_s5_n1_run(after_s5, iface_key)
        b_metric = b_run.get("act_set_value_ms") or b_run.get("total_ms") or b_run["cycle_total_ms"]
        a_metric = a_run.get("act_set_value_ms") or a_run.get("total_ms") or a_run["cycle_total_ms"]
        b_p50, b_p95 = _read_p50_p95(b_metric)
        a_p50, a_p95 = _read_p50_p95(a_metric)
        pairs.append(
            LatencyPair(
                category=label,
                before_p50=b_p50,
                before_p95=b_p95,
                after_p50=a_p50,
                after_p95=a_p95,
            )
        )
    return pairs


# ---------------------------------------------------------------------------
# Chart 1: Latency Before vs After (`phase3-latency-before-after.png`)
# ---------------------------------------------------------------------------


def _draw_latency_panel(
    ax: Any,
    pairs: list[LatencyPair],
    panel_title: str,
    panel_subtitle: str,
    before_tag: str,
    after_tag: str,
) -> None:
    x_positions = list(range(len(pairs)))
    width = 0.35

    max_val = max(
        max(p.before_p95, p.after_p95, p.before_p50, p.after_p50) for p in pairs
    )
    y_top = max(max_val * 1.34, 10.0)

    before_p50_color = "#64748B"
    before_p95_color = "#CBD5E1"
    after_p50_color = "#2563EB"
    after_p95_color = "#93C5FD"
    whisker_color = "#0F172A"

    for idx, pair in enumerate(pairs):
        xb = idx - width / 2.0
        xa = idx + width / 2.0

        # Before bar: solid P50 + hatched P50->P95 tail segment
        ax.bar(
            xb,
            pair.before_p50,
            width=width * 0.92,
            color=before_p50_color,
            edgecolor="#334155",
            linewidth=0.9,
            zorder=3,
            label=f"Before ({before_tag}) P50" if idx == 0 else None,
        )
        b_tail = max(0.0, pair.before_p95 - pair.before_p50)
        ax.bar(
            xb,
            b_tail,
            bottom=pair.before_p50,
            width=width * 0.92,
            color=before_p95_color,
            edgecolor="#475569",
            linewidth=0.8,
            hatch="///",
            zorder=3,
            label="P50 → P95 Tail Span" if idx == 0 else None,
        )
        ax.plot(
            [xb - width * 0.24, xb + width * 0.24],
            [pair.before_p95, pair.before_p95],
            color=whisker_color,
            linewidth=1.5,
            zorder=4,
        )

        # After bar: solid P50 + hatched P50->P95 tail segment
        ax.bar(
            xa,
            pair.after_p50,
            width=width * 0.92,
            color=after_p50_color,
            edgecolor="#1D4ED8",
            linewidth=0.9,
            zorder=3,
            label=f"After ({after_tag}) P50" if idx == 0 else None,
        )
        a_tail = max(0.0, pair.after_p95 - pair.after_p50)
        ax.bar(
            xa,
            a_tail,
            bottom=pair.after_p50,
            width=width * 0.92,
            color=after_p95_color,
            edgecolor="#2563EB",
            linewidth=0.8,
            hatch="///",
            zorder=3,
        )
        ax.plot(
            [xa - width * 0.24, xa + width * 0.24],
            [pair.after_p95, pair.after_p95],
            color="#1E3A8A",
            linewidth=1.5,
            zorder=4,
        )

        # Exact numeric labels above each bar (P50 & P95), nudged apart horizontally
        pad_b = y_top * 0.016
        lbl_fontsize = 7.0 if len(pairs) >= 6 else 7.5
        nudge = width * 0.12
        ax.text(
            xb - nudge,
            pair.before_p95 + pad_b,
            f"P50: {pair.before_p50:.1f}\nP95: {pair.before_p95:.1f}",
            ha="center",
            va="bottom",
            fontsize=lbl_fontsize,
            fontweight="normal",
            color="#334155",
            linespacing=1.15,
            zorder=5,
        )
        ax.text(
            xa + nudge,
            pair.after_p95 + pad_b,
            f"P50: {pair.after_p50:.1f}\nP95: {pair.after_p95:.1f}",
            ha="center",
            va="bottom",
            fontsize=lbl_fontsize,
            fontweight="bold",
            color="#1E40AF",
            linespacing=1.15,
            zorder=5,
        )

        # Speedup pill (`Nx faster`) above the pair
        ratio = pair.speedup_p50
        pair_peak = max(pair.before_p95, pair.after_p95) + y_top * 0.135
        improved = ratio >= 1.03
        badge_bg = "#ECFDF5" if improved else "#F1F5F9"
        badge_fg = "#047857" if improved else "#334155"
        badge_edge = "#10B981" if improved else "#94A3B8"
        badge_text = sanitize_public_text(f"{ratio:.2f}x faster")
        ax.text(
            idx,
            pair_peak,
            badge_text,
            ha="center",
            va="bottom",
            fontsize=8.3,
            fontweight="bold",
            color=badge_fg,
            bbox={
                "boxstyle": "round,pad=0.26,rounding_size=0.35",
                "facecolor": badge_bg,
                "edgecolor": badge_edge,
                "linewidth": 1.0,
            },
            zorder=6,
        )

    ax.set_xticks(x_positions)
    ax.set_xticklabels(
        [sanitize_public_text(p.category) for p in pairs],
        fontsize=8.6 if len(pairs) >= 6 else 9.0,
        fontweight="bold",
        color="#0F172A",
    )
    ax.set_ylim(0.0, y_top)
    ax.set_ylabel("Latency (ms, lower is better)", fontsize=9.8, fontweight="bold", color="#1E293B")
    ax.set_title(
        sanitize_public_text(panel_title),
        fontsize=11.8,
        fontweight="bold",
        color="#0F172A",
        loc="left",
        pad=20,
    )
    ax.text(
        0.0,
        1.015,
        sanitize_public_text(panel_subtitle),
        transform=ax.transAxes,
        fontsize=8.6,
        color="#475569",
        va="bottom",
        ha="left",
    )
    ax.grid(axis="y", linestyle="--", linewidth=0.7, color="#CBD5E1", alpha=0.75, zorder=0)
    ax.set_axisbelow(True)
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.spines["left"].set_color("#94A3B8")
    ax.spines["bottom"].set_color("#94A3B8")
    ax.tick_params(axis="y", labelsize=8.8, colors="#334155")


def generate_latency_chart(
    before_s14: dict[str, Any],
    after_s14: dict[str, Any],
    before_s5: dict[str, Any],
    after_s5: dict[str, Any],
    out_path: Path,
    dpi: int = DEFAULT_CHART_DPI,
    before_notepad: dict[str, Any] | None = None,
    after_notepad: dict[str, Any] | None = None,
) -> Path:
    effective_dpi = max(int(dpi), MIN_CHART_DPI)
    snap_pairs = extract_snapshot_pairs(before_s14, after_s14, before_notepad, after_notepad)
    act_pairs = extract_act_pairs(before_s5, after_s5)

    before_tag = short_commit_label(before_s5.get("commit_sha"), "117e0fb")
    after_raw_sha = short_commit_label(after_s5.get("commit_sha"), "Phase 3")
    after_tag = "Phase 3" if after_raw_sha == before_tag else f"Phase 3 · {after_raw_sha}"

    width_ratios = [max(len(snap_pairs), 4), max(len(act_pairs) + 0.5, 3.5)]
    fig, (ax_snap, ax_act) = plt.subplots(
        1,
        2,
        figsize=(16.4, 8.2),
        gridspec_kw={"width_ratios": width_ratios, "wspace": 0.18},
    )
    fig.patch.set_facecolor("#FFFFFF")

    _draw_latency_panel(
        ax_snap,
        snap_pairs,
        "A. Structured Snapshot Latency (P50 & P95)",
        "Single-window observation (N = 1) · Light/Heavy Win32 UIA"
        + (" + Real WinUI3 Notepad" if before_notepad and after_notepad else ""),
        before_tag,
        after_tag,
    )
    _draw_latency_panel(
        ax_act,
        act_pairs,
        "B. Layer-1 Action Latency Across Interfaces (P50 & P95)",
        "Headless semantic set_value (N = 1, allow_physical_fallback = false)",
        before_tag,
        after_tag,
    )

    handles, labels = ax_snap.get_legend_handles_labels()
    fig.legend(
        handles,
        labels,
        loc="upper right",
        bbox_to_anchor=(0.975, 0.965),
        ncol=3,
        frameon=True,
        facecolor="#F8FAFC",
        edgecolor="#CBD5E1",
        fontsize=9.0,
    )

    title_str = sanitize_public_text(
        f"Phase 3 Latency Optimization — Before ({before_tag}) vs After ({after_tag})"
    )
    subtitle_str = sanitize_public_text(
        "Solid bars: P50 median latency (ms)  |  Hatched caps: P95 tail latency (ms)  |  Badges: P50 speedup ratio from benchmark JSON"
    )
    assert_privacy_clean_text(title_str, "latency title")
    assert_privacy_clean_text(subtitle_str, "latency subtitle")

    fig.suptitle(
        title_str,
        x=0.035,
        y=0.972,
        ha="left",
        fontsize=14.5,
        fontweight="bold",
        color="#0F172A",
    )
    fig.text(
        0.035,
        0.928,
        subtitle_str,
        ha="left",
        fontsize=9.6,
        color="#475569",
    )

    fig.subplots_adjust(left=0.055, right=0.975, top=0.83, bottom=0.12)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(
        out_path,
        dpi=effective_dpi,
        facecolor="#FFFFFF",
        metadata={"Software": "agent-desktop-phase3-visuals"},
    )
    plt.close(fig)
    assert_png_privacy_clean(out_path)
    return out_path


# ---------------------------------------------------------------------------
# Chart 2: Parallel Scaling (`phase3-parallel-scaling.png`)
# ---------------------------------------------------------------------------


def _extract_scaling_series(
    s14: dict[str, Any],
    s5: dict[str, Any],
) -> dict[str, tuple[list[int], list[float], list[float]]]:
    """Return `{series_key: (n_list, throughput_ops_s, speedup_s_n)}`."""
    s1_runs = [
        r
        for r in s14.get("s1_observe", {}).get("runs", [])
        if str(r.get("profile", "")).lower() == "light"
        and str(r.get("mode", "")).lower() == "full"
    ]
    s1_runs.sort(key=lambda r: int(r["n_agents"]))

    s2_runs = list(s14.get("s2_act", {}).get("runs", []))
    s2_runs.sort(key=lambda r: int(r["n_agents"]))

    mcp_runs = list(
        s5.get("interfaces", {}).get("warm_mcp_stdio", {}).get("runs", [])
    )
    mcp_runs.sort(key=lambda r: int(r["n_agents"]))

    return {
        "S1": (
            [int(r["n_agents"]) for r in s1_runs],
            [float(r["snapshots_per_sec"]) for r in s1_runs],
            [float(r["speedup_s_n"]) for r in s1_runs],
        ),
        "S2": (
            [int(r["n_agents"]) for r in s2_runs],
            [float(r["throughput_ops_per_sec"]) for r in s2_runs],
            [float(r["speedup_s_n"]) for r in s2_runs],
        ),
        "S5": (
            [int(r["n_agents"]) for r in mcp_runs],
            [float(r.get("ops_per_sec", float(r["cycles_per_sec"]) * 5.0)) for r in mcp_runs],
            [float(r["speedup_s_n"]) for r in mcp_runs],
        ),
    }


def _annotate_column_points(
    ax: Any,
    items_by_x: dict[int, list[tuple[float, str, str, float]]],
    y_span: float,
    min_gap_frac: float = 0.052,
) -> None:
    """Place exact value labels per X coordinate with separate left/right vertical repulsion."""
    min_gap = y_span * min_gap_frac
    for x_val, entries in items_by_x.items():
        if not entries:
            continue
        left_side = [item for item in entries if item[3] < 0]
        right_side = [item for item in entries if item[3] >= 0]

        for side_entries in (left_side, right_side):
            if not side_entries:
                continue
            ordered = sorted(side_entries, key=lambda item: item[0])
            adjusted_y = [item[0] for item in ordered]

            for i in range(1, len(adjusted_y)):
                if adjusted_y[i] - adjusted_y[i - 1] < min_gap:
                    adjusted_y[i] = adjusted_y[i - 1] + min_gap

            ceiling = y_span * 0.955
            if adjusted_y[-1] > ceiling:
                shift = adjusted_y[-1] - ceiling
                adjusted_y = [max(y_span * 0.03, y - shift) for y in adjusted_y]

            for (raw_y, txt, color, dx_pts), final_y in zip(ordered, adjusted_y):
                clean_txt = sanitize_public_text(txt)
                if abs(final_y - raw_y) < (min_gap * 0.25):
                    ax.annotate(
                        clean_txt,
                        xy=(x_val, raw_y),
                        xytext=(dx_pts, 0),
                        textcoords="offset points",
                        ha="left" if dx_pts >= 0 else "right",
                        va="center",
                        fontsize=7.8,
                        fontweight="bold",
                        color=color,
                        bbox={
                            "boxstyle": "round,pad=0.16",
                            "facecolor": "#FFFFFF",
                            "edgecolor": "none",
                            "alpha": 0.86,
                        },
                        zorder=6,
                    )
                else:
                    ax.annotate(
                        clean_txt,
                        xy=(x_val, raw_y),
                        xytext=(x_val + (0.16 if dx_pts >= 0 else -0.16), final_y),
                        ha="left" if dx_pts >= 0 else "right",
                        va="center",
                        fontsize=7.8,
                        fontweight="bold",
                        color=color,
                        arrowprops={
                            "arrowstyle": "-",
                            "color": color,
                            "lw": 0.7,
                            "alpha": 0.65,
                        },
                        bbox={
                            "boxstyle": "round,pad=0.16",
                            "facecolor": "#FFFFFF",
                            "edgecolor": "none",
                            "alpha": 0.88,
                        },
                        zorder=6,
                    )


def generate_scaling_chart(
    before_s14: dict[str, Any],
    after_s14: dict[str, Any],
    before_s5: dict[str, Any],
    after_s5: dict[str, Any],
    out_path: Path,
    dpi: int = DEFAULT_CHART_DPI,
) -> Path:
    effective_dpi = max(int(dpi), MIN_CHART_DPI)
    before_series = _extract_scaling_series(before_s14, before_s5)
    after_series = _extract_scaling_series(after_s14, after_s5)

    before_tag = short_commit_label(before_s5.get("commit_sha"), "117e0fb")
    after_raw_sha = short_commit_label(after_s5.get("commit_sha"), "Phase 3")
    after_tag = "Phase 3" if after_raw_sha == before_tag else f"Phase 3 · {after_raw_sha}"

    scenario_meta = [
        ("S1", "S1 Observe (Light Full)", "#2563EB", "o"),
        ("S2", "S2 Layer-1 Headless Act", "#16A34A", "s"),
        ("S5", "S5 Warm MCP 5-Op Cycle", "#EA580C", "^"),
    ]

    all_n = sorted(
        {1, 2, 4, 8}
        | {n for ns, _, _ in before_series.values() for n in ns}
        | {n for ns, _, _ in after_series.values() for n in ns}
    )

    fig, (ax_tput, ax_sp) = plt.subplots(
        1,
        2,
        figsize=(16.4, 8.2),
        gridspec_kw={"wspace": 0.18},
    )
    fig.patch.set_facecolor("#FFFFFF")

    tput_labels_by_x: dict[int, list[tuple[float, str, str, float]]] = {n: [] for n in all_n}
    sp_labels_by_x: dict[int, list[tuple[float, str, str, float]]] = {n: [] for n in all_n}

    max_tput = 10.0
    max_sp = float(max(all_n))

    for key, display_name, color, marker in scenario_meta:
        b_ns, b_tput, b_sp = before_series[key]
        a_ns, a_tput, a_sp = after_series[key]
        if b_tput:
            max_tput = max(max_tput, max(b_tput))
        if a_tput:
            max_tput = max(max_tput, max(a_tput))
        if b_sp:
            max_sp = max(max_sp, max(b_sp))
        if a_sp:
            max_sp = max(max_sp, max(a_sp))

        # Panel Left: Throughput (ops/s)
        ax_tput.plot(
            b_ns,
            b_tput,
            linestyle="--",
            linewidth=1.8,
            color=color,
            alpha=0.68,
            marker=marker,
            markersize=6.8,
            markerfacecolor="#FFFFFF",
            markeredgewidth=1.8,
            markeredgecolor=color,
            label=f"{display_name} — Before ({before_tag})",
            zorder=3,
        )
        ax_tput.plot(
            a_ns,
            a_tput,
            linestyle="-",
            linewidth=2.5,
            color=color,
            marker=marker,
            markersize=7.2,
            markerfacecolor=color,
            markeredgecolor="#FFFFFF",
            markeredgewidth=0.9,
            label=f"{display_name} — After ({after_tag})",
            zorder=4,
        )

        for n_val, v_val in zip(b_ns, b_tput):
            dx = -7.0 if n_val != 2 else 7.0
            tput_labels_by_x[n_val].append((v_val, f"B:{v_val:.1f}", "#475569", dx))
        for n_val, v_val in zip(a_ns, a_tput):
            dx = -7.0 if n_val == 1 else 7.0
            tput_labels_by_x[n_val].append((v_val, f"A:{v_val:.1f}", color, dx))

        # Panel Right: Parallel Speedup S(N)
        ax_sp.plot(
            b_ns,
            b_sp,
            linestyle="--",
            linewidth=1.8,
            color=color,
            alpha=0.68,
            marker=marker,
            markersize=6.8,
            markerfacecolor="#FFFFFF",
            markeredgewidth=1.8,
            markeredgecolor=color,
            label=f"{display_name} — Before",
            zorder=3,
        )
        ax_sp.plot(
            a_ns,
            a_sp,
            linestyle="-",
            linewidth=2.5,
            color=color,
            marker=marker,
            markersize=7.2,
            markerfacecolor=color,
            markeredgecolor="#FFFFFF",
            markeredgewidth=0.9,
            label=f"{display_name} — After",
            zorder=4,
        )

        for n_val, v_val in zip(b_ns, b_sp):
            dx = -7.0 if n_val != 2 else 7.0
            sp_labels_by_x[n_val].append((v_val, f"B:{v_val:.2f}x", "#475569", dx))
        for n_val, v_val in zip(a_ns, a_sp):
            dx = -7.0 if n_val == 1 else 7.0
            sp_labels_by_x[n_val].append((v_val, f"A:{v_val:.2f}x", color, dx))

    # Ideal linear reference line S(N) = N on Panel Right
    ax_sp.plot(
        all_n,
        [float(n) for n in all_n],
        linestyle="--",
        linewidth=1.8,
        color="#0F172A",
        alpha=0.6,
        label="Ideal Linear Scaling S(N) = N",
        zorder=2,
    )
    ax_sp.axhline(1.0, linestyle=":", linewidth=1.0, color="#94A3B8", zorder=1)

    tput_y_top = max_tput * 1.24
    sp_y_top = max(max_sp, float(max(all_n))) * 1.14

    _annotate_column_points(ax_tput, tput_labels_by_x, tput_y_top)
    _annotate_column_points(ax_sp, sp_labels_by_x, sp_y_top)

    for ax in (ax_tput, ax_sp):
        ax.set_xticks(all_n)
        ax.set_xticklabels([f"N={n}" for n in all_n], fontsize=9.5, fontweight="bold", color="#0F172A")
        ax.set_xlim(min(all_n) - 1.35, max(all_n) + 1.25)
        ax.set_xlabel("Concurrent Agents (N)", fontsize=10.0, fontweight="bold", color="#1E293B")
        ax.grid(True, linestyle="--", linewidth=0.7, color="#CBD5E1", alpha=0.75, zorder=0)
        ax.set_axisbelow(True)
        ax.spines["top"].set_visible(False)
        ax.spines["right"].set_visible(False)
        ax.spines["left"].set_color("#94A3B8")
        ax.spines["bottom"].set_color("#94A3B8")
        ax.tick_params(axis="y", labelsize=9.0, colors="#334155")

    ax_tput.set_ylim(0.0, tput_y_top)
    ax_tput.set_ylabel("Aggregate Throughput (ops/s, higher is better)", fontsize=9.8, fontweight="bold", color="#1E293B")
    ax_tput.set_title(
        "A. Multi-Agent Aggregate Throughput (ops/s)",
        fontsize=11.8,
        fontweight="bold",
        color="#0F172A",
        loc="left",
        pad=20,
    )
    ax_tput.text(
        0.0,
        1.015,
        "S1 (snapshots/s), S2 (Layer-1 actions/s), S5 Warm MCP (5-op cycle ops/s) · B = Before, A = After",
        transform=ax_tput.transAxes,
        fontsize=8.5,
        color="#475569",
        va="bottom",
        ha="left",
    )

    ax_sp.set_ylim(0.0, sp_y_top)
    ax_sp.set_ylabel("Parallel Speedup S(N) = Tput(N) / Tput(1)", fontsize=9.8, fontweight="bold", color="#1E293B")
    ax_sp.set_title(
        "B. Parallel Speedup S(N) vs Linear Ideal",
        fontsize=11.8,
        fontweight="bold",
        color="#0F172A",
        loc="left",
        pad=20,
    )
    ax_sp.text(
        0.0,
        1.015,
        "Dashed black diagonal: Ideal Linear S(N) = N · Dashed colored: Before · Solid colored: After",
        transform=ax_sp.transAxes,
        fontsize=8.5,
        color="#475569",
        va="bottom",
        ha="left",
    )

    handles_l, labels_l = ax_tput.get_legend_handles_labels()
    ideal_patch = mpatches.Patch(facecolor="none", edgecolor="none")
    ideal_line = plt.Line2D([0], [0], color="#0F172A", linestyle="--", linewidth=1.8, label="Ideal Linear S(N) = N")
    _ = ideal_patch
    fig.legend(
        [*handles_l, ideal_line],
        [*labels_l, "Ideal Linear S(N) = N"],
        loc="lower center",
        bbox_to_anchor=(0.5, 0.012),
        ncol=4,
        frameon=True,
        facecolor="#F8FAFC",
        edgecolor="#CBD5E1",
        fontsize=8.5,
    )

    title_str = sanitize_public_text(
        f"Phase 3 Parallel Scaling Across N = 1, 2, 4, 8 Agents — Before ({before_tag}) vs After ({after_tag})"
    )
    subtitle_str = sanitize_public_text(
        "Headless multi-window execution (no focus steal, no cursor hijacking) · Exact measurements annotated per concurrency level"
    )
    assert_privacy_clean_text(title_str, "scaling title")
    assert_privacy_clean_text(subtitle_str, "scaling subtitle")

    fig.suptitle(
        title_str,
        x=0.035,
        y=0.972,
        ha="left",
        fontsize=14.2,
        fontweight="bold",
        color="#0F172A",
    )
    fig.text(
        0.035,
        0.928,
        subtitle_str,
        ha="left",
        fontsize=9.5,
        color="#475569",
    )

    fig.subplots_adjust(left=0.055, right=0.975, top=0.83, bottom=0.175)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(
        out_path,
        dpi=effective_dpi,
        facecolor="#FFFFFF",
        metadata={"Software": "agent-desktop-phase3-visuals"},
    )
    plt.close(fig)
    assert_png_privacy_clean(out_path)
    return out_path


# ---------------------------------------------------------------------------
# Win32 Isolated Test Window Host + PrintWindow Capture (Windows Only)
# ---------------------------------------------------------------------------


def _enable_per_monitor_dpi_v2() -> None:
    if sys.platform != "win32":
        return
    try:
        ctypes.windll.user32.SetProcessDpiAwarenessContext(ctypes.c_ssize_t(-4))
    except Exception:
        try:
            ctypes.windll.shcore.SetProcessDpiAwareness(2)
        except Exception:
            pass


def _run_internal_win32_host(count: int) -> int:
    """Internal subprocess hosting `count` isolated non-activating Win32 windows."""
    if sys.platform != "win32":
        raise RuntimeError("Win32 test window host requires Windows")

    from ctypes import wintypes

    _enable_per_monitor_dpi_v2()
    user32 = ctypes.windll.user32
    gdi32 = ctypes.windll.gdi32
    kernel32 = ctypes.windll.kernel32

    LRESULT = ctypes.c_ssize_t
    WPARAM = ctypes.c_size_t
    LPARAM = ctypes.c_ssize_t
    WNDPROC = ctypes.WINFUNCTYPE(LRESULT, wintypes.HWND, wintypes.UINT, WPARAM, LPARAM)

    class WNDCLASSW(ctypes.Structure):
        _fields_ = [
            ("style", wintypes.UINT),
            ("lpfnWndProc", WNDPROC),
            ("cbClsExtra", ctypes.c_int),
            ("cbWndExtra", ctypes.c_int),
            ("hInstance", wintypes.HINSTANCE),
            ("hIcon", wintypes.HANDLE),
            ("hCursor", wintypes.HANDLE),
            ("hbrBackground", wintypes.HBRUSH),
            ("lpszMenuName", wintypes.LPCWSTR),
            ("lpszClassName", wintypes.LPCWSTR),
        ]

    user32.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT, WPARAM, LPARAM]
    user32.DefWindowProcW.restype = LRESULT
    user32.RegisterClassW.argtypes = [ctypes.POINTER(WNDCLASSW)]
    user32.RegisterClassW.restype = wintypes.ATOM
    user32.CreateWindowExW.argtypes = [
        wintypes.DWORD,
        wintypes.LPCWSTR,
        wintypes.LPCWSTR,
        wintypes.DWORD,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        wintypes.HWND,
        wintypes.HMENU,
        wintypes.HINSTANCE,
        wintypes.LPVOID,
    ]
    user32.CreateWindowExW.restype = wintypes.HWND
    user32.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
    user32.ShowWindow.restype = wintypes.BOOL
    user32.UpdateWindow.argtypes = [wintypes.HWND]
    user32.UpdateWindow.restype = wintypes.BOOL
    user32.DestroyWindow.argtypes = [wintypes.HWND]
    user32.DestroyWindow.restype = wintypes.BOOL
    user32.IsWindow.argtypes = [wintypes.HWND]
    user32.IsWindow.restype = wintypes.BOOL
    user32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT]
    user32.GetMessageW.restype = wintypes.BOOL
    user32.TranslateMessage.argtypes = [ctypes.POINTER(wintypes.MSG)]
    user32.TranslateMessage.restype = wintypes.BOOL
    user32.DispatchMessageW.argtypes = [ctypes.POINTER(wintypes.MSG)]
    user32.DispatchMessageW.restype = LRESULT
    user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, WPARAM, LPARAM]
    user32.PostMessageW.restype = wintypes.BOOL
    user32.PostQuitMessage.argtypes = [ctypes.c_int]
    user32.PostQuitMessage.restype = None
    user32.SendMessageW.argtypes = [wintypes.HWND, wintypes.UINT, WPARAM, LPARAM]
    user32.SendMessageW.restype = LRESULT
    user32.SetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPCWSTR]
    user32.SetWindowTextW.restype = wintypes.BOOL
    user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetWindowTextW.restype = ctypes.c_int
    user32.InvalidateRect.argtypes = [wintypes.HWND, ctypes.c_void_p, wintypes.BOOL]
    user32.InvalidateRect.restype = wintypes.BOOL
    kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
    kernel32.GetModuleHandleW.restype = wintypes.HINSTANCE
    gdi32.CreateSolidBrush.argtypes = [wintypes.COLORREF]
    gdi32.CreateSolidBrush.restype = wintypes.HBRUSH
    gdi32.CreateFontW.argtypes = [
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPCWSTR,
    ]
    gdi32.CreateFontW.restype = wintypes.HANDLE
    gdi32.DeleteObject.argtypes = [wintypes.HANDLE]
    gdi32.DeleteObject.restype = wintypes.BOOL
    gdi32.SetBkMode.argtypes = [wintypes.HDC, ctypes.c_int]
    gdi32.SetBkMode.restype = ctypes.c_int
    gdi32.SetTextColor.argtypes = [wintypes.HDC, wintypes.COLORREF]
    gdi32.SetTextColor.restype = wintypes.COLORREF

    WS_OVERLAPPEDWINDOW = 0x00CF0000
    WS_CHILD = 0x40000000
    WS_VISIBLE = 0x10000000
    WS_BORDER = 0x00800000
    WS_EX_NOACTIVATE = 0x08000000
    SW_SHOWNOACTIVATE = 4
    BS_AUTOCHECKBOX = 0x0003
    ES_AUTOHSCROLL = 0x0080
    WM_COMMAND = 0x0111
    WM_CLOSE = 0x0010
    WM_DESTROY = 0x0002
    WM_SETFONT = 0x0030
    WM_CTLCOLORSTATIC = 0x0138
    EN_CHANGE = 0x0300

    IDC_SAVE = 4001
    IDC_VALIDATE = 4002
    IDC_CHECK = 4005
    IDC_EDIT = 4006
    IDC_STATUS = 4007

    bg_brush = gdi32.CreateSolidBrush(0x00FCFAF8)  # BGR for #F8FAFC
    state_by_hwnd: dict[int, dict[str, int]] = {}
    state_lock = threading.Lock()

    def _wnd_proc(hwnd: int, msg: int, wparam: int, lparam: int) -> int:
        key = int(hwnd or 0)
        if msg == WM_COMMAND:
            ctrl_id = wparam & 0xFFFF
            notify_code = (wparam >> 16) & 0xFFFF
            with state_lock:
                st = state_by_hwnd.get(key)
            if st is not None:
                status_h = st["status"]
                edit_h = st["edit"]
                if ctrl_id == IDC_EDIT and notify_code == EN_CHANGE:
                    buf = ctypes.create_unicode_buffer(512)
                    user32.GetWindowTextW(edit_h, buf, 512)
                    val = buf.value
                    user32.SetWindowTextW(status_h, f"Status: UIA ValueUpdated -> {val}")
                    user32.InvalidateRect(hwnd, None, True)
                elif ctrl_id == IDC_SAVE:
                    st["clicks"] += 1
                    user32.SetWindowTextW(status_h, f"Status: Save#{st['clicks']} verified")
                    user32.InvalidateRect(hwnd, None, True)
            return 0
        if msg == WM_CTLCOLORSTATIC:
            hdc = wintypes.HDC(wparam)
            gdi32.SetBkMode(hdc, 1)  # TRANSPARENT
            gdi32.SetTextColor(hdc, 0x003B291E)  # #1E293B in BGR
            return int(bg_brush)
        if msg == WM_CLOSE:
            user32.DestroyWindow(hwnd)
            return 0
        if msg == WM_DESTROY:
            user32.PostQuitMessage(0)
            return 0
        return int(user32.DefWindowProcW(hwnd, msg, wparam, lparam))

    wnd_proc_cb = WNDPROC(_wnd_proc)
    hinstance = kernel32.GetModuleHandleW(None)
    cls_name = f"CuPhase3VerifyWindow_{os.getpid()}"
    wc = WNDCLASSW()
    wc.style = 0x0003  # CS_HREDRAW | CS_VREDRAW
    wc.lpfnWndProc = wnd_proc_cb
    wc.cbClsExtra = 0
    wc.cbWndExtra = 0
    wc.hInstance = hinstance
    wc.hIcon = None
    wc.hCursor = None
    wc.hbrBackground = bg_brush
    wc.lpszMenuName = None
    wc.lpszClassName = cls_name

    if not user32.RegisterClassW(ctypes.byref(wc)):
        raise RuntimeError("RegisterClassW failed for isolated verification window")

    ready_events: list[threading.Event] = []
    win_records: list[dict[str, Any] | None] = [None] * count
    gui_threads: list[threading.Thread] = []
    created_fonts: list[int] = []
    font_lock = threading.Lock()

    def _gui_worker(idx: int, ev: threading.Event) -> None:
        title = (
            AGENT_SPECS[idx][3]
            if idx < len(AGENT_SPECS)
            else f"Worker Window {idx + 1}"
        )
        greek = GREEK_TAGS[idx] if idx < len(GREEK_TAGS) else f"W{idx + 1}"

        dpi = 96
        try:
            dpi = int(user32.GetDpiForSystem()) or 96
        except Exception:
            dpi = 96
        scale = dpi / 96.0

        def sc(px: int) -> int:
            return int(round(px * scale))

        col = idx % 2
        row = idx // 2
        x = sc(48 + col * 660)
        y = sc(48 + row * 270)
        w = sc(640)
        h = sc(238)

        root = user32.CreateWindowExW(
            WS_EX_NOACTIVATE,
            cls_name,
            title,
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            w,
            h,
            None,
            None,
            hinstance,
            None,
        )
        if not root:
            ev.set()
            return

        font_regular = gdi32.CreateFontW(
            -sc(14), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, "Segoe UI"
        )
        font_bold = gdi32.CreateFontW(
            -sc(14), 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, "Segoe UI"
        )
        with font_lock:
            if font_regular:
                created_fonts.append(int(font_regular))
            if font_bold:
                created_fonts.append(int(font_bold))

        hdr = user32.CreateWindowExW(
            0,
            "STATIC",
            f"Isolated Headless Win32 Target  |  Slot {idx + 1} ({greek})  |  SW_SHOWNOACTIVATE",
            WS_CHILD | WS_VISIBLE,
            sc(14),
            sc(10),
            sc(590),
            sc(22),
            root,
            None,
            hinstance,
            None,
        )
        save_btn = user32.CreateWindowExW(
            0,
            "BUTTON",
            "Save",
            WS_CHILD | WS_VISIBLE,
            sc(14),
            sc(38),
            sc(88),
            sc(28),
            root,
            wintypes.HMENU(IDC_SAVE),
            hinstance,
            None,
        )
        val_btn = user32.CreateWindowExW(
            0,
            "BUTTON",
            "Validate",
            WS_CHILD | WS_VISIBLE,
            sc(110),
            sc(38),
            sc(96),
            sc(28),
            root,
            wintypes.HMENU(IDC_VALIDATE),
            hinstance,
            None,
        )
        chk_box = user32.CreateWindowExW(
            0,
            "BUTTON",
            "Auto-Verify",
            WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX,
            sc(220),
            sc(38),
            sc(130),
            sc(28),
            root,
            wintypes.HMENU(IDC_CHECK),
            hinstance,
            None,
        )
        lbl = user32.CreateWindowExW(
            0,
            "STATIC",
            "Layer-1 Semantic ValuePattern Input:",
            WS_CHILD | WS_VISIBLE,
            sc(14),
            sc(76),
            sc(340),
            sc(20),
            root,
            None,
            hinstance,
            None,
        )
        edit = user32.CreateWindowExW(
            0,
            "EDIT",
            "ready",
            WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL,
            sc(14),
            sc(100),
            sc(590),
            sc(30),
            root,
            wintypes.HMENU(IDC_EDIT),
            hinstance,
            None,
        )
        status = user32.CreateWindowExW(
            0,
            "STATIC",
            "Status: Idle (awaiting parallel Layer-1 action)",
            WS_CHILD | WS_VISIBLE,
            sc(14),
            sc(142),
            sc(590),
            sc(24),
            root,
            wintypes.HMENU(IDC_STATUS),
            hinstance,
            None,
        )

        for ctrl, fnt in (
            (hdr, font_bold),
            (save_btn, font_regular),
            (val_btn, font_regular),
            (chk_box, font_regular),
            (lbl, font_bold),
            (edit, font_bold),
            (status, font_regular),
        ):
            if ctrl and fnt:
                user32.SendMessageW(ctrl, WM_SETFONT, int(fnt), 1)

        with state_lock:
            state_by_hwnd[int(root)] = {
                "edit": int(edit),
                "status": int(status),
                "clicks": 0,
            }

        user32.ShowWindow(root, SW_SHOWNOACTIVATE)
        user32.UpdateWindow(root)

        win_records[idx] = {
            "index": idx,
            "hwnd": int(root),
            "hwnd_hex": f"0x{int(root):x}",
            "window_id": f"w-{int(root)}",
            "title": title,
        }
        ev.set()

        msg = wintypes.MSG()
        while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            user32.TranslateMessage(ctypes.byref(msg))
            user32.DispatchMessageW(ctypes.byref(msg))

    for i in range(count):
        ev = threading.Event()
        ready_events.append(ev)
        th = threading.Thread(target=_gui_worker, args=(i, ev), daemon=False)
        gui_threads.append(th)
        th.start()

    for ev in ready_events:
        ev.wait(timeout=10.0)

    if any(r is None for r in win_records):
        for r in win_records:
            if r is not None:
                user32.PostMessageW(wintypes.HWND(r["hwnd"]), WM_CLOSE, 0, 0)
        raise RuntimeError("Failed to create all isolated Win32 test windows")

    sys.stdout.write(
        json.dumps({"ready": True, "pid": os.getpid(), "windows": win_records}) + "\n"
    )
    sys.stdout.flush()

    try:
        for line in sys.stdin:
            if line.strip().lower() in ("quit", "exit", "stop"):
                break
    except Exception:
        pass
    finally:
        for r in win_records:
            if r is not None and user32.IsWindow(wintypes.HWND(r["hwnd"])):
                user32.PostMessageW(wintypes.HWND(r["hwnd"]), WM_CLOSE, 0, 0)
        for th in gui_threads:
            th.join(timeout=3.0)
        for fnt in created_fonts:
            gdi32.DeleteObject(wintypes.HANDLE(fnt))
        if bg_brush:
            gdi32.DeleteObject(bg_brush)

    return 0


def _get_cursor_and_foreground() -> tuple[tuple[int, int], int]:
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    user32.GetCursorPos.argtypes = [ctypes.POINTER(wintypes.POINT)]
    user32.GetCursorPos.restype = wintypes.BOOL
    user32.GetForegroundWindow.argtypes = []
    user32.GetForegroundWindow.restype = wintypes.HWND

    pt = wintypes.POINT()
    user32.GetCursorPos(ctypes.byref(pt))
    fg = int(user32.GetForegroundWindow() or 0)
    return (int(pt.x), int(pt.y)), fg


def _is_window_alive(hwnd: int) -> bool:
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    user32.IsWindow.argtypes = [wintypes.HWND]
    user32.IsWindow.restype = wintypes.BOOL
    return bool(user32.IsWindow(wintypes.HWND(hwnd)))


def print_window_isolated(hwnd: int) -> Image.Image:
    """Capture ONLY `hwnd` via `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)` — zero screen BitBlt."""
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    gdi32 = ctypes.windll.gdi32
    dwmapi = ctypes.windll.dwmapi

    class BITMAPINFOHEADER(ctypes.Structure):
        _fields_ = [
            ("biSize", wintypes.DWORD),
            ("biWidth", wintypes.LONG),
            ("biHeight", wintypes.LONG),
            ("biPlanes", wintypes.WORD),
            ("biBitCount", wintypes.WORD),
            ("biCompression", wintypes.DWORD),
            ("biSizeImage", wintypes.DWORD),
            ("biXPelsPerMeter", wintypes.LONG),
            ("biYPelsPerMeter", wintypes.LONG),
            ("biClrUsed", wintypes.DWORD),
            ("biClrImportant", wintypes.DWORD),
        ]

    class BITMAPINFO(ctypes.Structure):
        _fields_ = [
            ("bmiHeader", BITMAPINFOHEADER),
            ("bmiColors", wintypes.DWORD * 3),
        ]

    user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
    user32.GetWindowRect.restype = wintypes.BOOL
    user32.PrintWindow.argtypes = [wintypes.HWND, wintypes.HDC, wintypes.UINT]
    user32.PrintWindow.restype = wintypes.BOOL
    gdi32.CreateCompatibleDC.argtypes = [wintypes.HDC]
    gdi32.CreateCompatibleDC.restype = wintypes.HDC
    gdi32.DeleteDC.argtypes = [wintypes.HDC]
    gdi32.DeleteDC.restype = wintypes.BOOL
    gdi32.CreateDIBSection.argtypes = [
        wintypes.HDC,
        ctypes.POINTER(BITMAPINFO),
        wintypes.UINT,
        ctypes.POINTER(ctypes.c_void_p),
        wintypes.HANDLE,
        wintypes.DWORD,
    ]
    gdi32.CreateDIBSection.restype = wintypes.HBITMAP
    gdi32.SelectObject.argtypes = [wintypes.HDC, wintypes.HANDLE]
    gdi32.SelectObject.restype = wintypes.HANDLE
    gdi32.DeleteObject.argtypes = [wintypes.HANDLE]
    gdi32.DeleteObject.restype = wintypes.BOOL
    dwmapi.DwmGetWindowAttribute.argtypes = [
        wintypes.HWND,
        wintypes.DWORD,
        ctypes.c_void_p,
        wintypes.DWORD,
    ]
    dwmapi.DwmGetWindowAttribute.restype = ctypes.c_long

    win_rect = wintypes.RECT()
    if not user32.GetWindowRect(wintypes.HWND(hwnd), ctypes.byref(win_rect)):
        raise RuntimeError(f"GetWindowRect failed for HWND 0x{hwnd:x}")

    width = int(win_rect.right - win_rect.left)
    height = int(win_rect.bottom - win_rect.top)
    if width <= 0 or height <= 0:
        raise RuntimeError(f"Invalid window bounds {width}x{height} for HWND 0x{hwnd:x}")

    hdc_mem = gdi32.CreateCompatibleDC(None)
    if not hdc_mem:
        raise RuntimeError("CreateCompatibleDC(None) failed")

    hbmp = None
    old_obj = None
    try:
        bmi = BITMAPINFO()
        bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
        bmi.bmiHeader.biWidth = width
        bmi.bmiHeader.biHeight = -height  # top-down DIB
        bmi.bmiHeader.biPlanes = 1
        bmi.bmiHeader.biBitCount = 32
        bmi.bmiHeader.biCompression = 0  # BI_RGB

        bits_ptr = ctypes.c_void_p()
        hbmp = gdi32.CreateDIBSection(
            hdc_mem, ctypes.byref(bmi), 0, ctypes.byref(bits_ptr), None, 0
        )
        if not hbmp or not bits_ptr.value:
            raise RuntimeError("CreateDIBSection failed")

        old_obj = gdi32.SelectObject(hdc_mem, hbmp)

        PW_RENDERFULLCONTENT = 0x00000002
        ok = user32.PrintWindow(wintypes.HWND(hwnd), hdc_mem, PW_RENDERFULLCONTENT)
        if not ok:
            ok = user32.PrintWindow(wintypes.HWND(hwnd), hdc_mem, 0)
        if not ok:
            raise RuntimeError(f"PrintWindow failed for HWND 0x{hwnd:x}")

        buf_len = width * height * 4
        raw_bytes = ctypes.string_at(bits_ptr.value, buf_len)
        rgba_img = Image.frombuffer("RGBA", (width, height), raw_bytes, "raw", "BGRA", 0, 1).copy()
    finally:
        if old_obj:
            gdi32.SelectObject(hdc_mem, old_obj)
        if hbmp:
            gdi32.DeleteObject(hbmp)
        gdi32.DeleteDC(hdc_mem)

    # Trim invisible Windows 11 DWM extended shadow/resize margins if reported
    ext_rect = wintypes.RECT()
    DWMWA_EXTENDED_FRAME_BOUNDS = 9
    hr = dwmapi.DwmGetWindowAttribute(
        wintypes.HWND(hwnd),
        DWMWA_EXTENDED_FRAME_BOUNDS,
        ctypes.byref(ext_rect),
        ctypes.sizeof(wintypes.RECT),
    )
    if hr == 0:
        crop_l = max(0, int(ext_rect.left - win_rect.left))
        crop_t = max(0, int(ext_rect.top - win_rect.top))
        crop_r = min(width, int(ext_rect.right - win_rect.left))
        crop_b = min(height, int(ext_rect.bottom - win_rect.top))
        if crop_r - crop_l >= 64 and crop_b - crop_t >= 48:
            rgba_img = rgba_img.crop((crop_l, crop_t, crop_r, crop_b))

    # PrintWindow leaves alpha=0 on classic GDI child regions; force opaque interior
    r, g, b, _a = rgba_img.split()
    rgb_img = Image.merge("RGB", (r, g, b))
    return rgb_img


# ---------------------------------------------------------------------------
# Multiplexed MCP Client & Subprocess Host Wrapper for Live Verification
# ---------------------------------------------------------------------------


class IsolatedWin32Fleet:
    def __init__(self, count: int = 4) -> None:
        self.proc = subprocess.Popen(
            [sys.executable, str(Path(__file__).resolve()), "--_internal-win32-host", "--_count", str(count)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.windows: list[dict[str, Any]] = []
        self._wait_ready(count)

    def _wait_ready(self, expected: int) -> None:
        assert self.proc.stdout is not None
        box: dict[str, Any] = {}

        def _reader() -> None:
            try:
                box["line"] = self.proc.stdout.readline()
            except Exception as exc:
                box["err"] = str(exc)

        th = threading.Thread(target=_reader, daemon=True)
        th.start()
        th.join(timeout=15.0)
        if th.is_alive():
            self.close()
            raise RuntimeError("Timed out waiting for isolated Win32 test windows")
        line = str(box.get("line") or "").strip()
        if not line:
            stderr_out = self.proc.stderr.read() if self.proc.stderr else ""
            self.close()
            raise RuntimeError(f"Win32 host exited early: {stderr_out}")
        payload = json.loads(line)
        wins = payload.get("windows") or []
        if not payload.get("ready") or len(wins) != expected:
            self.close()
            raise RuntimeError(f"Unexpected Win32 host payload: {payload}")
        self.windows = wins

    def close(self) -> None:
        try:
            if self.proc.stdin and not self.proc.stdin.closed:
                try:
                    self.proc.stdin.write("quit\n")
                    self.proc.stdin.flush()
                except Exception:
                    pass
                try:
                    self.proc.stdin.close()
                except Exception:
                    pass
            try:
                self.proc.wait(timeout=4.0)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=2.0)
        finally:
            for stream in (self.proc.stdout, self.proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except Exception:
                        pass


class McpStdioSession:
    def __init__(self, binary_path: Path, isolated_home: Path) -> None:
        env = os.environ.copy()
        env["AGENT_DESKTOP_HOME"] = str(isolated_home)
        self.proc = subprocess.Popen(
            [str(binary_path), "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env,
        )
        self._write_lock = threading.Lock()
        self._pending_lock = threading.Lock()
        self._next_id = 1
        self._pending: dict[int, tuple[threading.Event, dict[str, Any]]] = {}
        self._closed = False
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self) -> None:
        assert self.proc.stdout is not None
        try:
            for line in self.proc.stdout:
                stripped = line.strip()
                if not stripped:
                    continue
                try:
                    msg = json.loads(stripped)
                except Exception:
                    continue
                req_id = msg.get("id")
                if req_id is None:
                    continue
                with self._pending_lock:
                    waiter = self._pending.pop(int(req_id), None)
                if waiter is not None:
                    ev, box = waiter
                    box["resp"] = msg
                    ev.set()
        finally:
            with self._pending_lock:
                self._closed = True
                for ev, box in self._pending.values():
                    box.setdefault("error", "MCP stdout closed")
                    ev.set()
                self._pending.clear()

    def request(self, method: str, params: dict[str, Any], timeout: float = 30.0) -> dict[str, Any]:
        assert self.proc.stdin is not None
        ev = threading.Event()
        box: dict[str, Any] = {}
        with self._write_lock:
            if self._closed:
                raise RuntimeError("MCP session already closed")
            req_id = self._next_id
            self._next_id += 1
            with self._pending_lock:
                self._pending[req_id] = (ev, box)
            wire = json.dumps(
                {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params},
                separators=(",", ":"),
            )
            self.proc.stdin.write(wire + "\n")
            self.proc.stdin.flush()

        if not ev.wait(timeout=timeout):
            with self._pending_lock:
                self._pending.pop(req_id, None)
            raise TimeoutError(f"MCP request {method} (id={req_id}) timed out")
        if "error" in box:
            raise RuntimeError(str(box["error"]))
        return box["resp"]

    def initialize(self) -> None:
        resp = self.request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "phase3-parallel-verifier", "version": "1.0"},
            },
        )
        if "error" in resp:
            raise RuntimeError(f"MCP initialize failed: {resp}")
        assert self.proc.stdin is not None
        with self._write_lock:
            self.proc.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            self.proc.stdin.flush()

    def call_tool(self, name: str, arguments: dict[str, Any], timeout: float = 30.0) -> dict[str, Any]:
        deadline = time.perf_counter() + 12.0
        while True:
            resp = self.request("tools/call", {"name": name, "arguments": arguments}, timeout=timeout)
            if "error" in resp:
                raise RuntimeError(f"JSON-RPC error calling {name}: {resp['error']}")
            result = resp["result"]
            if result.get("isError"):
                content = result.get("content") or []
                txt = str(content[0].get("text") or "") if content and isinstance(content[0], dict) else ""
                if "already running; retry when one finishes" in txt and time.perf_counter() < deadline:
                    time.sleep(0.002)
                    continue
                raise RuntimeError(f"MCP tool {name} returned error: {result}")
            return result["structuredContent"]["data"]

    def close(self) -> None:
        try:
            if self.proc.stdin and not self.proc.stdin.closed:
                try:
                    self.proc.stdin.close()
                except Exception:
                    pass
            try:
                self.proc.wait(timeout=4.0)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=2.0)
        finally:
            for stream in (self.proc.stdout, self.proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except Exception:
                        pass


def _find_edit_ref(controls: list[dict[str, Any]]) -> str:
    for ctrl in controls:
        role = str(ctrl.get("role") or "").strip().lower()
        ref_id = ctrl.get("ref_id")
        if ref_id and any(tok in role for tok in ("textfield", "edit", "textbox")):
            return str(ref_id)
    raise RuntimeError(f"No edit control found in structured snapshot controls ({len(controls)} controls)")


def _load_font(size: int, bold: bool = False, mono: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates: list[Path] = []
    if sys.platform == "win32":
        fonts_dir = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "Fonts"
        if mono:
            candidates.extend([fonts_dir / ("consolab.ttf" if bold else "consola.ttf")])
        else:
            candidates.extend([fonts_dir / ("segoeuib.ttf" if bold else "segoeui.ttf")])
    mpl_fonts = Path(matplotlib.get_data_path()) / "fonts" / "ttf"
    if mono:
        candidates.append(mpl_fonts / ("DejaVuSansMono-Bold.ttf" if bold else "DejaVuSansMono.ttf"))
    else:
        candidates.append(mpl_fonts / ("DejaVuSans-Bold.ttf" if bold else "DejaVuSans.ttf"))

    for path in candidates:
        if path.is_file():
            try:
                return ImageFont.truetype(str(path), size=size)
            except Exception:
                continue
    return ImageFont.load_default()


def _hex_to_rgb(hex_color: str) -> tuple[int, int, int]:
    s = hex_color.strip().lstrip("#")
    return int(s[0:2], 16), int(s[2:4], 16), int(s[4:6], 16)


def generate_verification_image(binary_path: Path, out_path: Path) -> Path:
    if sys.platform != "win32":
        raise RuntimeError("--capture-verification requires Windows (Win32 PrintWindow + UIA)")
    if not binary_path.is_file():
        raise FileNotFoundError(f"agent-desktop binary not found: {binary_path.name}")

    _enable_per_monitor_dpi_v2()
    scratch_home = Path(tempfile.mkdtemp(prefix="cu_p3_verify_")).resolve()
    pipe_name = rf"\\.\pipe\cu-phase3-verify-{os.getpid()}-{int(time.time() * 1000) % 100000}"

    fleet: IsolatedWin32Fleet | None = None
    mcp: McpStdioSession | None = None
    tracked_hwnds: list[int] = []

    cursor_before, _fg_before = _get_cursor_and_foreground()
    hub_started = False

    try:
        fleet = IsolatedWin32Fleet(count=4)
        windows = fleet.windows
        tracked_hwnds = [int(w["hwnd"]) for w in windows]

        mcp = McpStdioSession(binary_path=binary_path, isolated_home=scratch_home)
        mcp.initialize()

        # 1. Start headless MultiCursorHub on dedicated Named Pipe (`enable_overlay: false`)
        hub_start_data = mcp.call_tool(
            "cu_multicursor_hub",
            {
                "action": "start",
                "enable_overlay": False,
                "pipe_name": pipe_name,
            },
        )
        hub_started = True
        if not hub_start_data.get("running") or hub_start_data.get("enable_overlay") is not False:
            raise RuntimeError(f"Unexpected headless hub start state: {hub_start_data}")

        # 2. Register 4 independent color-coded agents
        for aid, aname, acolor, _wtitle in AGENT_SPECS:
            reg_data = mcp.call_tool(
                "cu_multicursor_hub",
                {
                    "action": "register_agent",
                    "agent_id": aid,
                    "agent_name": aname,
                    "cursor_color": acolor,
                },
            )
            agent_obj = reg_data.get("agent", {})
            if agent_obj.get("agent_name") != aname or str(agent_obj.get("cursor_color", "")).upper() != acolor.upper():
                raise RuntimeError(f"Agent registration mismatch for {aid}: {reg_data}")

        # 3. Prime structured snapshot per window/agent to resolve target Edit ref_id
        edit_refs: list[str] = []
        for idx, (aid, _aname, _acolor, _wtitle) in enumerate(AGENT_SPECS):
            snap_data = mcp.call_tool(
                "cu_structured_snapshot",
                {
                    "window": windows[idx]["window_id"],
                    "agent_id": aid,
                    "incremental": True,
                    "reset_baseline": True,
                    "max_depth": 10,
                    "timeout_ms": 15000,
                },
            )
            controls = snap_data["update"]["snapshot"]["controls"]
            edit_refs.append(_find_edit_ref(controls))

        # 4. Run 4 parallel Layer-1 `cu_hybrid_act` (`allow_physical_fallback=false`) calls
        barrier = threading.Barrier(5)
        act_results: list[dict[str, Any] | None] = [None] * 4
        worker_errors: list[str] = []
        err_lock = threading.Lock()

        def _act_worker(idx: int) -> None:
            aid, aname, _acolor, _wtitle = AGENT_SPECS[idx]
            greek = GREEK_TAGS[idx]
            win_id = windows[idx]["window_id"]
            ref_id = edit_refs[idx]
            payload_text = f"[{aname}] Parallel Layer-1 SetValue OK ({greek})"
            try:
                barrier.wait(timeout=10.0)
                t0 = time.perf_counter()
                res = mcp.call_tool(
                    "cu_hybrid_act",
                    {
                        "window": win_id,
                        "ref_id": ref_id,
                        "action": "set_value",
                        "value": payload_text,
                        "allow_physical_fallback": False,
                        "agent_id": aid,
                        "timeout_ms": 15000,
                    },
                )
                rpc_ms = (time.perf_counter() - t0) * 1000.0
                res["_rpc_ms"] = round(rpc_ms, 2)
                res["_payload"] = payload_text
                act_results[idx] = res
                barrier.wait(timeout=15.0)
            except Exception as exc:
                with err_lock:
                    worker_errors.append(f"{aid}: {exc}")
                try:
                    barrier.abort()
                except Exception:
                    pass

        threads = [threading.Thread(target=_act_worker, args=(i,)) for i in range(4)]
        for th in threads:
            th.start()

        barrier.wait(timeout=10.0)
        t_batch0 = time.perf_counter()
        barrier.wait(timeout=15.0)
        parallel_wall_ms = (time.perf_counter() - t_batch0) * 1000.0

        for th in threads:
            th.join(timeout=5.0)

        if worker_errors or any(r is None for r in act_results):
            raise RuntimeError(f"Parallel verification workers failed: {worker_errors}")

        # 5. Read live MultiCursorHub status after parallel Layer-1 execution
        hub_status = mcp.call_tool("cu_multicursor_hub", {"action": "status"})
        cursor_after, fg_after = _get_cursor_and_foreground()
        mouse_moved = cursor_before != cursor_after
        focus_stolen = fg_after in tracked_hwnds

        # Allow GDI child controls to settle paint before per-window PrintWindow
        time.sleep(0.05)
        window_captures: list[Image.Image] = [
            print_window_isolated(int(w["hwnd"])) for w in windows
        ]

        # Stop Hub explicitly before closing MCP process
        mcp.call_tool("cu_multicursor_hub", {"action": "stop"})
        hub_started = False
    finally:
        if mcp is not None:
            if hub_started:
                try:
                    mcp.call_tool("cu_multicursor_hub", {"action": "stop"}, timeout=3.0)
                except Exception:
                    pass
            mcp.close()
            mcp = None
        if fleet is not None:
            fleet.close()
            fleet = None
        shutil.rmtree(scratch_home, ignore_errors=True)

    # Confirm 100% of spawned Win32 HWNDs are destroyed before composing badge
    deadline_cleanup = time.perf_counter() + 2.0
    while time.perf_counter() < deadline_cleanup:
        if all(not _is_window_alive(h) for h in tracked_hwnds):
            break
        time.sleep(0.02)
    cleanup_verified = all(not _is_window_alive(h) for h in tracked_hwnds)
    if not cleanup_verified:
        raise RuntimeError("Cleanup verification failed: one or more test HWNDs remained alive")

    # Validate Hub telemetry integrity
    active_by_id = {
        str(a.get("agent_id")): a for a in (hub_status.get("active_agents") or [])
    }
    all_verified = all(
        r is not None and str(r.get("verdict")) == "delivered_verified"
        for r in act_results
    )
    all_idle = True
    profiles_intact = True
    for aid, aname, acolor, _wtitle in AGENT_SPECS:
        a_info = active_by_id.get(aid)
        if not a_info:
            profiles_intact = False
            all_idle = False
            continue
        if str(a_info.get("state", "")).lower() != "idle":
            all_idle = False
        if a_info.get("agent_name") != aname or str(a_info.get("cursor_color", "")).upper() != acolor.upper():
            profiles_intact = False

    # -----------------------------------------------------------------------
    # Compose 2x2 PrintWindow Evidence + Live Hub Telemetry Panel (2400x1640)
    # -----------------------------------------------------------------------
    canvas_w, canvas_h = 2400, 1640
    canvas = Image.new("RGB", (canvas_w, canvas_h), (241, 245, 249))  # #F1F5F9
    draw = ImageDraw.Draw(canvas)

    f_title = _load_font(30, bold=True)
    f_sub = _load_font(17, bold=False)
    f_pill = _load_font(15, bold=True)
    f_card_hdr = _load_font(18, bold=True)
    f_card_meta = _load_font(13, bold=False, mono=True)
    f_tbl_hdr = _load_font(16, bold=True)
    f_tbl_row = _load_font(15, bold=False, mono=True)
    f_tbl_bold = _load_font(15, bold=True, mono=True)

    # Top dark header banner
    header_h = 152
    draw.rectangle([(0, 0), (canvas_w, header_h)], fill=(15, 23, 42))  # #0F172A
    draw.text(
        (36, 20),
        "Phase 3 Parallel Execution Verification — 4 Isolated Win32 Windows (PrintWindow)",
        fill=(248, 250, 252),
        font=f_title,
    )
    draw.text(
        (36, 62),
        "Non-activating SW_SHOWNOACTIVATE windows · Headless MultiCursorHub (enable_overlay=false) · Layer-1 UIA (allow_physical_fallback=false) · Zero desktop capture",
        fill=(148, 163, 184),
        font=f_sub,
    )

    # Summary verification pills
    badges = [
        (f"verdict = {'delivered_verified (4/4)' if all_verified else 'check'}", all_verified),
        (f"mouse_moved = {str(mouse_moved).lower()}", not mouse_moved),
        (f"focus_stolen = {str(focus_stolen).lower()}", not focus_stolen),
        (f"Hub state = {'idle (4/4)' if all_idle else 'mixed'}", all_idle),
        (f"agent_name/color = {'intact (4/4)' if profiles_intact else 'mismatch'}", profiles_intact),
        (f"cleanup = {'verified (IsWindow=0)' if cleanup_verified else 'failed'}", cleanup_verified),
        (f"4-way wall = {parallel_wall_ms:.1f} ms", True),
    ]
    px = 36
    py = 102
    for b_txt, ok_flag in badges:
        clean_b = sanitize_public_text(b_txt)
        assert_privacy_clean_text(clean_b, "verification pill")
        bbox = draw.textbbox((0, 0), clean_b, font=f_pill)
        bw = (bbox[2] - bbox[0]) + 26
        bh = 34
        bg = (6, 78, 59) if ok_flag else (127, 29, 29)
        fg = (167, 243, 208) if ok_flag else (254, 202, 202)
        bd = (16, 185, 129) if ok_flag else (239, 68, 68)
        draw.rounded_rectangle([(px, py), (px + bw, py + bh)], radius=8, fill=bg, outline=bd, width=2)
        draw.text((px + 13, py + 7), clean_b, fill=fg, font=f_pill)
        px += bw + 14

    # 2x2 Grid of Isolated PrintWindow Captures
    margin_x = 36
    gap_x = 28
    gap_y = 24
    grid_top = 176
    card_w = (canvas_w - 2 * margin_x - gap_x) // 2  # 1150
    card_h = 496

    for idx in range(4):
        aid, aname, acolor, wtitle = AGENT_SPECS[idx]
        accent_rgb = _hex_to_rgb(acolor)
        win_info = windows[idx]
        act_info = act_results[idx]
        assert act_info is not None
        cap_img = window_captures[idx]

        col = idx % 2
        row = idx // 2
        cx0 = margin_x + col * (card_w + gap_x)
        cy0 = grid_top + row * (card_h + gap_y)
        cx1 = cx0 + card_w
        cy1 = cy0 + card_h

        draw.rounded_rectangle(
            [(cx0, cy0), (cx1, cy1)],
            radius=12,
            fill=(255, 255, 255),
            outline=(203, 213, 225),
            width=2,
        )
        # Colored agent header strip
        draw.rounded_rectangle(
            [(cx0, cy0), (cx1, cy0 + 48)],
            radius=12,
            fill=(248, 250, 252),
            outline=(203, 213, 225),
            width=1,
        )
        draw.rectangle([(cx0 + 2, cy0 + 2), (cx1 - 2, cy0 + 8)], fill=accent_rgb)

        # Agent color swatch + header text
        draw.ellipse([(cx0 + 18, cy0 + 18), (cx0 + 36, cy0 + 36)], fill=accent_rgb)
        hdr_left = sanitize_public_text(
            f"{aname} ({acolor})  →  {wtitle}  [{win_info['hwnd_hex']}]"
        )
        assert_privacy_clean_text(hdr_left, "card header")
        draw.text((cx0 + 46, cy0 + 15), hdr_left, fill=(15, 23, 42), font=f_card_hdr)

        tot_ms = float(act_info.get("total_ms", 0.0))
        verdict_str = str(act_info.get("verdict", ""))
        right_tag = sanitize_public_text(f"{verdict_str} · {tot_ms:.2f} ms")
        rb = draw.textbbox((0, 0), right_tag, font=f_pill)
        rw = (rb[2] - rb[0]) + 22
        draw.rounded_rectangle(
            [(cx1 - rw - 16, cy0 + 12), (cx1 - 16, cy0 + 40)],
            radius=6,
            fill=(236, 253, 245),
            outline=(16, 185, 129),
            width=1,
        )
        draw.text((cx1 - rw - 5, cy0 + 16), right_tag, fill=(4, 120, 87), font=f_pill)

        # Fit isolated PrintWindow bitmap inside card viewport
        vp_x0 = cx0 + 20
        vp_y0 = cy0 + 58
        vp_w = card_w - 40
        vp_h = card_h - 104

        scale = min(vp_w / cap_img.width, vp_h / cap_img.height)
        new_w = max(1, int(round(cap_img.width * scale)))
        new_h = max(1, int(round(cap_img.height * scale)))
        resized = cap_img.resize((new_w, new_h), Image.Resampling.LANCZOS)

        paste_x = vp_x0 + (vp_w - new_w) // 2
        paste_y = vp_y0 + (vp_h - new_h) // 2
        draw.rectangle(
            [(paste_x - 2, paste_y - 2), (paste_x + new_w + 1, paste_y + new_h + 1)],
            outline=accent_rgb,
            width=2,
        )
        canvas.paste(resized, (paste_x, paste_y))

        # Per-window footer telemetry line
        val_ms = float(act_info.get("validate_ms", 0.0))
        act_ms = float(act_info.get("act_ms", 0.0))
        ver_ms = float(act_info.get("verify_ms", 0.0))
        layer_str = str(act_info.get("layer_used", ""))
        pat_str = str(act_info.get("pattern_used", ""))
        cur_upd = str(bool(act_info.get("cursor_updated"))).lower()
        footer_txt = sanitize_public_text(
            f"PrintWindow(PW_RENDERFULLCONTENT) | {layer_str} ({pat_str}) | "
            f"val={val_ms:.2f}ms act={act_ms:.2f}ms ver={ver_ms:.2f}ms total={tot_ms:.2f}ms | cursor_updated={cur_upd}"
        )
        assert_privacy_clean_text(footer_txt, "card footer")
        draw.line([(cx0 + 14, cy1 - 38), (cx1 - 14, cy1 - 38)], fill=(226, 232, 240), width=1)
        draw.text((cx0 + 18, cy1 - 30), footer_txt, fill=(51, 65, 85), font=f_card_meta)

    # Bottom Live Telemetry Panel
    panel_top = grid_top + 2 * card_h + gap_y + 18  # 1210
    panel_bottom = canvas_h - 28  # 1612
    px0, px1 = margin_x, canvas_w - margin_x

    draw.rounded_rectangle(
        [(px0, panel_top), (px1, panel_bottom)],
        radius=12,
        fill=(15, 23, 42),
        outline=(51, 65, 85),
        width=2,
    )
    draw.text(
        (px0 + 24, panel_top + 16),
        "Live MultiCursorHub & HybridExecutor Telemetry Readback (Captured Post-Execution)",
        fill=(248, 250, 252),
        font=f_card_hdr,
    )

    col_x = [px0 + 24, px0 + 200, px0 + 400, px0 + 620, px0 + 960, px0 + 1140, px0 + 1430, px0 + 1780]
    headers = [
        "agent_id",
        "agent_name",
        "cursor_color",
        "target_window (HWND)",
        "hub_state",
        "verdict",
        "layer / pattern",
        "validate / act / verify / total",
    ]
    hdr_y = panel_top + 56
    draw.line([(px0 + 20, hdr_y + 28), (px1 - 20, hdr_y + 28)], fill=(51, 65, 85), width=1)
    for cx, h_txt in zip(col_x, headers):
        draw.text((cx, hdr_y), h_txt, fill=(148, 163, 184), font=f_tbl_hdr)

    for idx, (aid, aname, acolor, wtitle) in enumerate(AGENT_SPECS):
        ry = hdr_y + 42 + idx * 54
        if idx % 2 == 1:
            draw.rounded_rectangle(
                [(px0 + 16, ry - 8), (px1 - 16, ry + 36)],
                radius=6,
                fill=(30, 41, 59),
            )
        a_hub = active_by_id.get(aid, {})
        act_info = act_results[idx]
        assert act_info is not None

        obs_name = str(a_hub.get("agent_name", aname))
        obs_color = str(a_hub.get("cursor_color", acolor)).upper()
        obs_state = str(a_hub.get("state", "unknown")).lower()
        obs_hwnd = a_hub.get("target_hwnd") or windows[idx]["hwnd"]
        verdict_val = str(act_info.get("verdict", ""))
        layer_pat = f"{act_info.get('layer_used', '')} / {act_info.get('pattern_used', '')}"
        timings = (
            f"{float(act_info.get('validate_ms', 0.0)):5.2f} / "
            f"{float(act_info.get('act_ms', 0.0)):5.2f} / "
            f"{float(act_info.get('verify_ms', 0.0)):5.2f} / "
            f"{float(act_info.get('total_ms', 0.0)):6.2f} ms"
        )

        draw.text((col_x[0], ry), sanitize_public_text(aid), fill=(226, 232, 240), font=f_tbl_row)
        draw.text((col_x[1], ry), sanitize_public_text(obs_name), fill=(248, 250, 252), font=f_tbl_bold)

        swatch_rgb = _hex_to_rgb(obs_color)
        draw.rounded_rectangle([(col_x[2], ry + 2), (col_x[2] + 20, ry + 22)], radius=4, fill=swatch_rgb)
        draw.text((col_x[2] + 28, ry), sanitize_public_text(obs_color), fill=(248, 250, 252), font=f_tbl_bold)

        draw.text(
            (col_x[3], ry),
            sanitize_public_text(f"{wtitle} (0x{int(obs_hwnd):x})"),
            fill=(203, 213, 225),
            font=f_tbl_row,
        )
        state_color = (52, 211, 153) if obs_state == "idle" else (251, 191, 36)
        draw.text((col_x[4], ry), sanitize_public_text(obs_state), fill=state_color, font=f_tbl_bold)
        draw.text((col_x[5], ry), sanitize_public_text(verdict_val), fill=(52, 211, 153), font=f_tbl_bold)
        draw.text((col_x[6], ry), sanitize_public_text(layer_pat), fill=(147, 197, 253), font=f_tbl_row)
        draw.text((col_x[7], ry), sanitize_public_text(timings), fill=(248, 250, 252), font=f_tbl_bold)

    # Bottom footer inside telemetry box (strictly sanitized — binary basename only)
    bin_basename = sanitize_public_text(binary_path.name)
    pipe_display = sanitize_public_text(pipe_name)
    summary_line = sanitize_public_text(
        f"Hub Pipe: {pipe_display}  |  enable_overlay: false  |  mouse_moved: {str(mouse_moved).lower()}  |  "
        f"focus_stolen: {str(focus_stolen).lower()}  |  Binary: {bin_basename}  |  Teardown: 4/4 HWNDs destroyed & pipe closed"
    )
    assert_privacy_clean_text(summary_line, "telemetry footer")
    draw.line([(px0 + 20, panel_bottom - 44), (px1 - 20, panel_bottom - 44)], fill=(51, 65, 85), width=1)
    draw.text((px0 + 24, panel_bottom - 32), summary_line, fill=(148, 163, 184), font=f_tbl_row)

    out_path.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_path, format="PNG", dpi=(DEFAULT_CHART_DPI, DEFAULT_CHART_DPI))
    assert_png_privacy_clean(out_path)
    return out_path


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Generate Phase 3 benchmark charts and live Win32 PrintWindow verification image."
    )
    parser.add_argument("--before-s14", type=Path, default=None, help="Baseline S1-S4 JSON path")
    parser.add_argument("--after-s14", type=Path, default=None, help="Phase 3 After S1-S4 JSON path")
    parser.add_argument("--before-s5", type=Path, default=None, help="Baseline S5 interface JSON path")
    parser.add_argument("--after-s5", type=Path, default=None, help="Phase 3 After S5 interface JSON path")
    parser.add_argument("--before-notepad", type=Path, default=None, help="Optional baseline WinUI3 Notepad JSON path")
    parser.add_argument("--after-notepad", type=Path, default=None, help="Optional Phase 3 WinUI3 Notepad JSON path")
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path("docs/assets"),
        help="Output directory for generated PNG assets (default: docs/assets)",
    )
    parser.add_argument(
        "--dpi",
        type=int,
        default=DEFAULT_CHART_DPI,
        help=f"Chart output DPI (minimum {MIN_CHART_DPI}, default {DEFAULT_CHART_DPI})",
    )
    parser.add_argument(
        "--capture-verification",
        action="store_true",
        help="Spawn 4 isolated Win32 windows and capture PrintWindow parallel verification evidence",
    )
    parser.add_argument(
        "--bin",
        dest="bin_path",
        type=Path,
        default=None,
        help="Path to agent-desktop(.exe) binary for --capture-verification",
    )

    # Internal hidden flags for isolated Win32 test window child process
    parser.add_argument("--_internal-win32-host", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--_count", type=int, default=4, help=argparse.SUPPRESS)
    return parser.parse_args(argv)


def _load_json(path: Path) -> dict[str, Any]:
    return json.loads(path.read_text(encoding="utf-8"))


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args._internal_win32_host:
        return _run_internal_win32_host(args._count)

    chart_args = [args.before_s14, args.after_s14, args.before_s5, args.after_s5]
    has_any_chart = any(p is not None for p in chart_args)
    has_all_charts = all(p is not None for p in chart_args)

    if has_any_chart and not has_all_charts:
        print(
            "Error: --before-s14, --after-s14, --before-s5, and --after-s5 must all be provided together.",
            file=sys.stderr,
        )
        return 2

    if (args.before_notepad is None) != (args.after_notepad is None):
        print(
            "Error: --before-notepad and --after-notepad must both be provided when comparing Notepad.",
            file=sys.stderr,
        )
        return 2

    if not has_all_charts and not args.capture_verification:
        print(
            "Error: specify --before-s14/--after-s14/--before-s5/--after-s5 and/or --capture-verification.",
            file=sys.stderr,
        )
        return 2

    out_dir = args.out_dir
    generated: list[Path] = []

    if has_all_charts:
        b_s14 = _load_json(args.before_s14)
        a_s14 = _load_json(args.after_s14)
        b_s5 = _load_json(args.before_s5)
        a_s5 = _load_json(args.after_s5)
        b_np = _load_json(args.before_notepad) if args.before_notepad else None
        a_np = _load_json(args.after_notepad) if args.after_notepad else None

        p_lat = generate_latency_chart(
            before_s14=b_s14,
            after_s14=a_s14,
            before_s5=b_s5,
            after_s5=a_s5,
            out_path=out_dir / "phase3-latency-before-after.png",
            dpi=args.dpi,
            before_notepad=b_np,
            after_notepad=a_np,
        )
        generated.append(p_lat)

        p_scale = generate_scaling_chart(
            before_s14=b_s14,
            after_s14=a_s14,
            before_s5=b_s5,
            after_s5=a_s5,
            out_path=out_dir / "phase3-parallel-scaling.png",
            dpi=args.dpi,
        )
        generated.append(p_scale)

    if args.capture_verification:
        repo_root = Path(__file__).resolve().parent.parent
        exe_name = "agent-desktop.exe" if os.name == "nt" else "agent-desktop"
        bin_path = args.bin_path or (repo_root / "target" / "release" / exe_name)
        p_ver = generate_verification_image(
            binary_path=bin_path,
            out_path=out_dir / "phase3-parallel-verification.png",
        )
        generated.append(p_ver)

    for p in generated:
        with Image.open(p) as im:
            w, h = im.size
        size_kb = p.stat().st_size / 1024.0
        print(f"[ok] {p.name}: {w}x{h} px ({size_kb:.1f} KiB)")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
