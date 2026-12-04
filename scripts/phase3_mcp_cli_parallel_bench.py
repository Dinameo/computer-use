#!/usr/bin/env python3
"""Phase 3 S5 End-to-End Interface Comparison Benchmark.

Compares three parallel execution interfaces at N = 1, 4, 8 (configurable):
  1. Direct Rust Executor (`phase3_parallel_benchmark --s5-direct`)
  2. Warm Persistent MCP Stdio Server (`agent-desktop mcp`)
  3. Concurrent Cold CLI Processes (`agent-desktop cu ...`)

All interfaces operate on identical live Win32 fixture windows launched by
`phase3_parallel_benchmark --fixture-server` in 100% headless mode by default
(no focus steal, no physical mouse movement) unless `--physical-overlay` is passed.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any


def round2(value: float) -> float:
    if not math.isfinite(value):
        return 0.0
    return round(value, 2)


def percentile_sorted(sorted_vals: list[float], q: float) -> float:
    n = len(sorted_vals)
    if n == 0:
        return 0.0
    if n == 1:
        return sorted_vals[0]
    rank = max(0.0, min(1.0, q)) * (n - 1)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return sorted_vals[lo]
    frac = rank - lo
    return sorted_vals[lo] + (sorted_vals[hi] - sorted_vals[lo]) * frac


def summarize(samples: list[float]) -> dict[str, Any]:
    if not samples:
        return {
            "count": 0,
            "min": 0.0,
            "p50": 0.0,
            "p95": 0.0,
            "p99": 0.0,
            "avg": 0.0,
            "max": 0.0,
        }
    s = sorted(samples)
    return {
        "count": len(s),
        "min": round2(s[0]),
        "p50": round2(percentile_sorted(s, 0.50)),
        "p95": round2(percentile_sorted(s, 0.95)),
        "p99": round2(percentile_sorted(s, 0.99)),
        "avg": round2(sum(s) / len(s)),
        "max": round2(s[-1]),
    }


def parse_n_values(raw: str) -> list[int]:
    vals: list[int] = []
    for part in raw.split(","):
        trimmed = part.strip()
        if not trimmed:
            continue
        v = int(trimmed)
        if v < 1:
            raise ValueError(f"--n values must be >= 1, got {v}")
        if v not in vals:
            vals.append(v)
    if not vals:
        raise ValueError("--n must specify at least one concurrency level")
    return vals


def git_head_sha(repo_root: Path) -> str:
    try:
        out = subprocess.check_output(
            ["git", "-C", str(repo_root), "rev-parse", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        )
        return out.strip()
    except Exception:
        return "unknown"


def ensure_binaries(
    repo_root: Path,
    agent_desktop_bin: Path,
    bench_example_bin: Path,
) -> None:
    if not agent_desktop_bin.is_file():
        print(
            f"[setup] Building release binary: {agent_desktop_bin} ...",
            file=sys.stderr,
        )
        subprocess.run(
            ["cargo", "build", "--release", "-p", "agent-desktop"],
            cwd=str(repo_root),
            check=True,
        )
    if not bench_example_bin.is_file():
        print(
            f"[setup] Building release benchmark example: {bench_example_bin} ...",
            file=sys.stderr,
        )
        subprocess.run(
            [
                "cargo",
                "build",
                "--release",
                "-p",
                "agent-desktop-windows",
                "--example",
                "phase3_parallel_benchmark",
            ],
            cwd=str(repo_root),
            check=True,
        )


def find_core_refs(controls: list[dict[str, Any]]) -> tuple[str, str, str]:
    edit_ref: str | None = None
    save_ref: str | None = None
    check_ref: str | None = None

    for ctrl in controls:
        role = str(ctrl.get("role") or "").strip().lower()
        name = ctrl.get("name")
        ref_id = ctrl.get("ref_id")
        if not ref_id:
            continue
        if edit_ref is None and any(tok in role for tok in ("textfield", "edit", "textbox")):
            edit_ref = str(ref_id)
        elif save_ref is None and role in ("button", "pushbutton") and name == "Save":
            save_ref = str(ref_id)
        elif check_ref is None and role == "checkbox" and name == "Auto-Verify":
            check_ref = str(ref_id)

    if not edit_ref or not save_ref or not check_ref:
        raise RuntimeError(
            f"Missing core refs in snapshot controls (edit={edit_ref}, save={save_ref}, check={check_ref})"
        )
    return edit_ref, save_ref, check_ref


class FixtureServer:
    def __init__(self, bench_bin: Path, count: int, headed_physical: bool) -> None:
        cmd = [
            str(bench_bin),
            "--fixture-server",
            "--count",
            str(count),
            "--profile",
            "light",
        ]
        if headed_physical:
            cmd.append("--physical-overlay")
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.windows: list[dict[str, Any]] = []
        self._wait_ready(count)

    def _wait_ready(self, expected_count: int) -> None:
        assert self.proc.stdout is not None
        result_box: dict[str, Any] = {}

        def _read_line() -> None:
            try:
                result_box["line"] = self.proc.stdout.readline()
            except Exception as exc:  # pragma: no cover
                result_box["error"] = str(exc)

        t = threading.Thread(target=_read_line, daemon=True)
        t.start()
        t.join(timeout=20.0)
        if t.is_alive():
            self.close()
            raise RuntimeError("Timed out waiting for Win32 fixture server readiness")
        if "error" in result_box:
            self.close()
            raise RuntimeError(f"Fixture server stdout error: {result_box['error']}")
        line = str(result_box.get("line") or "").strip()
        if not line:
            stderr_txt = self.proc.stderr.read() if self.proc.stderr else ""
            self.close()
            raise RuntimeError(f"Fixture server exited before readiness: {stderr_txt}")
        payload = json.loads(line)
        windows = payload.get("windows") or []
        if not payload.get("ready") or len(windows) != expected_count:
            self.close()
            raise RuntimeError(f"Unexpected fixture server payload: {payload}")
        tids = [w.get("tid") for w in windows if w.get("tid")]
        if len(set(tids)) != expected_count:
            self.close()
            raise RuntimeError(
                f"Expected {expected_count} distinct STA window TIDs, got {len(set(tids))}: {payload}"
            )
        self.windows = windows

    def close(self) -> None:
        try:
            if self.proc.stdin is not None and not self.proc.stdin.closed:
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
                self.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=3.0)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=2.0)
        finally:
            if self.proc.stdout is not None:
                try:
                    self.proc.stdout.close()
                except Exception:
                    pass
            if self.proc.stderr is not None:
                try:
                    self.proc.stderr.close()
                except Exception:
                    pass


class MultiplexedMcpClient:
    def __init__(self, agent_desktop_bin: Path, home_dir: Path) -> None:
        env = os.environ.copy()
        env["AGENT_DESKTOP_HOME"] = str(home_dir)
        self.proc = subprocess.Popen(
            [str(agent_desktop_bin), "mcp"],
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

    def request(self, method: str, params: dict[str, Any], timeout: float = 60.0) -> dict[str, Any]:
        assert self.proc.stdin is not None
        ev = threading.Event()
        box: dict[str, Any] = {}
        with self._write_lock:
            if self._closed:
                raise RuntimeError("MCP client is closed")
            req_id = self._next_id
            self._next_id += 1
            with self._pending_lock:
                self._pending[req_id] = (ev, box)
            payload = json.dumps(
                {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params},
                separators=(",", ":"),
            )
            self.proc.stdin.write(payload + "\n")
            self.proc.stdin.flush()

        if not ev.wait(timeout=timeout):
            with self._pending_lock:
                self._pending.pop(req_id, None)
            raise TimeoutError(f"MCP request '{method}' (id={req_id}) timed out after {timeout}s")
        if "error" in box:
            raise RuntimeError(box["error"])
        return box["resp"]

    def notify(self, method: str, params: dict[str, Any] | None = None) -> None:
        assert self.proc.stdin is not None
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        line = json.dumps(msg, separators=(",", ":"))
        with self._write_lock:
            self.proc.stdin.write(line + "\n")
            self.proc.stdin.flush()

    def initialize(self) -> None:
        resp = self.request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "phase3-s5-bench", "version": "1.0"},
            },
        )
        if "error" in resp:
            raise RuntimeError(f"MCP initialize failed: {resp}")
        self.notify("notifications/initialized")

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any],
        timeout: float = 60.0,
    ) -> dict[str, Any]:
        deadline = time.perf_counter() + 10.0
        while True:
            resp = self.request(
                "tools/call",
                {"name": name, "arguments": arguments},
                timeout=timeout,
            )
            if "error" in resp:
                raise RuntimeError(f"JSON-RPC error calling {name}: {resp['error']}")
            result = resp["result"]
            if result.get("isError"):
                text = ""
                content = result.get("content") or []
                if content and isinstance(content[0], dict):
                    text = str(content[0].get("text") or "")
                if "already running; retry when one finishes" in text and time.perf_counter() < deadline:
                    time.sleep(0.002)
                    continue
            return result

    def close(self) -> None:
        try:
            if self.proc.stdin is not None and not self.proc.stdin.closed:
                try:
                    self.proc.stdin.close()
                except Exception:
                    pass
            try:
                self.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                self.proc.wait(timeout=3.0)
        finally:
            if self.proc.stdout is not None:
                try:
                    self.proc.stdout.close()
                except Exception:
                    pass
            if self.proc.stderr is not None:
                try:
                    self.proc.stderr.close()
                except Exception:
                    pass


def run_direct_rust(
    bench_bin: Path,
    windows: list[dict[str, Any]],
    n_values: list[int],
    iterations: int,
    warmup: int,
    headed_physical: bool,
    scratch_root: Path,
) -> dict[str, Any]:
    out_json = scratch_root / "direct_rust_s5.json"
    hwnd_csv = ",".join(str(w["hwnd"]) for w in windows)
    n_csv = ",".join(str(n) for n in n_values)
    cmd = [
        str(bench_bin),
        "--s5-direct",
        "--hwnds",
        hwnd_csv,
        "--n",
        n_csv,
        "--iterations",
        str(iterations),
        "--warmup",
        str(warmup),
        "--json-out",
        str(out_json),
    ]
    if headed_physical:
        cmd.append("--physical-overlay")
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
    data = json.loads(out_json.read_text(encoding="utf-8"))
    out_json.unlink(missing_ok=True)
    return data


def build_interface_run(
    n: int,
    distinct_tids: int,
    iterations: int,
    warmup: int,
    obs_full: list[float],
    set_val: list[float],
    invoke: list[float],
    toggle: list[float],
    obs_delta: list[float],
    cycle_total: list[float],
    batch_wall_ms: list[float],
    delta_hits: int,
    verified_ops: int,
    verifiable_ops: int,
    errors: int,
    baseline_cycles_per_sec: float | None,
) -> dict[str, Any]:
    cycles_completed = len(cycle_total)
    total_wall_secs = sum(batch_wall_ms) / 1000.0
    cycles_per_sec = round2(cycles_completed / total_wall_secs) if total_wall_secs > 0 else 0.0
    ops_per_sec = round2((cycles_completed * 5) / total_wall_secs) if total_wall_secs > 0 else 0.0
    speedup_s_n = (
        1.0
        if baseline_cycles_per_sec is None or baseline_cycles_per_sec <= 0
        else round2(cycles_per_sec / baseline_cycles_per_sec)
    )
    delta_hit_rate_pct = round2((delta_hits / cycles_completed) * 100.0) if cycles_completed > 0 else 0.0
    set_toggle_verified_pct = round2((verified_ops / verifiable_ops) * 100.0) if verifiable_ops > 0 else 0.0

    return {
        "n_agents": n,
        "distinct_tids": distinct_tids,
        "iterations": iterations,
        "warmup": warmup,
        "cycles_completed": cycles_completed,
        "observe_full_ms": summarize(obs_full),
        "act_set_value_ms": summarize(set_val),
        "act_invoke_ms": summarize(invoke),
        "act_toggle_ms": summarize(toggle),
        "observe_delta_ms": summarize(obs_delta),
        "cycle_total_ms": summarize(cycle_total),
        "batch_wall_ms": summarize(batch_wall_ms),
        "cycles_per_sec": cycles_per_sec,
        "ops_per_sec": ops_per_sec,
        "speedup_s_n": speedup_s_n,
        "delta_hit_rate_pct": delta_hit_rate_pct,
        "set_toggle_verified_pct": set_toggle_verified_pct,
        "error_count": errors,
    }


def run_warm_mcp(
    agent_desktop_bin: Path,
    windows: list[dict[str, Any]],
    n_values: list[int],
    iterations: int,
    warmup: int,
    headed_physical: bool,
    scratch_root: Path,
) -> dict[str, Any]:
    mcp_home = (scratch_root / "mcp_home").resolve()
    mcp_home.mkdir(parents=True, exist_ok=True)
    client = MultiplexedMcpClient(agent_desktop_bin, mcp_home)
    runs: list[dict[str, Any]] = []
    baseline_tput: float | None = None

    try:
        client.initialize()
        total_rounds = warmup + iterations

        for n in n_values:
            # Prime controls map per agent before entering the barrier loop.
            initial_refs: list[tuple[str, str, str]] = []
            for idx in range(n):
                win_id = windows[idx]["window_id"]
                aid = f"mcp-s5-{n}-{idx}"
                prime = client.call_tool(
                    "cu_structured_snapshot",
                    {
                        "window": win_id,
                        "agent_id": aid,
                        "incremental": True,
                        "reset_baseline": True,
                        "max_depth": 12,
                        "timeout_ms": 15000,
                    },
                )
                if prime.get("isError"):
                    raise RuntimeError(f"MCP prime snapshot failed for {aid}: {prime}")
                controls = prime["structuredContent"]["data"]["update"]["snapshot"]["controls"]
                initial_refs.append(find_core_refs(controls))

            round_barrier = threading.Barrier(n + 1)
            worker_results: list[dict[str, Any] | None] = [None] * n
            worker_errors: list[str] = []
            err_lock = threading.Lock()

            def worker(idx: int) -> None:
                win_id = windows[idx]["window_id"]
                aid = f"mcp-s5-{n}-{idx}"
                edit_ref, save_ref, check_ref = initial_refs[idx]
                obs_full: list[float] = []
                set_val: list[float] = []
                invoke: list[float] = []
                toggle: list[float] = []
                obs_delta: list[float] = []
                cycle_total: list[float] = []
                delta_hits = 0
                verified_ops = 0
                verifiable_ops = 0
                errors = 0

                try:
                    for r in range(total_rounds):
                        round_barrier.wait()
                        c_t0 = time.perf_counter()

                        # 1. observe_full
                        t0 = time.perf_counter()
                        s1 = client.call_tool(
                            "cu_structured_snapshot",
                            {
                                "window": win_id,
                                "agent_id": aid,
                                "incremental": True,
                                "reset_baseline": True,
                                "max_depth": 12,
                                "timeout_ms": 15000,
                            },
                        )
                        full_ms = (time.perf_counter() - t0) * 1000.0
                        if s1.get("isError"):
                            errors += 1
                        else:
                            controls = s1["structuredContent"]["data"]["update"]["snapshot"]["controls"]
                            edit_ref, save_ref, check_ref = find_core_refs(controls)

                        # 2. act_set_value
                        t0 = time.perf_counter()
                        a_set = client.call_tool(
                            "cu_hybrid_act",
                            {
                                "window": win_id,
                                "ref_id": edit_ref,
                                "action": "set_value",
                                "value": f"s5-mcp-a{idx}-r{r}",
                                "allow_physical_fallback": headed_physical,
                                "agent_id": aid,
                                "timeout_ms": 20000,
                            },
                        )
                        set_ms = (time.perf_counter() - t0) * 1000.0

                        # 3. act_invoke
                        t0 = time.perf_counter()
                        a_inv = client.call_tool(
                            "cu_hybrid_act",
                            {
                                "window": win_id,
                                "ref_id": save_ref,
                                "action": "invoke",
                                "allow_physical_fallback": headed_physical,
                                "agent_id": aid,
                                "timeout_ms": 20000,
                            },
                        )
                        inv_ms = (time.perf_counter() - t0) * 1000.0

                        # 4. act_toggle
                        t0 = time.perf_counter()
                        a_tog = client.call_tool(
                            "cu_hybrid_act",
                            {
                                "window": win_id,
                                "ref_id": check_ref,
                                "action": "toggle",
                                "value": "true" if (r % 2 == 0) else "false",
                                "allow_physical_fallback": headed_physical,
                                "agent_id": aid,
                                "timeout_ms": 20000,
                            },
                        )
                        tog_ms = (time.perf_counter() - t0) * 1000.0

                        # 5. observe_delta
                        t0 = time.perf_counter()
                        s2 = client.call_tool(
                            "cu_structured_snapshot",
                            {
                                "window": win_id,
                                "agent_id": aid,
                                "incremental": True,
                                "reset_baseline": False,
                                "max_depth": 12,
                                "timeout_ms": 15000,
                            },
                        )
                        delta_ms = (time.perf_counter() - t0) * 1000.0
                        cycle_ms = (time.perf_counter() - c_t0) * 1000.0

                        if r >= warmup:
                            obs_full.append(full_ms)
                            set_val.append(set_ms)
                            invoke.append(inv_ms)
                            toggle.append(tog_ms)
                            obs_delta.append(delta_ms)
                            cycle_total.append(cycle_ms)

                            if s2.get("isError"):
                                errors += 1
                            elif s2["structuredContent"]["data"]["update"].get("mode") == "delta":
                                delta_hits += 1

                            verifiable_ops += 2
                            if a_set.get("isError"):
                                errors += 1
                            elif a_set["structuredContent"]["data"].get("verdict") == "delivered_verified":
                                verified_ops += 1

                            if a_inv.get("isError"):
                                errors += 1

                            if a_tog.get("isError"):
                                errors += 1
                            elif a_tog["structuredContent"]["data"].get("verdict") == "delivered_verified":
                                verified_ops += 1

                        round_barrier.wait()

                    worker_results[idx] = {
                        "obs_full": obs_full,
                        "set_val": set_val,
                        "invoke": invoke,
                        "toggle": toggle,
                        "obs_delta": obs_delta,
                        "cycle_total": cycle_total,
                        "delta_hits": delta_hits,
                        "verified_ops": verified_ops,
                        "verifiable_ops": verifiable_ops,
                        "errors": errors,
                    }
                except Exception as exc:
                    with err_lock:
                        worker_errors.append(f"MCP worker {idx}: {exc}")
                    try:
                        round_barrier.abort()
                    except Exception:
                        pass

            threads = [threading.Thread(target=worker, args=(i,)) for i in range(n)]
            for th in threads:
                th.start()

            batch_wall_ms: list[float] = []
            for r in range(total_rounds):
                round_barrier.wait()
                b_t0 = time.perf_counter()
                round_barrier.wait()
                b_ms = (time.perf_counter() - b_t0) * 1000.0
                if r >= warmup:
                    batch_wall_ms.append(b_ms)
                # Let MCP server's finished JoinHandles clear before next 8-way wave.
                time.sleep(0.002)

            for th in threads:
                th.join()

            if worker_errors:
                raise RuntimeError("; ".join(worker_errors))

            merged_full: list[float] = []
            merged_set: list[float] = []
            merged_inv: list[float] = []
            merged_tog: list[float] = []
            merged_delta: list[float] = []
            merged_cycle: list[float] = []
            total_delta_hits = 0
            total_verified = 0
            total_verifiable = 0
            total_errors = 0

            for part in worker_results:
                assert part is not None
                merged_full.extend(part["obs_full"])
                merged_set.extend(part["set_val"])
                merged_inv.extend(part["invoke"])
                merged_tog.extend(part["toggle"])
                merged_delta.extend(part["obs_delta"])
                merged_cycle.extend(part["cycle_total"])
                total_delta_hits += part["delta_hits"]
                total_verified += part["verified_ops"]
                total_verifiable += part["verifiable_ops"]
                total_errors += part["errors"]

            run_entry = build_interface_run(
                n=n,
                distinct_tids=len({w.get("tid") for w in windows[:n] if w.get("tid")}),
                iterations=iterations,
                warmup=warmup,
                obs_full=merged_full,
                set_val=merged_set,
                invoke=merged_inv,
                toggle=merged_tog,
                obs_delta=merged_delta,
                cycle_total=merged_cycle,
                batch_wall_ms=batch_wall_ms,
                delta_hits=total_delta_hits,
                verified_ops=total_verified,
                verifiable_ops=total_verifiable,
                errors=total_errors,
                baseline_cycles_per_sec=baseline_tput,
            )
            if baseline_tput is None:
                baseline_tput = run_entry["cycles_per_sec"]
            runs.append(run_entry)
    finally:
        client.close()

    return {
        "interface": "warm_mcp_stdio",
        "headless_default": not headed_physical,
        "runs": runs,
    }


def run_cli_cmd(agent_desktop_bin: Path, env: dict[str, str], args: list[str]) -> dict[str, Any]:
    proc = subprocess.run(
        [str(agent_desktop_bin), *args],
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=30.0,
    )
    stdout_txt = proc.stdout.strip()
    if not stdout_txt:
        raise RuntimeError(
            f"CLI `{ ' '.join(args) }` returned empty stdout (rc={proc.returncode}): {proc.stderr}"
        )
    return json.loads(stdout_txt)


def run_cold_cli(
    agent_desktop_bin: Path,
    windows: list[dict[str, Any]],
    n_values: list[int],
    iterations: int,
    warmup: int,
    headed_physical: bool,
    scratch_root: Path,
) -> dict[str, Any]:
    max_n = max(n_values)
    agent_homes: list[Path] = []
    for i in range(max_n):
        d = (scratch_root / f"cli_home_{i}").resolve()
        d.mkdir(parents=True, exist_ok=True)
        agent_homes.append(d)

    runs: list[dict[str, Any]] = []
    baseline_tput: float | None = None
    total_rounds = warmup + iterations

    for n in n_values:
        # Prime diff cache once per agent so step 5 (`cu snapshot --diff`) always emits a delta.
        for idx in range(n):
            hwnd_str = str(windows[idx]["hwnd"])
            session = f"cli-s5-n{n}-a{idx}"
            env = os.environ.copy()
            env["AGENT_DESKTOP_HOME"] = str(agent_homes[idx])
            primed = run_cli_cmd(
                agent_desktop_bin,
                env,
                ["--session", session, "cu", "snapshot", "--window", hwnd_str, "--diff", "--timeout-ms", "15000"],
            )
            if not primed.get("ok"):
                raise RuntimeError(f"CLI diff baseline prime failed: {primed}")

        round_barrier = threading.Barrier(n + 1)
        worker_results: list[dict[str, Any] | None] = [None] * n
        worker_errors: list[str] = []
        err_lock = threading.Lock()

        def worker(idx: int) -> None:
            hwnd_str = str(windows[idx]["hwnd"])
            session = f"cli-s5-n{n}-a{idx}"
            env = os.environ.copy()
            env["AGENT_DESKTOP_HOME"] = str(agent_homes[idx])

            obs_full: list[float] = []
            set_val: list[float] = []
            invoke: list[float] = []
            toggle: list[float] = []
            obs_delta: list[float] = []
            cycle_total: list[float] = []
            delta_hits = 0
            verified_ops = 0
            verifiable_ops = 0
            errors = 0

            try:
                for r in range(total_rounds):
                    round_barrier.wait()
                    c_t0 = time.perf_counter()

                    # 1. observe_full (persists fresh @ref store)
                    t0 = time.perf_counter()
                    snap_full = run_cli_cmd(
                        agent_desktop_bin,
                        env,
                        ["--session", session, "cu", "snapshot", "--window", hwnd_str, "--timeout-ms", "15000"],
                    )
                    full_ms = (time.perf_counter() - t0) * 1000.0
                    if not snap_full.get("ok"):
                        errors += 1
                        round_barrier.wait()
                        continue
                    edit_ref, save_ref, check_ref = find_core_refs(snap_full["data"]["controls"])

                    phys_flags = ["--allow-physical-fallback"] if headed_physical else []

                    # 2. act_set_value
                    t0 = time.perf_counter()
                    a_set = run_cli_cmd(
                        agent_desktop_bin,
                        env,
                        [
                            "--session",
                            session,
                            "cu",
                            "act",
                            "--window",
                            hwnd_str,
                            "--ref",
                            edit_ref,
                            "--action",
                            "set-value",
                            "--value",
                            f"s5-cli-a{idx}-r{r}",
                            "--timeout-ms",
                            "20000",
                            *phys_flags,
                        ],
                    )
                    set_ms = (time.perf_counter() - t0) * 1000.0

                    # 3. act_invoke
                    t0 = time.perf_counter()
                    a_inv = run_cli_cmd(
                        agent_desktop_bin,
                        env,
                        [
                            "--session",
                            session,
                            "cu",
                            "act",
                            "--window",
                            hwnd_str,
                            "--ref",
                            save_ref,
                            "--action",
                            "invoke",
                            "--timeout-ms",
                            "20000",
                            *phys_flags,
                        ],
                    )
                    inv_ms = (time.perf_counter() - t0) * 1000.0

                    # 4. act_toggle
                    t0 = time.perf_counter()
                    a_tog = run_cli_cmd(
                        agent_desktop_bin,
                        env,
                        [
                            "--session",
                            session,
                            "cu",
                            "act",
                            "--window",
                            hwnd_str,
                            "--ref",
                            check_ref,
                            "--action",
                            "toggle",
                            "--value",
                            "true" if (r % 2 == 0) else "false",
                            "--timeout-ms",
                            "20000",
                            *phys_flags,
                        ],
                    )
                    tog_ms = (time.perf_counter() - t0) * 1000.0

                    # 5. observe_delta
                    t0 = time.perf_counter()
                    snap_delta = run_cli_cmd(
                        agent_desktop_bin,
                        env,
                        ["--session", session, "cu", "snapshot", "--window", hwnd_str, "--diff", "--timeout-ms", "15000"],
                    )
                    delta_ms = (time.perf_counter() - t0) * 1000.0
                    cycle_ms = (time.perf_counter() - c_t0) * 1000.0

                    if r >= warmup:
                        obs_full.append(full_ms)
                        set_val.append(set_ms)
                        invoke.append(inv_ms)
                        toggle.append(tog_ms)
                        obs_delta.append(delta_ms)
                        cycle_total.append(cycle_ms)

                        if not snap_delta.get("ok"):
                            errors += 1
                        elif snap_delta["data"]["update"].get("mode") == "delta":
                            delta_hits += 1

                        verifiable_ops += 2
                        if not a_set.get("ok"):
                            errors += 1
                        elif a_set["data"].get("verdict") == "delivered_verified":
                            verified_ops += 1

                        if not a_inv.get("ok"):
                            errors += 1

                        if not a_tog.get("ok"):
                            errors += 1
                        elif a_tog["data"].get("verdict") == "delivered_verified":
                            verified_ops += 1

                    round_barrier.wait()

                worker_results[idx] = {
                    "obs_full": obs_full,
                    "set_val": set_val,
                    "invoke": invoke,
                    "toggle": toggle,
                    "obs_delta": obs_delta,
                    "cycle_total": cycle_total,
                    "delta_hits": delta_hits,
                    "verified_ops": verified_ops,
                    "verifiable_ops": verifiable_ops,
                    "errors": errors,
                }
            except Exception as exc:
                with err_lock:
                    worker_errors.append(f"CLI worker {idx}: {exc}")
                try:
                    round_barrier.abort()
                except Exception:
                    pass

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(n)]
        for th in threads:
            th.start()

        batch_wall_ms: list[float] = []
        for r in range(total_rounds):
            round_barrier.wait()
            b_t0 = time.perf_counter()
            round_barrier.wait()
            b_ms = (time.perf_counter() - b_t0) * 1000.0
            if r >= warmup:
                batch_wall_ms.append(b_ms)

        for th in threads:
            th.join()

        if worker_errors:
            raise RuntimeError("; ".join(worker_errors))

        merged_full: list[float] = []
        merged_set: list[float] = []
        merged_inv: list[float] = []
        merged_tog: list[float] = []
        merged_delta: list[float] = []
        merged_cycle: list[float] = []
        total_delta_hits = 0
        total_verified = 0
        total_verifiable = 0
        total_errors = 0

        for part in worker_results:
            assert part is not None
            merged_full.extend(part["obs_full"])
            merged_set.extend(part["set_val"])
            merged_inv.extend(part["invoke"])
            merged_tog.extend(part["toggle"])
            merged_delta.extend(part["obs_delta"])
            merged_cycle.extend(part["cycle_total"])
            total_delta_hits += part["delta_hits"]
            total_verified += part["verified_ops"]
            total_verifiable += part["verifiable_ops"]
            total_errors += part["errors"]

        run_entry = build_interface_run(
            n=n,
            distinct_tids=len({w.get("tid") for w in windows[:n] if w.get("tid")}),
            iterations=iterations,
            warmup=warmup,
            obs_full=merged_full,
            set_val=merged_set,
            invoke=merged_inv,
            toggle=merged_tog,
            obs_delta=merged_delta,
            cycle_total=merged_cycle,
            batch_wall_ms=batch_wall_ms,
            delta_hits=total_delta_hits,
            verified_ops=total_verified,
            verifiable_ops=total_verifiable,
            errors=total_errors,
            baseline_cycles_per_sec=baseline_tput,
        )
        if baseline_tput is None:
            baseline_tput = run_entry["cycles_per_sec"]
        runs.append(run_entry)

    return {
        "interface": "cold_cli_processes",
        "headless_default": not headed_physical,
        "runs": runs,
    }


def compute_comparison(
    direct: dict[str, Any],
    mcp: dict[str, Any],
    cli: dict[str, Any],
    n_values: list[int],
) -> dict[str, Any]:
    d_map = {r["n_agents"]: r for r in direct["runs"]}
    m_map = {r["n_agents"]: r for r in mcp["runs"]}
    c_map = {r["n_agents"]: r for r in cli["runs"]}
    out: dict[str, Any] = {}
    for n in n_values:
        dr = d_map[n]
        mr = m_map[n]
        cr = c_map[n]
        d_cyc = max(dr["cycle_total_ms"]["p50"], 0.01)
        m_cyc = max(mr["cycle_total_ms"]["p50"], 0.01)
        d_bat = max(dr["batch_wall_ms"]["p50"], 0.01)
        m_bat = max(mr["batch_wall_ms"]["p50"], 0.01)
        out[f"n_{n}"] = {
            "direct_cycle_p50_ms": dr["cycle_total_ms"]["p50"],
            "mcp_cycle_p50_ms": mr["cycle_total_ms"]["p50"],
            "cli_cycle_p50_ms": cr["cycle_total_ms"]["p50"],
            "mcp_vs_direct_cycle_p50_ratio": round2(mr["cycle_total_ms"]["p50"] / d_cyc),
            "cli_vs_direct_cycle_p50_ratio": round2(cr["cycle_total_ms"]["p50"] / d_cyc),
            "cli_vs_mcp_cycle_p50_ratio": round2(cr["cycle_total_ms"]["p50"] / m_cyc),
            "direct_batch_wall_p50_ms": dr["batch_wall_ms"]["p50"],
            "mcp_batch_wall_p50_ms": mr["batch_wall_ms"]["p50"],
            "cli_batch_wall_p50_ms": cr["batch_wall_ms"]["p50"],
            "mcp_vs_direct_batch_wall_p50_ratio": round2(mr["batch_wall_ms"]["p50"] / d_bat),
            "cli_vs_direct_batch_wall_p50_ratio": round2(cr["batch_wall_ms"]["p50"] / d_bat),
            "cli_vs_mcp_batch_wall_p50_ratio": round2(cr["batch_wall_ms"]["p50"] / m_bat),
        }
    return out


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Phase 3 S5 End-to-End Interface Comparison (Direct Rust vs Warm MCP vs Cold CLI)"
    )
    parser.add_argument("--n", default="1,4,8", help="Comma-separated agent counts (default: 1,4,8)")
    parser.add_argument("--iterations", type=int, default=30, help="Measured iterations per step (default: 30)")
    parser.add_argument("--warmup", type=int, default=5, help="Warmup iterations per step (default: 5)")
    parser.add_argument(
        "--physical-overlay",
        dest="headed_physical",
        action="store_true",
        help="Opt in to physical/overlay mode (default: 100%% headless)",
    )
    parser.add_argument("--json-out", type=Path, default=None, help="Optional JSON output file path")
    parser.add_argument("--agent-desktop-bin", type=Path, default=None, help="Path to agent-desktop binary")
    parser.add_argument(
        "--bench-example-bin",
        type=Path,
        default=None,
        help="Path to phase3_parallel_benchmark example binary",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.iterations < 1:
        print("--iterations must be >= 1", file=sys.stderr)
        return 2
    if args.warmup < 0:
        print("--warmup must be >= 0", file=sys.stderr)
        return 2

    n_values = parse_n_values(args.n)
    max_n = max(n_values)
    repo_root = Path(__file__).resolve().parent.parent
    exe_suffix = ".exe" if os.name == "nt" else ""
    agent_desktop_bin = args.agent_desktop_bin or (repo_root / "target" / "release" / f"agent-desktop{exe_suffix}")
    bench_example_bin = args.bench_example_bin or (
        repo_root / "target" / "release" / "examples" / f"phase3_parallel_benchmark{exe_suffix}"
    )

    ensure_binaries(repo_root, agent_desktop_bin, bench_example_bin)

    scratch_root = Path(tempfile.mkdtemp(prefix="cu_p3_s5_")).resolve()
    fixture: FixtureServer | None = None

    try:
        fixture = FixtureServer(bench_example_bin, max_n, args.headed_physical)
        windows = fixture.windows

        print("=========================================================================", flush=True)
        print(
            f"  Phase 3 S5 Interface Comparison | headless={not args.headed_physical} | warmup={args.warmup} | iterations={args.iterations} | N={n_values}",
            flush=True,
        )
        print("=========================================================================", flush=True)

        direct = run_direct_rust(
            bench_example_bin,
            windows,
            n_values,
            args.iterations,
            args.warmup,
            args.headed_physical,
            scratch_root,
        )
        mcp = run_warm_mcp(
            agent_desktop_bin,
            windows,
            n_values,
            args.iterations,
            args.warmup,
            args.headed_physical,
            scratch_root,
        )
        cli = run_cold_cli(
            agent_desktop_bin,
            windows,
            n_values,
            args.iterations,
            args.warmup,
            args.headed_physical,
            scratch_root,
        )

        comparison = compute_comparison(direct, mcp, cli, n_values)
        report = {
            "benchmark": "phase3_s5_interface_comparison",
            "commit_sha": git_head_sha(repo_root),
            "platform": sys.platform,
            "config": {
                "n_values": n_values,
                "iterations": args.iterations,
                "warmup": args.warmup,
                "headless_default": not args.headed_physical,
                "fixture_profile": "light",
                "cycle_steps": [
                    "observe_full",
                    "act_set_value",
                    "act_invoke",
                    "act_toggle",
                    "observe_delta",
                ],
            },
            "interfaces": {
                "direct_rust_executor": direct,
                "warm_mcp_stdio": mcp,
                "cold_cli_processes": cli,
            },
            "comparison_by_n": comparison,
        }

        for iface_key, iface_obj in report["interfaces"].items():
            print(f"\n[{iface_key}]", flush=True)
            for r in iface_obj["runs"]:
                print(
                    f"  N={r['n_agents']:<2} | full={r['observe_full_ms']['p50']:>6.2f}ms set={r['act_set_value_ms']['p50']:>5.2f}ms inv={r['act_invoke_ms']['p50']:>5.2f}ms tog={r['act_toggle_ms']['p50']:>5.2f}ms delta={r['observe_delta_ms']['p50']:>6.2f}ms | cyc P50={r['cycle_total_ms']['p50']:>7.2f} P95={r['cycle_total_ms']['p95']:>7.2f} P99={r['cycle_total_ms']['p99']:>7.2f}ms | batch P50={r['batch_wall_ms']['p50']:>7.2f}ms | {r['cycles_per_sec']:>6.2f} cyc/s ({r['speedup_s_n']:.2f}x) | err={r['error_count']}",
                    flush=True,
                )

        print("\n[Comparison Ratios by N]", flush=True)
        for n in n_values:
            c = comparison[f"n_{n}"]
            print(
                f"  N={n:<2} | cycle P50: Direct={c['direct_cycle_p50_ms']:.2f}ms, MCP={c['mcp_cycle_p50_ms']:.2f}ms ({c['mcp_vs_direct_cycle_p50_ratio']:.2f}x), CLI={c['cli_cycle_p50_ms']:.2f}ms ({c['cli_vs_direct_cycle_p50_ratio']:.2f}x vs Direct, {c['cli_vs_mcp_cycle_p50_ratio']:.2f}x vs MCP)",
                flush=True,
            )

        json_text = json.dumps(report, indent=2) + "\n"
        if args.json_out is not None:
            args.json_out.parent.mkdir(parents=True, exist_ok=True)
            args.json_out.write_text(json_text, encoding="utf-8")
            print(f"\nSaved S5 JSON report to {args.json_out}")
        else:
            print(json_text)
    finally:
        if fixture is not None:
            fixture.close()
        shutil.rmtree(scratch_root, ignore_errors=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
