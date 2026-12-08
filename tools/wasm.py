#!/usr/bin/env python3
"""Build and lint the workspace wasm32 feature matrix."""

from __future__ import annotations

import json
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET = "wasm32-unknown-unknown"
LEDGER = "r402-ledger-sqlite"
BACKEND = "r402-wasm-example"
TABLE = ROOT / "target" / "wasm-matrix.md"


@dataclass(frozen=True)
class Row:
    crate: str
    features: str
    build: str
    clippy: str
    log: str


def metadata() -> dict[str, dict]:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=ROOT
    )
    data = json.loads(raw)
    return {package["name"]: package for package in data["packages"]}


def dependency_key(dependency: dict) -> str:
    return dependency.get("rename") or dependency["name"]


def dependency_map(package: dict) -> dict[str, dict]:
    return {
        dependency_key(dependency): dependency
        for dependency in package["dependencies"]
        if dependency["kind"] != "dev"
    }


def feature_closure(
    packages: dict[str, dict], crate: str, initial: set[str]
) -> tuple[dict[str, set[str]], set[str]]:
    """Compute activated workspace package features with ordinary Cargo syntax."""
    active: dict[str, set[str]] = {}
    reasons: set[str] = set()

    def activate_package(name: str, features: set[str]) -> None:
        if name not in packages:
            return
        known = active.setdefault(name, set())
        before = frozenset(known)
        package = packages[name]
        dependencies = dependency_map(package)
        enabled = set(features)
        for key, dependency in dependencies.items():
            if not dependency.get("optional", False):
                enabled.add(key)
        for feature in sorted(enabled):
            if feature in known:
                continue
            known.add(feature)
            expand_feature(name, feature)
        for key in sorted(enabled):
            dependency = dependencies.get(key)
            if dependency is not None and dependency["name"] in packages:
                dep_features = {"default"} if dependency.get("uses_default_features", True) else set()
                dep_features.update(dependency.get("features", []))
                activate_package(dependency["name"], dep_features)
        if frozenset(known) != before:
            expand_feature(name, "__rescan__")

    def expand_feature(package_name: str, feature: str) -> None:
        package = packages[package_name]
        dependencies = dependency_map(package)
        active_features = active[package_name]
        if feature == "__rescan__":
            values = []
            for existing in sorted(active_features):
                values.extend(package["features"].get(existing, []))
        elif feature in package["features"]:
            values = package["features"][feature]
        elif feature in dependencies and dependencies[feature].get("optional", False):
            values = []
        else:
            return
        for value in values:
            if value.startswith("dep:"):
                activate_package(dependencies[value[4:]]["name"], {"default"})
                continue
            if "/" in value:
                dep_key, dep_feature = value.split("/", 1)
                weak = dep_key.endswith("?")
                if weak:
                    dep_key = dep_key[:-1]
                dependency = dependencies.get(dep_key)
                if dependency is None or dependency["name"] not in packages:
                    continue
                if weak and dep_key not in active_features:
                    continue
                activate_package(dependency["name"], {dep_feature})
                continue
            if value in active_features:
                continue
            active_features.add(value)
            expand_feature(package_name, value)

    activate_package(crate, set(initial))
    if LEDGER in active:
        reasons.add("reaches r402-ledger-sqlite")
    if "reqwest" in active.get("r402-transport", set()):
        reasons.add("reaches r402-transport/reqwest")
    return active, reasons


def feature_sets(package: dict) -> tuple[list[tuple[str, list[str]]], dict[str, set[str]]]:
    features = sorted(package["features"])
    sets: list[tuple[str, list[str]]] = [("none", [])]
    exclusions: dict[str, set[str]] = {}
    allowed: list[str] = []
    for feature in features:
        _, reasons = feature_closure(PACKAGES, package["name"], {feature})
        if reasons:
            exclusions[feature] = reasons
        else:
            allowed.append(feature)
            sets.append((feature, [feature]))
    sets.append(("all-wasm", allowed))
    return sets, exclusions


def cargo_command(kind: str, crate: str, features: list[str]) -> list[str]:
    command = [
        "cargo",
        kind,
        "--target",
        TARGET,
        "-p",
        crate,
        "-p",
        BACKEND,
        "--no-default-features",
    ]
    if kind == "clippy":
        command.extend(["--lib", "--bins"])
    if features:
        command.extend(["--features", ",".join(f"{crate}/{feature}" for feature in features)])
    if kind == "clippy":
        command.extend(["--", "-D", "warnings"])
    return command


def run_one(kind: str, crate: str, features: list[str], stem: str) -> tuple[str, str]:
    log = ROOT / "target" / "wasm-matrix" / f"{stem}-{kind}.log"
    log.parent.mkdir(parents=True, exist_ok=True)
    command = cargo_command(kind, crate, features)
    with log.open("w") as output:
        output.write("$ " + " ".join(command) + "\n")
        result = subprocess.run(
            command,
            cwd=ROOT,
            stdout=output,
            stderr=subprocess.STDOUT,
            check=False,
        )
    return ("ok" if result.returncode == 0 else f"FAIL({result.returncode})"), str(log)


PACKAGES = metadata()
if LEDGER not in PACKAGES:
    print(f"fatal: {LEDGER} is missing from the workspace", file=sys.stderr)
    sys.exit(2)
members = sorted(PACKAGES)
excluded_crates = {LEDGER}
if excluded_crates != {LEDGER}:
    print(f"fatal: unexpected crate exclusions {sorted(excluded_crates)}", file=sys.stderr)
    sys.exit(2)

start = time.monotonic()
rows: list[Row] = []
all_exclusions: dict[str, dict[str, set[str]]] = {}
for crate in members:
    if crate in excluded_crates:
        continue
    package = PACKAGES[crate]
    sets, exclusions = feature_sets(package)
    all_exclusions[crate] = exclusions
    print(f"{crate}: exclusions " + (json.dumps({k: sorted(v) for k, v in exclusions.items()}, sort_keys=True) if exclusions else "none"))
    for label, features in sets:
        stem = f"{crate}-{label}".replace("/", "-")
        build, build_log = run_one("build", crate, features, stem)
        clippy, clippy_log = run_one("clippy", crate, features, stem)
        rows.append(Row(crate, label or "none", build, clippy, clippy_log if clippy != "ok" else build_log))
        print(f"{crate:22} {label:22} build {build:8} clippy {clippy}", flush=True)
        if build != "ok" or clippy != "ok":
            print(f"fatal: wasm matrix failure; see {build_log} and {clippy_log}", file=sys.stderr)
            sys.exit(1)

lines = [
    "| crate | feature set | build | clippy |",
    "|---|---|---:|---:|",
]
lines.extend(f"| `{row.crate}` | `{row.features}` | {row.build} | {row.clippy} |" for row in rows)
TABLE.parent.mkdir(exist_ok=True)
TABLE.write_text("\n".join(lines) + "\n")
elapsed = time.monotonic() - start
print(f"wrote {TABLE}")
print(f"wasm matrix completed in {elapsed:.1f}s")
