//! The arithmetic behind a verdict: rates, the two-sided binomial
//! test and its normal approximation, and the false-discovery threshold.

use super::*;

pub(super) fn rate(n: u64, seconds: f64) -> f64 {
    if seconds > 0.0 {
        n as f64 / seconds
    } else {
        0.0
    }
}

pub(super) fn ratio(num: f64, den: f64) -> f64 {
    if den > 0.0 {
        num / den
    } else {
        0.0
    }
}

pub(super) fn relative_change(a: u64, seconds_a: f64, b: u64, seconds_b: f64) -> Option<f64> {
    let (ra, rb) = (rate(a, seconds_a), rate(b, seconds_b));
    (ra > 0.0).then(|| sig6(rb / ra - 1.0))
}

/// A two-sample rate comparison and the numbers behind it.
#[derive(Debug)]
pub(super) struct RateTest {
    pub(super) p_null: f64,
    pub(super) z: f64,
    pub(super) p_value: f64,
    pub(super) method: Method,
}

/// Is a template's rate the same in both windows?
///
/// Counts over a window are Poisson, so conditioning on the total removes the
/// unknown rate: if `a + b = k` rows arrived and the rate did not change, the
/// share landing in window B is Binomial(k, p) with p the share of the combined
/// time that B is. That is exact, it handles windows of different lengths
/// without a correction, and every input to it is reported on the row.
///
/// Exact below `exact_max` rows and normal above, because the two disagree
/// exactly where the counts are small, which in a log store is most
/// templates.
pub(super) fn rate_test(
    a: u64,
    b: u64,
    seconds_a: f64,
    seconds_b: f64,
    exact_max: u64,
) -> RateTest {
    let k = a + b;
    let total = seconds_a + seconds_b;
    if k == 0 || seconds_a <= 0.0 || seconds_b <= 0.0 || total <= 0.0 {
        return RateTest {
            p_null: 0.0,
            z: 0.0,
            p_value: 1.0,
            method: Method::Exact,
        };
    }
    let p = seconds_b / total;
    let mean = k as f64 * p;
    let sd = (k as f64 * p * (1.0 - p)).sqrt();
    // Continuity correction: the normal is continuous and the count is not, so
    // without it every borderline row reads as more significant than it is.
    let excess = b as f64 - mean;
    let z = if sd > 0.0 {
        excess.signum() * (excess.abs() - 0.5).max(0.0) / sd
    } else {
        0.0
    };
    let (p_value, method) = if k <= exact_max {
        (binomial_two_sided(k as usize, b as usize, p), Method::Exact)
    } else {
        (
            erfc(z.abs() / std::f64::consts::SQRT_2).clamp(0.0, 1.0),
            Method::Normal,
        )
    };
    RateTest {
        p_null: round6(p),
        z,
        // Not rounded: a p-value is compared against a threshold derived
        // from the other p-values, and rounding one side of a comparison
        // is how a borderline row silently changes verdict.
        p_value,
        method,
    }
}

/// Two-sided binomial p-value by the method of small p-values: the total
/// probability of every outcome no more likely than the one observed.
///
/// Log space throughout, built by the ratio between neighbouring terms, so no
/// factorial is ever formed and a `k` in the thousands cannot overflow.
pub(super) fn binomial_two_sided(k: usize, b: usize, p: f64) -> f64 {
    if !(0.0..=1.0).contains(&p) || k == 0 {
        return 1.0;
    }
    let (lp, lq) = (p.ln(), (1.0 - p).ln());
    let odds = lp - lq;
    let mut ln_pmf = Vec::with_capacity(k + 1);
    let mut cur = k as f64 * lq;
    ln_pmf.push(cur);
    for j in 0..k {
        cur += ((k - j) as f64 / (j + 1) as f64).ln() + odds;
        ln_pmf.push(cur);
    }
    // A relative tolerance, not an absolute one: two outcomes that are the same
    // probability in exact arithmetic differ in the last bit here, and dropping
    // one of them halves the p-value of a perfectly symmetric case.
    let cutoff = ln_pmf[b.min(k)] + 1e-7;
    ln_pmf
        .iter()
        .filter(|l| **l <= cutoff)
        .map(|l| l.exp())
        .sum::<f64>()
        .clamp(0.0, 1.0)
}

/// The complementary error function, to a fractional error under 1.2e-7.
///
/// Numerical Recipes' rational approximation. `erfc(|z| / sqrt(2))` is the
/// two-sided normal tail, which is the only thing this is used for, and 1.2e-7
/// is far finer than any threshold a diff compares against.
pub(super) fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let poly = -1.26551223
        + t * (1.00002368
            + t * (0.37409196
                + t * (0.09678418
                    + t * (-0.18628806
                        + t * (0.27886807
                            + t * (-1.13520398
                                + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277))))))));
    let ans = t * (-z * z + poly).exp();
    if x >= 0.0 {
        ans
    } else {
        2.0 - ans
    }
}

/// The largest p-value that still clears Benjamini-Hochberg at `alpha`.
///
/// A diff tests every template it saw, so at alpha = 0.01 and a thousand
/// templates roughly ten would look significant with nothing happening at all.
/// Benjamini-Hochberg keeps the *proportion* of false calls among the calls
/// made at alpha, which is the guarantee a person reading a list of spiking
/// templates actually wants. Zero when nothing clears, which marks nothing.
pub(super) fn bh_threshold(p_values: impl Iterator<Item = f64>, alpha: f64) -> f64 {
    let mut ps: Vec<f64> = p_values.collect();
    let m = ps.len();
    if m == 0 {
        return 0.0;
    }
    ps.sort_by(f64::total_cmp);
    let mut threshold = 0.0;
    for (i, p) in ps.iter().enumerate() {
        if *p <= alpha * (i + 1) as f64 / m as f64 {
            threshold = *p;
        }
    }
    threshold
}
