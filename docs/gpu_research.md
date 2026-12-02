The short answer: columnar, fixed-width, dictionary-encoded, struct-of-arrays, so that every query decomposes into "each thread reads element i of a flat array, evaluates a branchless predicate, writes a bit." That's the whole trick — everything below is making that possible for messy log data. This is essentially what HeavyDB (ex-MapD), NVIDIA RAPIDS/cuDF, and Arrow-on-GPU do, so you're rediscovering a proven design.

The core layout principles

1. Struct-of-Arrays, never Array-of-Structs. A log record as a struct scattered in memory is GPU poison — thread i reading records[i].status produces strided, uncoalesced access. Instead, every field is its own contiguous array:

timestamps:   [t0, t1, t2, ...]        // u64, 8B each
status_codes: [s0, s1, s2, ...]        // u16
latencies_us: [l0, l1, l2, ...]        // u32
service_ids:  [d0, d1, d2, ...]        // u16 dictionary codes

Now warp threads 0–31 read 32 adjacent elements → one coalesced memory transaction. This single decision is worth more than everything else combined. A query touching 3 of 40 columns reads only those 3 arrays — the other 37 never leave disk.

2. Everything fixed-width; strings become integers. GPU kernels want no pointer chasing and no per-element branching on length. So:

Low-cardinality strings (service, env, level, method, route) → dictionary encoding: a global (or per-block) table mapping string→u16/u32, and the column stores only codes. service = "checkout" becomes code == 17, a one-cycle integer compare per thread. This is why log data is such a good fit — it's mostly repeated enums.
Timestamps → u64 nanos, then delta or delta-of-delta encoded + frame-of-reference + bit-packed (logs are near-sorted by time, so deltas fit in ~10–20 bits).
High-cardinality strings (message bodies, trace IDs) → offsets array + one giant contiguous bytes blob (Arrow's variable-length layout), plus precomputed fingerprints so most queries never touch the blob (see §4).

3. Fixed-size blocks with per-block metadata (zone maps). Chunk each column into blocks of, say, 2^20 rows. Per block, store a tiny header: min/max timestamp, min/max of numeric columns, a bitset of which dictionary codes appear, maybe a bloom filter over token hashes. At query time the CPU (or a trivial pre-kernel) scans headers and skips blocks that can't match — status >= 500 skips every block whose max status is 404. This is how "scan a month" becomes "scan the 2% of blocks that could contain errors." Blocks are also your unit of GPU transfer, compression, and kernel launch — sized so a block's working set fits in L2/shared memory nicely.

4. Handle free-text without free-text. The killer for GPUs is message CONTAINS "connection refused". Three-tier trick:

Extract structure at ingest (status, route, error class) so most "text" queries become integer predicates.
Store a template/pattern ID per message (logs are ~99% repeated templates with variable slots — this is what Drain-style parsers extract). "connection refused" lives in template #4812, so the query becomes template_id == 4812 — an integer compare again.
For true substring search, store per-row n-gram bloom fingerprints (a u64 or two per row): hash the query's trigrams, AND against the fingerprint, and only rows that pass do actual byte comparison against the blob. The fast path is bitwise ops at full memory bandwidth; the slow path touches a tiny surviving fraction.

5. Compression must be GPU-decodable at bandwidth. Skip zstd/gzip for the hot format — they decompress serially-ish and become the bottleneck. Use lightweight nested encodings: dictionary + RLE + frame-of-reference + bit-packing (nvCOMP calls this "Cascaded"). These decode in registers, per-thread, essentially free — and often you don't decompress at all: you can compare against encoded values (rewrite the predicate constant into dictionary/FOR space) and only decode the rows that survive. You still get 5–15x compression on typical telemetry, and the compression helps speed because PCIe/disk bandwidth is your real limit.

6. Alignment and layout hygiene. Align every array to 128 bytes; pad block row-counts to multiples of the warp size (32) so kernels have no tail branches; nulls as a separate validity bitmask (1 bit/row, Arrow-style), not sentinels. If you follow Arrow's spec you get all of this for free plus zero-copy interop with cuDF.

What the query kernel then looks like

Nearly every log query becomes the same 3-stage pipeline, and each stage is an embarrassingly-parallel classic:

cuda
// Stage 1: predicate → bitmask. One thread per row, branchless.
__global__ void eval(const u16* status, const u16* svc, const u64* ts,
                     u64* bitmask, int n) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) {
        bool hit = (status[i] >= 500) & (svc[i] == 17)
                 & (ts[i] >= t_lo) & (ts[i] < t_hi);
        // ballot: each warp writes one u32 of the mask, coalesced
        u32 m = __ballot_sync(0xffffffff, hit);
        if ((threadIdx.x & 31) == 0) ((u32*)bitmask)[i >> 5] = m;
    }
}
Stage 2 — count/aggregate: popcount over the bitmask, or masked reduction (sum/min/max/histogram) using warp shuffles + shared-memory atomics. Group-by low-cardinality dict codes = histogram into shared memory. This is your "errors by service over 30 days" bar chart.
Stage 3 — materialize matching rows: prefix-sum (scan) over the bitmask → stream compaction → gather the surviving row indices' values from the other columns (late materialization — only now do you touch wide columns like the message blob).

Bitmask → popcount → prefix-sum → gather covers filters, counts, top-N, group-bys, and time-histograms. That's ~95% of the query patterns from my previous answer, all as textbook GPU primitives (Thrust/CUB give you scan and compaction off the shelf).

The numbers that make it "absurdly fast"

A single modern GPU has 1–3 TB/s of HBM bandwidth. A month of logs at 5 TB raw ≈ 300–500 GB in this encoded format after zone-map pruning drops what's actually scanned to maybe 30–80 GB → tens of milliseconds of pure scan time once data is in GPU memory. The real engineering problem shifts entirely to feeding the GPU: PCIe 5.0 is ~64 GB/s, NVMe arrays ~10–50 GB/s. Hence the last piece of the design: GPUDirect Storage (DMA from NVMe straight to HBM, skipping the CPU), decompression on the GPU so you move compressed bytes over the narrow links, and keeping the hot recent blocks resident in GPU memory permanently. When you hear HeavyDB demo billions of rows filtered in milliseconds, this layout + resident data is exactly why.

One honest caveat: this buys you spectacular scan/aggregate speed, which is the right trade for observability (append-only, scan-heavy, point-lookups rare). It does not make you a database — joins, updates, exactly-once ingest, and multi-tenancy are where the other 90% of the engineering goes. If you want to explore rather than build from scratch: Arrow + cuDF gives you the format and kernels for free, and reading HeavyDB's open-source storage layer is the best "annotated version" of this whole answer in real code.
