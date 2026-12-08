#!/usr/bin/env python3
"""Measure the wasm proof binary in raw, wasm-opt and gzip forms."""

import gzip
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "target" / "wasm-size"
WASM = ROOT / "target" / "wasm32-unknown-unknown" / "release" / "r402_wasm_example.wasm"

SETS = [
    ("evm", ["--no-default-features", "--features", "evm"]),
    ("svm", ["--no-default-features", "--features", "svm"]),
    ("default", []),
]

for tool in ("wasm-bindgen", "wasm-opt"):
    if shutil.which(tool) is None:
        print(f"missing required tool: {tool}", file=sys.stderr)
        sys.exit(2)

env = os.environ.copy()
env["CARGO_PROFILE_RELEASE_STRIP"] = "debuginfo"
print("| feature set | raw .wasm | wasm-opt -Oz | gzip -9 |")
print("|---|---:|---:|---:|")
for name, features in SETS:
    build = ["cargo", "build", "--release", "--target", "wasm32-unknown-unknown", "-p", "r402-wasm-example", *features]
    result = subprocess.run(build, cwd=ROOT, env=env)
    if result.returncode:
        sys.exit(result.returncode)
    out = OUT / name
    out.mkdir(parents=True, exist_ok=True)
    subprocess.run(["wasm-bindgen", "--target", "web", "--out-dir", str(out), str(WASM)], check=True)
    generated = out / "r402_wasm_example_bg.wasm"
    optimized = out / "optimized.wasm"
    subprocess.run(["wasm-opt", "-Oz", str(generated), "-o", str(optimized)], check=True)
    raw = generated.stat().st_size
    opt = optimized.stat().st_size
    compressed = len(gzip.compress(optimized.read_bytes(), compresslevel=9))
    print(f"| `{name}` | {raw} | {opt} | {compressed} |")
print("note: measured with CARGO_PROFILE_RELEASE_STRIP=debuginfo so wasm-bindgen retains required wasm sections")
