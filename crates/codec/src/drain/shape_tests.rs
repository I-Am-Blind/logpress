//! The compiled shape and the walk it compiles, checked against
//! each other.

use super::matcher::{compile_shape, Step};
use super::*;

/// The compiled shape is the walk it compiles, piece for piece.
///
/// `compile_shape` exists only to avoid `matches` re-deriving what
/// `for_each_piece_kind` already derives. If the two disagree, the query
/// filter and the renderer disagree about what a row says.
#[test]
fn the_compiled_shape_is_the_walk_it_replaces() {
    let cases = [
        "",
        "plain text",
        "<*>",
        "task <*> done",
        "<*> <*>",
        "key=<*><*> done",
        "a<#>b",
        "<#>",
        "cart <*> flushed by node-<*>.eu-west-<*>.internal in <*>",
        "trailing <*>",
        "<*> leading",
        "  double  spaces  ",
        "<#> then <*> then <#>",
    ];
    for t in cases {
        let (n_wild, n_mark) = slot_counts(t);
        let wilds: Vec<String> = (0..n_wild).map(|i| format!("W{i}")).collect();
        let marks: Vec<String> = (0..n_mark).map(|i| format!("M{i}")).collect();

        // What the walk yields.
        let mut want: Vec<String> = Vec::new();
        for_each_piece_kind(
            t,
            wilds.iter().map(String::as_str),
            marks.iter().map(String::as_str),
            |p| match p {
                Piece::Literal(l) => want.push(format!("L{l}")),
                Piece::Value(v) => want.push(format!("V{v}")),
            },
        )
        .expect("walk");

        // What the compiled shape yields.
        let shape = compile_shape(t);
        let mut got: Vec<String> = Vec::new();
        let (mut w, mut m) = (0usize, 0usize);
        for step in &shape {
            match *step {
                Step::Literal(a, b) => got.push(format!("L{}", &t[a as usize..b as usize])),
                Step::Wildcard => {
                    got.push(format!("V{}", wilds[w]));
                    w += 1;
                }
                Step::Marker => {
                    got.push(format!("V{}", marks[m]));
                    m += 1;
                }
            }
        }
        assert_eq!(got, want, "shape disagrees with the walk for {t:?}");
    }
}
