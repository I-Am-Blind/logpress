"""Split a rustfmt'd Rust file into top-level items, each with its doc comment.

Ranges are inclusive and 1-based, ready to paste into a slicing script. A
single-line item prints with end == start - 1 for `use` lines, which a split
re-derives rather than slices.

No brace counting: in rustfmt'd code every top-level item begins at column
zero, so an item simply runs until the next one begins, and a `{` inside a
string or comment cannot fool it.
"""
import re
import sys

START = re.compile(
    r"^(pub(\([^)]*\))?\s+)?"
    r"((async|unsafe|const|extern\s+\"[^\"]*\")\s+)*"
    r"(fn|struct|enum|trait|type|const|static|impl|union|mod|use|macro_rules!)\b")
LEAD = ("///", "//!", "//", "#[")

def items(path):
    lines = open(path).read().split("\n")
    heads = []
    for i, ln in enumerate(lines):
        if not START.match(ln):
            continue
        s = i
        while s > 0 and lines[s - 1].startswith(LEAD) and not lines[s - 1].startswith("//!"):
            s -= 1
        heads.append((s, i))
    out = []
    for k, (s, decl) in enumerate(heads):
        end = heads[k + 1][0] - 1 if k + 1 < len(heads) else len(lines)
        while end > decl and lines[end - 1].strip() == "":
            end -= 1
        m = re.search(r"(fn|struct|enum|trait|type|const|static|impl|mod)\s+(?:<[^>]*>\s*)?"
                      r"(?:[A-Za-z_]\w*\s+for\s+)?([A-Za-z_]\w*)", lines[decl])
        out.append({"name": m.group(2) if m else "use", "decl": lines[decl][:64],
                    "start": s + 1, "end": end})
    return out

if __name__ == "__main__":
    for it in items(sys.argv[1]):
        print(f"{it['start']:5}-{it['end']:5} {it['end']-it['start']+1:5}  "
              f"{it['name']:26} {it['decl'][:44]}")

MSTART = re.compile(r"^    (pub(\([^)]*\))?\s+)?((async|unsafe|const)\s+)*fn\s+([A-Za-z_]\w*)")

def methods(path, impl_start, impl_end):
    """Methods inside one impl block, each with its doc comment. Same rule as
    top-level items, one indent in: a method runs until the next one starts."""
    lines = open(path).read().split("\n")
    heads = []
    for i in range(impl_start, impl_end):
        m = MSTART.match(lines[i])
        if not m:
            continue
        s = i
        while s > impl_start and lines[s - 1].lstrip().startswith(("///", "//", "#[")):
            s -= 1
        heads.append((s, i, m.group(5)))
    out = []
    for k, (s, decl, name) in enumerate(heads):
        end = heads[k + 1][0] - 1 if k + 1 < len(heads) else impl_end - 1
        while end > decl and lines[end - 1].strip() == "":
            end -= 1
        out.append({"name": name, "start": s + 1, "end": end})
    return out
