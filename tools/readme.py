#!/usr/bin/env python3
"""Generate or check the README.md of each crate from its crate-level doc.

For every crates/*/src/lib.rs, the leading `//!` doc lines become the
body of crates/<name>/README.md: the `//! ` prefix is stripped and
rustdoc intra-doc links like [`time::Clock`] become plain code spans.
The README starts with `# <crate-name>` and ends with a license line.

Plain mode rewrites the READMEs; --check exits 1 when any differs.
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

LICENSE_LINE = (
    "## License\n\n"
    "Licensed under either of MIT or Apache-2.0 at your option.\n"
)

INTRA_DOC = re.compile(r"\[`([^`\]]+)`\](?!\()|\[([^`\]\[]+)\](?!\()")


def strip_intra_doc(line):
    def repl(match):
        text = match.group(1) or match.group(2) or ""
        return f"`{text}`"

    return INTRA_DOC.sub(repl, line)


def crate_doc(lib_rs):
    lines = lib_rs.read_text().splitlines()
    doc = []
    in_code = False
    for line in lines:
        if line.startswith("//!"):
            body = line[3:]
            if body.startswith(" "):
                body = body[1:]
            if body.startswith("```"):
                # Doc tests are Rust by default; rustdoc hides `# ` lines.
                doc.append("```rust" if not in_code and body == "```" else body)
                in_code = not in_code
            elif in_code:
                if not (body == "#" or body.startswith("# ")):
                    doc.append(body)
            else:
                doc.append(strip_intra_doc(body))
        elif line.strip() == "" or line.startswith("#!") or line.startswith("//"):
            continue
        else:
            break
    while doc and doc[-1] == "":
        doc.pop()
    return "\n".join(doc).strip()


def render(crate, doc):
    parts = [f"# {crate}\n"]
    if doc:
        parts.append(doc + "\n")
    parts.append(LICENSE_LINE)
    return "\n".join(parts)


def main():
    check = "--check" in sys.argv
    failed = False
    for crate_dir in sorted((ROOT / "crates").iterdir()):
        if not crate_dir.is_dir():
            continue
        lib_rs = crate_dir / "src" / "lib.rs"
        if not lib_rs.exists():
            continue
        crate = crate_dir.name
        expected = render(crate, crate_doc(lib_rs))
        readme = crate_dir / "README.md"
        if check:
            if not readme.exists() or readme.read_text() != expected:
                print(f"ERROR: {readme} is out of date; run python3 tools/readme.py")
                failed = True
        else:
            readme.write_text(expected)
            print(f"wrote {readme}")
    if failed:
        sys.exit(1)
    if check:
        print("OK: crate READMEs match their crate docs")


if __name__ == "__main__":
    main()
