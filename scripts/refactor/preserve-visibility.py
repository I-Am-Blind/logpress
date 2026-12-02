"""Give every item a child file inherited the visibility it had before the split.

Everything in these files was private to the one big module, reachable from
anywhere inside it. `pub(super)` in a child module means the same thing:
visible in the parent module and its descendants.

Touches column-0 items and the fields of column-0 structs. Never anything
inside a function or an `impl`.
"""
import glob
import re
import sys

KIND = r"(?:async\s+|unsafe\s+|const\s+)*(?:fn|struct|enum|trait|type|union)\s"
n_items = n_fields = 0
for path in sorted(glob.glob(sys.argv[1])):
    lines = open(path).read().split("\n")
    out, i = [], 0
    while i < len(lines):
        ln = lines[i]
        if re.match(r"^" + KIND, ln) and not ln.startswith("pub"):
            ln = "pub(super) " + ln
            n_items += 1
        out.append(ln)
        # a struct's own fields, one indent in, up to the closing brace
        if re.match(r"^(pub\(super\) |pub )?struct \w+.*\{\s*$", ln):
            i += 1
            while i < len(lines) and lines[i] != "}":
                f = lines[i]
                if re.match(r"^    [a-z_][a-z0-9_]*\s*:", f):
                    f = "    pub(super) " + f.lstrip()
                    n_fields += 1
                out.append(f)
                i += 1
            continue
        i += 1
    open(path, "w").write("\n".join(out))
print(f"{n_items} items and {n_fields} fields given back their pre-split visibility")
