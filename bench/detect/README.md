# The detectors: the measurement

Two deliverables measure themselves here. The four counter-and-scan detectors
are below; the three **declared** classes are in
[Declared anomalies](#declared-anomalies) at the end, with their own harness
and their own results file.

Two questions, and they need two different corpora.

> 1. Do four detectors built on counters that already exist produce a list a
>    person will read, rather than a pager?
> 2. `bench/results/findings.json` left the confidence field open — "a finding
>    from a provisional band is weaker evidence than one from an established
>    band, and `Evidence::Rate` has no field for that, so today both rank the
>    same. Close it in deliverable 24, **with a measurement**." Does closing it
>    change anything?

The answer to the second is the interesting one, and it is close to "no". That
is written up in `bench/results/detect.json` rather than quietly dropped.

## Two harnesses

**`crates/detect/examples/detect.rs`** runs the detectors over
`bench/data/BGL.log` — 4.75M lines, 30.7 weeks, a real supercomputer's RAS log.
It imports `logpress_detect::rules`, so the detectors under test
are the shipped ones and not a copy. That is why `detect.rs` holds no store, no
clock and no printing: those live in `crates/detect/src/cmd.rs`.

**`bench/detect/store.py`** runs the shipped `logpress detect` against
`bench/data/baseline-store`, a real 441 MB store, and reads the counters out of
`--explain`. This is the only place the claim that matters can be checked: the
two detectors meant to run on a timer read `meta.db` and open no day file.

```sh
cargo build --release
cargo build --release --example detect

./target/release/examples/detect --log bench/data/BGL.log \
    --label bgl --out bench/out/detect/bgl.json     # ~9 s
python3 bench/detect/store.py                       # ~5 s
python3 bench/detect/report.py                      # writes bench/results/detect.json
```

`bench/data/baseline-store` is built by `python3 bench/baseline/load.py`, which
takes about ninety seconds. `--limit N` on the example keeps the first N minutes
of every service, for a smoke test.

## Why BGL

Warm-up is counted in visits to an hour-of-week bucket and a visit is a week, so
a corpus has to span months for the question to have an answer at all.

* `bench/data/HDFS.log` spans 38.7 hours and revisits no hour-of-week bucket, so
  warm-up on it is not long, it is undefined.
* `bench/data/corpus30` claims 30 days and its daily shape is a stationary
  sinusoid; `bench/results/baseline.json` measured it warming in two visits
  where BGL takes eight.
* BGL is 30.7 weeks of real timestamps, and it is the only thing here that can
  answer this.

**BGL is not a web service and no number here is a claim about one.** 91.1% of
its minutes are empty, its fourteen subsystems are not fourteen microservices,
and its alert labels are hardware faults. A busy HTTP service sits somewhere
between BGL and corpus30 and nothing in this tree says where.

## The labels, and the circularity in using them

BGL's first field is the corpus's own alert category — `-` for a line it did not
flag, and one of 41 categories otherwise. 348,460 of 4,747,963 lines are
labelled. That is a ground truth of a sort, and using it naively is circular: an
alert line is a log line, so a volume spike made of alert lines correlates with
an alert by construction.

So the measurement runs twice. The second arm **deletes every labelled line from
the counts the detector sees**, which means a card there was produced entirely
by the unlabelled traffic around the fault.

The control is not "what share of all busy minutes are labelled" — cards appear
in busy hours and busy hours are where the faults are, so that bar is too low.
It is: of the busy minutes inside the very hours that produced a card, what
share is labelled. Beating that means the ranking picked the right minute
*within* the hour, which is the only thing it can take credit for.

## What is deliberately not measured here

* **Path novelty on corpus30.** `bench/results/path-fingerprints.json` calls
  that corpus a negative control: its generator draws every line of a session
  independently, so a session has no code path in it. The report carries the
  number anyway — the shipped detector reads a top-ten share of 1.7% where the
  harness read 1.79% — as a check that the two compute the same fingerprint, and
  says plainly that it is not a result.
* **Path novelty on BGL.** BGL carries no trace or request id, so it has no
  requests. The numbers for that class are in
  `bench/results/path-fingerprints.json`, on three real corpora.
* **Resource drift, anywhere.** No corpus in this tree carries real resource
  metrics over enough time to warm a baseline: the longest is six hours and a
  bucket is visited once a week. The class is built and gated end to end by
  `crates/agent/tests/detect.rs`, and it has no number. That is the honest state
  of it rather than an omission.

## Declared anomalies

`docs/ANOMALY-ATTRIBUTES.md` is a normative contract for an application to
declare what mattered — an invariant, a checkpoint, a value with no fixed
threshold — and the shipped `@logpress/otel` writes it today. The read side is
three more detectors on the same block scan `--paths` and `--metrics` already
pay for.

```sh
cargo build --release
python3 bench/detect/declared.py           # ~1 min; --skip-load reuses the store
python3 bench/detect/declared_report.py    # writes bench/results/declared-anomalies.json
```

**Two arms, and only one of them is about a real store.**

`bench/data/baseline-store` is the cost arm. It is real, it is 441 MB, and it
declares *nothing*, which is the point: it measures what every row pays to be
looked at and found not to be a declared record, and it measures the claim the
flag rests on — that a second detector on a scan somebody else is already
paying for costs nothing. The arms run round-robin rather than one at a time,
because this machine's throughput wanders by more than the difference being
measured; an earlier run of the file read `--metrics` at 2810 ms and
`--metrics --declared` at 1009, which is not a saving, it is another process.

`bench/data/declared-store` is written by `declared.py` itself, because no
corpus in this tree carries `logpress.anomaly.*` records. **Nothing that arm
reports is a fact about any application.** A corpus whose faults were planted by
the same file that measures them cannot say anything about precision, and the
file does not try to. It answers two things a synthetic corpus can answer
honestly:

* the three classes survive a real OTLP ingest and a real block read-back at
  scale — every record is written the way the SDK writes one, `{OriginalFormat}`
  and all, so the ingest path under test is the template fast path a real
  producer takes;
* a declared value warms up on the same eight-visit schedule
  `bench/results/baseline.json` measured for a row counter, and the card says
  `Provisional` until it does.

It carries a control: the same hour of the week, one week before the planted
fault, with the same volume of declared records and nothing wrong with them. A
detector that reports the corpus rather than the fault fails there.
