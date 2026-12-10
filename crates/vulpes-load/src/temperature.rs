//! Temperature-anomaly correction for a profile forecast.
//!
//! A similar-day profile already reflects the recent temperature regime; it
//! cannot anticipate a change (a heatwave or cold snap starting tomorrow).
//! This correction regresses the profile's past errors on how much the target
//! hour's cooling/heating demand differs from the reference days' average:
//!
//! `error ≈ β_c · ΔCDH + β_h · ΔHDH`, with cooling degree-hours
//! `CDH = max(0, T − cool_base)` and heating degree-hours `HDH = max(0, heat_base − T)`.
//!
//! [`fit_recent`] fits it on the profile's errors of the last weeks and
//! [`corrected`] applies it: the planner and the replay both use these.

use crate::profile::ProfileForecaster;
use std::collections::HashMap;

/// Days of past errors the correction is fitted on: what a host with two
/// months of load history can use, and recent enough to follow the season.
pub const FIT_DAYS: i64 = 28;

/// Ridge of the fit: with few or small anomalies the slopes stay near zero.
pub const RIDGE: f64 = 100.0;

/// Days of hourly errors [`fit_recent`] needs before it fits at all. In the first days
/// of a load history the profile itself still moves, and a slope fitted on its errors
/// comes out several times too steep.
pub const MIN_FIT_DAYS: i64 = 7;

#[derive(Debug, Clone, Copy)]
pub struct DegreeBases {
    pub cool_base: f64,
    pub heat_base: f64,
}

impl Default for DegreeBases {
    fn default() -> Self {
        Self {
            cool_base: 18.0,
            heat_base: 12.0,
        }
    }
}

impl DegreeBases {
    pub fn cdh(&self, t: f64) -> f64 {
        (t - self.cool_base).max(0.0)
    }
    pub fn hdh(&self, t: f64) -> f64 {
        (self.heat_base - t).max(0.0)
    }
}

/// One training sample: profile error (actual − profile) and the degree-hour anomalies.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub error: f64,
    pub d_cdh: f64,
    pub d_hdh: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Correction {
    pub beta_cool: f64,
    pub beta_heat: f64,
}

impl Correction {
    pub const NONE: Self = Self {
        beta_cool: 0.0,
        beta_heat: 0.0,
    };

    pub fn apply(&self, d_cdh: f64, d_hdh: f64) -> f64 {
        self.beta_cool * d_cdh + self.beta_heat * d_hdh
    }

    /// Ridge least squares (no intercept: the profile is unbiased on average).
    /// Coefficients are clamped at ≥ 0: more cooling/heating demand never
    /// lowers load. Returns `NONE` without enough informative samples.
    pub fn fit(samples: &[Sample], ridge: f64) -> Self {
        let informative = samples
            .iter()
            .filter(|s| s.d_cdh != 0.0 || s.d_hdh != 0.0)
            .count();
        if informative < 48 {
            return Self::NONE;
        }
        let (mut a11, mut a12, mut a22, mut b1, mut b2) = (ridge, 0.0, ridge, 0.0, 0.0);
        for s in samples {
            a11 += s.d_cdh * s.d_cdh;
            a12 += s.d_cdh * s.d_hdh;
            a22 += s.d_hdh * s.d_hdh;
            b1 += s.d_cdh * s.error;
            b2 += s.d_hdh * s.error;
        }
        let det = a11 * a22 - a12 * a12;
        if det.abs() < 1e-12 {
            return Self::NONE;
        }
        Self {
            beta_cool: ((a22 * b1 - a12 * b2) / det).max(0.0),
            beta_heat: ((a11 * b2 - a12 * b1) / det).max(0.0),
        }
    }
}

/// The profile's forecast for hour `h` and how much warmer and colder (cooling and
/// heating degree-hours) a temperature of `temp` is than the reference days the forecast
/// used, by `history` (hourly °C by hour start). `None` without a forecast or without
/// those days' temperatures.
pub fn anomaly(
    profile: &ProfileForecaster,
    history: &HashMap<i64, f64>,
    h: i64,
    temp: f64,
) -> Option<(f64, f64, f64)> {
    let bases = DegreeBases::default();
    let cdh = |t: i64| history.get(&t).map(|&x| bases.cdh(x));
    let hdh = |t: i64| history.get(&t).map(|&x| bases.hdh(x));
    match (profile.forecast_with(h, &cdh), profile.forecast_with(h, &hdh)) {
        (Some((v, Some(c_ref))), Some((_, Some(h_ref)))) => {
            Some((v, bases.cdh(temp) - c_ref, bases.hdh(temp) - h_ref))
        }
        _ => None,
    }
}

/// The temperature correction of `profile`, fitted on its errors in the `days` before
/// `until`: for each of those hours, what the profile said from the days before it, what
/// was measured (`actual`, by hour start), and the hour's temperature against its
/// reference days. [`Correction::NONE`] while there is too little to learn from: fewer
/// than [`MIN_FIT_DAYS`] days of such hours, or too few with an anomaly.
pub fn fit_recent(
    profile: &ProfileForecaster,
    actual: &HashMap<i64, f64>,
    history: &HashMap<i64, f64>,
    until: i64,
    days: i64,
) -> Correction {
    let samples: Vec<Sample> = (1..=days * 24)
        .map(|k| until - k * 3600)
        .filter_map(|h| {
            let (a, temp) = (actual.get(&h)?, history.get(&h)?);
            let (v, d_cdh, d_hdh) = anomaly(profile, history, h, *temp)?;
            Some(Sample {
                error: a - v,
                d_cdh,
                d_hdh,
            })
        })
        .collect();
    if (samples.len() as i64) < MIN_FIT_DAYS * 24 {
        return Correction::NONE;
    }
    Correction::fit(&samples, RIDGE)
}

/// The profile's forecast for hour `h` at a temperature of `temp`, corrected for how that
/// differs from the hour's reference days; never below zero. `None` without a forecast or
/// without those days' temperatures in `history`: the caller falls back to the profile.
pub fn corrected(
    profile: &ProfileForecaster,
    history: &HashMap<i64, f64>,
    correction: Correction,
    h: i64,
    temp: f64,
) -> Option<f64> {
    anomaly(profile, history, h, temp).map(|(v, d_cdh, d_hdh)| (v + correction.apply(d_cdh, d_hdh)).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Country, ProfileOptions};

    /// The temperature of hour `t`: a level that differs from day to day, warmest in the afternoon.
    fn temp(t: i64) -> f64 {
        let day = t / 86_400;
        let hour = ((t / 3600) % 24) as f64;
        16.0 + ((day * 7) % 11) as f64 + 4.0 * (std::f64::consts::PI * (hour - 6.0) / 12.0).sin().max(0.0)
    }

    /// `days` of hourly load `f(temperature)` with those temperatures, and the hour after the last.
    fn house(days: i64, f: impl Fn(f64) -> f64) -> (Vec<(i64, f64)>, HashMap<i64, f64>, i64) {
        let t0 = 1_780_272_000; // 2026-06-01 00:00 UTC
        let hours: Vec<i64> = (0..days * 24).map(|k| t0 + k * 3600).collect();
        let load = hours.iter().map(|&t| (t, f(temp(t)))).collect();
        let temps = hours.iter().map(|&t| (t, temp(t))).collect();
        (load, temps, t0 + days * 86_400)
    }

    fn profile(load: &[(i64, f64)]) -> ProfileForecaster {
        ProfileForecaster::new(load, chrono_tz::UTC, Country::None, ProfileOptions::default())
    }

    #[test]
    fn a_fit_on_recent_days_learns_the_cooling_slope() {
        // 50 W per °C above 18.
        let (load, temps, until) = house(100, |t| 400.0 + 50.0 * (t - 18.0).max(0.0));
        let actual: HashMap<i64, f64> = load.iter().copied().collect();
        let p = profile(&load);
        let fit = fit_recent(&p, &actual, &temps, until, FIT_DAYS);
        assert!((fit.beta_cool - 50.0).abs() < 10.0, "{fit:?}");
        assert_eq!(fit.beta_heat, 0.0, "it never gets cold enough to heat");
        // The corrected forecast for a hot hour is closer than the profile's.
        let hot = (until - 30 * 3600..until)
            .step_by(3600)
            .max_by(|a, b| temp(*a).total_cmp(&temp(*b)))
            .unwrap();
        let (v, d_cdh, d_hdh) = anomaly(&p, &temps, hot, temp(hot)).unwrap();
        let better = corrected(&p, &temps, fit, hot, temp(hot)).unwrap();
        assert_eq!(better, v + fit.apply(d_cdh, d_hdh));
        assert!((better - actual[&hot]).abs() < 0.5 * (v - actual[&hot]).abs());
        // At the temperature of its reference days the profile stands.
        let usual = DegreeBases::default().cool_base + d_cdh_free(&p, &temps, hot);
        let same = corrected(&p, &temps, fit, hot, usual).unwrap();
        assert!((same - v).abs() < 1e-9, "{same} vs {v}");
    }

    /// The reference days' mean cooling degree-hours for hour `h`.
    fn d_cdh_free(p: &ProfileForecaster, temps: &HashMap<i64, f64>, h: i64) -> f64 {
        let base = DegreeBases::default().cool_base;
        let (_, d_cdh, _) = anomaly(p, temps, h, base).unwrap();
        -d_cdh
    }

    #[test]
    fn a_fit_learns_the_heating_slope_of_a_cold_spell() {
        // The same weather 12 °C colder: 30 W per °C below 12.
        let (load, temps, until) = house(60, |t| 300.0 + 30.0 * (12.0 - (t - 12.0)).max(0.0));
        let temps: HashMap<i64, f64> = temps.into_iter().map(|(t, x)| (t, x - 12.0)).collect();
        let actual: HashMap<i64, f64> = load.iter().copied().collect();
        let fit = fit_recent(&profile(&load), &actual, &temps, until, FIT_DAYS);
        assert!((fit.beta_heat - 30.0).abs() < 6.0, "{fit:?}");
        assert_eq!(fit.beta_cool, 0.0);
    }

    #[test]
    fn the_first_week_of_a_load_history_is_not_fitted() {
        let slope = |days: i64| {
            let (load, temps, until) = house(days, |t| 400.0 + 50.0 * (t - 18.0).max(0.0));
            let actual: HashMap<i64, f64> = load.iter().copied().collect();
            fit_recent(&profile(&load), &actual, &temps, until, FIT_DAYS).beta_cool
        };
        // The first day has no profile, so N days of history give N - 1 days of errors.
        // Six of them are plenty of hours with an anomaly, but not a week.
        assert_eq!(slope(MIN_FIT_DAYS), 0.0);
        assert!(slope(MIN_FIT_DAYS + 1) > 0.0);
        // And a window shorter than a week never fits, whatever the history.
        let (load, temps, until) = house(100, |t| 400.0 + 50.0 * (t - 18.0).max(0.0));
        let actual: HashMap<i64, f64> = load.iter().copied().collect();
        let p = profile(&load);
        assert_eq!(
            fit_recent(&p, &actual, &temps, until, MIN_FIT_DAYS - 1),
            Correction::NONE
        );
        assert_ne!(
            fit_recent(&p, &actual, &temps, until, MIN_FIT_DAYS),
            Correction::NONE
        );
    }

    #[test]
    fn without_temperatures_or_days_there_is_no_correction() {
        let (load, temps, until) = house(100, |t| 400.0 + 50.0 * (t - 18.0).max(0.0));
        let actual: HashMap<i64, f64> = load.iter().copied().collect();
        let p = profile(&load);
        let none = HashMap::new();
        assert_eq!(fit_recent(&p, &actual, &none, until, FIT_DAYS), Correction::NONE);
        assert_eq!(fit_recent(&p, &actual, &temps, until, 0), Correction::NONE);
        assert_eq!(fit_recent(&p, &none, &temps, until, FIT_DAYS), Correction::NONE);
        assert_eq!(anomaly(&p, &none, until, 25.0), None);
        assert_eq!(corrected(&p, &none, Correction::NONE, until, 25.0), None);
        // An hour the profile has no forecast for.
        assert_eq!(anomaly(&profile(&[]), &temps, until, 25.0), None);
    }

    #[test]
    fn one_reference_day_without_a_temperature_leaves_the_hour_uncorrected() {
        let (load, mut temps, until) = house(30, |t| 400.0 + 50.0 * (t - 18.0).max(0.0));
        let p = profile(&load);
        assert!(anomaly(&p, &temps, until, 25.0).is_some());
        // The day before is a working day like the target (a Wednesday), so it is one of them.
        temps.remove(&(until - 86_400));
        assert_eq!(anomaly(&p, &temps, until, 25.0), None);
        // Another hour of the day still has all of its reference days.
        assert!(anomaly(&p, &temps, until + 3600, 25.0).is_some());
    }

    #[test]
    fn a_corrected_forecast_is_never_negative() {
        let (load, temps, until) = house(30, |_| 50.0);
        let steep = Correction {
            beta_cool: 500.0,
            beta_heat: 0.0,
        };
        // Much cooler than the reference days: the correction alone would go below zero.
        assert_eq!(corrected(&profile(&load), &temps, steep, until, 0.0), Some(0.0));
    }

    #[test]
    fn recovers_cooling_slope() {
        let samples: Vec<Sample> = (0..200)
            .map(|i| {
                let d = (i % 10) as f64 - 2.0;
                Sample {
                    error: 60.0 * d + if i % 2 == 0 { 15.0 } else { -15.0 },
                    d_cdh: d,
                    d_hdh: 0.0,
                }
            })
            .collect();
        let c = Correction::fit(&samples, 1.0);
        assert!((c.beta_cool - 60.0).abs() < 2.0, "{c:?}");
        assert_eq!(c.beta_heat, 0.0);
    }

    #[test]
    fn needs_enough_data() {
        let few = [Sample {
            error: 10.0,
            d_cdh: 1.0,
            d_hdh: 0.0,
        }; 10];
        assert_eq!(Correction::fit(&few, 1.0), Correction::NONE);
    }

    #[test]
    fn degree_hours() {
        let b = DegreeBases::default();
        assert_eq!((b.cdh(25.0), b.cdh(18.0), b.cdh(5.0)), (7.0, 0.0, 0.0));
        assert_eq!((b.hdh(2.0), b.hdh(12.0), b.hdh(30.0)), (10.0, 0.0, 0.0));
        let c = Correction {
            beta_cool: 30.0,
            beta_heat: 8.0,
        };
        assert_eq!(c.apply(2.0, 0.5), 64.0);
        assert_eq!(Correction::NONE.apply(5.0, 5.0), 0.0);
    }

    #[test]
    fn coefficients_are_never_negative() {
        // Load *drops* when it gets warmer: the fit must not learn a negative slope.
        let samples: Vec<Sample> = (0..100)
            .map(|i| {
                let d = (i % 10) as f64 - 5.0;
                Sample {
                    error: -20.0 * d,
                    d_cdh: d,
                    d_hdh: 0.0,
                }
            })
            .collect();
        let c = Correction::fit(&samples, 1.0);
        assert_eq!(c.beta_cool, 0.0);
        assert!(c.beta_heat >= 0.0);
    }

    #[test]
    fn heating_slope_is_learned_independently() {
        let samples: Vec<Sample> = (0..200)
            .map(|i| {
                let (dc, dh) = (((i % 7) as f64 - 3.0).max(0.0), ((i % 5) as f64 - 2.0).max(0.0));
                Sample {
                    error: 40.0 * dc + 10.0 * dh,
                    d_cdh: dc,
                    d_hdh: dh,
                }
            })
            .collect();
        let c = Correction::fit(&samples, 1e-6);
        assert!(
            (c.beta_cool - 40.0).abs() < 0.01 && (c.beta_heat - 10.0).abs() < 0.01,
            "{c:?}"
        );
    }
}
