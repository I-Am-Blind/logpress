#!/usr/bin/env python3
"""Translate the measured compression advantage into infrastructure cost.

MEASURED (bench/signoz, 3,000,000 records, 567,286,953 bytes raw, real
ClickHouse 25.5.6, SigNoz's own logs_v2 schema):

    SigNoz stock   150,431,815 bytes on disk   3.77x vs raw
    logpress        61,034,413 bytes on disk   9.29x vs raw
    advantage                                  2.46x

Everything else here is a stated assumption, not a measurement. The point of
the script is that you can change them and watch the answer move.

Prices are AWS us-east-1 list, quoted on AWS's own pricing pages:
  EBS gp3 $0.08/GB-month, EBS st1 $0.045/GB-month,
  S3 Standard $0.023/GB-month, S3 Standard-IA $0.0125/GB-month.

One structural point drives the whole model: SigNoz Cloud bills $0.30 per GB
*ingested*, not per GB stored. Compression therefore does not change revenue
at all -- it comes straight off cost of goods sold, so every dollar saved is a
dollar of gross margin.
"""
import argparse

# --- measured, from bench/signoz -------------------------------------------
# Three corpora, all on real ClickHouse 25.5.6 running SigNoz's own logs_v2:
#   raw bytes, SigNoz stock, SigNoz fully tuned (no per-row ULID + ZSTD(9)
#   body + skip indexes at GRANULARITY 4), logpress.
CORPORA = {
    "synthetic": (567_286_953, 150_431_815,  99_630_615,  61_034_413),
    "bgl":       (743_185_031, 135_913_531,  56_342_848,  33_720_822),
    "hdfs":    (1_577_982_906, 331_504_819, 157_941_987,  87_241_996),
}

# The ratio swings a lot by log shape (2.46x - 4.03x vs stock), but the thing
# that actually drives cost is the *difference in stored fraction*, and that is
# strikingly stable: logpress stores 13.7% - 15.8% less of each raw byte
# ingested than SigNoz does, across corpora as different as an app-log stream
# and a supercomputer RAS log. That is the number to plan capacity with.
def saved_fraction(corpus="synthetic", vs="stock"):
    raw, sz, tuned, lp = CORPORA[corpus]
    other = sz if vs == "stock" else tuned
    return raw / other and (1.0 / (raw / other) - 1.0 / (raw / lp))

RAW_BYTES, SIGNOZ_BYTES, SIGNOZ_TUNED_BYTES, LOGPRESS_BYTES = CORPORA["synthetic"]
SIGNOZ_RATIO = RAW_BYTES / SIGNOZ_BYTES
LOGPRESS_RATIO = RAW_BYTES / LOGPRESS_BYTES

# --- list prices, $/GB-month ------------------------------------------------
PRICES = {
    "ebs-gp3": 0.080,
    "ebs-st1": 0.045,
    "s3": 0.023,
    "s3-ia": 0.0125,
}

SIGNOZ_PRICE_PER_GB_INGESTED = 0.30


def stored_gb(gb_per_day, retention_days, ratio, replication):
    """Steady-state stored GB for a given ingest rate and retention."""
    return gb_per_day / ratio * retention_days * replication


def model(gb_per_day, retention_days, replication, price):
    sz = stored_gb(gb_per_day, retention_days, SIGNOZ_RATIO, replication)
    lp = stored_gb(gb_per_day, retention_days, LOGPRESS_RATIO, replication)
    return {
        "signoz_gb": sz,
        "logpress_gb": lp,
        "saved_gb": sz - lp,
        "signoz_cost": sz * price,
        "logpress_cost": lp * price,
        "saved_month": (sz - lp) * price,
        "saved_year": (sz - lp) * price * 12,
        "revenue_month": gb_per_day * 30.44 * SIGNOZ_PRICE_PER_GB_INGESTED,
    }


def fmt_money(x):
    if x >= 1_000_000:
        return "$%.2fM" % (x / 1_000_000)
    if x >= 1000:
        return "$%.1fk" % (x / 1000)
    return "$%.2f" % x


def fmt_gb(x):
    if x >= 1_000_000:
        return "%.1f PB" % (x / 1_000_000)
    if x >= 1000:
        return "%.1f TB" % (x / 1000)
    return "%.0f GB" % x


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--replication", type=int, default=2,
                    help="ClickHouse replica count (SigNoz Cloud is HA; 2 is the usual)")
    ap.add_argument("--storage", default="ebs-gp3", choices=list(PRICES))
    a = ap.parse_args()
    price = PRICES[a.storage]

    print("MEASURED: SigNoz %.2fx vs raw, logpress %.2fx vs raw, advantage %.2fx"
          % (SIGNOZ_RATIO, LOGPRESS_RATIO, SIGNOZ_RATIO and LOGPRESS_RATIO / SIGNOZ_RATIO))
    print("ASSUMED : %s at $%.4f/GB-month, replication %dx, SigNoz bills $%.2f/GB ingested\n"
          % (a.storage, price, a.replication, SIGNOZ_PRICE_PER_GB_INGESTED))

    tiers = [
        ("entry     ", 5),
        ("small     ", 25),
        ("mid       ", 100),
        ("large     ", 500),
        ("very large", 2000),
    ]
    for retention in (15, 30, 90, 365):
        print("--- %d-day retention ---" % retention)
        print("%-11s %10s %11s %11s %11s %12s %9s" % (
            "customer", "GB/day", "SigNoz", "logpress", "saved/mo", "saved/yr", "% of rev"))
        for name, gbd in tiers:
            m = model(gbd, retention, a.replication, price)
            print("%-11s %10s %11s %11s %11s %12s %8.1f%%" % (
                name, gbd, fmt_gb(m["signoz_gb"]), fmt_gb(m["logpress_gb"]),
                fmt_money(m["saved_month"]), fmt_money(m["saved_year"]),
                100 * m["saved_month"] / m["revenue_month"]))
        print()

    print("--- fleet scenarios (aggregate ingest, 30-day retention) ---")
    print("%-22s %12s %12s %12s %12s" % (
        "fleet daily ingest", "SigNoz", "logpress", "saved/mo", "saved/yr"))
    for label, total in [("1 TB/day", 1000), ("10 TB/day", 10_000),
                         ("50 TB/day", 50_000), ("100 TB/day", 100_000)]:
        m = model(total, 30, a.replication, price)
        print("%-22s %12s %12s %12s %12s" % (
            label, fmt_gb(m["signoz_gb"]), fmt_gb(m["logpress_gb"]),
            fmt_money(m["saved_month"]), fmt_money(m["saved_year"])))


if __name__ == "__main__":
    main()
