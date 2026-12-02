#!/usr/bin/env python3
"""Byte-identity oracle for ingest.

Hashes every block payload in order, which is exactly the codec's output;
this can see a single-byte change. Day files are visited in stamp order and
blocks within them by id, so the digest depends only on what was encoded.
"""

import glob
import hashlib
import json
import os
import sqlite3
import sys


def digest(data_dir):
    h = hashlib.sha256()
    blocks = 0
    payload_bytes = 0

    for day in sorted(glob.glob(os.path.join(data_dir, "logs-*.db"))):
        con = sqlite3.connect(f"file:{day}?mode=ro", uri=True)
        try:
            for (payload,) in con.execute("SELECT payload FROM blocks ORDER BY id"):
                h.update(payload)
                blocks += 1
                payload_bytes += len(payload)
        finally:
            con.close()

    meta = sqlite3.connect(f"file:{os.path.join(data_dir, 'meta.db')}?mode=ro", uri=True)
    try:
        def count(table):
            try:
                return meta.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
            except sqlite3.OperationalError:
                return None
        def scalar(sql):
            try:
                return meta.execute(sql).fetchone()[0]
            except sqlite3.OperationalError:
                return None

        counts = {
            "templates": count("templates"),
            # Every byte of template text in the store; a template count alone
            # does not size this.
            "template_text_bytes": scalar("SELECT sum(length(text)) FROM templates"),
            "attr_keys": count("attr_keys"),
            "global_dict_chunks": count("global_dict"),
        }
    finally:
        meta.close()

    return {
        "payload_sha256": h.hexdigest(),
        "blocks": blocks,
        "payload_bytes": payload_bytes,
        "store_bytes": sum(
            os.path.getsize(os.path.join(r, f))
            for r, _, fs in os.walk(data_dir) for f in fs
        ),
        **counts,
    }


if __name__ == "__main__":
    print(json.dumps(digest(sys.argv[1]), indent=1))
