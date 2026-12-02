//! Reading what the engine printed. Pure: text in, values or a sentence out.

use serde::Serialize;
use serde_json::Value;

use crate::store;

/// The answer to `logpress query --json`.
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct QueryOutput {
    /// One object per matching line, passed through untouched.
    pub rows: Vec<Value>,
    /// The `_summary` object, present when a histogram or a grouping was asked
    /// for: the counts cover the whole range, not just the rows listed.
    pub summary: Option<Value>,
    /// The `_partial` object, present when blocks were skipped.
    pub partial: Option<Value>,
}

/// Splits query output into rows and the summary lines that may follow them.
///
/// A `_error` line means the scan failed after it started printing, so the rows
/// before it are not the whole answer and are not returned.
pub fn parse_query(stdout: &str) -> Result<QueryOutput, String> {
    let mut out = QueryOutput::default();
    for (n, line) in stdout.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line).map_err(|e| {
            format!(
                "The engine printed a line that is not JSON (line {}): {e}",
                n + 1
            )
        })?;
        if let Some(e) = v.get("_error") {
            let msg = e
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| e.to_string());
            return Err(format!("The search stopped part way: {msg}"));
        }
        if let Some(s) = v.get("_summary") {
            out.summary = Some(s.clone());
        } else if let Some(p) = v.get("_partial") {
            out.partial = Some(p.clone());
        } else if v.get("_cursor").is_none() {
            out.rows.push(v);
        }
    }
    Ok(out)
}

/// One JSON document, as `stats`, `facets`, `rate` and `waterfall` print it.
pub fn parse_document(stdout: &str) -> Result<Value, String> {
    serde_json::from_str(stdout.trim()).map_err(|e| format!("The engine's answer is not JSON: {e}"))
}

/// One JSON object per line, as `detect` prints its findings.
pub fn parse_lines(stdout: &str) -> Result<Vec<Value>, String> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str(l)
                .map_err(|e| format!("The engine printed a line that is not JSON: {e}"))
        })
        .collect()
}

/// The most characters of a failed engine's reason that are shown.
pub const MAX_REASON: usize = 400;

/// The sentence to show when the engine exits unsuccessfully, at most
/// [`MAX_REASON`] characters long.
///
/// The engine writes `Error: <what happened>`, then optionally `Caused by:`
/// and one indented reason per line. That line is already a sentence for a
/// person; the reasons are added after it when there are any. Lines the engine
/// logged before it are not the reason and are skipped. A missing table means
/// the folder's `meta.db` is not a store's, and is said so.
///
/// A panic is written `thread '<name>' panicked at <place>:` with its message
/// on the lines after, so the message is read from there. Anything else is
/// shown as its first paragraph.
pub fn engine_error(stderr: &str, code: Option<i32>) -> String {
    let lines: Vec<&str> = stderr.lines().map(str::trim_end).collect();
    if lines.iter().all(|l| l.trim().is_empty()) {
        return match code {
            Some(c) => format!("The engine stopped with exit code {c} and gave no reason."),
            None => "The engine was stopped before it answered.".to_string(),
        };
    }
    if let Some(at) = lines.iter().position(|l| l.starts_with("Error: ")) {
        if lines[at].starts_with("Error: no such table: ") {
            return store::NOT_A_STORE_DATABASE.to_string();
        }
        return bounded(&error_with_causes(&lines[at..]));
    }
    if let Some(at) = lines.iter().position(|l| is_panic_line(l)) {
        return bounded(&panic_reason(&lines[at..]));
    }
    let first: Vec<&str> = lines
        .iter()
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .map(|l| l.trim())
        .collect();
    bounded(&first.join(" "))
}

/// `Error: <head>` and the reasons listed under `Caused by:`, as one line.
fn error_with_causes(lines: &[&str]) -> String {
    let head = lines[0].trim_start_matches("Error: ").trim();
    let causes: Vec<&str> = lines[1..]
        .iter()
        .filter(|l| !l.trim().is_empty())
        .skip_while(|l| l.trim() != "Caused by:")
        .skip(1)
        .map(|l| l.trim())
        .map(|l| {
            l.split_once(": ")
                .filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit()))
                .map_or(l, |(_, rest)| rest)
        })
        .collect();
    if causes.is_empty() {
        head.to_string()
    } else {
        format!("{head} ({})", causes.join("; "))
    }
}

fn is_panic_line(l: &str) -> bool {
    l.starts_with("thread '") && l.contains("' panicked at ")
}

/// A panic's message and where it happened.
///
/// The message is on the lines after `thread '<name>' panicked at <place>:`, up
/// to the note about backtraces. A panic written on one line, as
/// `panicked at '<message>', <place>`, is read from that line.
fn panic_reason(lines: &[&str]) -> String {
    let (_, after) = lines[0]
        .split_once(" panicked at ")
        .unwrap_or(("", lines[0]));
    let message: Vec<&str> = lines[1..]
        .iter()
        .map(|l| l.trim())
        .take_while(|l| !l.starts_with("note: ") && !l.starts_with("stack backtrace:"))
        .filter(|l| !l.is_empty())
        .collect();
    let (message, place) = if message.is_empty() {
        match after.strip_prefix('\'').and_then(|s| s.rsplit_once("', ")) {
            Some((m, p)) => (m.to_string(), p.trim().to_string()),
            None => (after.trim().to_string(), String::new()),
        }
    } else {
        (
            message.join(" "),
            after.trim().trim_end_matches(':').to_string(),
        )
    };
    if place.is_empty() {
        format!("The engine crashed: {message}")
    } else {
        format!("The engine crashed: {message} (at {place})")
    }
}

/// `s`, cut to [`MAX_REASON`] characters with an ellipsis when it is longer.
fn bounded(s: &str) -> String {
    if s.chars().count() <= MAX_REASON {
        return s.to_string();
    }
    let mut out: String = s.chars().take(MAX_REASON - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rows_and_the_summary_are_told_apart() {
        let out = concat!(
            "{\"time\":\"2026-07-30T23:58:38.754Z\",\"severity\":\"ERROR\",\"severity_number\":17,\"body\":\"a\"}\n",
            "{\"time\":\"2026-07-30T23:58:38.753Z\",\"severity\":\"INFO\",\"severity_number\":9,\"body\":\"b\"}\n",
            "{\"_summary\":{\"v\":1,\"matched\":2,\"histogram\":[],\"groups\":[]}}\n",
        );
        let q = parse_query(out).unwrap();
        assert_eq!(q.rows.len(), 2);
        assert_eq!(q.rows[0]["body"], "a");
        assert_eq!(q.summary.unwrap()["matched"], 2);
        assert!(q.partial.is_none());
    }

    #[test]
    fn a_partial_line_is_kept_and_a_cursor_is_not_a_row() {
        let out = "{\"body\":\"x\"}\n{\"_partial\":{\"blocks_skipped\":1}}\n{\"_cursor\":\"v1:a:b:c:d\"}\n";
        let q = parse_query(out).unwrap();
        assert_eq!(q.rows, vec![json!({"body": "x"})]);
        assert_eq!(q.partial.unwrap()["blocks_skipped"], 1);
    }

    #[test]
    fn an_error_line_fails_the_whole_answer() {
        let out = "{\"body\":\"x\"}\n{\"_error\":\"decoding block 412: corrupt\"}\n";
        assert_eq!(
            parse_query(out).unwrap_err(),
            "The search stopped part way: decoding block 412: corrupt"
        );
    }

    #[test]
    fn nothing_printed_is_an_empty_answer() {
        assert_eq!(parse_query("").unwrap(), QueryOutput::default());
    }

    #[test]
    fn a_broken_line_is_reported_not_skipped() {
        let err = parse_query("{\"body\":\"x\"}\n{not json\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn documents_and_lines_parse() {
        assert_eq!(parse_document("  {\"events\": 3}\n").unwrap()["events"], 3);
        assert!(parse_document("").is_err());
        let found =
            parse_lines("{\"kind\":\"rate-shift\"}\n\n{\"kind\":\"error-rate\"}\n").unwrap();
        assert_eq!(found.len(), 2);
        assert!(parse_lines("").unwrap().is_empty());
    }

    #[test]
    fn engine_errors_lose_their_prefix() {
        assert_eq!(
            engine_error(
                "Error: /tmp is not a logpress data directory (no meta.db)\n",
                Some(1)
            ),
            "/tmp is not a logpress data directory (no meta.db)"
        );
    }

    #[test]
    fn engine_errors_keep_their_reasons() {
        let stderr =
            "Error: cannot read \"banana\" as a time; try 15m\n\nCaused by:\n    too short\n";
        assert_eq!(
            engine_error(stderr, Some(1)),
            "cannot read \"banana\" as a time; try 15m (too short)"
        );
        let numbered = "Error: opening the store\n\nCaused by:\n    0: reading meta.db\n    1: permission denied\n";
        assert_eq!(
            engine_error(numbered, Some(1)),
            "opening the store (reading meta.db; permission denied)"
        );
    }

    #[test]
    fn a_meta_db_without_a_stores_tables_is_not_a_store() {
        for table in ["meta", "templates"] {
            let stderr = format!(
                "Error: no such table: {table}\n\nCaused by:\n    Error code 1: SQL logic error\n"
            );
            assert_eq!(engine_error(&stderr, Some(1)), store::NOT_A_STORE_DATABASE);
        }
    }

    #[test]
    fn a_panic_keeps_its_message_and_where_it_happened() {
        let stderr = "thread 'main' panicked at crates/query/src/scan.rs:412:9:\n\
                      attempt to subtract with overflow\n\
                      note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n";
        assert_eq!(
            engine_error(stderr, Some(101)),
            "The engine crashed: attempt to subtract with overflow (at crates/query/src/scan.rs:412:9)"
        );
        let multi = "thread 'main' panicked at src/a.rs:1:1:\nassertion `left == right` failed\n  left: 1\n right: 2\nnote: run with `RUST_BACKTRACE=1`\n";
        assert_eq!(
            engine_error(multi, Some(101)),
            "The engine crashed: assertion `left == right` failed left: 1 right: 2 (at src/a.rs:1:1)"
        );
        let one_line = "thread 'main' panicked at 'index out of bounds', src/b.rs:2:3\n";
        assert_eq!(
            engine_error(one_line, Some(101)),
            "The engine crashed: index out of bounds (at src/b.rs:2:3)"
        );
    }

    #[test]
    fn lines_logged_before_the_error_are_not_the_reason() {
        let stderr = "2026-10-23T10:00:00Z  WARN logpress: retention is off\n\
                      Error: /data is not a logpress data directory (no meta.db)\n";
        assert_eq!(
            engine_error(stderr, Some(1)),
            "/data is not a logpress data directory (no meta.db)"
        );
    }

    #[test]
    fn anything_else_is_its_first_paragraph() {
        let stderr = "error: unexpected argument '--frob' found\n  tip: to pass it as a value, use '-- --frob'\n\nUsage: logpress query [OPTIONS]\n";
        assert_eq!(
            engine_error(stderr, Some(2)),
            "error: unexpected argument '--frob' found tip: to pass it as a value, use '-- --frob'"
        );
    }

    #[test]
    fn a_long_reason_is_cut_to_a_bound() {
        let stderr = format!(
            "thread 'main' panicked at src/c.rs:1:1:\n{}\n",
            "é".repeat(5000)
        );
        let msg = engine_error(&stderr, Some(101));
        assert_eq!(msg.chars().count(), MAX_REASON);
        assert!(msg.starts_with("The engine crashed: éé"));
        assert!(msg.ends_with('…'));
        let fits = format!("Error: {}\n", "x".repeat(MAX_REASON));
        assert_eq!(engine_error(&fits, Some(1)), "x".repeat(MAX_REASON));
        let over = format!("Error: {}\n", "x".repeat(MAX_REASON + 1));
        let cut = engine_error(&over, Some(1));
        assert_eq!(cut.chars().count(), MAX_REASON);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn a_silent_failure_still_says_something() {
        assert_eq!(
            engine_error("", Some(3)),
            "The engine stopped with exit code 3 and gave no reason."
        );
        assert_eq!(
            engine_error("\n", None),
            "The engine was stopped before it answered."
        );
    }
}
