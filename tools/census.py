#!/usr/bin/env python3
"""Census of panicking constructs, lossy casts, unsafe code and async-trait
in the non-test code of all workspace crates.

Runs the pinned nightly clippy over --lib --bins only (so #[cfg(test)]
modules and tests/ are excluded) with the panicking-construct lints
escalated to warnings, counts each lint per crate, scans the sources for
`unsafe` tokens and `#![forbid(unsafe_code)]`, and counts async-trait
mentions. Prints a markdown table; exits 1 on any non-zero count.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = [
    "r402-core",
    "r402-client",
    "r402-evm",
    "r402-extensions",
    "r402-facilitator",
    "r402-http",
    "r402-mcp",
    "r402-ledger-sqlite",
    "r402-server",
    "r402-svm",
    "r402-testkit",
    "r402",
    "r402-conformance",
]

LINTS = [
    "unwrap_used",
    "expect_used",
    "panic",
    "unreachable",
    "todo",
    "unimplemented",
    "indexing_slicing",
    "cast_possible_truncation",
    "cast_possible_wrap",
    "cast_sign_loss",
    "as_conversions",
]

FORBID_MSG = "#![forbid(unsafe_code)]"


def clippy_messages():
    nightly = (ROOT / ".github" / "nightly-toolchain").read_text().strip()
    args = []
    for c in CRATES:
        args += ["-p", c]
    args += ["--lib", "--bins", "--message-format=json", "--"]
    args += [f"-W clippy::{lint}" for lint in LINTS]
    full = ["cargo", f"+{nightly}", "clippy"] + args
    if os.environ.get("R402_NICE") == "1":
        full = ["nice", "-n", "10"] + full
    env = dict(os.environ)
    if "CARGO_BUILD_JOBS" in env:
        env["CARGO_BUILD_JOBS"] = env["CARGO_BUILD_JOBS"]
    proc = subprocess.run(full, capture_output=True, text=True, env=env)
    return proc.stdout, proc


def count_lints(stdout):
    counts = {c: {lint: 0 for lint in LINTS} for c in CRATES}
    for line in stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-message":
            continue
        inner = msg.get("message", {})
        code = inner.get("code")
        if not code:
            continue
        lint = code["code"].removeprefix("clippy::")
        if lint not in LINTS:
            continue
        # package_id looks like "path+file:///.../crates/r402-core#1.0.0-alpha.0".
        pkg = msg.get("package_id", "")
        crate = None
        for c in CRATES:
            if re.search(rf"(^|[#@/]){re.escape(c)}([@ /#]|$)", pkg):
                crate = c
                break
        if crate is None:
            continue
        counts[crate][lint] += 1
    return counts


def strip_comment_lines(text):
    out = []
    in_block = False
    for line in text.splitlines():
        stripped = line.strip()
        if in_block:
            if "*/" in stripped:
                in_block = False
                stripped = stripped.split("*/", 1)[1]
            else:
                continue
        while "/*" in stripped:
            before, _, after = stripped.partition("/*")
            if "*/" in after:
                stripped = before + after.split("*/", 1)[1]
            else:
                stripped = before
                in_block = True
        if stripped.lstrip().startswith("//"):
            continue
        # Drop trailing line comments.
        if "//" in stripped:
            stripped = stripped.split("//", 1)[0]
        out.append(stripped)
    return out


def scan_sources():
    results = {c: {"unsafe": 0, "forbid": True} for c in CRATES}
    for crate in CRATES:
        src_dir = ROOT / "crates" / crate / "src"
        if not src_dir.is_dir():
            continue
        files = list(src_dir.rglob("*.rs"))
        for f in files:
            text = f.read_text()
            for line in strip_comment_lines(text):
                if re.search(r"\bunsafe\b", line):
                    results[crate]["unsafe"] += 1
        # Check forbid attribute in lib.rs / main.rs / bins.
        entry_points = [src_dir / "lib.rs", src_dir / "main.rs"]
        bin_dir = src_dir / "bin"
        if bin_dir.is_dir():
            entry_points += list(bin_dir.rglob("*.rs"))
        entry_points = [p for p in entry_points if p.exists()]
        for ep in entry_points:
            if FORBID_MSG not in (line.strip() for line in ep.read_text().splitlines()):
                results[crate]["forbid"] = False
        if not entry_points:
            results[crate]["forbid"] = False
    return results


def scan_async_trait():
    counts = {c: 0 for c in CRATES}
    for crate in CRATES:
        cdir = ROOT / "crates" / crate
        toml = cdir / "Cargo.toml"
        total = 0
        if toml.exists():
            total += len(re.findall(r"async[-_]trait", toml.read_text()))
        for f in (cdir / "src").rglob("*.rs") if (cdir / "src").is_dir() else []:
            total += len(re.findall(r"async_trait", f.read_text()))
        counts[crate] = total
    return counts


def main():
    stdout, proc = clippy_messages()
    counts = count_lints(stdout)
    unsafe = scan_sources()
    atrait = scan_async_trait()

    columns = LINTS + ["unsafe", "forbid_missing", "async_trait"]
    rows = []
    failed = False
    for crate in CRATES:
        row = [counts[crate][lint] for lint in LINTS]
        row.append(unsafe[crate]["unsafe"])
        row.append(0 if unsafe[crate]["forbid"] else 1)
        row.append(atrait[crate])
        rows.append((crate, row))
        if any(v != 0 for v in row):
            failed = True

    print("| crate | " + " | ".join(columns) + " |")
    print("|" + "---|" * (len(columns) + 1))
    for crate, row in rows:
        print(f"| {crate} | " + " | ".join(str(v) for v in row) + " |")

    if proc.returncode not in (0, 101) and not stdout.strip():
        print(f"\nclippy failed to run (exit {proc.returncode}):")
        print(proc.stderr[-2000:])
        sys.exit(1)

    if failed:
        print("\ncensus FAILED: non-zero counts above")
        sys.exit(1)
    print("\ncensus OK: all counts zero")


if __name__ == "__main__":
    main()
