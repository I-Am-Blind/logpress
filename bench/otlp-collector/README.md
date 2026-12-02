# Verifying OTLP ingest against a stock Collector

Testing the receiver against our own encoder would prove only that prost agrees
with itself — the mistake the SDK/agent version drift already taught this repo
once. So this fixture puts a **real, unmodified** OpenTelemetry Collector in the
path and checks what comes out the other end.

```
send.py --(OTLP/HTTP)--> collector --(otlphttp, gzip)--> logpress --> query
```

Nothing in `collector.yaml` is special. It is the ordinary `otlphttp` exporter
with the endpoint changed, which is the entire pitch: an existing OTLP pipeline
points at logpress and keeps working. In particular **`compression` is left
unset**, so the Collector applies its default gzip — a receiver that does not
handle it fails against a stock deployment, and this is what proves that does
not happen.

```bash
cargo build --release
cp bench/otlp-collector/.env.example bench/otlp-collector/.env   # optional
./bench/otlp-collector/verify.sh
```

Result on 2026-08-20, `otel/opentelemetry-collector-contrib:0.139.0`:

```
collector accepted: HTTP 200
logpress received: 500 of 500
{"events":500,"blocks":1,"raw_bytes":47394,"stored_bytes":624,"ratio":75.952,
 "templates":1,"attr_keys":1,"dropped_records":0}
```

`attr_keys` is 1, not 2, and that is correct: `http.route` is an OpenTelemetry
semantic-convention name, so `semconv::key_id` resolves it to a position in a
table both ends compile in and it is never shipped. Only `app.order_id` is
minted.

The image is pinned by tag in `.env.example` rather than by digest, unlike
`bench/signoz-selfhost`. That is a weaker pin and is deliberate here: this
fixture asserts "works against a current stock Collector", which a frozen digest
would stop testing over time.
