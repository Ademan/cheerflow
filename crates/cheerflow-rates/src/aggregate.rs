//! Combining several sources' rates into one (`cheerflow-wallet.md` §3.11).

use crate::number::Units;

/// The median selects; the result is the mean of the rates within 1% of it,
/// rounded half up. Fewer than two within 1% → the rate closest to the
/// median (the lower one on a tie). Returns the result and the indices of
/// the rates it used, in input order. `None` for no rates.
///
/// The median of an even count is the mean of the middle two. Working with
/// twice the median keeps that exact.
pub fn aggregate(rates: &[Units]) -> Option<(Units, Vec<usize>)> {
    let mut sorted = rates.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let median2 = match n {
        0 => return None,
        n if n % 2 == 1 => 2 * sorted[n / 2],
        n => sorted[n / 2 - 1] + sorted[n / 2],
    };
    let distance2 = |rate: Units| (2 * rate).abs_diff(median2);
    // |rate − median| ≤ median / 100, in doubled units.
    let kept: Vec<usize> = (0..rates.len())
        .filter(|&i| 100 * distance2(rates[i]) <= median2)
        .collect();
    if kept.len() >= 2 {
        let sum: Units = kept.iter().map(|&i| rates[i]).sum();
        let count = kept.len() as Units;
        return Some(((2 * sum + count) / (2 * count), kept));
    }
    let closest = (0..rates.len())
        .min_by_key(|&i| (distance2(rates[i]), rates[i]))
        .expect("not empty");
    Some((rates[closest], vec![closest]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_rate() {
        assert_eq!(aggregate(&[]), None);
        assert_eq!(aggregate(&[500]), Some((500, vec![0])));
    }

    #[test]
    fn drops_outliers_and_averages_the_rest() {
        // Median 10,000; 10,150 is 1.5% away.
        assert_eq!(
            aggregate(&[10_000, 10_150, 9_990, 10_050]),
            // Even count: median (10,000 + 10,050) / 2 = 10,025; 10,150 is
            // 1.25% away, the rest within 1%.
            Some((10_013, vec![0, 2, 3]))
        );
        assert_eq!(
            aggregate(&[10_000, 10_100, 9_900, 20_000, 10]),
            Some((10_000, vec![0, 1, 2]))
        );
    }

    #[test]
    fn exactly_one_percent_is_kept() {
        assert_eq!(
            aggregate(&[10_000, 10_100, 9_900]),
            Some((10_000, vec![0, 1, 2]))
        );
        assert_eq!(
            aggregate(&[10_000, 10_101, 9_900]),
            Some((9_950, vec![0, 2]))
        );
    }

    #[test]
    fn rounds_the_mean_half_up() {
        assert_eq!(aggregate(&[10_000, 10_001]), Some((10_001, vec![0, 1])));
        assert_eq!(
            aggregate(&[10_000, 10_001, 10_001]),
            Some((10_001, vec![0, 1, 2]))
        );
        assert_eq!(
            aggregate(&[10_000, 10_000, 10_001]),
            Some((10_000, vec![0, 1, 2]))
        );
    }

    #[test]
    fn falls_back_to_the_closest() {
        // Two rates 10% apart: both are 5% from their mean; the lower wins.
        assert_eq!(aggregate(&[11_000, 10_000]), Some((10_000, vec![1])));
        // Only the median itself is within 1%.
        assert_eq!(aggregate(&[9_000, 10_000, 11_000]), Some((10_000, vec![1])));
    }
}
