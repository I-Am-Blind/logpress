# logpress-codec

Log template mining and lossless columnar compression, as a library. This is the
storage half of [logpress](https://github.com/logpress/logpress); the agent that
speaks OTLP and owns the files on disk is
[`logpress-agent`](https://crates.io/crates/logpress-agent).

Most log lines are the same sentence with different values in it. The codec
finds that sentence, stores it once, and keeps the values as typed columns
instead of text. Every line comes back byte for byte.

- `drain::Miner` turns a stream of lines into templates and their parameters.
- `block` encodes a batch of events into one self-describing compressed block,
  and decodes it back.

The crate is pure computation: no I/O, no async, no clock. The on-disk format is
normative and versioned. See
[`SPEC.md`](https://github.com/logpress/logpress/blob/main/SPEC.md).

The design, the measurements behind it, and the wire protocol are in the
[project README](https://github.com/logpress/logpress#readme) and
[`docs/`](https://github.com/logpress/logpress/tree/main/docs).

AGPL-3.0-only. See `LICENSE` and `NOTICE` at the repository root.
