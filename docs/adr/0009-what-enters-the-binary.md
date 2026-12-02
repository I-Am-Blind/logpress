# 9. What enters the shipped binary, and what each one costs

**Status:** accepted, 2026-09-23
**Affects:** every crate

## Context

This is an AGPL binary that a user runs beside their application, so two
questions get asked of every dependency: what does it cost in bytes, and would
owning the code instead be better. The answers are not consistent — base64 is
hand-rolled here and a protobuf decoder is not — and the inconsistency is
deliberate. This records the rule and the measurements behind each call.

## The rule

**Hand-roll what is small and boring. Depend for what is small and dangerous.**

base64 is twenty lines and a mistake in it is a wrong string. A protobuf
decoder is thousands of lines over attacker-supplied input and a mistake in it
is a parse bug with a CVE number. HMAC-SHA256 verifying an attacker-supplied
proof is the same shape as the second: a subtle mistake is a silent
authentication bypass rather than an error, and it would be ours to own.

## The measurements

All from `bench/results/otlp-binary-cost.json` and the binary-size harness,
stripped-binary deltas unless stated.

| dependency | cost | verdict |
| --- | --- | --- |
| `httparse` + `flate2` | 52,144 bytes | carried; HTTP/1.1 parsing is where hand-rolling earns CVEs |
| `prost` + the generated OTLP message set | +42,736 on top of that | carried; 0.6% of the binary is not worth owning a protobuf parser |
| `tonic` (OTLP/gRPC) | +328,512 bytes | carried; 3.5x the whole HTTP path for a byte-identical payload |
| `sha2` + `getrandom` | +36,080 bytes (+0.334%) | carried |
| `hmac` | +128 bytes of `__text` | carried |
| `toml` 0.9 or later rather than 0.8 | −104,032 bytes | taken; 0.8 routes parsing through a format-preserving document model nothing here needs |
| `zstd` without `legacy` | −155,280 bytes | taken; those decoders read 2015-2016 frame formats logpress never writes |

`tonic` is the interesting one. It costs more than everything else together
and buys nothing a payload can see. It is carried because
`@opentelemetry/exporter-logs-otlp-grpc` is a stock exporter and gRPC is the
OTel Collector's default receiver protocol: a receiver without it is one an
existing pipeline may simply be unable to reach. A megabyte of binary is not a
real constraint; being unreachable is.

## Two ways to measure this wrong, both of which happened

**Measuring before the code is reachable gives +0**, because the linker
discards what nothing calls. A dependency added in one commit and called in the
next must be measured after the second.

**A page-aligned section hides a small delta.** `hmac` measured +0 bytes of
stripped binary and +128 bytes of `__text`. arm64 Mach-O pads `__TEXT` to a
page, so 128 bytes of code lands inside padding that was already there and the
file size does not move. The section number is the honest one.

Neither zero means "this is free".

## Consequence

A dependency's manifest entry says what it is for and what its features buy.
It does not carry these numbers: a byte count in a comment goes stale silently,
and this file is where to re-measure against.
