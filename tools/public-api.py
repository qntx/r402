#!/usr/bin/env python3
"""Print the public API of publishable r402 crates (or the crates given as arguments)
from rustdoc JSON.

Runs the pinned nightly rustdoc with all features and `--output-format json` and walks
public modules and re-exports from the crate root, printing one line per
public item: `kind path — first line of docs`. Variants and struct fields
are skipped; inherent methods print as `Type::method`, trait methods as
`Trait::method`. `--markdown` prints a table instead.

The listing of each crate is frozen in `crates/<crate>/public-api.txt`:
`--write` regenerates that file, `--check` exits 1 when it differs from
the current API (any change to the public surface must update it in the
same commit).
"""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

ITEM_KINDS = {
    "struct": "struct",
    "enum": "enum",
    "trait": "trait",
    "function": "function",
    "type_alias": "type alias",
    "constant": "constant",
    "static": "static",
    "assoc_const": "constant",
    "macro": "macro",
    "proc_attribute": "attribute macro",
    "proc_derive": "derive macro",
}


def inner_of(item):
    inner = item.get("inner")
    if not isinstance(inner, dict):
        return None, None
    if len(inner) == 1:
        kind = next(iter(inner))
        return kind, inner[kind]
    # Older format: inner is the kind payload with a discriminant key.
    for key in inner:
        return key, inner[key]
    return None, None


def join_path(prefix, name):
    return f"{prefix}::{name}" if prefix else name


def first_doc_line(item):
    docs = item.get("docs") or ""
    for line in docs.splitlines():
        if line.strip():
            return line.strip()
    return ""


def is_public(item):
    vis = item.get("visibility")
    return vis == "public" or (isinstance(vis, dict) and vis.get("public"))


def collect(data):
    index = data["index"]
    paths = data.get("paths", {})
    out = {}

    def emit(kind, path, item):
        if path not in out or out[path][1].get("docs") in (None, ""):
            out.setdefault(path, (kind, item))

    def walk_module(mod_id, prefix, seen):
        if mod_id in seen:
            return
        seen = seen | {mod_id}
        item = index.get(str(mod_id)) or index.get(mod_id)
        if item is None:
            return
        kind, body = inner_of(item)
        if kind != "module" or not isinstance(body, dict):
            return
        for child_id in body.get("items", []):
            child = index.get(str(child_id)) or index.get(child_id)
            if child is None:
                continue
            walk_item(child, prefix, seen)

    def walk_item(item, prefix, seen):
        kind, body = inner_of(item)
        name = item.get("name") or ""
        vis = item.get("visibility")
        if kind == "module":
            if not is_public(item) and prefix:
                # Private modules are still entered: they may hold
                # re-exported items, but their own path is not public.
                pass
            path = join_path(prefix, name) if name else prefix
            if is_public(item) and name:
                emit("module", path, item)
            walk_module(item.get("id"), path, seen)
            return
        if kind == "use" and isinstance(body, dict):
            target = index.get(str(body.get("id"))) or index.get(body.get("id"))
            use_name = name or body.get("name") or ""
            reexport_path = join_path(prefix, use_name) if use_name else prefix
            if target is not None:
                reexport(target, reexport_path, seen)
            else:
                external = paths.get(str(body.get("id"))) or paths.get(body.get("id"))
                if isinstance(external, dict):
                    kind = ITEM_KINDS.get(external.get("kind"), external.get("kind"))
                    if kind:
                        emit(kind, reexport_path, item)
                elif use_name and "::" not in (body.get("source") or ""):
                    emit("module", reexport_path, item)
            return
        if not name:
            return
        path = join_path(prefix, name)
        if kind in ITEM_KINDS:
            emit(ITEM_KINDS[kind], path, item)
        if kind == "struct" and isinstance(body, dict):
            walk_impls(name_path=path, type_id=item.get("id"))
        if kind == "enum" and isinstance(body, dict):
            walk_impls(name_path=path, type_id=item.get("id"))
        if kind == "trait" and isinstance(body, dict):
            for child_id in body.get("items", []):
                child = index.get(str(child_id)) or index.get(child_id)
                if child is None:
                    continue
                ckind, _ = inner_of(child)
                cname = child.get("name") or ""
                if not cname:
                    continue
                if ckind == "function":
                    emit("trait method", f"{path}::{cname}", child)
                elif ckind in ("assoc_const", "type_alias"):
                    emit(ITEM_KINDS.get(ckind, ckind), f"{path}::{cname}", child)

    def reexport(target, path, seen):
        kind, body = inner_of(target)
        if kind in ITEM_KINDS:
            emit(ITEM_KINDS[kind], path, target)
        if kind in ("struct", "enum"):
            walk_impls(name_path=path, type_id=target.get("id"))
        elif kind == "trait" and isinstance(body, dict):
            for child_id in body.get("items", []):
                child = index.get(str(child_id)) or index.get(child_id)
                if child is None:
                    continue
                ckind, _ = inner_of(child)
                cname = child.get("name") or ""
                if ckind == "function" and cname:
                    emit("trait method", f"{path}::{cname}", child)
        elif kind == "module":
            emit("module", path, target)
            walk_module(target.get("id"), path, seen)

    def walk_impls(name_path, type_id):
        for impl in body_impls.get(type_id, []):
            for child_id in impl:
                child = index.get(str(child_id)) or index.get(child_id)
                if child is None:
                    continue
                ckind, _ = inner_of(child)
                cname = child.get("name") or ""
                if ckind == "function" and cname and is_public(child):
                    emit("method", f"{name_path}::{cname}", child)
                elif ckind == "assoc_const" and cname and is_public(child):
                    emit("constant", f"{name_path}::{cname}", child)

    # Map type id -> list of inherent impl item-id lists.
    body_impls = {}
    for item in index.values():
        kind, body = inner_of(item)
        if kind != "impl" or not isinstance(body, dict):
            continue
        if body.get("trait"):
            continue
        for_type = body.get("for")
        type_id = None
        if isinstance(for_type, dict):
            type_id = (for_type.get("resolved_path") or {}).get("id") or for_type.get("id")
        if type_id is not None:
            body_impls.setdefault(type_id, []).append(body.get("items", []))

    root = index.get(str(data["root"])) or index.get(data["root"])
    if root is not None:
        walk_module(root.get("id"), "", frozenset())
    return out


def rustdoc_json(crate):
    nightly = (ROOT / ".github" / "nightly-toolchain").read_text().strip()
    subprocess.run(
        [
            "cargo", f"+{nightly}", "rustdoc", "-p", crate, "--lib", "--all-features",
            "--", "-Z", "unstable-options", "--output-format", "json",
        ],
        check=True,
    )
    path = ROOT / "target" / "doc" / (crate.replace("-", "_") + ".json")
    return json.loads(path.read_text())


def listing(crate):
    items = collect(rustdoc_json(crate))
    return sorted((path, kind, first_doc_line(item)) for path, (kind, item) in items.items())


def plain(rows):
    lines = []
    for path, kind, docs in rows:
        line = f"{kind} {path}"
        if docs:
            line += f" — {docs}"
        lines.append(line + "\n")
    return "".join(lines)


def main():
    args = sys.argv[1:]
    markdown = "--markdown" in args
    write = "--write" in args
    check = "--check" in args
    crates = [a for a in args if not a.startswith("--")] or sorted(p.parent.name for p in ROOT.glob("crates/*/public-api.txt"))

    stale = []
    for crate in crates:
        rows = listing(crate)
        frozen = ROOT / "crates" / crate / "public-api.txt"
        if write:
            frozen.write_text(plain(rows))
        elif check:
            if not frozen.exists() or frozen.read_text() != plain(rows):
                stale.append(str(frozen.relative_to(ROOT)))
        elif markdown:
            print(f"## {crate}\n")
            print("| kind | item | docs |")
            print("|---|---|---|")
            for path, kind, docs in rows:
                print(f"| {kind} | `{path}` | {docs} |")
        else:
            print(plain(rows), end="")
    if stale:
        for path in stale:
            print(f"ERROR: {path} differs from the public API; run `just api-write`")
        sys.exit(1)
    if check:
        print("OK: public API matches " + ", ".join(f"crates/{c}/public-api.txt" for c in crates))


if __name__ == "__main__":
    main()
