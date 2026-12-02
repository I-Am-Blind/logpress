# Request path fingerprints: the measurement

The question, asked before anything was built on top of it:

> Every request emits a sequence of log lines, and every line has a mined
> template id. Canonicalise that sequence and you have a name for the code path
> the request took. **Does real traffic concentrate on a few such paths?**

If it does not — if a fingerprint names a request rather than a path — then a
baseline engine, a detector and a noise-control layer built on top of it are a
novelty alarm. The brief that commissioned this work cites two findings against
novelty alarms, neither of them verified here: a study attributing 84.2% of
"new" log sequences to a single added logging statement, and a 312-response
practitioner survey in which 48.2% were dissatisfied with the anomaly detection
they already had.

So this harness measures the distribution first and asks about the feature
second.

## What it does

`crates/detect/examples/path-fingerprints.rs`:

1. Reads a raw log corpus and mines it with **this store's own miner**
   (`logpress_codec::drain`), so the template ids are the ids ingest would
   assign. Two passes: a shape has to recur before Drain gives it a template, so
   a single pass reports the head of a corpus as unminable and its early
   requests as all-unique. The second pass reads the settled miner, which is
   what `Miner::parse_again` does on the real ingest path.
2. Groups lines into requests by **the corpus's own request id** — an HDFS block
   id, an OpenStack `req-` id, a YARN application id, a trace id. None of these
   is a guess: they are what the systems themselves group their work by.
3. Fingerprints each request six ways (the ladder in
   `crates/detect/src/fingerprint.rs`) and publishes the distribution of each.
4. Fills a `Registry` at one-minute, one-hour and one-day grain, writes its rows
   into SQLite, `VACUUM`s and stats the file — the same method
   `bench/results/alert-rollups.json` used, because a row count is not a size.
5. Times the first-occurrence query against that stored table.

## Running it

```sh
cargo build --release --example path-fingerprints
./target/release/examples/path-fingerprints \
    --input bench/data/HDFS.log --format hdfs \
    --out bench/out/path-fingerprints/hdfs.json
```

`--input` takes a file or a directory; a directory is read in name order, which
for a corpus written a day to a file is time order. `--format` is one of `hdfs`,
`openstack`, `hadoop`, `corpus30`. `--limit N` stops after N records, for a
smoke test.

Write the per-corpus outputs into `bench/out/path-fingerprints/`, which is
gitignored; `report.py` merges them into the one tracked file,
`bench/results/path-fingerprints.json`.

## What it found

On 11.17M lines of real production HDFS logs — 580,406 requests, grouped by the
block id the lines carry:

| canonicalisation | distinct paths | top ten cover | requests on a path of their own |
|---|---|---|---|
| sequence (naive) | 17,178 | 54.8% | 1.73% |
| runs | 7,523 | 59.3% | 0.71% |
| cycles | 7,057 | 62.0% | 0.66% |
| regions, fine emitter | 6,650 | 52.3% | 0.58% |
| regions, coarse emitter | **968** | **85.6%** | **0.07%** |
| set (the floor) | 134 | 98.2% | 0.01% |

Traffic concentrates, and it concentrates before the canonicalisation as well as
after it. The naive hash — the one the brief expected to give a fresh
fingerprint for nearly every request — already puts more than half of a
production Hadoop cluster's traffic on ten paths.

The synthetic control says the opposite, loudly: 1,470,059 requests give
1,128,655 distinct fingerprints, the ten busiest cover 1.17%, and 72.7% of
requests are alone on their path. That is what "this does not work" looks like,
and it is what this deliverable would have reported had it been measured only
where the brief said to measure it.

## The emitter, and why every number is reported twice

`Canon::Regions` refuses to order two lines written by different emitters,
because nothing orders them: two processes' clocks were never synchronised, so
their arrival order is a race and not a path. That needs an emitter identity per
line. In this store it is `(service.name, host.name)`, which every event carries
as its resource — but **no raw log corpus carries it**, so the harness measures
two proxies and presents neither as the answer:

* **fine** — the narrowest thing the line names: the thread, the process, the
  service instance.
* **coarse** — the widest: the logger, the component, the daemon.

The right granularity is between them, and the gap between the two is large. It
is the single biggest lever on every number here, which is itself a finding.

## What these corpora can and cannot say

`bench/data/HDFS.log` is 1.6 GB of real production Hadoop logs, and its 580,406
block sessions are real requests with real concurrency — three datanodes writing
replicas at once. It is the corpus this deliverable rests on.

`bench/data/corpus30` is **synthetic**, and cannot answer this question at all.
Its generator draws each line of a session independently from a per-service Zipf
distribution (`bench/corpus30/gen_corpus30.py`, `Corpus.session`), so a session
has no code path in it: the "path" is an i.i.d. sample. Measuring fingerprint
concentration there measures the generator's `random.choice`. It is included as
a **negative control** — the shape "no structure" makes on this metric — and for
no other purpose. Any concentration number from it is meaningless and any
absence of concentration in it says nothing about production.
