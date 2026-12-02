# 4. Accept OTLP rather than require an SDK

**Status:** accepted
**Affects:** `logpress-otlp`

## Context

logpress ships its own SDK and wire protocol. The question was whether an
OpenTelemetry pipeline should have to adopt them to get anything.

## The measurement

`bench/results/sdk-wire-value.json` held the storage engine constant and varied
only the wire format. The SDK was worth **1.02x** on stored bytes.

The compression is the engine's, not the SDK's. So the SDK earns almost nothing
that OTLP could not also get, and requiring it would cost adoption for a
rounding error.

## Decision

Accept OTLP directly. An existing OpenTelemetry pipeline points at logpress
unchanged and gets the same storage.

`logpress-otlp` is the crate that makes this true: it turns an OTLP request into
the codec's event model and back, for logs, spans and metrics alike, producing
one `Export` so there is one storage path rather than three.

## What the SDK still buys

The template fast path, when the producer is already sending one.

OTel .NET sets `LogRecord.Body` to the `{OriginalFormat}` message template and
ships the arguments as named attributes — with `IncludeFormattedMessage`
**false by default**, so the rendered string is not transmitted at all. Where
that is present the record already *is* `(template, arguments)` and can take the
same fast path the SDK uses, with no SDK and no application change.

The rule is deliberately narrow: **the `{OriginalFormat}` attribute must be
present.** Inferring a template from a body that merely contains `{...}` is
unsafe, and quietly so. A real log line reading `config {timeout} invalid`
alongside an attribute named `timeout` would be stored as a template and render
back as `config 30 invalid` — a corrupted log that decodes without complaint.
Only the producer knows it meant a template, and `{OriginalFormat}` is it saying
so.

## A cost worth naming

`severity_text` is **5.5% of stored bytes**. Both of logpress's own producers
write `""` deliberately and let the reader re-derive the name from the number.

OTLP carries the text explicitly, and vendors put arbitrary strings in it. So it
is stored only when it is *not* what the number would have derived — which keeps
the 5.5% for the common case and stays lossless for the rest.
