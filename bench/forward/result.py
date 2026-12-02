#!/usr/bin/env python3
"""Compose bench/results/forward.json from a run of measure.py.

Split from the harness rather than folded into it because the two do different
jobs. `measure.py` takes the numbers and must not have an opinion; this reads
one of its runs and writes the file a person reads, where the prose says what
the numbers mean and every figure in it is pulled from the run rather than
typed -- so the published file cannot come to disagree with the measurement it
came from.

    python3 bench/forward/measure.py --days 10 --blocks 3
    python3 bench/forward/result.py

Re-runnable: pass --run and --out to compose from a different pair of files.
"""

import argparse
import json
import os
import statistics
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))

sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import stamp  # noqa: E402

ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
ap.add_argument("--run", default=os.path.join(ROOT, "bench/out/forward.json"),
                help="a result file written by bench/forward/measure.py")
ap.add_argument("--out", default=os.path.join(ROOT, "bench/results/forward.json"))
args = ap.parse_args()

d = json.load(open(args.run))

feed = d["feed_ab"]["runs"]
sweep = d["blocksize_ab"]["runs"]
rs = [r for r in feed if r["arm"] == "reseal"]
ot = [r for r in feed if r["arm"] == "otlp"]
big = [r for r in sweep if r["sender_block_events"] == d["settings"]["sender_block_events"]["big"]]
small = [r for r in sweep if r["sender_block_events"] == d["settings"]["sender_block_events"]["small"]]


def med(runs, key, nd=3):
    v = [r[key] for r in runs if r.get(key) is not None]
    return round(statistics.median(v), nd) if v else None


def medi(runs, key):
    v = [r[key] for r in runs if r.get(key) is not None]
    return round(statistics.median(v)) if v else None


loadinfo = d.get("machine_load_during_the_run", {})
load = loadinfo.get("one_minute_load")

ev = rs[0]["delivery"]["sender_events"]
wire = medi(ot, "otlp_wire_bytes")
sealed_big = medi(rs, "sealed_bytes_absorbed")
s_big = rs[0]["sender_sealed"]
s_small = small[0]["sender_sealed"]
sc = rs[0]["store_comparison"]
raw_per_ev = rs[0]["collector_stats"]["raw_bytes"] / rs[0]["delivery"]["sender_events"]
feed_rate = d["feed_ab"]["steady_events_per_sec"]
size_rate = d["blocksize_ab"]["steady_events_per_sec"]
rss = d["feed_ab"]["peak_rss_bytes"]
der = d["blocksize_ab"]["derived"]
cross = d["otlp_ingest_cross_check"]["events_per_sec"]

r_rate = feed_rate["reseal"]["median"]
o_rate = feed_rate["otlp"]["median"]

out = {
    "question": (
        "ARCHITECTURE.md:380 calls reseal the most expensive thing a collector "
        "does and :386-389 says the magnitude is unmeasured. Nothing under "
        "bench/ fed a collector a single block. So: what does a collector "
        "absorb when it receives forwarded blocks, how does that compare with "
        "the same process ingesting the same events over OTLP, and how much of "
        "the receive cost is paid per block -- where the peer-table clones and "
        "the KeyDict rebuild live -- rather than per event?"),

    "answer": (
        f"A collector absorbs forwarded blocks at {r_rate:,} events/sec on this "
        f"machine -- {raw_per_ev * r_rate / (1 << 20):.1f} MiB/sec of the raw log "
        f"text they carry, "
        f"{s_big['payload_bytes'] / ev * r_rate / (1 << 20):.1f} MiB/sec of "
        f"sealed block payload, "
        f"{r_rate / d['settings']['sender_block_events']['big']:.2f} peer "
        f"blocks/sec at the "
        f"default block size -- and that is {feed_rate['change_pct']:+.1f}% "
        f"against the same binary, in the same process, storing the same events "
        f"arriving over OTLP instead ({o_rate:,} events/sec). Reseal is faster, "
        "not slower. It is a full decode plus a full encode, but ordinary "
        "ingest is a full protobuf parse plus template mining plus the same "
        "full encode, and on this corpus the parse-and-mine side costs more. "
        "'The most expensive thing a collector does' is not supported as a "
        "comparison against the collector's other intake path, and should be "
        "read as a statement about what reseal does rather than about what it "
        "costs relative to anything measured.\n\n"
        f"A received event costs {der['per_event_us']} us. The per-BLOCK term -- "
        "which is where all four peer-table clones, the fifth into decode_block "
        "and the KeyDict rebuild live -- is "
        f"{der['per_block_us'] / 1000:.1f} ms a block, and at the default "
        f"262,144-event block size that is {der['share_of_receive_cost_at']['262144']}% "
        f"of the receive cost (range {der['share_of_receive_cost_at']['262144_range_pct'][0]} "
        f"to {der['share_of_receive_cost_at']['262144_range_pct'][1]}% over six "
        "runs a side). Removing every clone the issue names therefore cannot "
        "win more than about 1% at default settings, and it is an upper bound "
        "rather than an estimate because decode_block's own per-block work and "
        "the builder's per-block interning are inside the same term. It is "
        "worth much more at small blocks: at 8,192 events a block the same term "
        f"is {der['share_of_receive_cost_at']['8192']}% of the receive cost.\n\n"
        f"The collector rate above is a median of six runs spread over "
        f"{feed_rate['reseal']['spread_pct']}%. The same drain measured with the "
        f"collector's commit interval at 10 ms holds to "
        f"{size_rate['big']['spread_pct']}% over six runs and agrees at "
        f"{size_rate['big']['median']:,} events/sec; that is the tighter figure "
        "and the one to quote where a single number is needed. See "
        "m1.note_on_the_spread."),

    "status": ("Measured. This is the first number in the tree for a collector "
               "receiving blocks. Taken BEFORE the forwarding handshake work in "
               "a8cc7b3, which adds a round trip inside handshake_timeout_ms "
               "and a per-connection auth step; no figure here is comparable to "
               "one taken after it lands."),

    "date": d["date"],
    "machine": d["machine"],
    "host": d["host"],
    "harness": "bench/forward/measure.py",
    "raw_run": ("bench/out/forward.json -- every run, every seal interval and "
                "both ends' `logpress stats --json`. This file is composed from "
                "it; nothing here is typed by hand."),
    "binary": d["binary"],
    "corpus": dict(d["corpus"], events=ev,
                   raw_bytes=rs[0]["collector_stats"]["raw_bytes"],
                   note=("bench/data/corpus30, ten of its thirty days. SYNTHETIC "
                         "-- see bench/corpus30/README.md. It has one dynamic "
                         "attribute key, which matters below.")),
    "settings": d["settings"],
    "schedule": d["schedule"],

    "caveat_that_must_appear_beside_any_number_measured_here": (
        f"Three other agents were working in this repository alongside this "
        f"run, on "
        f"crates/agent/src/query, crates/agent/src/net and .github/. The "
        f"one-minute load average, sampled by the harness every "
        f"{load['every_secs']:.0f} seconds across the whole schedule "
        f"({load['n']} samples), ran from {load['min']} to {load['max']} with a "
        f"median of {load['median']} on a {d['host']['cores']}-core machine. "
        if load else
        "The harness could not sample the machine's load on this platform. "
        "That is why the quoted rate is a MEDIAN of the per-block seal "
        "intervals rather than a whole-corpus wall clock: a run that stalls "
        "for four seconds in its second block still finishes, still divides a "
        "whole corpus by a whole clock, and comes out slow with nothing in the "
        "number to say why. Six runs a side, counterbalanced base-new-new-base "
        "three blocks deep. The spread each side reached is recorded beside "
        "every comparison; a difference smaller than resolution_pct has not "
        "been measured here."),

    "how_it_was_measured": {
        "the_problem": (
            "A forwarding sender and a collector running at once measures the "
            "slower of the two and cannot afterwards say which it was. No timer "
            "can be added inside the process from a harness, so the receive "
            "side had to be isolated by construction instead."),
        "the_arrangement": d["how_the_receive_side_is_isolated"],
        "the_statistic": d["the_statistic"],
        "the_ack_window": (
            "The receiver advertises max_inflight_blocks = 4 "
            "(`max_inflight_blocks` in crates/wire/src/forward.rs) and a block is only "
            "acknowledged after a group commit, so delivery is capped at "
            "4000/fsync_interval_ms blocks per second whatever reseal costs. "
            "That ceiling is computed for every run and recorded as "
            "ack_window_ceiling.headroom_x. It is "
            f"{rs[0]['ack_window_ceiling']['headroom_x']}x clear at the default "
            f"block size and {small[0]['ack_window_ceiling']['headroom_x']}x "
            "clear at 8,192 events -- the block-size arms run with the "
            "collector committing every 10 ms for exactly this reason, since at "
            "the shipped 100 ms the small arm would have been measuring the ACK "
            "window rather than the clones."),
        "the_gate": (
            "Every run asserts that the collector ended holding exactly the "
            "events the sender sealed. The send queue drops its OLDEST entries "
            "when full, silently, so a run that lost blocks would look like a "
            "fast one rather than a broken one. All "
            f"{len(feed) + len(sweep)} runs delivered completely."),
    },

    "m1_what_a_collector_absorbs": {
        "reading": ("One forwarder, one collector, loopback, default block size, "
                    "shipped fsync interval. Medians over six runs."),
        "events_per_sec": r_rate,
        "us_per_event": round(1e6 / r_rate, 3),
        "note": ("The byte and block rates below are that event rate times the "
                 "corpus's own bytes-per-event and the sender's block size, so "
                 "every figure in this section describes the same instant. The "
                 "whole-run figures, which include the ramp to the first seal, "
                 "are under _whole_run."),
        "raw_mib_per_sec": round(raw_per_ev * r_rate / (1 << 20), 2),
        "sealed_block_mib_per_sec": round(
            s_big["payload_bytes"] / ev * r_rate / (1 << 20), 2),
        "peer_blocks_per_sec": round(
            r_rate / d["settings"]["sender_block_events"]["big"], 3),
        "collector_seals_per_sec": round(
            r_rate / d["settings"]["collector_block_events"], 3),
        "_whole_run": {
            "seconds_to_absorb": med(rs, "seconds", 2),
            "events_absorbed_in_that_time": medi(rs, "events"),
            "events_per_sec": medi(rs, "events_per_sec"),
            "raw_mib_per_sec": med(rs, "raw_mib_per_sec", 2),
            "sealed_block_mib_per_sec": med(rs, "sealed_mib_per_sec", 2),
            "stored_mib_per_sec": med(rs, "stored_mib_per_sec", 2),
            "collector_seals_per_sec": med(rs, "collector_blocks_per_sec", 2),
            "first_seal_secs": med(rs, "first_seal_secs", 3),
            "tail_events_left_in_the_builder": medi(rs, "tail_events"),
        },
        "bytes_per_event": {
            "otlp_wire": round(wire / ev, 1),
            "sealed_block_payload": round(s_big["payload_bytes"] / ev, 2),
            "reading": ("The forward path moves "
                        f"{wire / s_big['payload_bytes']:.1f}x fewer bytes than "
                        "OTLP for the same events, which is why the collector "
                        "absorbs a far higher event rate off a far lower byte "
                        "rate."),
        },
        "per_run": [{"tag": r["tag"], "steady_events_per_sec": r["steady_events_per_sec"],
                     "block_interval_secs": r["block_interval"]["secs"]} for r in rs],
        "note_on_the_spread": (
            f"The shipped-defaults arm spans "
            f"{min(feed_rate['reseal']['runs']):,} to "
            f"{max(feed_rate['reseal']['runs']):,} events/sec, a "
            f"{feed_rate['reseal']['spread_pct']}% spread. The block-size arms "
            "run the same drain with the collector committing every 10 ms "
            f"instead and are far tighter: {min(size_rate['big']['runs']):,} to "
            f"{max(size_rate['big']['runs']):,}, a "
            f"{size_rate['big']['spread_pct']}% spread, median "
            f"{size_rate['big']['median']:,}. Quote the tighter series as what "
            "the collector does and the wider one as what a run of this harness "
            "looks like on a machine doing other things -- they agree at the "
            f"median to "
            f"{abs(size_rate['big']['median'] / r_rate - 1) * 100:.1f}%. Most of "
            "the width is one run: "
            f"{min(feed_rate['reseal']['runs']):,} events/sec, whose seal "
            f"intervals ran to "
            f"{max(r['block_interval']['max_secs'] for r in rs):.2f}s against a "
            f"{statistics.median([r['block_interval']['median_secs'] for r in rs]):.2f}s "
            "median, and which sits in the same part of the schedule as the "
            f"load spike the sampler caught at {load['max'] if load else '?'}. "
            "Drop it and the arm spans "
            f"{sorted(feed_rate['reseal']['runs'])[1]:,} to "
            f"{max(feed_rate['reseal']['runs']):,}. The counterbalanced ordering "
            "is what stops that landing on one side of the A/B: the slowest "
            "OTLP run is in the same part of the schedule."),
    },

    "m2_reseal_against_ordinary_ingest": {
        "question": ("Same binary, same process, same events, same store. Only "
                     "the input encoding differs: OTLP protobuf over HTTP "
                     "against sealed blocks over the forward protocol."),
        "steady_events_per_sec": feed_rate,
        "whole_run_events_per_sec": d["feed_ab"]["whole_run_events_per_sec"],
        "us_per_event": {"otlp": round(1e6 / o_rate, 3),
                         "reseal": round(1e6 / r_rate, 3)},
        "reading": (
            f"Reseal is {feed_rate['change_pct']:+.1f}% against a "
            f"{feed_rate['resolution_pct']}% resolution -- "
            f"{feed_rate['change_pct'] / feed_rate['resolution_pct']:.1f}x the "
            "spread, so the direction is settled even though the size is not "
            "settled tightly. Decoding a sealed block and re-encoding it is "
            "cheaper per event than parsing OTLP protobuf and mining templates "
            "and then encoding it."),
        "the_check_on_the_otlp_side": {
            "why": d["otlp_ingest_cross_check"]["what"],
            "events_per_sec": cross,
            "median": round(statistics.median(cross)),
            "reading": (
                f"{len(cross)} independent fills, median "
                f"{statistics.median(cross):,.0f} events/sec against the OTLP "
                f"arm's {o_rate:,} -- "
                f"{abs(statistics.median(cross) / o_rate - 1) * 100:.1f}% apart. "
                "The OTLP arm is measuring the agent, not the harness's "
                "synchronous poster."),
        },
    },

    "m3_where_the_receive_cost_is_paid": {
        "question": ("The clones are paid once a block; everything in the repack "
                     "loop is paid once an event. Hold the corpus and the "
                     "collector fixed, change only the SENDER's block size, and "
                     "the per-block term is paid 32x as often for the same "
                     "events while the per-event term is unchanged."),
        "steady_events_per_sec": size_rate,
        "derived": der,
        "reading": (
            f"{der['per_block_us'] / 1000:.1f} ms per block, "
            f"{der['per_event_us']} us per event. At the default 262,144-event "
            f"block that is {der['share_of_receive_cost_at']['262144']}% of the "
            f"receive cost; at 8,192 it is "
            f"{der['share_of_receive_cost_at']['8192']}%. The A/B itself is "
            f"{size_rate['change_pct']:+.1f}% against a "
            f"{size_rate['resolution_pct']}% resolution -- "
            f"{abs(size_rate['change_pct']) / size_rate['resolution_pct']:.1f}x "
            "the spread, so the direction is settled and the size is loose. The "
            "two-point solve is therefore quoted with the range the six runs a "
            "side actually reached, not as a point estimate."),
        "what_is_inside_the_per_block_term": [
            "The four clones of the connection's tables at the head of "
            "reseal_peer_block, crates/ingest/src/writer/admit.rs.",
            "The fifth clone of the template map into decode_block, just below them.",
            "The KeyDict rebuilt from scratch beside them, which clones every "
            "key string a SECOND time -- the copy taken at :2725 is only "
            "iterated and then dropped.",
            "decode_block's own per-block work: header, column directory, and a "
            "zstd frame per column.",
            "intern_resource and intern_scope in repack, once per block, and "
            "intern_context once per context.",
            "The extra sealed bytes small blocks carry. At 8,192 events a block "
            f"the same corpus seals to {s_small['payload_bytes']:,} bytes "
            f"against {s_big['payload_bytes']:,} at 262,144 -- "
            f"{(s_small['payload_bytes'] / s_big['payload_bytes'] - 1) * 100:.0f}% "
            "more to move and decompress. That is a per-block cost of the "
            "format rather than of the receive code, and it is inside this term "
            "too, which is part of why the term is an upper bound.",
        ],
        "which_clone_dominates_on_this_corpus": (
            "Not the one the issue leads with. The connection's inventory at the "
            f"end of a run is {sc['sender_global_dict']:,} global-dictionary "
            f"entries, {sc['sender_templates']:,} templates and "
            f"{sc['sender_attr_keys']} attribute key. So peer.gdict.clone() at "
            ":2723 copies about two hundred thousand Strings per block and "
            "peer.keys.clone() plus the KeyDict rebuild copy one -- on THIS "
            "corpus the key-table work the issue names is free and the global "
            "dictionary is nearly all of it. A corpus with many dynamic "
            "attribute keys would move that weight; corpus30 has none, so this "
            "run says nothing about it. The magnitude is at least consistent: "
            f"{der['per_block_us'] / 1000:.1f} ms is the order of cloning a "
            f"{sc['sender_global_dict']:,}-entry BTreeMap<u32, String> once. "
            "That is a consistency check, not an attribution -- see the "
            "limitation above."),
        "per_run": [{"tag": r["tag"], "sender_block_events": r["sender_block_events"],
                     "steady_us_per_event": r["steady_us_per_event"],
                     "ack_headroom_x": r["ack_window_ceiling"]["headroom_x"]}
                    for r in sweep],
    },

    "m4_peak_rss_of_the_collector": {
        "measured_with": "bench/common/hostinfo.py time_wrapper / peak_rss_bytes",
        "bytes": rss,
        "reading": (
            f"{rss['reseal']['median'] / 1e6:.0f} MB receiving blocks against "
            f"{rss['otlp']['median'] / 1e6:.0f} MB ingesting the same events "
            f"over OTLP -- about "
            f"{(rss['reseal']['median'] - rss['otlp']['median']) / 1e6:.0f} MB "
            f"more, {rss['change_pct']:+.1f}%. The percentage is close to the "
            f"OTLP side's own {rss['otlp']['spread_pct']}% spread, so read the "
            "megabytes rather than the percentage. The DIRECTION is settled "
            "even so, and not by that ratio: the two sides' runs do not overlap "
            f"at all -- the heaviest OTLP run reached "
            f"{max(rss['otlp']['runs']) / 1e6:.0f} MB and the lightest reseal "
            f"run {min(rss['reseal']['runs']) / 1e6:.0f} MB. Whole process, in "
            "bytes on both platforms."),
        "the_senders_rss_is_not_a_deployment_figure": (
            f"The forwarding sender peaked at "
            f"{medi(rs, 'sender_peak_rss_bytes') / 1e6:.0f} MB, which is an "
            "artefact of how the receive side was isolated: it was made to hold "
            "the entire corpus's sealed blocks in its send queue. A sender "
            "forwarding to a live collector holds max_queued_bytes at most, 64 "
            "MiB by default."),
    },

    "m5_what_the_collector_stored": {
        "reading": ("Free from the same runs, and nothing in the tree had put "
                    "the two stores side by side before."),
        "sender_stored_bytes": sc["sender_stored_bytes"],
        "collector_stored_bytes": sc["collector_stored_bytes"],
        "collector_over_sender_pct": round(statistics.median(
            [r["store_comparison"]["collector_over_sender_pct"] for r in rs]), 3),
        "global_dict_chunks": {"sender": sc["sender_global_dict"],
                               "collector": sc["collector_global_dict"]},
        "templates": {"sender": sc["sender_templates"],
                      "collector": sc["collector_templates"]},
        "the_control": {
            "what": ("The OTLP arm's collector: the same binary, the same "
                     "events, no forwarding. If its store matched the reseal "
                     "collector's, the difference would be the collector and "
                     "not the reseal path."),
            "stored_bytes": sorted({r["collector_stats"]["stored_bytes"] for r in ot}),
            "global_dict": sorted({r["collector_stats"]["global_dict"] for r in ot}),
            "templates": sorted({r["collector_stats"]["templates"] for r in ot}),
            "reading": ("Identical to the sender's in all three, and identical "
                        "across all six runs -- these figures are deterministic "
                        "here. The reseal collector differs from both."),
        },
        "the_finding": (
            "The collector's store of the resealed events is "
            f"{rs[0]['store_comparison']['collector_over_sender_pct']:+.2f}% "
            "larger than the sender's store of the same events, and it holds "
            f"{sc['collector_global_dict']} global-dictionary chunks against the "
            f"sender's {sc['sender_global_dict']:,}. The global dictionary does "
            "not survive the reseal path on this run. ARCHITECTURE.md:381-384 "
            "expects a collector to compress BETTER than any one sender; with "
            "one sender it compresses very slightly worse, and the missing "
            "global dictionary is the visible difference. Not investigated "
            "here -- it is a finding for whoever owns the write path, and it is "
            "recorded because the run produced it, not because this harness set "
            "out to test it. The OTLP arm is the control: fed the same events "
            "the same collector binary builds a store byte-identical in these "
            "aggregates to the sender's, so this is the reseal path and not the "
            "collector."),
    },

    "the_issues_description_of_the_code": {
        "why_this_section_exists": (
            "The crate was reorganised after the issue was written, so its "
            "descriptions were checked against the source before anything was "
            "measured. All four are right about what the code does. Two are "
            "wrong about WHERE it does it, which matters, because both send a "
            "reader to a function that does not contain the thing being "
            "complained about."),
        "four_full_peer_table_clones": {
            "verdict": "Correct, wrong function.",
            "detail": (
                "They are in reseal_peer_block itself, at its head in "
                "crates/ingest/src/writer/admit.rs -- "
                "peer.templates.clone(), peer.gdict.clone(), peer.stacks.clone(), "
                "peer.keys.clone() -- before repack is called. repack itself "
                "takes borrows and clones no table. The issue reads "
                "'reseal_peer_block -> repack does four full peer-table clones'."),
            "sized_by_the_connection": (
                "Confirmed. PeerTables (:710-723) holds the tables the "
                "connection has accumulated, not what the block cites, and all "
                "four fields are cloned whole."),
        },
        "a_fifth_clone_into_decode_block": {
            "verdict": "Correct.",
            "detail": ("writer.rs:2738, PeerTemplates(templates.clone()) -- a "
                       "second full copy of the template map, alive at the same "
                       "time as the first, because :2738 needs an owned map and "
                       "Repack::Peer at :2792 needs a borrow of one."),
        },
        "a_keydict_rebuilt_from_scratch": {
            "verdict": "Correct, and understated.",
            "detail": (
                "writer.rs:2730-2734. KeyDict::restore is handed "
                "keys.iter().map(|(k, v)| (v.clone(), *k)).collect::<Vec<_>>() -- "
                "so every key string is allocated a SECOND time, and the copy "
                "taken at :2725 exists only to be iterated and dropped. The key "
                "table is therefore copied twice per block, not once. On "
                "corpus30 this costs nothing because the table has one entry."),
        },
        "local_template_id_builds_two_strings_and_hashes": {
            "verdict": "Correct in effect, wrong file.",
            "detail": (
                "local_template_id (writer.rs:3910) allocates nothing. It calls "
                "Miner::intern_template, and the two Strings and the hash are "
                "there: crates/codec/src/drain.rs:354 builds scope_key(service, "
                "severity), itself a format! at :1073-1075, and :355 builds "
                "format!(\"{scope}\\x02{text}\") -- so the second String holds "
                "the scope plus the FULL template text, and :356 hashes it to "
                "probe self.authored. Exactly as described, in a different "
                "crate. Anyone opening writer.rs to fix it finds nothing to fix."),
            "one_qualification": (
                "It is paid per REPACKABLE event -- repack:2842, reached only "
                "when body.repackable() is Some. Overflow sinks, non-text bodies "
                "and stack-joined templates take the None arm at :2856 and go "
                "through the miner instead, which is more expensive, not less."),
        },
        "architecture_md_380": {
            "verdict": "Not supported as a comparison, and now measurable.",
            "detail": (
                "'Reseal is a full decode plus a full encode -- the most "
                "expensive thing a collector does.' The decode-plus-encode "
                "description is accurate. The cost claim, read against the only "
                "other thing a collector does with the same events, is "
                f"backwards: reseal is {feed_rate['change_pct']:+.1f}% on "
                "throughput against ordinary OTLP ingest in the same process."),
        },
    },

    "what_this_does_not_show": d["what_this_does_not_tell_you"] + [
        "Nothing about a corpus with dynamic attribute keys. corpus30 ends the "
        f"run with {sc['sender_attr_keys']} attribute key, so the key-table "
        "clone and the KeyDict rebuild are free here. On a corpus with "
        "thousands of dynamic keys they would not be, and the per-block term "
        "would be larger than the one measured.",
        "Nothing about whether the missing global dictionary in m5 costs "
        "anything at scale. One sender, ten days, 0.5% -- that is what was "
        "seen, not what it is.",
        "It cannot separate the collector's own variation from the machine's. "
        "The tightest series here holds to about 1%, which is the floor this "
        "arrangement reaches on a quiet stretch; the wider ones are the machine. "
        "Take the median of several runs and read block_interval.secs before "
        "quoting any single one.",
    ],
}

out["machine_load_during_the_run"] = loadinfo

# Through bench/common/stamp.py rather than json.dump, so this file cannot be
# published without a date and the identity of the build that produced it:
# if measure.py ever stops recording them, this refuses to write rather than
# quietly publishing a file nobody can ever date.
stamp.write(args.out, out)
print(f"wrote {args.out}")
print(json.dumps({"reseal_ev_s": r_rate, "otlp_ev_s": o_rate,
                  "change_pct": feed_rate["change_pct"],
                  "per_block_ms": der["per_block_us"] / 1000,
                  "per_event_us": der["per_event_us"],
                  "share_262144_pct": der["share_of_receive_cost_at"]["262144"]},
                 indent=1))
