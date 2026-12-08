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
    """Compute activated workspace package features to a fixed point."""
    active_features: dict[str, set[str]] = {name: set() for name in packages}
    active_dependencies: dict[str, set[str]] = {name: set() for name in packages}
    dependency_maps = {name: dependency_map(package) for name, package in packages.items()}

    for name, dependencies in dependency_maps.items():
        active_dependencies[name].update(
            key for key, dependency in dependencies.items() if not dependency.get("optional", False)
        )
    active_features[crate].update(initial)

    changed = True
    while changed:
        changed = False
        for name in packages:
            package = packages[name]
            dependencies = dependency_maps[name]
            for feature in sorted(active_features[name]):
                values = package["features"].get(feature, [])
                if not values and feature in dependencies and dependencies[feature].get("optional", False):
                    if feature not in active_dependencies[name]:
                        active_dependencies[name].add(feature)
                        changed = True
                for value in values:
                    if value.startswith("dep:"):
                        key = value[4:]
                        if key not in dependencies:
                            raise RuntimeError(f"{name}/{feature} references unknown dependency {key}")
                        if key not in active_dependencies[name]:
                            active_dependencies[name].add(key)
                            changed = True
                        continue
                    if "/" in value:
                        key, dep_feature = value.split("/", 1)
                        weak = key.endswith("?")
                        if weak:
                            key = key[:-1]
                        dependency = dependencies.get(key)
                        if dependency is None:
                            continue
                        if not weak and key not in active_dependencies[name]:
                            active_dependencies[name].add(key)
                            changed = True
                        if key in active_dependencies[name] and dependency["name"] in packages:
                            target = dependency["name"]
                            if dep_feature not in active_features[target]:
                                active_features[target].add(dep_feature)
                                changed = True
                        continue
                    if value in package["features"]:
                        if value not in active_features[name]:
                            active_features[name].add(value)
                            changed = True
                    elif value in dependencies and dependencies[value].get("optional", False):
                        if value not in active_dependencies[name]:
                            active_dependencies[name].add(value)
                            changed = True

            for key in sorted(active_dependencies[name]):
                dependency = dependencies[key]
                target = dependency["name"]
                if target not in packages:
                    continue
                if dependency.get("uses_default_features", True) and "default" not in active_features[target]:
                    active_features[target].add("default")
                    changed = True
                for dep_feature in dependency.get("features", []):
                    if dep_feature not in active_features[target]:
                        active_features[target].add(dep_feature)
                        changed = True

    active = {
        name: features
        for name, features in active_features.items()
        if features or any(
            dependency_maps[name][key]["name"] in packages for key in active_dependencies[name]
        )
    }
    # A package with only non-featured workspace dependencies is still reached;
    # derive package reachability directly from active dependency edges.
    reached = {crate}
    while True:
        before = len(reached)
        for name in list(reached):
            for key in active_dependencies[name]:
                target = dependency_maps[name][key]["name"]
                if target in packages:
                    reached.add(target)
        if len(reached) == before:
            break
    active = {name: active_features[name] for name in reached}

    reasons: set[str] = set()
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
        "--no-default-features",
    ]
    if crate != BACKEND:
        command.extend(["-p", BACKEND])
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
valid_reasons = {"reaches r402-ledger-sqlite", "reaches r402-transport/reqwest"}
for crate in members:
    if crate in excluded_crates:
        continue
    package = PACKAGES[crate]
    sets, exclusions = feature_sets(package)
    all_exclusions[crate] = exclusions
    for feature, reasons in exclusions.items():
        if not reasons or not reasons <= valid_reasons:
            print(f"fatal: invalid exclusion reason for {crate}/{feature}: {sorted(reasons)}", file=sys.stderr)
            sys.exit(2)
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
