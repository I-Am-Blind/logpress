//! The tokenizer's rules, and the proof that a filter never rules out a block
//! holding the needle.

use super::*;
use proptest::prelude::*;

const U1: &str = "550e8400-e29b-41d4-a716-446655440000";
const U2: &str = "123e4567-e89b-12d3-a456-426614174000";

fn toks(line: &str) -> Vec<String> {
    let mut v = Vec::new();
    for_each_token(line, |t| v.push(String::from_utf8(t.to_vec()).unwrap()));
    v.sort();
    v.dedup();
    v
}

fn sorted(mut v: Vec<&str>) -> Vec<String> {
    v.sort();
    v.into_iter().map(String::from).collect()
}

fn set_of(lines: &[&str]) -> TokenSet {
    let mut s = TokenSet::new();
    for l in lines {
        s.add_line(l);
    }
    s
}

/// Whether every usable token of `needle` is one `set` holds, exactly, with no
/// bloom in between to hide a missing token behind a false positive.
fn set_admits(set: &TokenSet, needle: &str) -> bool {
    NeedleTokens::of(needle)
        .keys
        .iter()
        .all(|k| set.keys.contains(k))
}

#[test]
fn a_uuid_inside_longer_hex_runs_is_found_and_so_are_the_runs() {
    let line = format!("abc123de{U1}ffff9");
    assert_eq!(
        toks(&line),
        sorted(vec![U1, "abc123de550e8400", "446655440000ffff9"])
    );
}

#[test]
fn a_bare_uuid_is_one_token_and_its_groups_are_not_hex_runs() {
    assert_eq!(toks(U1), sorted(vec![U1]));
    assert_eq!(toks(&format!("id={U1};")), sorted(vec![U1]));
}

#[test]
fn an_uppercase_uuid_is_stored_lowercased() {
    assert_eq!(toks(&U1.to_ascii_uppercase()), sorted(vec![U1]));
    assert_eq!(toks("ID=DEADBEEF00 ok"), sorted(vec!["deadbeef00"]));
}

#[test]
fn two_adjacent_uuids_are_both_found() {
    // Run together, the first one's last group and the second one's first
    // group make one twenty-digit run.
    assert_eq!(
        toks(&format!("{U1}{U2}")),
        sorted(vec![U1, U2, "446655440000123e4567"])
    );
    assert_eq!(toks(&format!("{U1} {U2}")), sorted(vec![U1, U2]));
    assert_eq!(toks(&format!("{U1}-{U2}")), sorted(vec![U1, U2]));
}

/// The case a leftmost, non-overlapping scan gets wrong: the second UUID
/// begins inside the first one's last group.
#[test]
fn overlapping_uuids_are_both_found() {
    let line = "aaaaaaaa-bbbb-cccc-dddd-eeee11112222-3333-4444-5555-666666666666";
    let second = "11112222-3333-4444-5555-666666666666";
    let t = toks(line);
    assert!(t.contains(&"aaaaaaaa-bbbb-cccc-dddd-eeee11112222".to_string()));
    assert!(t.contains(&second.to_string()));
    let set = set_of(&[line]);
    assert!(set_admits(&set, second));
    assert!(set_admits(&set, &format!("x{second}")));
}

#[test]
fn hex_runs_at_the_line_edges_are_tokens() {
    assert_eq!(toks("deadbeef1 x"), sorted(vec!["deadbeef1"]));
    assert_eq!(toks("x 1234abcd"), sorted(vec!["1234abcd"]));
    assert_eq!(toks("1234abcd"), sorted(vec!["1234abcd"]));
}

#[test]
fn a_run_must_be_eight_long() {
    assert!(toks("x abc1234 y").is_empty());
    assert_eq!(toks("x abc12345 y"), sorted(vec!["abc12345"]));
}

#[test]
fn a_run_needs_a_digit_and_a_letter() {
    assert!(toks("pid 12345678901 started").is_empty());
    assert!(toks("x deadbeefcafe y").is_empty());
    assert!(toks("x DEADBEEFCAFE y").is_empty());
}

#[test]
fn utf8_around_a_token_bounds_it() {
    assert_eq!(toks("é1234abcdé"), sorted(vec!["1234abcd"]));
    assert_eq!(toks("日本deadbeef00日本"), sorted(vec!["deadbeef00"]));
    assert_eq!(toks(&format!("→{U1}←")), sorted(vec![U1]));
}

/// A run that is longer than a UUID's group but ends at its dash is not that
/// group, so it is a run of its own.
#[test]
fn a_run_that_overhangs_a_uuid_group_is_a_token() {
    let line = format!("a{U1}f");
    assert_eq!(toks(&line), sorted(vec![U1, "a550e8400", "446655440000f"]));
}

#[test]
fn a_needle_uuid_is_usable_anywhere() {
    assert_eq!(NeedleTokens::of(U1).len(), 1);
    assert_eq!(NeedleTokens::of(&format!("id={U1}")).len(), 1);
    assert_eq!(NeedleTokens::of(&format!("{U1} done")).len(), 1);
    assert_eq!(NeedleTokens::of(&format!("ab{U1}cd")).len(), 1);
    assert_eq!(
        NeedleTokens::of(&U1.to_ascii_uppercase()),
        NeedleTokens::of(U1)
    );
}

#[test]
fn a_needle_hex_run_at_an_edge_is_not_usable() {
    assert!(NeedleTokens::of("deadbeef12").is_empty());
    assert!(NeedleTokens::of("x deadbeef12").is_empty());
    assert!(NeedleTokens::of("deadbeef12 x").is_empty());
}

#[test]
fn a_bounded_needle_hex_run_is_usable() {
    assert_eq!(NeedleTokens::of("x deadbeef12 y").len(), 1);
    assert_eq!(NeedleTokens::of("req=DEADBEEF12;").len(), 1);
    // Too short, or not mixed: bounded but still not a token.
    assert!(NeedleTokens::of("x abc1234 y").is_empty());
    assert!(NeedleTokens::of("x 12345678 y").is_empty());
}

/// An eight-digit run followed by what could be the rest of a UUID may be that
/// UUID's first group in the line, which the line does not store as a run.
#[test]
fn a_needle_run_that_may_open_a_uuid_is_not_usable() {
    assert!(NeedleTokens::of("x deadbee1-12").is_empty());
    assert!(NeedleTokens::of("/deadbee1-").is_empty());
    assert_eq!(NeedleTokens::of("x deadbee1-zz").len(), 1);
    assert_eq!(NeedleTokens::of("x deadbee1-1234_").len(), 1);
}

/// The mirror case: a twelve-digit run after what could be the front of a UUID.
#[test]
fn a_needle_run_that_may_close_a_uuid_is_not_usable() {
    assert!(NeedleTokens::of("-deadbeef12ab-q").is_empty());
    assert!(NeedleTokens::of("a716-deadbeef12ab q").is_empty());
    assert_eq!(NeedleTokens::of("q-deadbeef12ab-q").len(), 1);
    let line = "aaaaaaaa-bbbb-cccc-dddd-deadbeef12ab-q";
    assert!(set_admits(&set_of(&[line]), "-deadbeef12ab-q"));
}

#[test]
fn a_filter_rules_out_a_block_without_the_needles_token() {
    let s = set_of(&[
        &format!("GET /api/v1/shipments/{U1} 200"),
        "worker 7f3a9c21b0 done",
    ]);
    let f = s.filter();
    assert!(f.may_contain(&NeedleTokens::of(&format!("/shipments/{U1}"))));
    assert!(f.may_contain(&NeedleTokens::of(" 7f3a9c21b0 ")));
    assert!(!f.may_contain(&NeedleTokens::of(&format!("/shipments/{U2}"))));
    // No usable token: never ruled out.
    assert!(f.may_contain(&NeedleTokens::of("shipments")));
}

#[test]
fn an_empty_filter_rules_out_any_needle_with_a_token() {
    let s = set_of(&["no identifiers here", "pid 12345678"]);
    let f = s.filter();
    assert_eq!(f, TokenFilter::Empty);
    assert!(!f.may_contain(&NeedleTokens::of(U1)));
    assert!(f.may_contain(&NeedleTokens::of("identifiers")));
}

#[test]
fn an_incomplete_filter_rules_out_nothing() {
    let mut s = set_of(&[U1]);
    s.mark_incomplete();
    s.add_line("more");
    let f = s.filter();
    assert_eq!(f, TokenFilter::Incomplete);
    assert!(f.may_contain(&NeedleTokens::of(U2)));
}

#[test]
fn encode_decode_roundtrip() {
    for f in [
        TokenFilter::Incomplete,
        TokenFilter::Empty,
        set_of(&[U1, "x deadbeef00 y"]).filter(),
    ] {
        let back = TokenFilter::decode(&f.encode()).unwrap();
        assert_eq!(f, back);
    }
    assert_eq!(TokenFilter::Incomplete.encode().len(), 2);
    assert_eq!(TokenFilter::Empty.encode().len(), 2);
}

#[test]
fn a_filter_that_will_not_decode_is_an_error_not_a_guess() {
    assert!(TokenFilter::decode(&[]).is_err());
    assert!(TokenFilter::decode(&[VERSION]).is_err());
    assert!(TokenFilter::decode(&[VERSION + 1, FLAG_COMPLETE | FLAG_EMPTY]).is_err());
    assert!(TokenFilter::decode(&[VERSION, FLAG_EMPTY]).is_err());
    assert!(TokenFilter::decode(&[VERSION, 0, 1]).is_err());
    assert!(TokenFilter::decode(&[VERSION, FLAG_COMPLETE]).is_err());
    let mut long = set_of(&[U1]).filter().encode();
    long.push(0);
    assert!(TokenFilter::decode(&long).is_err());
}

#[test]
fn a_filter_is_sized_to_its_distinct_tokens_under_the_ceiling() {
    let small = set_of(&[U1]).filter().encode().len();
    let lines: Vec<String> = (0..10_000u32).map(|i| format!("id {i:08}abcd")).collect();
    let mut s = TokenSet::new();
    for l in &lines {
        s.add_line(l);
        s.add_line(l);
    }
    assert_eq!(s.len(), 10_000);
    let big = s.filter().encode().len();
    // 9.585 bits a token at 1%.
    assert!((11_000..13_000).contains(&big), "{big} bytes");
    assert!(small < 16, "{small} bytes");
    let huge = Bloom::with_capacity_max(10_000_000, FILTER_FP, FILTER_MAX_BITS);
    // One byte of `k` and four of varint `m_bits` precede the bits.
    assert_eq!(huge.encoded_len() - 5, (FILTER_MAX_BITS / 8) as usize);
}

/// However a line is cut into pieces, the tokens are the whole line's.
#[test]
fn pieces_yield_the_tokens_of_the_whole_line() {
    let line = format!("GET /x/{U1}?q=DEADbeef00&r={U2}{U1} 1234abcd");
    for cut in 0..=line.len() {
        for cut2 in cut..=line.len() {
            if !(line.is_char_boundary(cut) && line.is_char_boundary(cut2)) {
                continue;
            }
            let mut split = TokenSet::new();
            {
                let mut l = split.line();
                l.push(&line[..cut]);
                l.push("");
                l.push(&line[cut..cut2]);
                l.push(&line[cut2..]);
            }
            let whole = set_of(&[&line]);
            assert_eq!(split.keys, whole.keys, "cut at {cut}, {cut2}");
        }
    }
}

#[test]
fn a_token_does_not_span_two_lines() {
    let s = set_of(&["x deadbeef", "00 y"]);
    assert!(s.is_empty());
}

/// A small deterministic generator, so the exhaustive test below needs no
/// seed to reproduce.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn hex(&mut self, n: usize) -> String {
        const H: &[u8] = b"0123456789abcdefABCDEF";
        (0..n).map(|_| H[self.below(H.len())] as char).collect()
    }
    fn uuid(&mut self) -> String {
        format!(
            "{}-{}-{}-{}-{}",
            self.hex(8),
            self.hex(4),
            self.hex(4),
            self.hex(4),
            self.hex(12)
        )
    }
}

/// A line built from the pieces that make the rules hard: UUIDs, two UUIDs
/// sharing digits, runs of every length near the threshold, dashes, and
/// separators of one byte and of several.
fn gen_line(r: &mut Rng) -> String {
    let mut s = String::new();
    let parts = 1 + r.below(8);
    for _ in 0..parts {
        match r.below(10) {
            0 | 1 => s.push_str(&r.uuid()),
            2 => {
                // Two UUIDs, the second starting inside the first's last group.
                let a = r.uuid();
                let b = r.uuid();
                let keep = 28 + r.below(9);
                s.push_str(&a[..keep]);
                s.push_str(&b);
            }
            3 | 4 => {
                let n = 4 + r.below(14);
                s.push_str(&r.hex(n));
            }
            5 => s.push('-'),
            6 => {
                let n = 1 + r.below(12);
                let d: String = (0..n).map(|_| (b'0' + r.below(10) as u8) as char).collect();
                s.push_str(&d);
            }
            7 => s.push_str(["é", "日", "→"][r.below(3)]),
            _ => s.push([' ', '/', '=', 'x', 'g', '_', ':'][r.below(7)]),
        }
    }
    s
}

/// The no-false-negative proof: for every substring of every line of a block,
/// every usable needle token is one the block's lines yielded. Checked against
/// the exact set of tokens, so a bloom's false positives cannot mask a miss,
/// and then against the encoded filter.
#[test]
fn every_substring_of_every_line_is_admitted() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let mut needles_with_tokens = 0u64;
    for _block in 0..40 {
        let lines: Vec<String> = (0..20).map(|_| gen_line(&mut r)).collect();
        let mut set = TokenSet::new();
        for l in &lines {
            set.add_line(l);
        }
        let filter = TokenFilter::decode(&set.filter().encode()).unwrap();
        for l in &lines {
            for i in 0..l.len() {
                if !l.is_char_boundary(i) {
                    continue;
                }
                for j in i + 1..=l.len() {
                    if !l.is_char_boundary(j) {
                        continue;
                    }
                    let needle = &l[i..j];
                    let nt = NeedleTokens::of(needle);
                    needles_with_tokens += u64::from(!nt.is_empty());
                    assert!(
                        nt.keys.iter().all(|k| set.keys.contains(k)),
                        "needle {needle:?} of line {l:?} has a token the line did not yield"
                    );
                    assert!(filter.may_contain(&nt), "{needle:?} ruled out of its block");
                }
            }
        }
    }
    // The test is only worth its time if a good share of its needles had a
    // token to rule a block out with.
    assert!(needles_with_tokens > 10_000, "{needles_with_tokens}");
}

/// The definition in the module docs read literally, one byte at a time: the
/// line is lowercased and cut into segments, every 36-byte window of a segment
/// is tested for a UUID, and every dash-free run of it for a hex run.
fn reference_toks(line: &str) -> Vec<String> {
    let lower = line.to_ascii_lowercase().into_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut keep = |t: &[u8]| out.push(String::from_utf8(t.to_vec()).unwrap());
    for seg in lower.split(|&b| !in_segment(b)) {
        if seg.len() >= UUID_LEN {
            for i in 0..=seg.len() - UUID_LEN {
                if uuid_at(&seg[i..]) {
                    keep(&seg[i..i + UUID_LEN]);
                }
            }
        }
        let mut start = 0;
        for run in seg.split(|&b| b == b'-') {
            let end = start + run.len();
            let group = (run.len() == FIRST_GROUP && uuid_at(&seg[start..]))
                || (run.len() == LAST_GROUP && end >= UUID_LEN && uuid_at(&seg[end - UUID_LEN..]));
            if run.len() >= MIN_RUN && mixed(run) && !group {
                keep(run);
            }
            start = end + 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Lines of every shape `gen_line` makes, some of them long enough that their
/// segments run past several words, each in its own case and in upper case.
fn gen_lines(r: &mut Rng, n: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for _ in 0..n {
        let mut l = gen_line(r);
        if r.below(4) == 0 {
            l.push_str(&gen_line(r));
            l.push_str(&gen_line(r));
        }
        lines.push(l.to_ascii_uppercase());
        lines.push(l);
    }
    lines
}

#[test]
fn the_scan_yields_what_a_byte_at_a_time_reading_does() {
    let mut r = Rng(0x2545_f491_4f6c_dd1d);
    let mut with_tokens = 0;
    for l in gen_lines(&mut r, 20_000) {
        let want = reference_toks(&l);
        with_tokens += usize::from(!want.is_empty());
        assert_eq!(toks(&l), want, "{l:?}");
        let mut set = TokenSet::new();
        set.add_line(&l);
        let keys: FxHashSet<BloomKey> = want.iter().map(|t| BloomKey::of(t.as_bytes())).collect();
        assert_eq!(set.keys, keys, "{l:?}");
    }
    assert!(with_tokens > 10_000, "{with_tokens}");
}

/// Feed `l` to `set` as one line, cut at up to five random char boundaries,
/// empty pieces included. Returns the cuts.
fn feed_in_pieces(r: &mut Rng, set: &mut TokenSet, l: &str) -> Vec<usize> {
    let mut cuts: Vec<usize> = (0..r.below(6))
        .map(|_| r.below(l.len() + 1))
        .filter(|&c| l.is_char_boundary(c))
        .collect();
    cuts.sort_unstable();
    let mut line = set.line();
    let mut from = 0;
    for &c in &cuts {
        line.push(&l[from..c]);
        from = c;
    }
    line.push(&l[from..]);
    cuts
}

/// A line cut anywhere, any number of times, empty pieces included, yields the
/// tokens of the whole line.
#[test]
fn any_cut_into_pieces_yields_the_tokens_of_the_whole_line() {
    let mut r = Rng(0x6a09_e667_f3bc_c908);
    for l in gen_lines(&mut r, 5_000) {
        let whole = set_of(&[&l]);
        for _ in 0..8 {
            let mut split = TokenSet::new();
            let cuts = feed_in_pieces(&mut r, &mut split, &l);
            assert_eq!(split.keys, whole.keys, "{l:?} cut at {cuts:?}");
        }
    }
}

/// `l` with each ASCII letter in a case of its own.
fn mixed_case(r: &mut Rng, l: &str) -> String {
    l.chars()
        .map(|c| match r.below(2) {
            0 => c.to_ascii_uppercase(),
            _ => c.to_ascii_lowercase(),
        })
        .collect()
}

/// A block's set holds exactly the tokens a byte-at-a-time reading finds in
/// its lines, however each line is fed (whole, or cut at random points),
/// and however often a line comes back, in whatever case. Every substring of
/// every line is then admitted by the set, with no bloom between them, and by
/// the block's encoded filter.
///
/// A line that comes back finds its segments in [`Recent`], so this is the
/// test of that cache standing in for the tokens it skips.
#[test]
fn a_block_of_repeated_lines_holds_every_token_however_they_are_fed() {
    let mut r = Rng(0xbb67_ae85_84ca_a73b);
    let mut needles_with_tokens = 0u64;
    for _block in 0..300 {
        let n = 1 + r.below(3);
        let distinct = gen_lines(&mut r, n);
        let lines: Vec<String> = (0..4 + r.below(24))
            .map(|_| {
                let l = distinct[r.below(distinct.len())].clone();
                match r.below(3) {
                    0 => mixed_case(&mut r, &l),
                    _ => l,
                }
            })
            .collect();
        let mut set = TokenSet::new();
        let mut want: FxHashSet<BloomKey> = FxHashSet::default();
        for l in &lines {
            want.extend(reference_toks(l).iter().map(|t| BloomKey::of(t.as_bytes())));
            match r.below(2) {
                0 => set.add_line(l),
                _ => {
                    feed_in_pieces(&mut r, &mut set, l);
                }
            }
        }
        assert_eq!(set.keys, want, "{lines:?}");

        let filter = TokenFilter::decode(&set.filter().encode()).unwrap();
        // A needle's tokens are taken lowercased, so a line's substrings are
        // the same needles in every case it comes in.
        let mut asked: FxHashSet<String> = FxHashSet::default();
        for l in &lines {
            if !asked.insert(l.to_ascii_lowercase()) {
                continue;
            }
            for i in (0..l.len()).filter(|&i| l.is_char_boundary(i)) {
                for j in (i + 1..=l.len()).filter(|&j| l.is_char_boundary(j)) {
                    let needle = &l[i..j];
                    let nt = NeedleTokens::of(needle);
                    needles_with_tokens += u64::from(!nt.is_empty());
                    assert!(
                        nt.keys.iter().all(|k| set.keys.contains(k)),
                        "needle {needle:?} of line {l:?} has a token the block did not yield"
                    );
                    assert!(filter.may_contain(&nt), "{needle:?} ruled out of its block");
                }
            }
        }
    }
    assert!(needles_with_tokens > 10_000, "{needles_with_tokens}");
}

/// Lines fed one after another through pieces leave nothing open between them.
#[test]
fn a_line_fed_in_pieces_does_not_run_into_the_next() {
    let mut set = TokenSet::new();
    {
        let mut line = set.line();
        line.push("x ");
        line.push("deadbeef");
    }
    {
        let mut line = set.line();
        line.push("00");
        line.push(" y");
    }
    assert!(set.is_empty());
    {
        let mut line = set.line();
        line.push("id=");
        line.push(&U1.to_ascii_uppercase()[..10]);
        line.push(&U1.to_ascii_uppercase()[10..]);
    }
    assert_eq!(set.keys, set_of(&[U1]).keys);
}

proptest! {
    #[test]
    fn a_line_admits_every_substring(
        line in "([0-9a-fA-F]{1,14}|-|[ /=xé]|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}){1,10}",
        i in 0usize..200,
        len in 1usize..80,
    ) {
        let set = set_of(&[&line]);
        let mut i = i.min(line.len());
        while !line.is_char_boundary(i) { i -= 1; }
        let mut j = (i + len).min(line.len());
        while !line.is_char_boundary(j) { j -= 1; }
        let needle = &line[i..j];
        prop_assert!(set_admits(&set, needle), "{:?} of {:?}", needle, line);
    }
}
