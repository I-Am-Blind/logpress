Here's the workload as it actually exists in medium/large orgs, organized by your three scopes — plus a crucial fact about the query mix that changes what "optimize" means.

First: the query traffic is bimodal, and machines dominate

Human-issued queries are maybe 5–10% of QPS. The rest is machine-issued: alert rules evaluating every 15–60s, dashboards auto-refreshing every 30s, SLO burn-rate calculations. These are the same few hundred queries repeated forever over a sliding window — which means they're the perfect target for incremental/pre-aggregated evaluation, not raw scan speed. Your GPU scan speed is for the human queries, which are bursty (10x during incidents), unpredictable, and latency-sensitive because a person is staring at a spinner during an outage. Design for both regimes explicitly: a recording-rule/materialized-view path for the repetitive machine load, and the fast raw-scan path for interactive investigation.

Also know the time-range distribution: ~90% of interactive queries touch the last 15 minutes to 6 hours. Day-wide is common, week-wide occasional, month+ rare (forensics/compliance). So recency tiering matters more than year-scan heroics: last few hours resident in GPU/RAM buys you most of perceived speed.

Level 1 — single instance (one binary)

This is the smallest slice of query volume but it's the crash-time slice, so latency expectations are brutal (sub-second, always).

Live tail with filter — tail -f semantics on instance=X level>=warn. This is a streaming path, not a scan path: matches must appear <1s from ingest. Forces you to make the write buffer queryable before compression/blocking (query = merge of hot memtable + cold blocks).
"What happened right before it died" — last N minutes of one instance, all levels, ordered, around a crash timestamp. A time-window + instance filter + ordered materialization. Implies your sort/clustering must make (service, instance, time) contiguous-ish so this doesn't touch the whole service's data.
Context window around a hit — user found one error line, wants ±50 surrounding lines from the same instance. Needs stable row ordering and cheap "give me neighbors of row R" — trivially easy if rows are stored time-ordered per instance, awkward if you shard by hash.
Startup/config errors after restart — "logs from this pod since it started." Same shape as #2.
Level 2 — one service across N replicas (the dominant level)

This is where 60–70% of human queries live, because alerts fire at service granularity.

Filter + time-histogram — service=checkout level=error last 1h, rendered as a count-per-30s bar chart plus the first page of matching rows. This is THE query. Every log UI issues it on every search, every refinement, every zoom. Optimize this one shape and you've optimized the product: predicate → bitmask → per-time-bucket popcount → gather top rows. Make time-bucketed count a first-class kernel, not a group-by special case.
Group-by-instance to find the bad replica — same filter, group by instance_id, looking for the one pod with 100x the errors (bad node, hot shard, OOM loop). Low-cardinality histogram — shared-memory atomics, trivial on GPU — but note instance_id cardinality: thousands of pods × churn from redeployments means the dictionary grows forever. Plan for per-block dictionaries or periodic remapping.
Deploy/canary comparison — errors grouped by version tag, or "window A vs window B" (before/after deploy at 14:32). Two filtered histograms diffed. Cheap if version is a dict column; make dual-window queries a native operation because during rollbacks people run this repeatedly.
Error breakdown by kind — group by error template/pattern: "which errors are new or spiking?" This is where template mining (Drain-style) at ingest pays off twice: it's the compression backbone AND it turns "cluster my errors" into group by template_id. New-template detection ("this error never existed before this deploy") is a killer feature almost nobody does well.
Latency-derived queries — "requests >2s on this endpoint." Only possible if you extracted duration as a typed numeric column at ingest. Design lesson: typed field extraction at ingest is what makes half the workload integer math instead of text search.
Alert-backing counts — count(level=error service=X last 5m) > threshold, machine-issued every 30s, thousands of variants. Serve from incremental counters over the hot buffer; never rescan for these.
Level 3 — cross-service

Smaller share of queries (~10–15%) but disproportionately valuable — this is where platforms differentiate.

trace_id / request_id exact lookup — "give me every log from every service for this request." The single most important cross-service query; it's how people follow a request through the system. A raw scan is embarrassing here — you want a bloom filter or inverted micro-index on trace_id per block so this is a point lookup (<100ms over a day of org-wide data), not a scan. High-cardinality, so this is your one justified secondary index.
Org-wide string hunt — "which services log 'connection refused to redis-7'?" or CVE/log4shell-style hunts across everything. Rare but scan-everything by nature; this is where your n-gram fingerprints + GPU brute force genuinely shine vs. Loki-style label-only indexing.
First/last occurrence — "when did this error first appear, anywhere?" Long-range (weeks), but answerable by walking zone maps + template-ID bitsets per block backwards in time and only scanning candidate blocks; make it a native query type rather than forcing users to binary-search manually.
Top-N noisy services / volume anomalies — "who's spamming the pipeline?" Group-by-service counts over hours/days; also serves the platform team's cost dashboards. Trivially pre-aggregatable.
Dependency-pair investigation — filter to two services (service IN (checkout, payments)), interleave by time, correlate errors. Union of two Level-2 queries + ordered merge; needs efficient time-ordered merging across services' blocks.
User/entity forensics — "everything user_id=123 / IP=x.y.z touched in 90 days" (abuse, security, GDPR). Long-range + high-cardinality — served by the same trace-id-style bloom/fingerprint machinery; accept minutes-latency, run as a job with streaming results.
The implicit queries everyone forgets (and regrets)
Facet/autocomplete counts: every time the search box is open, the UI issues "distinct values of service matching current filter, with counts" for the sidebar — often per keystroke. This can exceed the search QPS itself. Serve from block-level dictionary bitsets, never scans.
Schema/field discovery: "what fields exist on this service's logs?" — needs field-presence metadata per block.
Streaming partial results: for anything over a big range, return newest-blocks-first incrementally (Datadog does this). Perceived latency is "time to first useful rows," not time to completion — architect the scan to emit per-block results, which your block design gives you for free.
Priority order for your engine
Priority	Query shape	% of value	Engine feature it forces
1	filter + time-histogram + first page	~50%	bitmask kernel, bucketed popcount, late materialization, hot-buffer merge
2	group-by low-cardinality (instance/version/template/status)	~20%	dictionary encoding, shared-mem histograms
3	trace_id point lookup	~10%	per-block bloom/fingerprint index
4	live tail + context window	~8%	queryable memtable, per-instance time ordering
5	alert/dashboard repetition	huge QPS, low novelty	incremental counters / materialized rules
6	org-wide substring + first-occurrence	~5%, high wow-factor	n-gram fingerprints, zone-map time-walk
7	canary diff, dual-window compare	~5%	native multi-window execution

Two closing design warnings from real systems' scar tissue. First, cardinality is the recurring villain — instance_id, trace_id, user_id will each try to explode your dictionaries and indexes; decide per-column strategy (dict vs. fingerprint vs. raw) up front rather than one global scheme. Second, benchmark against the ugly real distribution: one service emitting 40% of all volume, 5% malformed lines that miss the template miner, label churn from Kubernetes redeploys every few minutes. Synthetic uniform logs will make everything look 10x better than production will.
