#!/usr/bin/env python3
"""Measure a QuickSearch release binary through its isolated benchmark pipe.

The benchmark server is a separate process that loads index.db once, then
answers JSON requests over a named pipe. This script reports engine latency,
the index file size, and Windows process memory before and after the queries.

Only the standard library is used. The measured process is always started
with --data-dir pointing at a disposable copy of the index.
"""
from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

DEFAULT_QUERIES = [
    "report",
    "测试报告",
    "csbg",
    "ceuibcgc",
    "path:documents",
    "report 2026",
    "report | invoice",
    "a",
    "zzzz_nonexistent_benchmark_token_99999",
]
WARMUP_ROUNDS = 2


def memory_snapshot(pid: int) -> dict:
    command = (
        "$p = Get-Process -Id %d; "
        "[pscustomobject]@{working_set=$p.WorkingSet64;"
        "peak_working_set=$p.PeakWorkingSet64;"
        "private_bytes=$p.PrivateMemorySize64;"
        "threads=$p.Threads.Count; handles=$p.HandleCount;"
        "cpu_seconds=($p.TotalProcessorTime.TotalSeconds)} | ConvertTo-Json -Compress"
    ) % pid
    result = subprocess.run(
        ["powershell", "-NoProfile", "-Command", command],
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(result.stdout.strip())


class PipeClient:
    def __init__(self, name: str):
        self.name = name
        self.file = None

    def connect(self, timeout: float = 60.0) -> None:
        deadline = time.monotonic() + timeout
        last_error = None
        path = rf"\\.\pipe\{self.name}"
        while time.monotonic() < deadline:
            try:
                self.file = open(path, "r+b", buffering=0)
                return
            except OSError as error:
                last_error = error
                time.sleep(0.02)
        raise RuntimeError(f"无法连接基准管道 {path}: {last_error}")

    def request(self, payload: dict) -> dict:
        line = json.dumps(payload, ensure_ascii=False).encode("utf-8") + b"\n"
        self.file.write(line)
        self.file.flush()
        response = self.file.readline()
        if not response:
            raise RuntimeError("基准进程提前关闭了管道")
        return json.loads(response)

    def close(self) -> None:
        if self.file is not None:
            try:
                self.file.close()
            finally:
                self.file = None


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", required=True)
    parser.add_argument("--data-dir", required=True)
    parser.add_argument("--workers", type=int)
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--limit", type=int, default=100)
    parser.add_argument("--out", required=True)
    parser.add_argument("--queries", nargs="*", default=None)
    args = parser.parse_args()

    data_dir = Path(args.data_dir)
    index_file = data_dir / "index.db"
    if not index_file.is_file():
        print(f"找不到索引文件: {index_file}", file=sys.stderr)
        return 2

    queries = args.queries or DEFAULT_QUERIES
    pipe_name = f"QuickSearchBench_{Path(args.out).stem}_{int(time.time() * 1000)}"
    ready_file = Path(args.out).with_suffix(".ready.json")
    if ready_file.exists():
        ready_file.unlink()

    command = [
        str(Path(args.exe).resolve()),
        "--serve-benchmark",
        pipe_name,
        "--data-dir",
        str(data_dir),
        "--ready-file",
        str(ready_file),
    ]
    if args.workers:
        command += ["--benchmark-workers", str(args.workers)]

    result: dict = {
        "exe": str(Path(args.exe).resolve()),
        "data_dir": str(data_dir.resolve()),
        "index_bytes": index_file.stat().st_size,
        "workers": args.workers,
        "rounds": args.rounds,
        "limit": args.limit,
        "queries": queries,
    }

    server = subprocess.Popen(
        command,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    client = PipeClient(pipe_name)
    try:
        deadline = time.monotonic() + 120
        while not ready_file.exists():
            if server.poll() is not None:
                stderr = server.stderr.read() if server.stderr else ""
                raise RuntimeError(f"基准进程启动失败: {stderr}")
            if time.monotonic() > deadline:
                raise RuntimeError("等待基准进程就绪超时")
            time.sleep(0.01)
        ready = json.loads(ready_file.read_text(encoding="utf-8"))
        result["ready"] = ready
        result["load_ms"] = ready.get("load_ms")
        result["idle_memory"] = memory_snapshot(server.pid)

        client.connect()
        result["warmup_two_rounds"] = True
        for _ in range(WARMUP_ROUNDS):
            for query in queries:
                response = client.request(
                    {
                        "query": query,
                        "phonetic": True,
                        "limit": args.limit,
                    }
                )
                if "error" in response:
                    raise RuntimeError(response["error"])

        samples: dict[str, list[float]] = {query: [] for query in queries}
        totals: dict[str, int] = {}
        last_cache_stats = None
        wall_start = time.perf_counter()
        for _ in range(args.rounds):
            for query in queries:
                response = client.request(
                    {
                        "query": query,
                        "phonetic": True,
                        "limit": args.limit,
                    }
                )
                if "error" in response:
                    raise RuntimeError(response["error"])
                samples[query].append(float(response["elapsed_ms"]))
                totals[query] = int(response.get("total", 0))
                last_cache_stats = response.get("cache_stats", last_cache_stats)
        wall_seconds = time.perf_counter() - wall_start
        result["query_wall_seconds"] = wall_seconds
        result["memory_after_queries"] = memory_snapshot(server.pid)

        by_query = {}
        for query in queries:
            values = sorted(samples[query])
            if not values:
                continue
            by_query[query] = {
                "hits": totals.get(query, 0),
                "p50_ms": statistics.median(values),
                "p95_ms": values[min(len(values) - 1, int(len(values) * 0.95))],
                "min_ms": values[0],
                "max_ms": values[-1],
                "samples": len(values),
            }
        result["latency"] = by_query
        result["cache_stats"] = last_cache_stats
        result["qps"] = (args.rounds * len(queries)) / wall_seconds if wall_seconds else None

        # Let the idle state settle, then take another snapshot.
        time.sleep(2.0)
        result["memory_after_idle"] = memory_snapshot(server.pid)
        result["all_ok"] = True
        client.request({"quit": True})
    finally:
        client.close()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait(timeout=10)
        result["exit_code"] = server.returncode
        if ready_file.exists():
            ready_file.unlink()
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(
            json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        print(json.dumps(result, ensure_ascii=False, indent=2))

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
