//! Reading a stored resource blob.
//!
//! A resource is stored as `key=value` pairs joined by `\u{1}`, matching what
//! the write path produces. This is the one place that defines what an absent
//! `service.name` means; a second definition elsewhere is how two readers end
//! up calling the same resource `unknown` in one place and `(none)` in
//! another.
//!
//! The raw read ([`attr`]) returns [`Option`] and applies no default; the
//! defaults live in named functions instead of being typed out at each call
//! site.
//!
//! Two distinct values exist for each field: the *stored* value, which is
//! what a resource interns to and what a person filters on (`--host ''`),
//! and the *label*, which is what a page prints for it (an empty cell under
//! a host column reads as a bug, not an answer). [`service`] and [`host`]
//! give the stored value; [`service_label`] and [`host_label`] give the
//! label. Every command that prints these buckets goes through the same
//! pair, so `--group-by host` and `summary facets --field host` cannot drift
//! apart.

/// The name a producer gets when it declares no `service.name`.
///
/// The OTLP receiver's default, and the one the block index stores: a
/// producer that omits the field keeps a bucket of its own instead of
/// merging into another service's.
pub const UNKNOWN_SERVICE: &str = "unknown";

/// One attribute out of a `\u{1}`-separated `key=value` resource blob.
///
/// `None` for a blob that is not UTF-8 or does not carry the key. A value may
/// itself contain `=`; only the first one separates.
pub fn attr<'a>(blob: &'a [u8], key: &str) -> Option<&'a str> {
    std::str::from_utf8(blob)
        .ok()?
        .split('\u{1}')
        .find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == key).then_some(v)
        })
}

/// The `service.name`, or [`UNKNOWN_SERVICE`] when there is none.
pub fn service(blob: &[u8]) -> &str {
    attr(blob, "service.name").unwrap_or(UNKNOWN_SERVICE)
}

/// The `host.name`, or `""` when there is none.
///
/// Empty, not `"unknown"` like [`service`]: a host is genuinely optional, so
/// an absent one is not a producer that failed to identify itself, and
/// naming it would invent a machine that does not exist.
pub fn host(blob: &[u8]) -> &str {
    attr(blob, "host.name").unwrap_or_default()
}

/// What a resource carrying no `host.name` is called on a page.
///
/// A label, not a value: these rows are still selected by the empty string
/// [`host`] returns (`--host ''`), which is what the `hosts` table stores.
/// `--group-by host` and `summary facets --field host` both print this
/// label, so it has to be one spelling.
///
/// `(none)` would read the same whether `host.name` was absent or literally
/// the string `none`; `(no host)` does not have that ambiguity.
pub const NO_HOST: &str = "(no host)";

/// The label a stored `service.name` reads as.
///
/// An empty value is the same claim as no value at all, so it reads as
/// [`UNKNOWN_SERVICE`]: the name the producer would have got had it left the
/// key out entirely.
pub fn service_label(stored: &str) -> &str {
    match stored {
        "" => UNKNOWN_SERVICE,
        s => s,
    }
}

/// The label a stored `host.name` reads as. See [`NO_HOST`].
pub fn host_label(stored: &str) -> &str {
    match stored {
        "" => NO_HOST,
        s => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOB: &[u8] = b"service.name=api\x01host.name=box-1\x01deployment=prod";

    #[test]
    fn an_attribute_is_read_by_its_whole_key() {
        assert_eq!(attr(BLOB, "service.name"), Some("api"));
        assert_eq!(attr(BLOB, "host.name"), Some("box-1"));
        assert_eq!(attr(BLOB, "deployment"), Some("prod"));
        assert_eq!(attr(BLOB, "absent"), None);
        // A prefix of a real key is not that key.
        assert_eq!(attr(BLOB, "service"), None);
    }

    #[test]
    fn a_value_may_contain_the_separator_between_key_and_value() {
        assert_eq!(attr(b"url=http://x/?a=b", "url"), Some("http://x/?a=b"));
    }

    #[test]
    fn the_two_defaults_differ_and_that_is_the_point() {
        assert_eq!(service(b"host.name=box-1"), UNKNOWN_SERVICE);
        assert_eq!(host(b"service.name=api"), "");
        assert_eq!(service(BLOB), "api");
        assert_eq!(host(BLOB), "box-1");
    }

    /// The label and the stored value are different strings; neither can
    /// stand in for the other.
    ///
    /// `--host '(no host)'` must not be how these rows are selected: a
    /// producer may send `host.name=(no host)`, and that host still has to
    /// be selectable by its own name. The filter value is the stored one,
    /// the empty string; only display goes through the label.
    #[test]
    fn the_label_is_not_the_value_that_selects_it() {
        assert_eq!(host(b"service.name=api"), "", "the stored value");
        assert_eq!(host_label(host(b"service.name=api")), NO_HOST);
        assert_ne!(NO_HOST, host(b"service.name=api"));
        // A host that really is called that is left alone.
        assert_eq!(host_label(NO_HOST), NO_HOST);
        assert_eq!(host_label("node-a"), "node-a");
    }

    /// A declared-but-empty `service.name` makes the same claim as an absent
    /// one, so it reads as the same name, not a blank cell.
    #[test]
    fn an_empty_service_name_reads_as_the_absent_one() {
        assert_eq!(service_label(service(b"host.name=box-1")), UNKNOWN_SERVICE);
        assert_eq!(service_label(service(b"service.name=")), UNKNOWN_SERVICE);
        assert_eq!(service_label("api"), "api");
    }

    #[test]
    fn a_blob_that_is_not_utf8_reads_as_absent_rather_than_panicking() {
        assert_eq!(attr(&[0xff, 0xfe], "service.name"), None);
        assert_eq!(service(&[0xff, 0xfe]), UNKNOWN_SERVICE);
    }
}
