#!/usr/bin/env python3
"""Check the workspace dependency-direction rules of ARCHITECTURE.md section 3.

Uses `cargo metadata --format-version 1 --all-features` for the workspace
direction graph. r402-core's pinned closure is read from `cargo tree -p
r402-core`, so features enabled only by downstream transport crates cannot be
unified into core's dependency closure. It enforces:

- each workspace crate may only depend on the workspace crates its table
  row allows (normal and build dependencies);
- no workspace crate may depend on r402-testkit or r402-conformance outside
  dev-dependencies;
- r402-core's transitive closure of normal dependencies must contain no
  async runtime, HTTP stack, OS randomness or blocking executor;
- no crate anywhere in the graph may be async-trait.
"""

import json
import subprocess
import sys

# Workspace crate -> workspace crates it may depend on with normal or
# build dependencies. Dev-dependencies are unconstrained except for the
# testkit/conformance rule below.
ALLOWED = {
    "r402-core": set(),
    "r402-client": {"r402-core"},
    "r402-server": {"r402-core"},
    "r402-facilitator": {"r402-core"},
    "r402-http": {"r402-core", "r402-client", "r402-server", "r402-facilitator", "r402-transport"},
    "r402-mcp": {"r402-core", "r402-client", "r402-server", "r402-facilitator"},
    "r402-a2a": {"r402-core", "r402-client", "r402-server", "r402-facilitator"},
    "r402-extensions": {"r402-core"},
    "r402-transport": {"r402-core"},
    "r402-evm": {"r402-core", "r402-transport", "r402-extensions"},
    "r402-svm": {"r402-core", "r402-transport"},
    "r402-ledger-sql": {"r402-core"},
    "r402-ledger-sqlite": {"r402-core", "r402-ledger-sql"},
    "r402-testkit": {"r402-core"},
    "r402-conformance": None,  # any workspace crate
    "r402-wasm-example": None,  # any workspace crate
}

# The facade may re-export any workspace crate except the publish = false
# internals.
FACADE = "r402"
FACADE_FORBIDDEN = {"r402-testkit", "r402-conformance", "r402-wasm-example"}

# Crates that must never be a normal or build dependency of anything in
# the workspace.
DEV_ONLY = {"r402-testkit", "r402-conformance", "r402-wasm-example"}

# r402-core's exact transitive closure of normal dependencies.
CORE_CLOSURE = {
    "base64",
    "itoa",
    "memchr",
    "pin-project-lite",
    "proc-macro2",
    "quote",
    "r402-core",
    "serde",
    "serde_core",
    "serde_derive",
    "serde_json",
    "syn",
    "thiserror",
    "thiserror-impl",
    "tracing",
    "tracing-core",
    "unicode-ident",
    "zmij",
}

# Forbidden inside r402-core's transitive closure of normal dependencies.
CORE_FORBIDDEN = {
    "tokio",
    "async-std",
    "smol",
    "reqwest",
    "hyper",
    "axum",
    "tower",
    "mio",
    "getrandom",
    "rand",
    "rand_core",
    "async-trait",
    "futures-executor",
}


def main():
    meta = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--all-features"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    )

    packages = {p["id"]: p for p in meta["packages"]}
    workspace_ids = set(meta["workspace_members"])
    workspace_names = {
        packages[pid]["name"]: pid for pid in workspace_ids
    }

    violations = []

    for name in sorted(workspace_names):
        if name in ALLOWED or name == FACADE:
            continue
        violations.append(
            f"{name}: not in the dependency-direction table; add it to tools/check-deps.py"
        )

    for pid in sorted(workspace_ids, key=lambda p: packages[p]["name"]):
        pkg = packages[pid]
        name = pkg["name"]
        if name in ALLOWED:
            allowed = ALLOWED[name]
        elif name == FACADE:
            allowed = set(workspace_names) - FACADE_FORBIDDEN - {FACADE}
        else:
            continue
        for dep in pkg["dependencies"]:
            dep_name = dep["name"]
            if dep_name not in workspace_names:
                continue
            is_dev_only = dep["kind"] == "dev"
            if dep_name in DEV_ONLY:
                if not is_dev_only:
                    violations.append(
                        f"{name}: depends on {dep_name} outside dev-dependencies"
                    )
                continue
            if is_dev_only:
                continue
            if allowed is not None and dep_name not in allowed:
                violations.append(
                    f"{name}: depends on {dep_name}, which its table row does not allow"
                )

    # Transitive closure of r402-core over normal dependencies only. This
    # deliberately uses cargo tree for the package rather than workspace
    # metadata: metadata resolves the whole workspace and unifies features
    # enabled only by downstream transport crates into shared dependencies.
    tree = subprocess.run(
        [
            "cargo",
            "tree",
            "-p",
            "r402-core",
            "--edges",
            "normal",
            "--prefix",
            "none",
        ],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    closure_names = []
    for line in tree.splitlines():
        line = line.strip()
        if line.endswith(" (*)"):
            line = line[:-4]
        if line:
            closure_names.append(line.split(" ", 1)[0])
    actual = set(closure_names)
    added = sorted(actual - CORE_CLOSURE)
    missing = sorted(CORE_CLOSURE - actual)
    if added:
        violations.append(
            "r402-core: added transitive normal dependencies: " + ", ".join(added)
        )
    if missing:
        violations.append(
            "r402-core: missing transitive normal dependencies: " + ", ".join(missing)
        )
    for bad in sorted(CORE_FORBIDDEN & actual):
        violations.append(f"r402-core: forbidden transitive normal dependency {bad}")

    # Neither mechanism's normal dependency graph may contain an async
    # runtime or HTTP implementation: both use the injected transport seam.
    for mechanism in ("r402-evm", "r402-svm"):
        tree = subprocess.run(
            [
                "cargo",
                "tree",
                "-p",
                mechanism,
                "--all-features",
                "-e",
                "normal",
                "--prefix",
                "none",
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        names = {
            line.strip().removesuffix(" (*)").split(" ", 1)[0]
            for line in tree.splitlines()
            if line.strip()
        }
        for bad in sorted({"tokio", "reqwest", "hyper", "mio"} & names):
            violations.append(f"{mechanism}: forbidden normal dependency {bad}")

    # async-trait anywhere in the workspace graph.
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    for pid in workspace_ids:
        node = nodes.get(pid)
        if node is None:
            continue
        owner = packages[pid]["name"]
        for dep in node["deps"]:
            dep_pkg = packages.get(dep["pkg"])
            if dep_pkg is not None and dep_pkg["name"] == "async-trait":
                violations.append(f"{owner}: async-trait is banned workspace-wide")

    if violations:
        for v in violations:
            print(f"ERROR: {v}")
        sys.exit(1)

    print(
        f"OK: {len(workspace_ids)} workspace crates checked; "
        f"r402-core normal closure has {len(actual)} packages: "
        + ", ".join(sorted(actual))
    )


if __name__ == "__main__":
    main()
