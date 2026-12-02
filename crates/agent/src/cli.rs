//! The command line: every subcommand, and the flags each one takes.

use super::*;

#[derive(Parser)]
#[command(name = "logpress", version = logpress_version::VERSION, about = "Single-binary telemetry backend")]
pub(super) struct Cli {
    /// TOML configuration file. Without it, ./logpress.toml is used if present,
    /// then /etc/logpress/logpress.toml, then the built-in defaults.
    #[arg(long, value_name = "PATH", global = true)]
    pub(super) config: Option<PathBuf>,

    /// Directory holding meta.db and the per-day block files. Overrides
    /// `server.data_dir`.
    // No default_value: the flag must stay distinguishable from "not given",
    // or it would outrank the config file even when absent.
    #[arg(long, env = "LOGPRESS_DATA", global = true)]
    pub(super) data: Option<PathBuf>,

    /// Log filter for the agent's own diagnostics. Overrides `logging.level`.
    #[arg(long, env = "LOGPRESS_LOG", global = true)]
    pub(super) log_level: Option<String>,

    /// How those diagnostics are written: `text` or `json`. Overrides
    /// `logging.format`.
    // Parsed by `logpress_config::LogFormat`, not a `value_parser` list
    // (unlike `--order`/`--group-by`): it also parses the config file and
    // `LOGPRESS_LOG_FORMAT`, so clap rejecting it first would just duplicate
    // that error.
    #[arg(long, env = "LOGPRESS_LOG_FORMAT", global = true)]
    pub(super) log_format: Option<String>,

    #[command(subcommand)]
    pub(super) cmd: Option<Cmd>,
}

#[derive(Subcommand)]
pub(super) enum Cmd {
    /// Accept telemetry and store it (default).
    Run {
        /// Unix socket to listen on. Overrides `server.socket`.
        #[arg(long, env = "LOGPRESS_SOCKET")]
        socket: Option<PathBuf>,
        /// Also accept OTLP/HTTP logs here, e.g. `tcp:0.0.0.0:4318`.
        /// Overrides `server.otlp_listen`.
        #[arg(long, env = "LOGPRESS_OTLP_LISTEN")]
        otlp_listen: Option<String>,
        /// Also accept OTLP/gRPC logs here, e.g. `tcp:0.0.0.0:4317`.
        /// Overrides `server.otlp_grpc_listen`.
        #[arg(long, env = "LOGPRESS_OTLP_GRPC_LISTEN")]
        otlp_grpc_listen: Option<String>,
        /// Serve `/healthz`, `/readyz` and `/metrics` for *this* agent here,
        /// e.g. `tcp:127.0.0.1:9110`. Overrides `server.probe_listen`.
        #[arg(long, env = "LOGPRESS_PROBE_LISTEN")]
        probe_listen: Option<String>,
    },
    /// Accept sealed blocks from forwarding agents and store them centrally.
    ///
    /// The same server as `run`, with its own defaults: the socket
    /// /tmp/logpress-collector.sock and the data directory
    /// ./logpress-collector-data. Only this command knows those defaults, so
    /// other commands reach that directory with `--data`.
    ///
    /// Give it a TCP address with `--listen` to receive from other hosts. A
    /// forwarder must hold a credential from `logpress auth add`, and a TCP
    /// address refuses to bind until one exists. SDK record writes are
    /// accepted only on a Unix socket: an SDK on another host writes to the
    /// agent on its own host, which forwards here.
    Collector {
        /// Address to listen on: `tcp:0.0.0.0:4317` or a path for a Unix
        /// socket. Overrides `server.socket`.
        #[arg(long, env = "LOGPRESS_COLLECTOR_LISTEN")]
        listen: Option<String>,
        /// Also accept OTLP/HTTP logs here, e.g. `tcp:0.0.0.0:4318`.
        /// Overrides `server.otlp_listen`.
        #[arg(long, env = "LOGPRESS_OTLP_LISTEN")]
        otlp_listen: Option<String>,
        /// Also accept OTLP/gRPC logs here, e.g. `tcp:0.0.0.0:4317`.
        /// Overrides `server.otlp_grpc_listen`.
        #[arg(long, env = "LOGPRESS_OTLP_GRPC_LISTEN")]
        otlp_grpc_listen: Option<String>,
        /// Serve `/healthz`, `/readyz` and `/metrics` for *this* agent here,
        /// e.g. `tcp:127.0.0.1:9110`. Overrides `server.probe_listen`.
        #[arg(long, env = "LOGPRESS_PROBE_LISTEN")]
        probe_listen: Option<String>,
    },
    /// Ingest a plain log file, for storage comparisons against other stores.
    IngestFile {
        file: PathBuf,
        #[arg(long, default_value = "corpus")]
        service: String,
        /// Events per block, overriding `storage.block_events` for this run.
        /// Exists for tests that need several blocks out of a short file.
        #[arg(long)]
        max_events: Option<usize>,
        /// Threads a block's columns are compressed on, overriding
        /// `ingest.threads` for this run. 0 means one per core.
        ///
        /// Exists so a thread-count sweep does not need a config file per
        /// value. The stored bytes must not move as it changes.
        #[arg(long)]
        threads: Option<usize>,
    },
    /// Measure which storage layout is smallest for a sample of real logs.
    Advise(advise::Args),
    /// Read stored events back out.
    Query(query::cmd::QueryArgs),
    /// Compare two time windows, template by template.
    ///
    /// Answered from the per-block summaries: no block is decoded and no
    /// payload byte is read. Every count is repeat-inclusive, so a burst that
    /// collapses into REPEAT rows is counted at its real size.
    Diff(query::summary::DiffArgs),
    /// When a template first appeared, and when it was last seen.
    ///
    /// Read from `template_registry`, which retention never prunes, so this
    /// still answers after the day file holding that first block is gone.
    FirstSeen(query::summary::FirstSeenArgs),
    /// Distinct services in a window, with counts.
    ///
    /// The shape an autocomplete fires on every keystroke, so it reads the
    /// per-block resource summaries and never scans.
    Facets(query::summary::FacetArgs),
    /// Show the named latency/compression profiles.
    Profile {
        /// Profile to explain. Omitted, lists them all.
        name: Option<String>,
    },
    /// Mint and manage the credentials this agent checks.
    ///
    /// Two of them, and they are unrelated. `add`, `list` and `revoke` are the
    /// per-sender credentials a forwarder proves: a network ingest endpoint
    /// refuses to bind until at least one exists, and a forwarder that cannot
    /// prove which one it holds is refused before it sends a block. `token` is
    /// the query API's single bearer token, which lives in a file, not in
    /// the store.
    Auth {
        #[command(subcommand)]
        what: AuthCmd,
    },
    /// Print what has been ingested and how much space it took.
    Stats {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Attribute every stored byte to the column role and the encoding
        /// that produced it.
        ///
        /// Answers "why does this corpus compress the way it does", not just
        /// "how much", by reading each block's column directory, which
        /// records the value type every column chose.
        #[arg(long)]
        columns: bool,
        /// With --columns, list every column of every block instead of
        /// totals.
        ///
        /// Large: a block can carry thousands of columns. Its use is
        /// diffing two stores built from the same input, where it says which
        /// column moved.
        #[arg(long)]
        per_column: bool,
    },
    /// Serve queries over HTTP.
    QueryServer {
        /// Where to listen: `unix:/path.sock` or `tcp:host:port`.
        /// Overrides `query.listen`. A network address needs
        /// `query.auth_token_file` set, or the server refuses to start.
        #[arg(long)]
        listen: Option<String>,
    },
    /// Rebuild one request's shape from the events it left behind.
    ///
    /// Fetches every event carrying one trace id, puts the spans back into a
    /// tree from the parent numbers stored on them, and draws the log lines
    /// that request wrote in place beside them. The tree comes from the stored
    /// parent and never from the times: two operations running at once overlap,
    /// and nesting by interval attaches a grandchild to a sibling.
    Waterfall(query::waterfall::Args),
    /// Count matching rows from the minute counters, reading no blocks.
    ///
    /// This is the shape an alert rule fires every fifteen seconds forever. It
    /// answers from `meta.db` and refuses instead of under-reporting when the
    /// counters do not cover the range asked for.
    Count {
        /// Lower bound: a relative age like 15m, 2h, 7d, or an RFC 3339 time. A
        /// zone offset is honoured; a time written without one is UTC.
        #[arg(long, default_value = "1h")]
        since: String,
        /// Upper bound, same forms. Defaults to now.
        #[arg(long)]
        until: Option<String>,
        /// Only this service.
        #[arg(long)]
        service: Option<String>,
        /// Rows at this OTLP severity number or above.
        #[arg(long)]
        min_severity: Option<i32>,
        /// One line per minute instead of a single total.
        #[arg(long)]
        buckets: bool,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Rate and error rate per service, from the same minute counters.
    ///
    /// The shape a dashboard opens with, answered from `meta.db` with no block
    /// read. Duration, the third of the three a dashboard usually wants, is
    /// not here: a route is a span attribute, not a column, so nothing
    /// counted at seal time is keyed by one. `logpress waterfall` gives
    /// per-request timings instead.
    Rate {
        /// Lower bound: a relative age like 15m, 2h, 7d, or an RFC 3339 time. A
        /// zone offset is honoured; a time written without one is UTC.
        #[arg(long, default_value = "1h")]
        since: String,
        /// Upper bound, same forms. Defaults to now.
        #[arg(long)]
        until: Option<String>,
        /// Rows at this OTLP severity number or above count as errors.
        #[arg(long, default_value_t = 17)]
        error_severity: i32,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Check the minute counters against a full scan of the same range.
    ///
    /// The counters outlive the blocks they summarise, so they cannot be
    /// recomputed once the raw is gone. This is how you find out they were right
    /// while the raw is still there to ask.
    ///
    /// It decodes every block in the range, so it is also how a block that
    /// cannot be read back is found. The write path checks only that a block's
    /// directory parses and that its time range matches what is indexed; it
    /// does not decode each block as it arrives. `reindex` reads the blocks
    /// too, and rebuilds the summaries.
    Verify {
        #[arg(long, default_value = "24h")]
        since: String,
        #[arg(long)]
        until: Option<String>,
    },
    /// What is worth someone's attention right now, ranked, with its
    /// arithmetic.
    ///
    /// Four detectors. Two of them, the rate of a service's rows and the rate
    /// of its failures, read the minute counters and open no block. The other
    /// two, `--paths` and `--metrics`, decode every block in the range,
    /// because a request's code path and a metric's value are not summarised
    /// anywhere.
    ///
    /// Every card shows its own derivation, and none of them is a threshold: a
    /// first-occurrence signal fires too often to page on, so this ranks
    /// instead of paging. Where the baseline is not warm for the hour in
    /// question the card says so and ranks below one that is: an hour-of-week
    /// bucket is visited once a week and needs about eight visits, so a new
    /// store spends two months with only a coarser opinion.
    Detect(detect::cmd::Args),
    /// Rebuild the per-block summaries a query prunes on.
    ///
    /// Needed for a store that lacks those summaries, and to repair the
    /// template registry after a crash between a block and its registry update.
    /// Takes the writer lock, so no agent may be running against the directory.
    ///
    /// It decodes every block in the store, so like `verify` it reports a block
    /// that cannot be read back. The write path does not check that far.
    Reindex,
}

#[derive(Subcommand, Debug)]
pub(super) enum AuthCmd {
    /// Mint a credential. The secret is printed once and never stored.
    Add {
        /// What this credential is for, so `list` is readable a year later.
        #[arg(long)]
        label: String,
    },
    /// Every credential, revoked ones included.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Refuse a credential from its next connection onward.
    Revoke { sender_id: String },
    /// Mint the query API's bearer token into the file the server reads.
    ///
    /// 256 bits from the operating system, written `0600`, and refused
    /// instead of overwritten if the file already exists. Unlike `add`, the
    /// token is stored: the query API is a bearer scheme, so the file the
    /// server reads and the string a client sends are the same bytes.
    Token {
        /// Where to write it. Defaults to `query.auth_token_file`, and is
        /// required when that key is unset, which is the state anyone
        /// running this for the first time is in.
        file: Option<PathBuf>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// Every command's long help, after the subcommand names that reach it.
    fn every_help() -> Vec<(String, String)> {
        fn walk(cmd: &mut clap::Command, path: &str, out: &mut Vec<(String, String)>) {
            out.push((path.to_string(), cmd.render_long_help().to_string()));
            for sub in cmd.get_subcommands_mut() {
                let path = format!("{path} {}", sub.get_name());
                walk(sub, &path, out);
            }
        }
        let mut cli = Cli::command();
        cli.build();
        let mut out = Vec::new();
        walk(&mut cli, "logpress", &mut out);
        out
    }

    /// `::` with a word on each side: how a Rust path reads, and how no
    /// address or path on a command line does.
    fn names_a_rust_path(text: &str) -> bool {
        let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        text.match_indices("::").any(|(at, _)| {
            word(text[..at].chars().next_back()) && word(text[at + 2..].chars().next())
        })
    }

    /// A doc comment on a command or a flag is printed by `--help`, where a
    /// link to a module is text the reader can do nothing with.
    #[test]
    fn no_help_names_a_rust_path() {
        assert!(names_a_rust_path("See `crate::probe`."));
        assert!(!names_a_rust_path(
            "tcp:[::1]:4318 or tcp:[2001:db8::1]:4318"
        ));
        for (cmd, help) in every_help() {
            assert!(
                !names_a_rust_path(&help),
                "`{cmd} --help` names a Rust path:\n{help}"
            );
        }
    }

    /// The defaults the collector's help names are the ones it applies.
    #[test]
    fn the_collector_help_names_the_collector_defaults() {
        let mut cfg = Config::default();
        cfg.use_collector_defaults();
        let (_, help) = every_help()
            .into_iter()
            .find(|(cmd, _)| cmd == "logpress collector")
            .expect("a collector command");
        for default in [&cfg.server.socket, &cfg.server.data_dir] {
            let default = default.display().to_string();
            assert!(
                help.contains(&default),
                "the help does not name {default}:\n{help}"
            );
        }
    }
}
