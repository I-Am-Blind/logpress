//! Dev helper: show the masked form and extracted variables of each stdin line.
use logpress_codec::mask::mask;
use std::io::BufRead;

fn main() {
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let m = mask(&line);
        println!("IN   {line}");
        println!("MASK {}", m.text);
        for v in &m.vars {
            println!("  var[{:?}] len={} {:?}", v.ty, v.raw.len(), v.raw);
        }
        println!();
    }
}
