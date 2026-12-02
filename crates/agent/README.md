# logpress-agent

The [logpress](https://github.com/logpress/logpress) agent: OTLP ingest, storage
and query in a single binary. The compression itself lives in
[`logpress-codec`](https://crates.io/crates/logpress-codec).

```bash
cargo install logpress-agent    # the crate is logpress-agent; the binary is `logpress`
```

```bash
logpress run                                  # ingest and store
logpress query --since 1h --contains "error"  # read it back
logpress stats                                # what is in the store
```

Point an existing OpenTelemetry pipeline at it and your application does not
change:

```toml
# logpress.toml
[server]
otlp_listen      = "tcp:0.0.0.0:4318"   # OTLP/HTTP — protobuf or JSON, gzip fine
otlp_grpc_listen = "tcp:0.0.0.0:4317"   # OTLP/gRPC
```

Read [`SECURITY.md`](https://github.com/logpress/logpress/blob/main/SECURITY.md)
before binding a network address: nothing on the ingest path authenticates.

The full documentation is in the
[project README](https://github.com/logpress/logpress#readme) and
[`docs/`](https://github.com/logpress/logpress/tree/main/docs).

AGPL-3.0-only. See `LICENSE` and `NOTICE` at the repository root.
