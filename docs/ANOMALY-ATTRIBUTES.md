# Declared anomalies: the reserved attribute contract

This is the contract between a producer that declares an anomaly and anything
that detects one. It is normative: a detector is built against this document,
not against any one SDK.

A declared anomaly is an ordinary OTLP log record. It has a string body, a
severity number, and attributes. There is no new signal, no new endpoint and no
new field. Any OTLP collector accepts these records and any backend that does
not know the keys shows them as attributes, which is the point — the convention
ships before the tooling does, so records written today are readable by a
detector written later.

The producer today is `@logpress/otel`, whose `log.expect_`, `log.checkpoint`
and `log.baseline` emit exactly what follows. The v2 native SDK emits the same
records over the native protocol. Nothing about this contract is specific to
either.

## Why declare anything

Mining finds patterns in text nobody labelled. It is good at "this line is new"
and bad at "this number is wrong", because it has to guess what mattered. A
declared anomaly is the application saying what mattered, so detection is a
comparison rather than an inference:

- an **invariant** is a fact the code asserts about itself, so a violation is a
  fact rather than a guess;
- a **checkpoint** is a named point on a request's path, so "how far did it
  get?" is a count rather than a reading exercise;
- a **baseline** is a value with no fixed threshold, to be compared against its
  own history.

## The keys

| key | type | on | meaning |
|---|---|---|---|
| `logpress.anomaly.class` | string | every declared record | `invariant`, `checkpoint`, or `baseline`. Its presence is what makes a record a declared anomaly. |
| `logpress.anomaly.name` | string | every declared record | The declared name. Stable across occurrences: this is what history is keyed on. |
| `logpress.anomaly.held` | bool | `invariant` only | Whether the invariant held on this occurrence. |
| `logpress.anomaly.value` | int or double | `baseline` only | The observed value. |

The `logpress.anomaly.` prefix is reserved. A producer must not put anything
else under it, and a detector must ignore keys under it that it does not know,
so that adding one later is not a breaking change.

Any other attributes on the record are the caller's own context and carry no
special meaning. A producer must not let a caller overwrite a reserved key.

## The records

Bodies are rendered from a message template, and the template travels with the
record in the `{OriginalFormat}` attribute so logpress stores it once rather
than once per occurrence. A detector should key on the attributes, never on the
body text.

**invariant** — one record per occurrence, whether or not it held.

```
severity   9 (INFO) when held, 17 (ERROR) when violated
body       "invariant <name> held"  |  "invariant <name> violated"
template   "invariant {logpress.anomaly.name} held"
           "invariant {logpress.anomaly.name} violated"
attributes logpress.anomaly.class = "invariant"
           logpress.anomaly.name  = <name>
           logpress.anomaly.held  = true | false
```

Both outcomes are recorded on purpose. A violation count without an occurrence
count is not a rate, and cannot be compared with last week's.

**checkpoint**

```
severity   9 (INFO)
body       "checkpoint <name>"
template   "checkpoint {logpress.anomaly.name}"
attributes logpress.anomaly.class = "checkpoint"
           logpress.anomaly.name  = <name>
```

**baseline**

```
severity   9 (INFO)
body       "baseline <name> <value>"
template   "baseline {logpress.anomaly.name} {logpress.anomaly.value}"
attributes logpress.anomaly.class = "baseline"
           logpress.anomaly.name  = <name>
           logpress.anomaly.value = <number>
```

The value is a typed attribute, not a number inside a sentence. A detector reads
the column; it never parses the body.

## Correlation

These records carry `trace_id` and `span_id` like any other log record, set from
whatever span was active when they were written. That is what makes a checkpoint
sequence reconstructible: the checkpoints of one request are the records sharing
its trace id, in timestamp order, and a request that stopped early is one whose
trace is missing a checkpoint that its peers have.

## What a detector can rely on

- Every declared record has `logpress.anomaly.class` and
  `logpress.anomaly.name`, both non-empty strings.
- `logpress.anomaly.held` is present on exactly the `invariant` records.
- `logpress.anomaly.value` is present on exactly the `baseline` records, and is
  numeric — an int when the producer's value was an integer, a double otherwise.
- Names are chosen by the application and are stable across occurrences. They
  are not validated, not registered anywhere in advance, and a producer may
  start emitting a new one at any time.
- Records arrive at the same volume as the code path that writes them. Nothing
  is sampled away, so occurrence counts are true counts rather than estimates.

## What it must not rely on

- Body text. It is for a human reading a log; the attributes are the data.
- Severity. Today an invariant's severity follows `held`; a detector that reads
  `held` does not need severity, and one that reads severity instead would break
  if the mapping ever changed.
- Attribute order, or the absence of other attributes.
- `{OriginalFormat}` being present. It is a storage optimisation, and a producer
  that omits it is still conformant.

## Where this is enforced

`sdk/node/otel/test/wire.test.mjs` asserts every key, type and severity above
against records decoded by an independent OTLP reader, and
`sdk/node/otel/test/package.test.mjs` fails if a key this document names stops
being documented here.
