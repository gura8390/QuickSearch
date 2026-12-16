#!/usr/bin/env python3
"""Measure the QuickSearch Streamable HTTP MCP process end to end.

The server is always started with an isolated --data-dir. The script records
idle/loaded/released process memory, tool discovery, search latency, CPU time
and the get_status loaded flag. Only the standard library is used.
"""
from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import sys
import time
import urllib.request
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


def rpc(url: str, method: str, params: dict | None = None, request_id: int = 1) -> dict:
    message = {"jsonrpc": "2.0", "id": request_id, "method": method}
    if params is not None:
        message["params"] = params
    request = urllib.request.Request(
        url,
        data=json.dumps(message, ensure_ascii=False).encode("utf-8"),
        headers={"Content-Type": "application/json", "Accept": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=120) as response:
        return json.loads(response.read())


def call_tool(url: str, name: str, arguments: dict | None = None, request_id: int = 1) -> dict:
    response = rpc(
        url,
        "tools/call",
        {"name": name, "arguments": arguments or {}},
        request_id,
    )
    result = response["result"]
    if result.get("isError"):
        raise RuntimeError(result.get("content", [{}])[0].get("text", "MCP 工具调用失败"))
    return result.get("structuredContent", {})


def percentile(values: list[float], fraction: float) -> float:
    ordered = sorted(values)
    if not ordered:
        return 0.0
    index = min(len(ordered) - 1, max(0, int(len(ordered) * fraction + 0.999999) - 1))
    return ordered[index]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", required=True)
    parser.add_argument("--data-dir", required=True)
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--limit", type=int, default=100)
    parser.add_argument("--idle-seconds", type=int, default=1)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    data_dir = Path(args.data_dir)
    endpoint = data_dir / "mcp-endpoint.json"
    endpoint.unlink(missing_ok=True)
    process = subprocess.Popen(
        [
            args.exe,
            "--data-dir",
            str(data_dir),
            "--mcp",
            "--mcp-port",
            "0",
            "--mcp-idle-seconds",
            str(args.idle_seconds),
        ]
    )
    try:
        deadline = time.monotonic() + 20
        while not endpoint.exists():
            if process.poll() is not None:
                raise RuntimeError(f"MCP 进程提前退出，退出码 {process.returncode}")
            if time.monotonic() > deadline:
                raise RuntimeError("MCP 端点文件未出现")
            time.sleep(0.05)
        discovered = json.loads(endpoint.read_text(encoding="utf-8"))
        url = discovered["url"]
        started_memory = memory_snapshot(process.pid)
        tools = rpc(url, "tools/list", {})["result"]["tools"]
        warmup_started = time.perf_counter()
        warm = call_tool(url, "search_files", {"query": "report", "limit": 1}, 100)
        warmup_search_ms = (time.perf_counter() - warmup_started) * 1000.0
        after_warmup_memory = memory_snapshot(process.pid)
        samples: list[dict] = []
        wall_start = time.perf_counter()
        for round_index in range(args.rounds):
            for query in DEFAULT_QUERIES:
                before = time.perf_counter()
                payload = call_tool(
                    url,
                    "search_files",
                    {"query": query, "limit": args.limit},
                    round_index * len(DEFAULT_QUERIES) + 1,
                )
                elapsed_ms = (time.perf_counter() - before) * 1000.0
                samples.append(
                    {
                        "round": round_index,
                        "query": query,
                        "wall_ms": elapsed_ms,
                        "engine_ms": payload.get("elapsed_ms"),
                        "total": payload.get("total"),
                        "returned": payload.get("returned"),
                    }
                )
        wall_seconds = time.perf_counter() - wall_start
        loaded_memory = memory_snapshot(process.pid)
        loaded_status = call_tool(url, "get_status", {}, 200)
        time.sleep(args.idle_seconds + 6)
        released_status = call_tool(url, "get_status", {}, 201)
        released_memory = memory_snapshot(process.pid)
        latency = {}
        for query in DEFAULT_QUERIES:
            values = [sample["wall_ms"] for sample in samples if sample["query"] == query]
            latency[query] = {
                "p50_ms": statistics.median(values),
                "p95_ms": percentile(values, 0.95),
                "samples": len(values),
            }
        output = {
            "exe": str(Path(args.exe).resolve()),
            "data_dir": str(data_dir.resolve()),
            "index_bytes": (data_dir / "index.db").stat().st_size,
            "rounds": args.rounds,
            "limit": args.limit,
            "queries": DEFAULT_QUERIES,
            "idle_seconds": args.idle_seconds,
            "tools": [tool["name"] for tool in tools],
            "server_info": rpc(
                url,
                "initialize",
                {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "benchmark", "version": "1"},
                },
                300,
            )["result"]["serverInfo"],
            "warmup_search": warm,
            "warmup_search_ms": warmup_search_ms,
            "startup_memory": started_memory,
            "after_warmup_memory": after_warmup_memory,
            "loaded_memory": loaded_memory,
            "released_memory": released_memory,
            "loaded_after_search": loaded_status["index"]["loaded"],
            "loaded_after_release": released_status["index"]["loaded"],
            "loaded_entries": loaded_status["index"]["entries"],
            "search_count": len(samples),
            "wall_seconds": wall_seconds,
            "qps": len(samples) / wall_seconds,
            "latency": latency,
            "samples": samples,
        }
        Path(args.out).write_text(
            json.dumps(output, ensure_ascii=False, indent=2), encoding="utf-8"
        )
        print(
            json.dumps(
                {
                    "out": str(Path(args.out).resolve()),
                    "startup_wss_mib": round(started_memory["working_set"] / 1048576, 1),
                    "after_warmup_wss_mib": round(after_warmup_memory["working_set"] / 1048576, 1),
                    "loaded_wss_mib": round(loaded_memory["working_set"] / 1048576, 1),
                    "released_wss_mib": round(released_memory["working_set"] / 1048576, 1),
                    "qps": round(output["qps"], 1),
                },
                ensure_ascii=False,
            )
        )
        return 0
    finally:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


if __name__ == "__main__":
    sys.exit(main())
