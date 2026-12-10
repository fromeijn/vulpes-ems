//! Load reconstruction and evaluation commands.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, TimeZone};
use chrono_tz::Tz;
use std::collections::HashMap;
use vulpes_core::{ErrorStats, SeriesKind, Store, keys};
use vulpes_load::reconstruct::Balance;
use vulpes_load::temperature::{Correction, DegreeBases, Sample};
use vulpes_load::{Country, ProfileForecaster, ProfileOptions};

use crate::solar::Weeks;

pub(crate) const LOAD_KEY: &str = keys::LOAD_HOUSE;

/// First series (in priority order) that has a value at each hour.
fn merged(store: &Store, keys: &[String], from: i64, to: i64) -> Result<HashMap<i64, f64>> {
    let mut out = HashMap::new();
    for k in keys.iter().rev() {
        out.extend(store.samples(k, 3600, from, to)?);
    }
    Ok(out)
}

pub(crate) struct LoadSources {
    pub grid_import: Vec<String>,
    pub grid_export: Vec<String>,
    /// Energy series in kWh per hour.
    pub energy_kwh: bool,
    pub pv: String,
    pub battery_in: Option<String>,
    pub battery_out: Option<String>,
    /// Battery power (W, hourly mean) used where the energy counters are missing.
    pub battery_power: Option<String>,
    /// +1 if `battery_power` is positive when charging, −1 if positive when discharging.
    pub battery_power_sign: f64,
}

/// Hourly inputs for load reconstruction, keyed by hour start.
struct Hourly {
    grid_import: HashMap<i64, f64>,
    grid_export: HashMap<i64, f64>,
    /// PV in W (hourly mean).
    pv: HashMap<i64, f64>,
    battery_in: HashMap<i64, f64>,
    battery_out: HashMap<i64, f64>,
    /// Battery power in W (hourly mean), the fallback where the counters are missing.
    battery_power: HashMap<i64, f64>,
}

/// House load per hour (W), excluding the battery. Grid and battery energy
/// are multiplied by `scale` (1000 for kWh per hour). Per hour, the battery
/// energy counters win; battery power (times `sign`) fills their gaps; hours
/// with neither are skipped when the site has a battery. Returns the load
/// and the number of hours that used the power fallback.
fn reconstruct(h: &Hourly, scale: f64, has_battery: bool, sign: f64) -> (Vec<(i64, f64)>, usize) {
    let mut hours: Vec<i64> = h.grid_import.keys().copied().collect();
    hours.sort_unstable();
    let (mut out, mut fallback) = (Vec::new(), 0);
    for t in hours {
        let (Some(&i), Some(&e), Some(&p)) = (h.grid_import.get(&t), h.grid_export.get(&t), h.pv.get(&t))
        else {
            continue;
        };
        let battery = match (
            h.battery_in.get(&t),
            h.battery_out.get(&t),
            h.battery_power.get(&t),
        ) {
            (Some(&a), Some(&b), _) => Some((a - b) * scale),
            (_, _, Some(&w)) => {
                fallback += 1;
                Some(w * sign)
            }
            _ if !has_battery => Some(0.0),
            _ => None,
        };
        let Some(battery_net_in) = battery else { continue };
        let bal = Balance {
            grid_import: i * scale,
            grid_export: e * scale,
            pv: p,
            battery_net_in,
        };
        out.push((t, bal.load()));
    }
    (out, fallback)
}

pub(crate) fn build(store: &mut Store, src: &LoadSources, from: NaiveDate) -> Result<()> {
    let from = from
        .and_hms_opt(0, 0, 0)
        .context("bad date")?
        .and_utc()
        .timestamp();
    let to = i64::MAX / 2;
    let scale = if src.energy_kwh { 1000.0 } else { 1.0 };
    let gi = merged(store, &src.grid_import, from, to)?;
    let ge = merged(store, &src.grid_export, from, to)?;
    let pv: HashMap<i64, f64> = store.samples(&src.pv, 3600, from, to)?.into_iter().collect();
    let get = |k: &Option<String>| -> Result<HashMap<i64, f64>> {
        Ok(match k {
            Some(k) => store.samples(k, 3600, from, to)?.into_iter().collect(),
            None => HashMap::new(),
        })
    };
    let (bi, bo, bp) = (
        get(&src.battery_in)?,
        get(&src.battery_out)?,
        get(&src.battery_power)?,
    );
    let has_battery = src.battery_in.is_some() || src.battery_power.is_some();
    let hourly = Hourly {
        grid_import: gi,
        grid_export: ge,
        pv,
        battery_in: bi,
        battery_out: bo,
        battery_power: bp,
    };
    let (out, fallback) = reconstruct(&hourly, scale, has_battery, src.battery_power_sign);
    if out.is_empty() {
        bail!("no complete hours found for the given series");
    }
    store.ensure_series(LOAD_KEY, "W", SeriesKind::Mean)?;
    let n = store.put_samples(LOAD_KEY, 3600, &out)?;
    println!("{LOAD_KEY}: {n} hours ({fallback} using battery power fallback)");
    Ok(())
}

/// Hourly errors of one method, plus its daily-energy error.
#[derive(Default)]
struct Score {
    err: ErrorStats,
    day_abs: f64,
    days: usize,
}

impl Score {
    fn add(&mut self, f: f64, a: f64) {
        self.err.add(f, a);
    }
}

/// Weather sources for the temperature correction: the day-ahead forecast for the
/// target hours, and the short-lead archive for the reference days.
pub(crate) struct TemperatureSources<'a> {
    pub forecast: &'a str,
    pub history: &'a str,
}

pub(crate) fn evaluate(
    store: &Store,
    from: NaiveDate,
    to: NaiveDate,
    tz: Tz,
    country: Country,
    sources: &TemperatureSources<'_>,
    weeks: Weeks,
) -> Result<()> {
    let all: Vec<(i64, f64)> = store.samples(LOAD_KEY, 3600, 0, i64::MAX / 2)?;
    if all.is_empty() {
        bail!("no '{LOAD_KEY}' series; run build-load first");
    }
    // Day-ahead temperature for target hours; short-lead archive for reference days.
    let temps = Temperatures {
        forecast: crate::series::hourly_forecast(store, sources.forecast, "temperature_2m")?,
        history: crate::series::hourly_forecast(store, sources.history, "temperature_2m")?,
    };
    let e = evaluate_days(&all, &temps, weeks, from, to, tz, country)?;
    let bases = DegreeBases::default();
    println!(
        "temperature correction (all data): +{:.0} W per °C above {} °C, +{:.0} W per °C below {} °C",
        e.correction.beta_cool, bases.cool_base, e.correction.beta_heat, bases.heat_base
    );
    println!(
        "{} hours, mean load {:.0} W; forecasts issued 12:00 UTC the day before",
        e.hours, e.mean_load
    );
    println!(
        "{:34} {:>14} {:>9} {:>8} {:>16}",
        "method", "hourly MAE", "RMSE", "bias", "daily MAE"
    );
    for (method, s) in methods().iter().zip(&e.scores) {
        let name = method.name;
        let (mae, rmse, bias) = (
            s.err.mae().unwrap_or(0.0),
            s.err.rmse().unwrap_or(0.0),
            s.err.bias().unwrap_or(0.0),
        );
        println!(
            "{name:34} {:5.0} W ({:4.1}%) {:7.0} W {:+6.0} W {:6.2} kWh/day",
            mae,
            100.0 * s.err.abs / s.err.n.max(1) as f64 / e.mean_load,
            rmse,
            bias,
            s.day_abs / s.days.max(1) as f64
        );
    }
    Ok(())
}

/// Hourly temperature (°C) keyed by hour start: day-ahead forecasts for the
/// target hours, and the short-lead archive for reference days.
pub(crate) struct Temperatures {
    pub forecast: HashMap<i64, f64>,
    pub history: HashMap<i64, f64>,
}

/// What a method starts from.
#[derive(Clone, Copy)]
enum Base {
    /// The last known day at the same hour.
    LastDay,
    /// The same hour a week before.
    LastWeek,
    Profile(ProfileOptions),
}

/// One row of the evaluation.
struct Method {
    name: &'static str,
    base: Base,
    /// Scale the profile to the level of the days before the issue time (see [`level`]).
    level: Option<Level>,
    /// Add the temperature correction, fitted on this method's own past errors.
    temperature: bool,
    /// Fit that correction on the errors of this many days only; `None` for all past days.
    fit_days: Option<i64>,
}

/// How the level factor of a method is applied.
#[derive(Clone, Copy)]
pub(crate) struct Level {
    /// Days before the issue time that are compared.
    pub days: i64,
    /// Share of the difference from 1 that is applied (1 = all of it).
    share: f64,
    /// A factor closer to 1 than this is left out: a stable load isn't touched.
    beyond: f64,
}

impl Level {
    const fn days(days: i64) -> Self {
        Self {
            days,
            share: 1.0,
            beyond: 0.0,
        }
    }

    /// The candidate for the engine: two weeks, and only a level that is clearly off.
    pub const CANDIDATE: Self = Self {
        days: 14,
        share: 1.0,
        beyond: 0.20,
    };

    /// The factor a method uses, from the measured ratio `k`.
    pub fn apply(&self, k: f64) -> f64 {
        if (k - 1.0).abs() <= self.beyond {
            1.0
        } else {
            1.0 + self.share * (k - 1.0)
        }
    }
}

/// The methods `eval-load` scores, in the order of its rows.
fn methods() -> Vec<Method> {
    let d = ProfileOptions::default();
    let naive = |name, base| Method {
        name,
        base,
        level: None,
        temperature: false,
        fit_days: None,
    };
    let profile = |name, opt, level, temperature| Method {
        name,
        base: Base::Profile(opt),
        level,
        temperature,
        fit_days: None,
    };
    let beyond = |days, beyond| Level {
        beyond,
        ..Level::days(days)
    };
    let half_life = |days| ProfileOptions {
        half_life_days: days,
        ..d
    };
    vec![
        naive("last known day, same hour", Base::LastDay),
        naive("same hour last week", Base::LastWeek),
        profile("profile, mean", d, None, false),
        profile(
            "profile, median",
            ProfileOptions { median: true, ..d },
            None,
            false,
        ),
        profile(
            "profile, mean + last year 30%",
            ProfileOptions {
                last_year_weight: 0.3,
                ..d
            },
            None,
            false,
        ),
        profile(
            "profile, median + last year 30%",
            ProfileOptions {
                median: true,
                last_year_weight: 0.3,
                ..d
            },
            None,
            false,
        ),
        profile("profile, mean + temperature", d, None, true),
        profile("profile, half-life 7 d", half_life(7.0), None, false),
        profile("profile, half-life 10 d", half_life(10.0), None, false),
        profile("profile, half-life 14 d", half_life(14.0), None, false),
        profile("profile + level 3 d", d, Some(Level::days(3)), false),
        profile("profile + level 7 d", d, Some(Level::days(7)), false),
        profile("profile + level 14 d", d, Some(Level::days(14)), false),
        profile("profile + level 7 d + temperature", d, Some(Level::days(7)), true),
        profile(
            "profile + half level 14 d",
            d,
            Some(Level {
                share: 0.5,
                ..Level::days(14)
            }),
            false,
        ),
        profile("level 7 d beyond 15%", d, Some(beyond(7, 0.15)), false),
        profile("level 14 d beyond 10%", d, Some(beyond(14, 0.10)), false),
        profile("level 14 d beyond 15%", d, Some(beyond(14, 0.15)), false),
        profile("level 14 d beyond 20%", d, Some(beyond(14, 0.20)), false),
        profile("level 14 d beyond 15% + temp.", d, Some(beyond(14, 0.15)), true),
        Method {
            fit_days: Some(TEMPERATURE_FIT_DAYS),
            ..profile("temperature, fitted on 28 d", d, None, true)
        },
    ]
}

/// The level factor stays within these bounds, so a few odd days can't halve
/// or double the forecast beyond them.
const LEVEL_BOUNDS: (f64, f64) = (0.5, 2.0);

/// How the measured load of the `days` before `until` compares with what
/// `profile` says for those same hours: Σ measured / Σ profile, within
/// [`LEVEL_BOUNDS`]. A profile follows a change in level only as fast as its
/// half-life allows; this ratio sees it within days. The profile's forecast for a
/// past hour looks at the days before that hour only, so nothing is compared
/// with itself. 1.0 when fewer than half of the hours have both values.
pub(crate) fn level(profile: &ProfileForecaster, actual: &HashMap<i64, f64>, until: i64, days: i64) -> f64 {
    let (mut measured, mut forecast, mut n) = (0.0, 0.0, 0i64);
    for h in (1..=days * 24).map(|k| until - k * 3600) {
        if let (Some(a), Some(f)) = (actual.get(&h), profile.forecast(h)) {
            measured += a;
            forecast += f;
            n += 1;
        }
    }
    if n * 2 < days * 24 || forecast <= 0.0 {
        return 1.0;
    }
    (measured / forecast).clamp(LEVEL_BOUNDS.0, LEVEL_BOUNDS.1)
}

/// Days of past errors the temperature correction is fitted on when it has no
/// longer record: what a host with two months of load history can use.
pub(crate) const TEMPERATURE_FIT_DAYS: i64 = 28;

/// The profile's forecast for hour `h` and how much warmer and colder (cooling and
/// heating degree-hours) a temperature of `temp` is than the reference days the forecast
/// used, by `history`. `None` without a forecast or without those days' temperatures.
pub(crate) fn temperature_anomaly(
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
/// was measured, and the hour's temperature against its reference days.
pub(crate) fn temperature_fit(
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
            let (v, d_cdh, d_hdh) = temperature_anomaly(profile, history, h, *temp)?;
            Some(Sample {
                error: a - v,
                d_cdh,
                d_hdh,
            })
        })
        .collect();
    Correction::fit(&samples, 100.0)
}

struct LoadEval {
    /// One score per entry of [`methods`].
    scores: Vec<Score>,
    hours: usize,
    mean_load: f64,
    /// Temperature correction of the plain profile, fitted on all evaluated days.
    correction: Correction,
}

/// Score every load forecasting method on each complete local day in
/// `[from, to]`, with forecasts issued 12:00 UTC the day before. Only data
/// before that moment is used, also for the level and for fitting the
/// temperature correction. Only days in `weeks` are scored; the corrections
/// learn from every day.
fn evaluate_days(
    all: &[(i64, f64)],
    temps: &Temperatures,
    weeks: Weeks,
    from: NaiveDate,
    to: NaiveDate,
    tz: Tz,
    country: Country,
) -> Result<LoadEval> {
    let (t_fc, t_hist) = (&temps.forecast, &temps.history);
    let bases = DegreeBases::default();
    let methods = methods();
    // Per method with a temperature correction: its past errors, with the end of their day.
    let mut past: Vec<Vec<(i64, Sample)>> = methods.iter().map(|_| Vec::new()).collect();
    let local_midnight = |d: NaiveDate| -> Result<i64> {
        Ok(tz
            .from_local_datetime(&d.and_hms_opt(0, 0, 0).context("bad date")?)
            .earliest()
            .context("tz")?
            .timestamp())
    };
    let actual: HashMap<i64, f64> = all.iter().copied().collect();
    let mut scores: Vec<Score> = methods.iter().map(|_| Score::default()).collect();
    let mut day = from;
    let (mut sum_actual, mut n_actual) = (0.0, 0usize);
    while day <= to {
        let (start, end) = (
            local_midnight(day)?,
            local_midnight(day + chrono::Duration::days(1))?,
        );
        // Issued at 12:00 UTC the day before; only data before that is used.
        let cutoff = start - start.rem_euclid(86_400) - 12 * 3600;
        let history: Vec<(i64, f64)> = all.iter().copied().filter(|&(t, _)| t < cutoff).collect();
        let hours: Vec<i64> = (0..).map(|k| start + k * 3600).take_while(|&t| t < end).collect();
        if !hours.iter().all(|t| actual.contains_key(t)) {
            day += chrono::Duration::days(1);
            continue;
        }
        let scored = weeks.includes(start + 12 * 3600);
        let profiles: Vec<Option<ProfileForecaster>> = methods
            .iter()
            .map(|m| match m.base {
                Base::Profile(o) => Some(ProfileForecaster::new(&history, tz, country, o)),
                _ => None,
            })
            .collect();
        let levels: Vec<f64> = methods
            .iter()
            .zip(&profiles)
            .map(|(m, p)| match (m.level, p) {
                (Some(l), Some(p)) => l.apply(level(p, &actual, cutoff, l.days)),
                _ => 1.0,
            })
            .collect();
        // Temperature corrections fitted on days whose data was complete before the cutoff.
        let corrections: Vec<Correction> = past
            .iter()
            .zip(&methods)
            .map(|(p, m)| {
                let since = m.fit_days.map_or(i64::MIN, |d| cutoff - d * 86_400);
                let train: Vec<Sample> = p
                    .iter()
                    .filter(|(end, _)| *end <= cutoff && *end > since)
                    .map(|(_, s)| *s)
                    .collect();
                Correction::fit(&train, 100.0)
            })
            .collect();
        let mut day_f = vec![0.0; methods.len()];
        let mut day_a = 0.0;
        for &t in &hours {
            let a = actual[&t];
            for (m, method) in methods.iter().enumerate() {
                let f = match (&profiles[m], method.base) {
                    (Some(p), _) if method.temperature => {
                        let cdh = |h: i64| t_hist.get(&h).map(|&x| bases.cdh(x));
                        let hdh = |h: i64| t_hist.get(&h).map(|&x| bases.hdh(x));
                        match (p.forecast_with(t, &cdh), p.forecast_with(t, &hdh), t_fc.get(&t)) {
                            (Some((v, Some(c_ref))), Some((_, Some(h_ref))), Some(&temp)) => {
                                let v = v * levels[m];
                                let (dc, dh) = (bases.cdh(temp) - c_ref, bases.hdh(temp) - h_ref);
                                past[m].push((
                                    end,
                                    Sample {
                                        error: a - v,
                                        d_cdh: dc,
                                        d_hdh: dh,
                                    },
                                ));
                                Some((v + corrections[m].apply(dc, dh)).max(0.0))
                            }
                            _ => p.forecast(t).map(|v| v * levels[m]),
                        }
                    }
                    (Some(p), _) => p.forecast(t).map(|v| v * levels[m]),
                    (None, Base::LastWeek) => actual.get(&(t - 7 * 86_400)).copied(),
                    (None, _) => {
                        // Last known day at the same hour: step back a day until before the cutoff.
                        let mut back = t - 86_400;
                        while back >= cutoff {
                            back -= 86_400;
                        }
                        actual.get(&back).copied()
                    }
                };
                if let Some(f) = f.filter(|_| scored) {
                    scores[m].add(f, a);
                    day_f[m] += f;
                }
            }
            if scored {
                day_a += a;
                sum_actual += a;
                n_actual += 1;
            }
        }
        if scored {
            for (m, s) in scores.iter_mut().enumerate() {
                s.day_abs += (day_f[m] - day_a).abs() / 1000.0;
                s.days += 1;
            }
        }
        day += chrono::Duration::days(1);
    }
    if n_actual == 0 {
        bail!("no complete days with load data between {from} and {to}");
    }
    let plain = methods
        .iter()
        .position(|m| m.temperature && m.level.is_none() && m.fit_days.is_none())
        .context("no temperature method")?;
    Ok(LoadEval {
        scores,
        hours: n_actual,
        mean_load: sum_actual / n_actual as f64,
        correction: Correction::fit(&past[plain].iter().map(|(_, s)| *s).collect::<Vec<_>>(), 100.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: &[(i64, f64)]) -> HashMap<i64, f64> {
        v.iter().copied().collect()
    }

    fn hourly() -> Hourly {
        // Hours 0..4 h; kWh per hour for grid and battery counters, W for PV and power.
        Hourly {
            grid_import: map(&[(0, 1.0), (3600, 0.2), (7200, 0.5), (10_800, 0.4), (14_400, 0.3)]),
            grid_export: map(&[(0, 0.0), (3600, 0.5), (7200, 0.0), (10_800, 0.0), (14_400, 0.0)]),
            pv: map(&[
                (0, 0.0),
                (3600, 2000.0),
                (7200, 0.0),
                (10_800, 0.0),
                (14_400, 0.0),
            ]),
            battery_in: map(&[(0, 0.5), (3600, 1.0)]),
            battery_out: map(&[(0, 0.0), (3600, 0.0), (10_800, 0.2)]),
            // Hour 2 has only power (+ = discharging here); hour 3 has a half pair; hour 4 nothing.
            battery_power: map(&[(7200, 300.0), (3600, 999.0)]),
        }
    }

    #[test]
    fn counters_win_power_fills_gaps_and_incomplete_hours_are_skipped() {
        let (load, fallback) = reconstruct(&hourly(), 1000.0, true, -1.0);
        // h0: 1000 import − 500 into battery = 500 W.
        // h1: 200 + 2000 − 500 − 1000 = 700 W (counters win over the power value).
        // h2: 500 import + 300 W from the battery (power × sign −1 = −300 net in) = 800 W.
        // h3 has only battery_out and no power: skipped. h4 has nothing: skipped.
        assert_eq!(load, vec![(0, 500.0), (3600, 700.0), (7200, 800.0)]);
        assert_eq!(fallback, 1);
    }

    #[test]
    fn without_a_battery_every_complete_hour_counts() {
        let mut h = hourly();
        h.battery_in.clear();
        h.battery_out.clear();
        h.battery_power.clear();
        let (load, fallback) = reconstruct(&h, 1000.0, false, 1.0);
        assert_eq!(load.len(), 5);
        assert_eq!(load[1], (3600, 1700.0));
        assert_eq!(fallback, 0);
    }

    #[test]
    fn missing_grid_or_pv_skips_the_hour_and_load_is_never_negative() {
        let mut h = hourly();
        h.pv.remove(&0);
        h.grid_export.insert(7200, 5.0); // impossible: exports more than it has
        let (load, _) = reconstruct(&h, 1000.0, true, -1.0);
        assert!(load.iter().all(|&(t, _)| t != 0));
        assert!(load.iter().all(|&(_, w)| w >= 0.0));
    }

    #[test]
    fn energy_in_watt_hours_needs_no_scaling() {
        let h = Hourly {
            grid_import: map(&[(0, 800.0)]),
            grid_export: map(&[(0, 0.0)]),
            pv: map(&[(0, 100.0)]),
            battery_in: HashMap::new(),
            battery_out: HashMap::new(),
            battery_power: HashMap::new(),
        };
        assert_eq!(reconstruct(&h, 1.0, false, 1.0).0, vec![(0, 900.0)]);
    }

    #[test]
    fn merged_prefers_earlier_series_per_hour() {
        let mut store = Store::open_in_memory().unwrap();
        for k in ["p1", "backup"] {
            store.ensure_series(k, "kWh", SeriesKind::Sum).unwrap();
        }
        store.put_samples("p1", 3600, &[(0, 1.0), (3600, 2.0)]).unwrap();
        store
            .put_samples("backup", 3600, &[(3600, 9.0), (7200, 3.0)])
            .unwrap();
        let m = merged(&store, &["p1".into(), "backup".into()], 0, 10_000).unwrap();
        assert_eq!(m, map(&[(0, 1.0), (3600, 2.0), (7200, 3.0)]));
        assert!(merged(&store, &[], 0, 10_000).unwrap().is_empty());
    }

    const TZ: Tz = chrono_tz::Europe::Amsterdam;

    fn date(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    /// Hourly series from 1 Jan 2026 for `days` days.
    fn series(days: i64, f: impl Fn(i64) -> f64) -> Vec<(i64, f64)> {
        let start = 1_767_225_600; // 2026-01-01 00:00 UTC
        (0..24 * days)
            .map(|k| start + k * 3600)
            .map(|t| (t, f(t)))
            .collect()
    }

    fn no_temps() -> Temperatures {
        Temperatures {
            forecast: HashMap::new(),
            history: HashMap::new(),
        }
    }

    #[test]
    fn constant_load_is_forecast_perfectly() {
        let all = series(60, |_| 500.0);
        let e = evaluate_days(
            &all,
            &no_temps(),
            Weeks::All,
            date("2026-02-01"),
            date("2026-02-07"),
            TZ,
            Country::None,
        )
        .unwrap();
        assert_eq!(e.hours, 7 * 24);
        assert_eq!(e.mean_load, 500.0);
        for (method, s) in methods().iter().zip(&e.scores) {
            assert_eq!(s.err.n, 7 * 24, "{}", method.name);
            assert!(s.err.abs < 1e-6, "{}: {}", method.name, s.err.abs);
        }
        assert_eq!(e.correction, Correction::NONE);
    }

    #[test]
    fn data_after_the_issue_time_is_never_used() {
        // Forecasts for 10 Feb are issued 9 Feb 12:00 UTC. Changing the load
        // between then and the start of 10 Feb must not change its scores.
        let base = series(60, |t| 300.0 + ((t / 3600) % 24) as f64 * 10.0);
        let target = date("2026-02-10");
        let start = TZ
            .from_local_datetime(&target.and_hms_opt(0, 0, 0).unwrap())
            .unwrap()
            .timestamp();
        let cutoff = start - start.rem_euclid(86_400) - 12 * 3600;
        let mut changed = base.clone();
        for (t, v) in &mut changed {
            if (cutoff..start).contains(t) {
                *v += 5000.0;
            }
        }
        let run = |all: &[(i64, f64)]| {
            let e = evaluate_days(all, &no_temps(), Weeks::All, target, target, TZ, Country::None).unwrap();
            e.scores
                .iter()
                .map(|s| (s.err.abs, s.err.sq, s.err.sum))
                .collect::<Vec<_>>()
        };
        assert_eq!(run(&base), run(&changed));
        // Data after the evaluated period doesn't matter either.
        let mut later = base.clone();
        for (t, v) in &mut later {
            if *t >= start + 86_400 {
                *v = 0.0;
            }
        }
        assert_eq!(run(&base), run(&later));
    }

    #[test]
    fn incomplete_days_are_skipped_and_no_days_is_an_error() {
        let mut all = series(40, |_| 400.0);
        let hole = TZ
            .from_local_datetime(&date("2026-02-03").and_hms_opt(13, 0, 0).unwrap())
            .unwrap()
            .timestamp();
        all.retain(|&(t, _)| t != hole);
        let e = evaluate_days(
            &all,
            &no_temps(),
            Weeks::All,
            date("2026-02-01"),
            date("2026-02-05"),
            TZ,
            Country::None,
        )
        .unwrap();
        assert_eq!(e.hours, 4 * 24);
        let err = evaluate_days(
            &all,
            &no_temps(),
            Weeks::All,
            date("2027-01-01"),
            date("2027-01-02"),
            TZ,
            Country::None,
        );
        assert!(err.is_err());
    }

    fn score<'a>(e: &'a LoadEval, name: &str) -> &'a Score {
        &e.scores[methods().iter().position(|m| m.name == name).unwrap()]
    }

    /// A house at 400 W that goes to 700 W on 20 Feb, around the clock.
    fn stepped(days: i64) -> Vec<(i64, f64)> {
        let change = 1_767_225_600 + 50 * 86_400; // 2026-02-20 00:00 UTC
        series(days, |t| if t < change { 400.0 } else { 700.0 })
    }

    #[test]
    fn the_level_is_the_recent_load_against_the_profile() {
        let all = stepped(70);
        let actual: HashMap<i64, f64> = all.iter().copied().collect();
        let end = all.last().unwrap().0 + 3600;
        let change = end - 20 * 86_400;
        let at = |until: i64| {
            let history: Vec<(i64, f64)> = all.iter().copied().filter(|&(t, _)| t < until).collect();
            ProfileForecaster::new(&history, TZ, Country::None, ProfileOptions::default())
        };
        // Before the change the load is what the profile says.
        assert_eq!(level(&at(change), &actual, change, 14), 1.0);
        // A week after it: 7 days at 400 and 7 at 700 against a profile that is still near 400.
        let week = change + 7 * 86_400;
        let k = level(&at(week), &actual, week, 14);
        assert!((1.25..1.40).contains(&k), "{k}");
        // The last 3 days only: all of them at the new level.
        let k3 = level(&at(week), &actual, week, 3);
        assert!(k3 > k && k3 < 1.75, "{k3}");
        // Fewer than half of the hours measured: nothing is known about the level.
        let sparse: HashMap<i64, f64> = actual
            .iter()
            .filter(|&(&t, _)| t >= week - 6 * 86_400)
            .map(|(&t, &v)| (t, v))
            .collect();
        assert_eq!(level(&at(week), &sparse, week, 14), 1.0);
        assert_eq!(level(&at(week), &HashMap::new(), week, 14), 1.0);
        // An absurd ratio stays within the bounds.
        let tenfold: HashMap<i64, f64> = actual.iter().map(|(&t, &v)| (t, 10.0 * v)).collect();
        assert_eq!(level(&at(week), &tenfold, week, 14), LEVEL_BOUNDS.1);
        let nothing: HashMap<i64, f64> = actual.keys().map(|&t| (t, 0.0)).collect();
        assert_eq!(level(&at(week), &nothing, week, 14), LEVEL_BOUNDS.0);
    }

    #[test]
    fn a_level_factor_can_be_damped_or_held_back() {
        assert_eq!(Level::days(7).apply(1.3), 1.3);
        let half = Level {
            share: 0.5,
            ..Level::days(14)
        };
        assert!((half.apply(1.3) - 1.15).abs() < 1e-12 && (half.apply(0.8) - 0.9).abs() < 1e-12);
        let c = Level::CANDIDATE;
        assert_eq!((c.days, c.apply(1.2), c.apply(0.8)), (14, 1.0, 1.0));
        assert_eq!((c.apply(1.21), c.apply(0.79)), (1.21, 0.79));
    }

    #[test]
    fn the_level_methods_follow_a_change_and_leave_a_steady_load_alone() {
        // Scored from a week after the change: the profile is still catching up.
        let e = evaluate_days(
            &stepped(75),
            &no_temps(),
            Weeks::All,
            date("2026-02-27"),
            date("2026-03-10"),
            TZ,
            Country::None,
        )
        .unwrap();
        let bias = |name: &str| score(&e, name).err.bias().unwrap();
        assert!(bias("profile, mean") < -100.0, "{}", bias("profile, mean"));
        for name in [
            "profile + level 7 d",
            "profile + level 14 d",
            "level 14 d beyond 20%",
        ] {
            assert!(
                bias(name).abs() < 0.4 * bias("profile, mean").abs(),
                "{name}: {}",
                bias(name)
            );
        }
        // A shorter half-life catches up faster than the default, but slower than the level.
        assert!(bias("profile, half-life 7 d") > bias("profile, mean"));
        assert!(bias("profile, half-life 7 d") < bias("profile + level 7 d"));
        // A steady load: a level factor held back until it is clearly off is exactly 1, so
        // those methods are the profile to the last bit; the others are within rounding.
        let steady = series(75, |t| 300.0 + ((t / 3600) % 24) as f64 * 10.0);
        let e = evaluate_days(
            &steady,
            &no_temps(),
            Weeks::All,
            date("2026-02-27"),
            date("2026-03-10"),
            TZ,
            Country::None,
        )
        .unwrap();
        let plain = score(&e, "profile, mean");
        for m in methods().iter().filter(|m| !m.temperature) {
            let (Some(level), s) = (m.level, score(&e, m.name)) else {
                continue;
            };
            if level.beyond > 0.0 {
                assert_eq!((s.err.abs, s.err.sq), (plain.err.abs, plain.err.sq), "{}", m.name);
            } else {
                assert!((s.err.abs - plain.err.abs).abs() < 1e-6, "{}", m.name);
            }
        }
    }

    #[test]
    fn weeks_split_the_scored_days() {
        let all = series(80, |t| 300.0 + ((t / 86_400) % 5) as f64 * 40.0);
        let run = |weeks: Weeks| {
            evaluate_days(
                &all,
                &no_temps(),
                weeks,
                date("2026-02-20"),
                date("2026-03-19"),
                TZ,
                Country::None,
            )
            .unwrap()
        };
        let (every, even, odd) = (run(Weeks::All), run(Weeks::Even), run(Weeks::Odd));
        assert_eq!(every.hours, 28 * 24);
        assert_eq!((even.hours, odd.hours), (14 * 24, 14 * 24));
        let n = |e: &LoadEval| score(e, "profile, mean").err.n;
        assert_eq!(n(&even) + n(&odd), n(&every));
        let abs = |e: &LoadEval| score(e, "profile, mean").err.abs;
        assert!((abs(&even) + abs(&odd) - abs(&every)).abs() < 1e-6);
        assert_eq!(score(&even, "profile, mean").days, 14);
    }

    #[test]
    fn a_temperature_fit_on_recent_days_learns_the_same_slope() {
        // The cooling house of the test below: 50 W per °C above 18.
        let temp = |t: i64| {
            let day = t / 86_400;
            let hour = ((t / 3600) % 24) as f64;
            16.0 + ((day * 7) % 11) as f64 + 4.0 * (std::f64::consts::PI * (hour - 6.0) / 12.0).sin().max(0.0)
        };
        let all = series(100, |t| 400.0 + 50.0 * (temp(t) - 18.0).max(0.0));
        let actual: HashMap<i64, f64> = all.iter().copied().collect();
        let temps: HashMap<i64, f64> = all.iter().map(|&(t, _)| (t, temp(t))).collect();
        let until = all.last().unwrap().0 + 3600;
        let profile = ProfileForecaster::new(&all, TZ, Country::None, ProfileOptions::default());
        let fit = temperature_fit(&profile, &actual, &temps, until, TEMPERATURE_FIT_DAYS);
        assert!((fit.beta_cool - 50.0).abs() < 10.0, "{fit:?}");
        assert_eq!(fit.beta_heat, 0.0, "it never gets cold enough to heat");
        // The corrected forecast for a hot hour is closer than the profile's.
        let hot = (until - 30 * 3600..until)
            .step_by(3600)
            .max_by(|a, b| temp(*a).total_cmp(&temp(*b)))
            .unwrap();
        let (v, d_cdh, d_hdh) = temperature_anomaly(&profile, &temps, hot, temp(hot)).unwrap();
        let corrected = v + fit.apply(d_cdh, d_hdh);
        assert!((corrected - actual[&hot]).abs() < 0.5 * (v - actual[&hot]).abs());
        // Without temperatures there is nothing to fit or correct.
        assert_eq!(
            temperature_fit(&profile, &actual, &HashMap::new(), until, TEMPERATURE_FIT_DAYS),
            Correction::NONE
        );
        assert_eq!(temperature_anomaly(&profile, &HashMap::new(), hot, 25.0), None);
        // And no days to learn from: no correction.
        assert_eq!(
            temperature_fit(&profile, &actual, &temps, until, 0),
            Correction::NONE
        );
    }

    #[test]
    fn temperature_correction_learns_cooling_load() {
        // A heatwave pattern: daily temperature cycles between days; each °C
        // above 18 adds 50 W. The plain profile lags; the corrected one doesn't.
        let temp = |t: i64| {
            let day = t / 86_400;
            let hour = ((t / 3600) % 24) as f64;
            16.0 + ((day * 7) % 11) as f64 + 4.0 * (std::f64::consts::PI * (hour - 6.0) / 12.0).sin().max(0.0)
        };
        let all = series(100, |t| 400.0 + 50.0 * (temp(t) - 18.0).max(0.0));
        let temps: HashMap<i64, f64> = all.iter().map(|&(t, _)| (t, temp(t))).collect();
        let temps = Temperatures {
            forecast: temps.clone(),
            history: temps,
        };
        let e = evaluate_days(
            &all,
            &temps,
            Weeks::All,
            date("2026-02-15"),
            date("2026-04-05"),
            TZ,
            Country::None,
        )
        .unwrap();
        let mae = |name: &str| {
            let s = &e.scores[methods().iter().position(|m| m.name == name).unwrap()];
            s.err.mae().unwrap()
        };
        assert!(
            mae("profile, mean + temperature") < 0.5 * mae("profile, mean"),
            "{} vs {}",
            mae("profile, mean + temperature"),
            mae("profile, mean")
        );
        assert!((e.correction.beta_cool - 50.0).abs() < 10.0, "{:?}", e.correction);
    }
}
