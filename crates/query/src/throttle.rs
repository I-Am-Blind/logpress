//! Making a wrong token cost something.
//!
//! `api::credential::authorised` compares the bearer token in constant
//! time, which closes the timing side channel but leaves the token's
//! *space* open to exhaustion: a wrong guess costs nothing on its own, and
//! a caller that can reach the port gets as many as the server can answer
//! 401s. This module is what makes a guess cost something.
//!
//! # A delay that grows, not a lockout
//!
//! A counter that refuses an address forever after N failures is a weapon
//! against the operator: behind the reverse proxy this API runs behind,
//! every client can share one address, so locking an address out can lock
//! out a real client too. The penalty is instead a delay, doubling per
//! failure, capped at `MAX_DELAY`, and cleared by one success. The worst
//! an attacker sharing an address with a real client can inflict is
//! `MAX_DELAY` on that client's next request, once.
//!
//! The cap means the guess rate never reaches zero: it floors at one
//! attempt per `MAX_DELAY`, meaningless against the 256-bit token
//! `logpress auth token` mints, but real against a weak hand-chosen one.
//!
//! # Scheduled, not slept
//!
//! Failing and then sleeping before answering throttles one connection,
//! not one attacker: a thousand connections opened at once all sleep
//! concurrently, so the guess rate is unchanged. So the state per address
//! is a *time*, not a duration: `Entry::next_allowed` is the earliest
//! moment the next attempt is answered, and [`Throttle::reserve`] moves it
//! further out as it hands each attempt a place in the queue. An arrival
//! that would wait longer than `MAX_DELAY` to reach the front is refused
//! outright with a 429 instead of parked, so a flood costs the attacker a
//! refusal per packet, not us a connection slot.
//!
//! # Which connections are counted
//!
//! Network ones, keyed by address without the port (see [`key_for`]); the
//! port changes every connection, so counting it would count nothing.
//!
//! A Unix socket peer is not throttled: filesystem permissions are the
//! access control there (see `Server::bind`), and every Unix peer renders
//! as the same socket path, so throttling one would let one hostile local
//! process delay every legitimate local client.

use logpress_wire::transport;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Failures from one address that cost nothing.
///
/// Three, so a typo, a stale token in a script, and one probe are all
/// free. The number is small: the patience this buys is for a person
/// pasting a token, and one who gets it wrong four times is not getting
/// it right on the fifth inside 250 ms.
const FREE_ATTEMPTS: u32 = 3;

/// What the first penalised attempt waits. Every further failure doubles it.
///
/// 250 ms is under the threshold at which a human notices a slow request,
/// so the first operator to fumble a token pays nothing perceptible,
/// while an attacker making millions of requests is on the doubling curve
/// from the same moment.
const BASE_DELAY: Duration = Duration::from_millis(250);

/// The longest any one attempt waits, and so the interval one address is
/// eventually limited to.
///
/// Eight seconds, which is six doublings from `BASE_DELAY` and reached on
/// the ninth consecutive failure. Long enough that guessing is over; short
/// enough that an operator who shares an address with whoever was guessing
/// waits once and gets on with their day.
const MAX_DELAY: Duration = Duration::from_secs(8);

/// `MAX_DELAY` as the `Retry-After` header spells it. Pinned by a test to
/// the constant above, because a header that lies about the wait is worse than
/// no header.
pub const RETRY_AFTER: &str = "8";

/// How long an address is remembered after its last failure.
///
/// Ten minutes. Not a security parameter (nothing stops an attacker
/// pausing for eleven); it just keeps the map from being a log of every
/// address that ever mistyped a token. It lets slip one `FREE_ATTEMPTS`
/// burst per ten minutes per address, which is not a guessing strategy.
const FORGET_AFTER: Duration = Duration::from_secs(600);

/// Addresses remembered at once.
///
/// The map is the one thing here an attacker can make grow, so it has a
/// ceiling: entries are pruned when they go stale and the least-penalised one
/// is evicted when the ceiling is reached anyway. 4,096 entries of a short
/// string and three words is on the order of a hundred kilobytes, which is
/// well under the 80 KiB *per connection* the connection cap already budgets.
const MAX_TRACKED: usize = 4_096;

/// What one address has done lately.
#[derive(Debug)]
struct Entry {
    /// Consecutive failures. Reset to nothing by a success, which removes the
    /// entry entirely.
    failures: u32,
    /// The earliest moment the next attempt from this address is answered.
    ///
    /// An instant, not a duration: two attempts arriving together get two
    /// different places in the queue, where two attempts each told to
    /// "wait 8 seconds" would get the same one.
    next_allowed: Instant,
    /// When the last failure was, for [`Throttle::forget_stale`].
    last_failure: Instant,
}

/// What an attempt from one address is allowed to do.
#[derive(Debug)]
pub enum Reservation {
    /// Answer it now. The address has no penalty outstanding.
    Now,
    /// Answer it after this long.
    After(Duration),
    /// Do not answer it at all. The queue for this address is already deeper
    /// than `MAX_DELAY`, so parking this one would hold a connection open
    /// for longer than the penalty it is serving.
    TooMany,
}

/// Failed authentication attempts, by address.
#[derive(Debug)]
pub struct Throttle {
    free: u32,
    base: Duration,
    max: Duration,
    /// Only addresses that have failed appear here. A request that succeeds,
    /// or one from an address with a clean record, allocates nothing.
    seen: Mutex<HashMap<String, Entry>>,
}

// `new_without_default` is the third lint a library emits and a binary cannot:
// it only fires on a type something outside the crate can name. The defaults
// are the constants above, which is what `new` already means.
impl Default for Throttle {
    fn default() -> Throttle {
        Throttle::new()
    }
}

impl Throttle {
    pub fn new() -> Throttle {
        Throttle::with(FREE_ATTEMPTS, BASE_DELAY, MAX_DELAY)
    }

    /// A throttle on a schedule of the caller's choosing, so the tests can
    /// assert the shape of the curve without waiting out eight seconds of it.
    fn with(free: u32, base: Duration, max: Duration) -> Throttle {
        Throttle {
            free,
            base,
            max,
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Take this attempt's place in the queue for `key`.
    ///
    /// Called *before* the token is compared, not after it fails: that is
    /// the only ordering that limits a guess rate, since a penalty applied
    /// after the comparison is one every parallel guess has already
    /// escaped. The cost is that a client holding the right token from a
    /// penalised address waits too, bounded by `MAX_DELAY` and ended for
    /// good by that client's success.
    pub fn reserve(&self, key: &str) -> Reservation {
        let now = Instant::now();
        let mut seen = self.seen();
        // No entry means no failures, which is the common case and the one
        // that must stay free.
        let Some(e) = seen.get_mut(key) else {
            return Reservation::Now;
        };
        let delay = self.delay_after(e.failures);
        if delay.is_zero() {
            return Reservation::Now;
        }
        let start = e.next_allowed.max(now);
        let wait = start.saturating_duration_since(now);
        if wait > self.max {
            return Reservation::TooMany;
        }
        // Whoever arrives next queues behind this attempt, not beside it.
        e.next_allowed = start + delay;
        if wait.is_zero() {
            Reservation::Now
        } else {
            Reservation::After(wait)
        }
    }

    /// Record a wrong or missing token from `key`, and say how long the next
    /// attempt from it will wait.
    ///
    /// The returned pair is what the refusal logs: the count is what makes one
    /// fumbled paste distinguishable from a campaign in the log, and neither
    /// number is reported to the caller, who is told only that the token was
    /// bad.
    pub fn failed(&self, key: &str) -> (u32, Duration) {
        let now = Instant::now();
        let mut seen = self.seen();
        self.forget_stale(&mut seen, now);
        let e = seen.entry(key.to_string()).or_insert(Entry {
            failures: 0,
            next_allowed: now,
            last_failure: now,
        });
        e.failures = e.failures.saturating_add(1);
        e.last_failure = now;
        let delay = self.delay_after(e.failures);
        // `max`, not assignment: `reserve` may already have queued
        // attempts past this point, and shortening the queue under them
        // would let a flood undo its own penalty by failing faster.
        e.next_allowed = e.next_allowed.max(now + delay);
        (e.failures, delay)
    }

    /// Forget `key` entirely, because it just proved it holds the token.
    ///
    /// One success clears the whole penalty instead of decrementing it. An
    /// attacker cannot reach this branch without the token, and by the time
    /// they can, the counter is the least of it.
    pub fn succeeded(&self, key: &str) {
        self.seen().remove(key);
    }

    /// What an address waits after this many consecutive failures.
    ///
    /// Zero through the free attempts, then `BASE_DELAY` doubling per
    /// failure, capped at `MAX_DELAY`.
    fn delay_after(&self, failures: u32) -> Duration {
        let over = failures.saturating_sub(self.free);
        if over == 0 {
            return Duration::ZERO;
        }
        // The exponent is bounded before the shift, not after: the count
        // is an attacker's to raise, and `1 << 32` panics in debug and is
        // wrong in release.
        let steps = (over - 1).min(31);
        let grown = self.base.saturating_mul(1u32 << steps);
        grown.min(self.max)
    }

    /// Drop addresses that have been quiet longer than [`FORGET_AFTER`], and
    /// make room if the ceiling is reached anyway.
    ///
    /// Called only from [`Throttle::failed`], because that is the only path
    /// that can grow the map, and the cost of a scan is paid by the caller
    /// whose failure is making it necessary.
    fn forget_stale(&self, seen: &mut HashMap<String, Entry>, now: Instant) {
        if seen.len() < MAX_TRACKED / 2 {
            return;
        }
        seen.retain(|_, e| now.saturating_duration_since(e.last_failure) < FORGET_AFTER);
        while seen.len() >= MAX_TRACKED {
            // The least-penalised entry goes: it is the one whose loss returns
            // the fewest free attempts to whoever was using it, and an address
            // deep in the curve is the one worth remembering.
            let Some(victim) = seen
                .iter()
                .min_by_key(|(_, e)| (e.failures, e.last_failure))
                .map(|(k, _)| k.clone())
            else {
                return;
            };
            seen.remove(&victim);
        }
    }

    /// The map, with a poisoned lock taken, not propagated.
    ///
    /// A panic while this was held would leave the counters in whatever
    /// state they were in, which is a wrong throttle. Refusing to serve
    /// queries afterwards would be a wrong server, and that is worse.
    fn seen(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The address a failure counts against, or `None` for a connection this
/// does not throttle.
///
/// Derived from [`transport::Source`]'s rendering, not from a `SocketAddr`:
/// that rendering is the type's public surface and a refusal already
/// prints it, so the string in the log and the key in the map are the
/// same string, with one grammar to grep for instead of two.
/// `a_network_source_keys_on_the_address_without_the_port` pins the parse
/// against a real accepted connection, so a change to that rendering fails
/// a test here instead of silently giving every connection its own
/// counter.
///
/// The port is dropped: a client picks a fresh ephemeral port per
/// connection, so a counter that kept it would never reuse a key.
///
/// Only a network source is keyed; a Unix socket peer returns `None` here
/// (see the module doc for why). `Source::default` renders as `wal`, the
/// write-ahead log connection the writer rebuilds, and cannot appear here:
/// this server only sees what its own listener accepted.
pub fn key_for(source: &transport::Source) -> Option<String> {
    if !source.is_network() {
        return None;
    }
    let who = source.to_string();
    let addr = who.strip_prefix("tcp:").unwrap_or(&who);
    // `SocketAddr` renders IPv6 bracketed, so the last colon separates the
    // port in both families and nothing has to know which one this is.
    Some(match addr.rsplit_once(':') {
        Some((host, _port)) => host.to_string(),
        None => addr.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The curve, at every point that has a reason: free attempts cost
    /// nothing, the first penalty is the base, it doubles, and it stops.
    #[test]
    fn the_delay_is_free_then_doubles_then_stops_growing() {
        let t = Throttle::with(3, Duration::from_millis(250), Duration::from_secs(8));
        for f in 0..=3 {
            assert_eq!(t.delay_after(f), Duration::ZERO, "failure {f} must be free");
        }
        assert_eq!(t.delay_after(4), Duration::from_millis(250));
        assert_eq!(t.delay_after(5), Duration::from_millis(500));
        assert_eq!(t.delay_after(6), Duration::from_secs(1));
        assert_eq!(t.delay_after(7), Duration::from_secs(2));
        assert_eq!(t.delay_after(8), Duration::from_secs(4));
        assert_eq!(t.delay_after(9), Duration::from_secs(8));
        // Stays there, not overflowing, on a number an attacker chooses by
        // continuing to guess.
        assert_eq!(t.delay_after(10), Duration::from_secs(8));
        assert_eq!(t.delay_after(1_000), Duration::from_secs(8));
        assert_eq!(t.delay_after(u32::MAX), Duration::from_secs(8));
    }

    /// The header must agree with the constant, or a client that honours it
    /// retries into a refusal.
    #[test]
    fn the_retry_after_header_is_the_cap_it_claims_to_be() {
        assert_eq!(
            RETRY_AFTER.parse::<u64>().expect("Retry-After is seconds"),
            MAX_DELAY.as_secs()
        );
    }

    /// The Nth consecutive failure from one address is delayed, and a success
    /// puts the address back to nothing.
    #[test]
    fn consecutive_failures_are_delayed_and_a_success_forgets_them() {
        let t = Throttle::with(3, Duration::from_millis(10), Duration::from_millis(80));
        for _ in 0..3 {
            assert!(matches!(t.reserve("10.0.0.1"), Reservation::Now));
            assert_eq!(t.failed("10.0.0.1").1, Duration::ZERO);
        }
        // The fourth failure is the first that costs, and the fifth attempt is
        // the first that waits for it.
        assert_eq!(t.failed("10.0.0.1").0, 4);
        assert!(matches!(
            t.reserve("10.0.0.1"),
            Reservation::After(d) if d > Duration::ZERO
        ));

        // Another address is untouched by any of it.
        assert!(matches!(t.reserve("10.0.0.2"), Reservation::Now));

        t.succeeded("10.0.0.1");
        assert!(matches!(t.reserve("10.0.0.1"), Reservation::Now));
        assert_eq!(
            t.failed("10.0.0.1").0,
            1,
            "a success must reset the count and not merely pause it"
        );
    }

    /// A flood from one address is refused, not parked: that is what stops
    /// the delay from being paid in connection slots instead of time.
    #[test]
    fn a_burst_from_one_address_is_refused_rather_than_queued_without_bound() {
        let t = Throttle::with(0, Duration::from_secs(8), Duration::from_secs(8));
        t.failed("10.0.0.3");
        // One attempt takes the place the failure just reserved; every other
        // arrival would have to wait past the cap to reach the front, and is
        // told to come back instead of being parked on a connection.
        let mut queued = 0;
        let mut refused = 0;
        for _ in 0..50 {
            match t.reserve("10.0.0.3") {
                Reservation::After(_) => queued += 1,
                Reservation::TooMany => refused += 1,
                Reservation::Now => panic!("a penalised address must not be answered now"),
            }
        }
        assert_eq!(queued, 1, "a burst must not hold connections open in bulk");
        assert_eq!(refused, 49);
    }

    /// The map is the one thing a stranger can make grow, so it has a
    /// ceiling, and reaching it evicts instead of accumulating.
    #[test]
    fn the_map_does_not_grow_without_bound() {
        let t = Throttle::new();
        for i in 0..MAX_TRACKED + 64 {
            t.failed(&format!("10.{}.{}.{}", i >> 16, (i >> 8) & 0xff, i & 0xff));
        }
        assert!(
            t.seen().len() <= MAX_TRACKED,
            "tracked {} addresses, ceiling is {MAX_TRACKED}",
            t.seen().len()
        );
    }
}
