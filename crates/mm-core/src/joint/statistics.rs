//! Distribution quantiles for the statistical tests of the learners.
use crate::Result;

/// The `probability` quantile of the χ² distribution with `degrees` degrees
/// of freedom: the x with P(degrees/2, x/2) = probability, P the regularized
/// lower incomplete gamma function. The root is bracketed from the mean
/// upward by doubling and found by bisection to the spacing of binary64.
pub fn chi_squared_quantile(probability: f64, degrees: usize) -> Result<f64> {
    if !(probability > 0.0 && probability < 1.0) || degrees == 0 {
        return Err("χ² quantile needs a probability in (0, 1) and positive degrees of freedom".into());
    }
    let shape = degrees as f64 / 2.0;
    let cdf = |x: f64| regularized_lower_gamma(shape, x / 2.0);
    let mut low = 0.0_f64;
    let mut high = degrees as f64;
    while cdf(high)? < probability {
        low = high;
        high *= 2.0;
        if !high.is_finite() {
            return Err("χ² quantile bracket overflow".into());
        }
    }
    loop {
        let middle = 0.5 * (low + high);
        if middle <= low || middle >= high {
            return Ok(high);
        }
        if cdf(middle)? < probability {
            low = middle;
        } else {
            high = middle;
        }
    }
}

/// P(a, x) = γ(a, x)/Γ(a) for a > 0, x ≥ 0: the power series below a + 1,
/// Lentz's continued fraction for the complement above it. Each runs until
/// its next term no longer changes the sum in binary64.
fn regularized_lower_gamma(a: f64, x: f64) -> Result<f64> {
    if !(a > 0.0 && a.is_finite()) || !(x >= 0.0) || x.is_nan() {
        return Err("regularized gamma needs a positive shape and a nonnegative argument".into());
    }
    if x == 0.0 {
        return Ok(0.0);
    }
    if x.is_infinite() {
        return Ok(1.0);
    }
    let log_prefactor = a * x.ln() - x - libm::lgamma(a);
    let value = if x < a + 1.0 {
        let mut denominator = a;
        let mut term = 1.0 / a;
        let mut sum = term;
        loop {
            denominator += 1.0;
            term *= x / denominator;
            let next = sum + term;
            if next == sum {
                break;
            }
            sum = next;
        }
        sum * log_prefactor.exp()
    } else {
        let tiny = f64::MIN_POSITIVE / f64::EPSILON;
        let mut b = x + 1.0 - a;
        let mut c = 1.0 / tiny;
        let mut d = 1.0 / b;
        let mut fraction = d;
        let mut index = 1.0_f64;
        loop {
            let numerator = -index * (index - a);
            b += 2.0;
            d = numerator * d + b;
            if d.abs() < tiny {
                d = tiny;
            }
            c = b + numerator / c;
            if c.abs() < tiny {
                c = tiny;
            }
            d = 1.0 / d;
            let step = d * c;
            let next = fraction * step;
            if next == fraction || (step - 1.0).abs() <= f64::EPSILON {
                fraction = next;
                break;
            }
            fraction = next;
            index += 1.0;
        }
        1.0 - log_prefactor.exp() * fraction
    };
    if !value.is_finite() {
        return Err("regularized gamma overflow".into());
    }
    Ok(value.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::chi_squared_quantile;

    #[test]
    fn chi_squared_quantiles_match_reference_values() {
        for (probability, degrees, expected) in [
            (0.95, 1, 3.841_458_820_694_124),
            (0.95, 2, 5.991_464_547_107_979),
            (0.99, 10, 23.209_251_158_954_356),
            (0.5, 3, 2.365_973_884_375_337_7),
            (0.999, 40, 73.401_957_518_991_03),
        ] {
            let quantile = chi_squared_quantile(probability, degrees).unwrap();
            assert!((quantile - expected).abs() <= 1e-9 * expected, "{degrees} {probability}: {quantile}");
        }
        assert!(chi_squared_quantile(1.0, 1).is_err());
        assert!(chi_squared_quantile(0.5, 0).is_err());
    }
}
