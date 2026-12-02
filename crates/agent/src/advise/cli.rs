//! The flags `logpress advise` takes, and the size parser one of them
//! needs.

use super::*;

/// Default cap on how much of the input is read, for a representative sample.
const DEFAULT_SAMPLE_BYTES: u64 = 128 << 20;

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct Args {
    /// Log file to sample.
    pub(super) file: PathBuf,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub(super) json: bool,

    /// Stop reading after this many bytes. Accepts k/m/g suffixes. 0 = whole file.
    #[arg(long, value_parser = parse_size, default_value_t = DEFAULT_SAMPLE_BYTES)]
    pub(super) sample_bytes: u64,

    /// `max_events` values to sweep.
    #[arg(long, value_delimiter = ',')]
    pub(super) block_sizes: Option<Vec<usize>>,

    /// zstd levels to sweep.
    #[arg(long, value_delimiter = ',')]
    pub(super) zstd_levels: Option<Vec<i32>>,

    /// service.name recorded for the sample, as `ingest-file` does.
    #[arg(long, default_value = "corpus")]
    pub(super) service: String,

    /// Analyse at most this many sealed blocks for the encoding report.
    #[arg(long, default_value_t = 2)]
    pub(super) analyse_blocks: usize,

    /// How many individually mis-encoded columns to list, in both outputs.
    /// 0 lists every analysed column.
    #[arg(long, default_value_t = 10)]
    pub(super) top: usize,
}

pub(super) fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let t = s.trim();
    let (digits, mul) = match t.as_bytes().last() {
        Some(b'k') | Some(b'K') => (&t[..t.len() - 1], 1u64 << 10),
        Some(b'm') | Some(b'M') => (&t[..t.len() - 1], 1u64 << 20),
        Some(b'g') | Some(b'G') => (&t[..t.len() - 1], 1u64 << 30),
        _ => (t, 1),
    };
    digits
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("{e}: expected a byte count, optionally suffixed k/m/g"))
        .and_then(|n| {
            n.checked_mul(mul)
                .ok_or_else(|| "size overflows u64".to_string())
        })
}
