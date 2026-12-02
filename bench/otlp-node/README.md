# Driving logpress with the real OpenTelemetry JavaScript SDK

Everything else in `bench/` talks to the agent with a hand-rolled client. That
is right for testing the receiver and says nothing about what a real service
gets. This uses `@opentelemetry/sdk-logs` and the stock exporters, unmodified,
on real Loghub Spark lines.

```bash
cargo build --release
cd bench/otlp-node && npm install
COUNT=500000 ./run.sh          # JSON, protobuf and gRPC arms
COUNT=100000 ./sweep.sh        # batch-size / fsync sensitivity
node capture-fixture.js ../../crates/agent/tests/fixtures/otel-js-logs.json
```

## What it found

On the bench VM (Azure `Standard_E8pds_v5`: Neoverse-N1, 8 vCPU), build
`93bff88`, 2026-10-22:

| exporter | events/sec | stored | vs raw |
|---|---:|---:|---:|
| OTLP/JSON | 88,861 | 1,216,516 | 44.6x |
| OTLP/protobuf | 102,104 | 1,216,516 | 44.6x |
| OTLP/gRPC | 97,650 | 1,216,516 | 44.6x |

500,000 lines, all stored, none dropped. `stored` is every file in the agent's
data directory, and `vs raw` divides the lines' bytes by it
(`docs/BENCHMARKS.md` §0). The three transports' block payloads are
75 bytes apart: compression does not care how the record
arrived. Every figure here is
[`otlp-node-sdk.json`](../results/otlp-node-sdk.json), `arms`.

## Three things worth knowing

**The default Node exporter sends JSON.**
`@opentelemetry/exporter-logs-otlp-http` is the package every Node guide names;
`-proto` is the one you have to know to ask for. It also sends
`Transfer-Encoding: chunked` with no `Content-Length`, and does not gzip. The
receiver handles all three.

**The OTel JS SDK drops logs silently.** `BatchLogRecordProcessor` discards on a
full queue and says nothing: a run that emits faster than the exporter drains
stores `maxQueueSize` plus one batch, and the rest never leaves the Node
process, so logpress's own `dropped_records` stays 0. A ratio computed over the
lines emitted would then divide the raw bytes of all of them by the stored bytes
of a few. `run.sh` refuses to report a ratio when stored ≠ emitted.

**`capture-fixture.js` writes the unit tests' fixture.** The decoder is checked
against bytes the real SDK actually produced. A hand-written fixture would only
prove the decoder agrees with whoever wrote the fixture — the same reason
`bench/otlp-collector/` puts a real Collector in the path.
