#!/usr/bin/env python3
"""Turn the raw output of OpenObserve's k8s_gen.py into a corpus both stores can
be given identically.

Their generator is used unmodified. It stamps `_timestamp` with the wall clock
at the moment each record is produced, which is right for their live dual-write
setup and useless for ours: we replay one file into two stores at different
times, and six parallel generators interleave, so the timestamps arrive
non-monotonic and clustered into the few minutes generation took.

So exactly one field is rewritten -- `_timestamp`, to the same synthetic
1_700_000_000_000_000_000 ns base plus 1 ms per record that logpress's file
ingest assigns and that bench/signoz-baseline already used. Nothing else in the
record is touched. After this the JSONL is byte-identical for both stores, a
re-run produces the same bytes, and 146 million records spread over about 41
hourly partitions instead of piling into one.

The rewrite is a string splice rather than a JSON round-trip, because
json.loads + json.dumps on 146 million records costs half an hour and this
costs two minutes. The splice is guarded: a line that does not start with
exactly the expected prefix falls back to the parse, and a line that will not
parse at all is dropped and counted. `head -c` tears the last line of each
part, so there are always a few of those.

    python3 k8s_prepare.py [--delete-parts] out.jsonl part-*.jsonl
"""
import json
import os
import sys

TS_BASE_MICROS = 1_700_000_000_000_000
TS_STEP_MICROS = 1_000
PREFIX = '{"_timestamp": '


def main():
    argv = sys.argv[1:]
    delete_parts = "--delete-parts" in argv
    argv = [x for x in argv if x != "--delete-parts"]
    if len(argv) < 2:
        sys.exit(__doc__)
    out_path, parts = argv[0], argv[1:]

    n = raw = spliced = parsed = dropped = 0
    with open(out_path, "w", buffering=1 << 22) as out:
        for part in parts:
            with open(part, encoding="utf-8", errors="replace",
                      buffering=1 << 22) as f:
                for line in f:
                    line = line.rstrip("\n")
                    if not line:
                        continue
                    ts = TS_BASE_MICROS + (n + 1) * TS_STEP_MICROS
                    # Guard the splice at both ends. The value between the
                    # prefix and the first comma has to be the integer we think
                    # it is, or we are editing the wrong field -- and the line
                    # has to close, or it is one of the records `head -c` tore
                    # in half. The tear lands at the end, so `_timestamp` at
                    # the front survives intact and a front-only check would
                    # splice a broken record straight into the corpus. That is
                    # not hypothetical: it is what the first version did, found
                    # by feeding this a deliberately torn line.
                    comma = -1
                    if line.startswith(PREFIX) and line.endswith("}"):
                        comma = line.find(",", len(PREFIX))
                        if comma > 0 and not line[len(PREFIX):comma].isdigit():
                            comma = -1
                    if comma > 0:
                        s = "%s%d%s" % (PREFIX, ts, line[comma:])
                        spliced += 1
                    else:
                        s = _reparse(line, ts)
                        if s is None:
                            dropped += 1
                            continue
                        parsed += 1
                    n += 1
                    raw += len(s.encode()) + 1
                    out.write(s)
                    out.write("\n")
            if delete_parts:
                os.unlink(part)
    print(json.dumps({"records": n, "raw_bytes": raw, "out": out_path,
                      "spliced": spliced, "reparsed": parsed,
                      "dropped_unparseable": dropped}))


def _reparse(line, ts):
    try:
        rec = json.loads(line)
    except json.JSONDecodeError:
        return None
    rec["_timestamp"] = ts
    return json.dumps(rec)


if __name__ == "__main__":
    main()
