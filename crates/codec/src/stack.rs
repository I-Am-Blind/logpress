//! Multi-line body handling.
//!
//! A stack trace is a variable header line followed by frames that repeat
//! verbatim across thousands of events. Splitting the two lets the header go
//! through Drain like any other log line while the frame block is stored once,
//! keyed by hash, and costs 8 bytes per later occurrence.

use crate::hash::fnv1a64;

/// A body split into its header line and, if it looks like a stack, its frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitBody<'a> {
    pub header: &'a str,
    /// Everything after the first newline, excluding that newline.
    pub frames: Option<&'a str>,
}

/// Split a body into header and frames.
///
/// Only bodies whose continuation lines are mostly indented are treated as
/// stacks. Multi-line output that is not frame-shaped (pretty-printed JSON, a
/// SQL statement) would otherwise put one unique row per event in the stack
/// table, which is strictly worse than leaving it in the normal path.
pub fn split_stack(text: &str) -> SplitBody<'_> {
    let Some(nl) = text.find('\n') else {
        return SplitBody {
            header: text,
            frames: None,
        };
    };
    let (header, rest) = text.split_at(nl);
    let frames = &rest[1..];
    if frames.is_empty() {
        return SplitBody {
            header: text,
            frames: None,
        };
    }
    let lines: Vec<&str> = frames.split('\n').collect();
    let indented = lines
        .iter()
        .filter(|l| l.starts_with(' ') || l.starts_with('\t'))
        .count();
    // Half is enough: Go traces alternate an unindented function line with an
    // indented file line.
    if indented * 2 >= lines.len() {
        SplitBody {
            header,
            frames: Some(frames),
        }
    } else {
        SplitBody {
            header: text,
            frames: None,
        }
    }
}

/// Stable 64-bit identity of a frame block. Reaches disk; see SPEC.md.
pub fn frames_hash(frames: &str) -> u64 {
    fnv1a64(frames.as_bytes())
}

/// Rejoin what [`split_stack`] separated.
pub fn join_stack(header: &str, frames: &str) -> String {
    let mut s = String::with_capacity(header.len() + frames.len() + 1);
    s.push_str(header);
    s.push('\n');
    s.push_str(frames);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const JAVA: &str = "java.lang.NullPointerException: oops\n\tat com.foo.Bar.baz(Bar.java:42)\n\tat com.foo.Qux.run(Qux.java:7)";
    const GO: &str = "panic: bad\ngoroutine 1 [running]:\n\tmain.main()\n\t/x/main.go:5 +0x1d";

    #[test]
    fn splits_java_stack() {
        let s = split_stack(JAVA);
        assert_eq!(s.header, "java.lang.NullPointerException: oops");
        assert!(s.frames.unwrap().starts_with("\tat com.foo.Bar"));
        assert_eq!(join_stack(s.header, s.frames.unwrap()), JAVA);
    }

    #[test]
    fn splits_go_stack_with_mixed_indentation() {
        let s = split_stack(GO);
        assert_eq!(s.header, "panic: bad");
        assert_eq!(join_stack(s.header, s.frames.unwrap()), GO);
    }

    #[test]
    fn leaves_non_frame_multiline_alone() {
        // Pretty JSON: unindented closing brace lines dominate.
        let json = "{\n\"a\": 1,\n\"b\": 2\n}";
        assert_eq!(split_stack(json).frames, None);
        assert_eq!(split_stack("single line").frames, None);
        assert_eq!(split_stack("trailing newline\n").frames, None);
    }

    #[test]
    fn identical_frames_hash_identically() {
        let a = split_stack(JAVA).frames.unwrap();
        let other = "java.lang.NullPointerException: different message\n\tat com.foo.Bar.baz(Bar.java:42)\n\tat com.foo.Qux.run(Qux.java:7)";
        let b = split_stack(other).frames.unwrap();
        assert_eq!(
            frames_hash(a),
            frames_hash(b),
            "same frames must share a hash"
        );
    }
}
