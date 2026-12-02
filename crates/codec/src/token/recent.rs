//! Segments a [`super::TokenSet`] tokenized recently. A segment's tokens
//! depend on its bytes alone, so a segment met again soon after is not
//! tokenized, hashed or looked up a second time: its tokens are in the set.
//!
//! Identifiers recur close together: a pod's name on every line it writes, a
//! trace id on every line of its trace.

/// Bytes in a slot: the segment's length, then up to 63 of its bytes.
const SLOT: usize = 64;

/// Slots, a power of two, so a hash's top bits pick one.
const SLOTS: usize = 256;

/// One segment a slot, in the slot a cheap hash of its bytes picks. A slot
/// holds the last segment that hashed to it; a segment too long for a slot,
/// or shorter than eight bytes, is never held.
#[derive(Clone)]
pub(super) struct Recent {
    slots: Box<[[u8; SLOT]; SLOTS]>,
}

/// Prints the size, never the segments.
impl std::fmt::Debug for Recent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recent")
            .field("slots", &SLOTS)
            .finish_non_exhaustive()
    }
}

impl Recent {
    /// Every slot empty.
    pub(super) fn new() -> Self {
        Recent {
            slots: Box::new([[0; SLOT]; SLOTS]),
        }
    }

    /// Whether `seg` is the segment its slot holds. When it is not, the slot
    /// holds it from now on, and the caller adds its tokens to the set.
    #[inline]
    pub(super) fn check_and_hold(&mut self, seg: &[u8]) -> bool {
        let (Some(head), Some(tail)) = (seg.first_chunk::<8>(), seg.last_chunk::<8>()) else {
            return false;
        };
        if seg.len() >= SLOT {
            return false;
        }
        let h = (u64::from_le_bytes(*head)
            ^ u64::from_le_bytes(*tail).rotate_left(29)
            ^ seg.len() as u64)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let slot = &mut self.slots[(h >> (64 - SLOTS.trailing_zeros())) as usize];
        let (len, held) = slot.split_at_mut(1);
        let held = &mut held[..seg.len()];
        if usize::from(len[0]) == seg.len() && *held == *seg {
            return true;
        }
        len[0] = seg.len() as u8;
        held.copy_from_slice(seg);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_segment_is_recognised_until_another_takes_its_slot() {
        let mut r = Recent::new();
        let a = b"0123456789abcdef";
        assert!(!r.check_and_hold(a));
        assert!(r.check_and_hold(a));
        // Different bytes, or the same bytes at another length, are not it.
        assert!(!r.check_and_hold(b"0123456789abcdee"));
        assert!(!r.check_and_hold(b"0123456789abcdef0"));
        // Find a segment that shares `a`'s slot and evict `a` with it.
        let rival = (0u32..)
            .map(|i| format!("{i:016x}"))
            .find(|t| {
                let mut probe = Recent::new();
                probe.check_and_hold(a);
                !probe.check_and_hold(t.as_bytes()) && !probe.check_and_hold(a)
            })
            .unwrap();
        let mut r = Recent::new();
        assert!(!r.check_and_hold(a));
        assert!(!r.check_and_hold(rival.as_bytes()));
        assert!(!r.check_and_hold(a), "evicted by {rival}");
    }

    #[test]
    fn short_and_long_segments_are_never_held() {
        let mut r = Recent::new();
        assert!(!r.check_and_hold(b"abc1234"));
        assert!(!r.check_and_hold(b"abc1234"));
        let long = [b'a'; SLOT];
        assert!(!r.check_and_hold(&long));
        assert!(!r.check_and_hold(&long));
        let longest = [b'a'; SLOT - 1];
        assert!(!r.check_and_hold(&longest));
        assert!(r.check_and_hold(&longest));
    }
}
