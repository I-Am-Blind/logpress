1. What actually gets stored in practice

You're right that 2xx access logs are the biggest source of waste. Mature setups typically look like this:

Dropped or heavily sampled:

Health checks / readiness probes (/healthz, /ping) — dropped at the Collector, almost universally. These can be 10–30% of total volume by themselves.
2xx access logs — either dropped entirely, sampled at 1–10%, or kept only for a short hot window (24–72h) then discarded. Debug/info app logs in prod get the same treatment.
Load balancer logs duplicating app access logs — one of the two gets dropped.

Always kept (full fidelity, long retention):

4xx/5xx errors, exceptions, stack traces
Anything with level=warn or above
Audit/security/auth logs (often legally required, 1–7 year retention)
Payment/transaction logs

The "keep the interesting ones" middle ground: tail sampling — keep 100% of errors and slow requests (e.g., >p99 latency), sample everything else at 1%. The OTel Collector's tailsamplingprocessor (for traces) and filter/probabilistic_sampler processors (for logs) do exactly this.

And yes — the 2xx signal is converted to metrics, not stored as logs. This is the core pattern. You don't need 50 million individual "200 OK in 43ms" log lines; you need:

http.server.request.duration — a histogram metric (per route/method/status_code), which gives you p50/p95/p99 latency and request rate
http.server.request.count by status code → error rate

In OTel this comes from instrumentation-emitted metrics directly, or from the spanmetrics connector in the Collector, which derives RED metrics (Rate, Errors, Duration) from spans. A histogram data point aggregating 100K requests costs a few hundred bytes vs ~100 MB of logs — a ~5 orders of magnitude reduction. That's why the standard advice is: metrics for trends and alerting, traces for request-level latency debugging, logs only for errors and events with real diagnostic content.

Typical retention tiers: hot/indexed 3–15 days → warm/queryable-but-slow 30–90 days → cold archive in S3 (1+ years, rehydrate on demand).

2. Most common query patterns

Roughly in order of frequency:

Needle-in-haystack over a short window (the dominant pattern, ~80% of queries): service:checkout status:error last 15m–4h, or grep for a specific trace_id, request_id, user_id, or error string. Time ranges are almost always minutes to hours — triggered by an alert or a user complaint.
Filter + aggregate: count of errors grouped by service/endpoint/status_code over the last hour/day; top-N noisiest services; error-rate timeline (the histogram bar chart every log UI renders on every search).
Trace-correlated lookup: from a slow trace → "show me all logs with this trace_id" (exact-match, very fast everywhere).
Deploy comparison: error patterns 1h before vs after a release; group by version tag.
Long-range queries (the rare ones): "when did this error first appear?" (weeks–months back), security/incident forensics ("all access by this IP/user over 90 days"), compliance audits, and capacity/trend reports. These are maybe 1–5% of queries but are exactly the month/year-wide scans you're asking about.

Note the design consequence: because 95%+ of queries touch <24h of data, every platform optimizes the hot path and treats long-range as a degraded/batch experience.

3. Month- and year-wide query times — what's actually published

There's no apples-to-apples vendor benchmark for "search 1 month / 1 year of logs" (vendors avoid publishing this), but here's what exists from vendor engineering blogs, benchmarks, and user reports:

Datadog: For hot indexed logs, Datadog's Husky engine serves interactive queries over up to 100 trillion events stored in blob storage, using streaming partial results so dashboards load progressively — filter queries over 15 days of indexed logs typically feel like 1–10 seconds. But in their own migration writeup they acknowledged real tail latencies: they accepted a few hundred ms increase in median latency in exchange for saving "seconds, tens of seconds, and hundreds of seconds" at p95/p99/max — i.e., heavy queries at p99 were previously minutes. The catch for your question: most Datadog customers only index 3–15 days. Month/year-old logs live in archives, and rehydration from archive is capped (around 1 billion events per job) — in practice rehydrating a month takes tens of minutes to hours, and a year is often impractical without splitting into many jobs. Flex Logs (their warm tier) makes months queryable directly, with queries in the ~10 seconds–minutes range rather than seconds. A third-party tool positioning against Datadog gives a sense of the goalposts: Scanner advertises 30–60 seconds to search 365 TB of logs (roughly a year at 1 TB/day) — that's considered fast for year-scale search. 
Datadog + 4

ClickHouse-based (SigNoz, ClickStack, self-hosted): SigNoz's published benchmark found it was 13x faster than ELK for aggregation queries, though ELK was better at simple COUNT queries (caveat: vendor benchmark, and the ELK/Loki configs were defaults, which HN commenters disputed). Real-world anchors for ClickHouse at scale: Uber runs 30+ trillion rows with sub-second queries, and eBay 100+ billion rows at ~100ms p99 — but those sub-second numbers are for indexed/sorted-key aggregations, not full-text scans. Realistic expectations for a well-tuned ClickHouse logs cluster: a month-wide aggregation on primary-key columns (service, status): seconds to ~30s; a month-wide substring search over raw bodies: minutes (it's bound by disk scan throughput — e.g., 30 TB compressed at 2–5 GB/s/node scan rate ÷ node count); a year-wide free-text scan: many minutes to an hour unless you add bloom-filter indexes or restrict columns. Cloudflare, running over a hundred petabytes across a few dozen ClickHouse clusters, runs year-scale analysis as scheduled aggregation jobs, not interactive queries. 
github + 3

Grafana Loki: Grafana's own numbers: peak query throughput in their cloud grew from 10 GB/s to over 1 TB/s</parameter>, and their largest clusters pull upwards of 1 Tbps from object storage — but a single query needs 256+ queriers to fully parallelize, and clusters autoscale past 1,000 queriers for concurrent users. Napkin math: your month of logs at 5 TB raw ÷ 100 GB/s effective throughput ≈ ~50 seconds if you're running a large, well-provisioned cluster; small self-hosted Loki installs routinely report multi-minute or timed-out queries for even hours-wide unfiltered searches (this is the most common complaint on their forums). Their telling internal stat: over seven days their prod clusters processed 280 PB of searched logs, and about half matched nothing — hence the bloom-filter query acceleration work. Label-filtered queries stay fast at any range; unfiltered regex over long ranges is Loki's worst case. 
Grafana + 2

Elasticsearch/ELK: the inverse profile — because everything is inverted-indexed, a term search ("this error string, last 30 days") returns in seconds even over a month, often faster than ClickHouse for that specific pattern. It pays for this with 2x+ storage, high ingest cost, and slower large aggregations (the 13x aggregation gap in SigNoz's test). Year-wide searches usually fail on retention economics before performance — few teams can afford a year hot in ES; frozen-tier searchable snapshots work but drop to minutes. 
github

Realistic summary table (typical filtered search / aggregation, well-configured system, ~5 TB/month raw):

Range	Datadog (indexed/Flex)	ClickHouse/SigNoz	Loki (large cluster)	Elasticsearch (hot)
1 hour	<1–2 s	<1 s	1–5 s	<1 s
30 days	5–60 s (Flex); archive rehydrate: 30 min–hrs	5–60 s agg; 1–5 min full-text	~1–5 min (seconds if label-filtered)	2–15 s term search
1 year	Generally archive-only → hours, job-based	10 min–1 hr scan; seconds if pre-aggregated/indexed	Usually impractical interactively	Rarely retained hot; frozen tier: minutes

The meta-lesson from all of this: nobody actually does year-wide raw log searches routinely. Every serious operation pre-aggregates (recording rules, materialized views, spanmetrics) so year-long questions hit metrics tables that answer in milliseconds, and reserves raw year-scale scans for occasional forensics where waiting 30 minutes — or paying for a rehydration job — is acceptable. If year-scale interactive search is a core requirement (common in security/SIEM), that's where S3-native scan engines (Scanner, Athena/Trino over Parquet, ClickHouse over S3) win, because you're trading query latency of ~a minute for storage costs near raw S3 prices.
