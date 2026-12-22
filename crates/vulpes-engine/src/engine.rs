use crate::time::{day_start, local_date, local_midnight};
use crate::{
    Error, FullChargePlan, LoadTemperature, Location, PlanRequest, PlanResponse, PlanSummary, PriceForecast,
    PriceMethod, Result, SlotPlan, TemperatureRequest, WeatherRequest, WeatherSlot,
};
use chrono::{DateTime, Datelike};
use chrono_tz::Tz;
use std::collections::{HashMap, HashSet};
use vulpes_load::temperature::{self, Correction};
use vulpes_load::{Country, ProfileForecaster, ProfileOptions};
use vulpes_opt::{FullCharge, Problem, SlotInput, optimize, terminal_value};
use vulpes_price::wholesale::{Drivers, Method, WholesaleForecaster, hourly_means};
use vulpes_solar::model::{Weather, system_ac_power, validate_planes};
use vulpes_solar::sun_position;
use vulpes_sources::open_meteo::WeatherSeries;
use vulpes_sources::{Location as SrcLocation, open_meteo};

pub(crate) const WEATHER_VARS: &[&str] = &[
    "shortwave_radiation",
    "direct_normal_irradiance",
    "diffuse_radiation",
    "temperature_2m",
    "wind_speed_10m",
];

/// How long a full charge stays at the maximum SOC (hours): a BMS typically wants the
/// absorption voltage for half an hour, after a taper.
const FULL_CHARGE_HOLD_H: f64 = 1.0;

/// Longest planning horizon accepted (hours): weather forecasts do not reach further.
pub(crate) const MAX_HORIZON_H: u32 = 240;

/// Weather per slot start: the request's own, or the forecast fetched for it.
fn fetch_weather(req: &PlanRequest) -> Result<HashMap<i64, WeatherSlot>> {
    if let Some(w) = &req.weather {
        return Ok(w.iter().map(|s| (s.start, *s)).collect());
    }
    fetch_forecast(
        &req.location,
        &req.weather_models,
        req.weather_tail_model.as_deref(),
        req.horizon_h,
    )
}

/// Forecast days to fetch for a plan over `horizon_h`, from the start of today (UTC):
/// the horizon from any hour of today, within what Open-Meteo offers.
fn forecast_days(horizon_h: u32) -> u8 {
    (horizon_h / 24 + 2).min(16) as u8
}

/// The forecast per slot start: the mean over all models that have the slot,
/// and the tail model where none of them does.
fn fetch_forecast(
    location: &Location,
    models: &[String],
    tail: Option<&str>,
    horizon_h: u32,
) -> Result<HashMap<i64, WeatherSlot>> {
    let mut models: Vec<&str> = models.iter().map(String::as_str).collect();
    // A tail model that is also a regular model is simply averaged with the rest.
    let tail = tail.filter(|t| !models.contains(t));
    models.extend(tail);
    let series = open_meteo::fetch(&open_meteo::Request {
        location: SrcLocation {
            lat: location.lat,
            lon: location.lon,
        },
        models: &models,
        vars: WEATHER_VARS,
        // One past day: the forecast starts at UTC midnight, after sunrise in the far east,
        // and "PV forecast today" needs the weather since local midnight.
        range: open_meteo::Range::Forecast {
            days: forecast_days(horizon_h),
            past_days: 1,
        },
    })
    .map_err(|e| Error::Weather(e.to_string()))?;
    Ok(with_tail(series, tail))
}

/// The weather slots in time order, as a plan request takes them.
fn in_order(weather: HashMap<i64, WeatherSlot>) -> Vec<WeatherSlot> {
    let mut slots: Vec<WeatherSlot> = weather.into_values().collect();
    slots.sort_by_key(|s| s.start);
    slots
}

/// Fetch the weather forecast a plan needs, to pass as [`PlanRequest::weather`].
/// A host that plans every quarter hour fetches it once an hour and keeps
/// planning on it when a later fetch fails.
pub fn weather(req: &WeatherRequest) -> Result<Vec<WeatherSlot>> {
    if req.horizon_h == 0 || req.horizon_h > MAX_HORIZON_H {
        return Err(Error::Request(format!("horizon_h must be 1 to {MAX_HORIZON_H}")));
    }
    let weather = fetch_forecast(
        &req.location,
        &req.weather_models,
        req.weather_tail_model.as_deref(),
        req.horizon_h,
    )?;
    Ok(in_order(weather))
}

const TEMPERATURE_VAR: &str = "temperature_2m";

/// Fetch the hourly air temperature of past days, to pass as
/// [`PlanRequest::temperature_history`]: archived short-range forecasts of the plan's
/// own weather models. A host fetches the days it has not got yet, once a day.
pub fn temperature_history(req: &TemperatureRequest) -> Result<Vec<(i64, f64)>> {
    if req.start > req.end {
        return Err(Error::Request(format!(
            "start {} is after end {}",
            req.start, req.end
        )));
    }
    let mut models: Vec<&str> = req.weather_models.iter().map(String::as_str).collect();
    let tail = req.weather_tail_model.as_deref().filter(|t| !models.contains(t));
    models.extend(tail);
    let series = open_meteo::fetch(&open_meteo::Request {
        location: SrcLocation {
            lat: req.location.lat,
            lon: req.location.lon,
        },
        models: &models,
        vars: &[TEMPERATURE_VAR],
        range: open_meteo::Range::Historical {
            start: req.start,
            end: req.end,
        },
    })
    .map_err(|e| Error::Weather(e.to_string()))?;
    Ok(hourly_temperature(series, tail))
}

/// Hourly mean temperature `(hour_start, °C)` in time order from the per-model
/// 15-minute series: the mean of the regular models that have the quarter hour, the
/// `tail` model where none of them does, as the forecast is combined ([`with_tail`]).
/// An hour without all four quarters is left out.
fn hourly_temperature(series: Vec<WeatherSeries>, tail: Option<&str>) -> Vec<(i64, f64)> {
    let mean = |series: Vec<WeatherSeries>| -> HashMap<i64, f64> {
        let mut acc: HashMap<i64, (f64, u32)> = HashMap::new();
        let points = series
            .into_iter()
            .filter(|s| s.var == TEMPERATURE_VAR)
            .flat_map(|s| s.points);
        for (t, v) in points.filter(|(_, v)| v.is_finite()) {
            let e = acc.entry(t).or_default();
            e.0 += v;
            e.1 += 1;
        }
        acc.into_iter()
            .map(|(t, (sum, n))| (t, sum / f64::from(n)))
            .collect()
    };
    let (tail_series, regular): (Vec<_>, Vec<_>) =
        series.into_iter().partition(|s| Some(s.model.as_str()) == tail);
    let mut quarters = mean(regular);
    for (t, v) in mean(tail_series) {
        quarters.entry(t).or_insert(v);
    }
    let mut hours: Vec<(i64, f64)> = hourly_means(quarters).into_iter().collect();
    hours.sort_by_key(|h| h.0);
    hours
}

/// The load profile's temperature correction for one plan: the hourly temperatures
/// it compares, and the slopes fitted on the profile's errors of the last weeks.
struct LoadCorrection {
    /// °C by hour start: the request's history, and the plan's weather for the hours
    /// that has (from yesterday on, and fetched more often than the history).
    temps: HashMap<i64, f64>,
    correction: Correction,
}

impl LoadCorrection {
    /// `None` when the request has no temperature history: the plain profile is used.
    /// `until` is the start of the current hour; the fit only uses hours before it.
    fn fit(
        req: &PlanRequest,
        weather: &HashMap<i64, WeatherSlot>,
        profile: &ProfileForecaster,
        load: &[(i64, f64)],
        until: i64,
    ) -> Option<Self> {
        if req.temperature_history.is_empty() {
            return None;
        }
        let finite = |&(_, v): &(i64, f64)| v.is_finite();
        let mut temps: HashMap<i64, f64> = req.temperature_history.iter().copied().filter(finite).collect();
        temps.extend(hourly_means(
            weather.values().map(|w| (w.start, w.temp_air)).filter(finite),
        ));
        let actual: HashMap<i64, f64> = load.iter().copied().collect();
        let correction = temperature::fit_recent(profile, &actual, &temps, until, temperature::FIT_DAYS);
        Some(Self { temps, correction })
    }

    /// Whether the fit found a slope: without one the profile needs no correcting.
    fn active(&self) -> bool {
        self.correction != Correction::NONE
    }

    /// The corrected forecast for `hour`; `None` without a temperature for the hour
    /// or for one of its reference days.
    fn forecast(&self, profile: &ProfileForecaster, hour: i64) -> Option<f64> {
        let temp = *self.temps.get(&hour)?;
        temperature::corrected(profile, &self.temps, self.correction, hour, temp)
    }
}

/// Average the regular models, then fill the slots none of them has from the
/// `tail` model. The regular models are finer and more accurate, but end
/// about two days ahead.
pub(crate) fn with_tail(series: Vec<WeatherSeries>, tail: Option<&str>) -> HashMap<i64, WeatherSlot> {
    let (tail_series, regular): (Vec<_>, Vec<_>) =
        series.into_iter().partition(|s| Some(s.model.as_str()) == tail);
    let mut weather = average_models(regular);
    for (t, slot) in average_models(tail_series) {
        weather.entry(t).or_insert(slot);
    }
    weather
}

/// Combine per-model series into one weather slot per start time: the mean
/// over the models that have all variables at that time.
pub(crate) fn average_models(series: Vec<WeatherSeries>) -> HashMap<i64, WeatherSlot> {
    // (start, model) -> [ghi, dni, dhi, temp, wind]
    let mut per: HashMap<(i64, String), [Option<f64>; 5]> = HashMap::new();
    for s in series {
        let Some(k) = WEATHER_VARS.iter().position(|v| *v == s.var) else {
            continue;
        };
        for (t, v) in s.points {
            per.entry((t, s.model.clone())).or_insert([None; 5])[k] = Some(v);
        }
    }
    let mut acc: HashMap<i64, ([f64; 5], u32)> = HashMap::new();
    for ((t, _), vals) in per {
        if let [Some(a), Some(b), Some(c), Some(d), Some(e)] = vals {
            let entry = acc.entry(t).or_default();
            for (x, v) in entry.0.iter_mut().zip([a, b, c, d, e]) {
                *x += v;
            }
            entry.1 += 1;
        }
    }
    acc.into_iter()
        .map(|(t, (s, n))| {
            let n = n as f64;
            (
                t,
                WeatherSlot {
                    start: t,
                    ghi: s[0] / n,
                    dni: s[1] / n,
                    dhi: s[2] / n,
                    temp_air: s[3] / n,
                    wind_speed: s[4] / n,
                },
            )
        })
        .collect()
}

/// AC power of the planes in the slot starting at `t` (mean W), from the
/// weather of its quarter hours; `None` without weather. Before curtailment.
fn slot_pv(req: &PlanRequest, weather: &HashMap<i64, WeatherSlot>, t: i64, step: i64) -> Option<f64> {
    let ws = weather_for(weather, t, step)?;
    let mut total = 0.0;
    for w in &ws {
        let sun = sun_position((w.start + 450) as f64, req.location.lat, req.location.lon);
        let doy = DateTime::from_timestamp(w.start, 0).map_or(1, |d| d.ordinal());
        let wx = Weather {
            ghi: w.ghi,
            dni: w.dni,
            dhi: w.dhi,
            temp_air: w.temp_air,
            wind_speed: w.wind_speed,
        };
        total += system_ac_power(&req.planes, sun, wx, doy);
    }
    Some(total / ws.len() as f64)
}

/// As [`slot_pv`], but a slot without weather counts as 0 when the sun is
/// down (the forecast may start at UTC midnight, after local midnight). With
/// the sun up it stays `None`.
fn slot_pv_or_dark(req: &PlanRequest, weather: &HashMap<i64, WeatherSlot>, t: i64, step: i64) -> Option<f64> {
    slot_pv(req, weather, t, step).or_else(|| {
        let sun = sun_position((t + step / 2) as f64, req.location.lat, req.location.lon);
        (sun.elevation() <= 0.0).then_some(0.0)
    })
}

/// PV energy per hour `(hour_start, Wh)`, before curtailment: the hours from
/// local midnight of the day of `start` that end at or before `end`,
/// including the ones that have passed. Each hour is the sum of its quarter
/// hours, whatever the plan's step. An hour with a daylight quarter hour
/// without weather is left out.
fn pv_hourly(
    req: &PlanRequest,
    weather: &HashMap<i64, WeatherSlot>,
    tz: Tz,
    start: i64,
    end: i64,
) -> Vec<(i64, f64)> {
    let Some(mut hour) = day_start(start, tz) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while hour + 3600 <= end {
        let wh: Option<f64> = (0..4)
            .map(|k| slot_pv_or_dark(req, weather, hour + k * 900, 900).map(|w| w * 0.25))
            .sum();
        if let Some(wh) = wh {
            out.push((hour, wh));
        }
        hour += 3600;
    }
    out
}

/// PV energy per local day (kWh): today, the rest of today from the current
/// slot, tomorrow and the day after. A slot without weather counts as 0 when
/// the sun is down (the forecast may start at UTC midnight, after local
/// midnight); with the sun up it makes that day's figure `None`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PvDays {
    pub today: Option<f64>,
    pub today_remaining: Option<f64>,
    pub tomorrow: Option<f64>,
    pub day_after: Option<f64>,
}

fn pv_days(req: &PlanRequest, weather: &HashMap<i64, WeatherSlot>, tz: Tz, start: i64, step: i64) -> PvDays {
    let dt_h = step as f64 / 3600.0;
    let midnight = |d| local_midnight(tz, d);
    let today = local_date(start, tz);
    // Energy of the slots in [from, to); None if a daylight slot has no weather.
    let energy = |from: i64, to: i64| -> Option<f64> {
        let first = from + (step - from.rem_euclid(step)) % step;
        let mut wh = 0.0;
        let mut t = first;
        while t < to {
            wh += slot_pv_or_dark(req, weather, t, step)? * dt_h;
            t += step;
        }
        Some(wh / 1000.0)
    };
    let day = |offset: u64| -> Option<(i64, i64)> {
        let d = today?.checked_add_days(chrono::Days::new(offset))?;
        Some((midnight(d)?, midnight(d.succ_opt()?)?))
    };
    let sum = |offset: u64| day(offset).and_then(|(a, b)| energy(a, b));
    PvDays {
        today: sum(0),
        today_remaining: day(0).and_then(|(_, end)| energy(start, end)),
        tomorrow: sum(1),
        day_after: sum(2),
    }
}

/// The quarter hours of a 15-minute weather series in `[start, start + step)`;
/// missing ones are skipped, `None` when there are none.
fn weather_for(weather: &HashMap<i64, WeatherSlot>, start: i64, step: i64) -> Option<Vec<WeatherSlot>> {
    let v: Vec<WeatherSlot> = (0..(step / 900).max(1))
        .filter_map(|k| weather.get(&(start + k * 900)).copied())
        .collect();
    (!v.is_empty()).then_some(v)
}

/// How far the weather reaches over the PV forecast of the horizon:
/// `(covered, gaps)`. `covered` counts the slots up to the last one with
/// weather; the plan ends there, because planning further would mean guessing
/// the sun. `gaps` counts the slots without weather before that point.
///
/// An error when the weather is too thin to plan on: it must reach three
/// quarters of the first day (`day_slots`), or of the horizon when that is
/// shorter, with at most a quarter of the covered slots missing.
fn weather_cover(pv: &[Option<f64>], day_slots: usize) -> std::result::Result<(usize, usize), String> {
    let n = pv.len();
    let covered = pv.iter().rposition(|p| p.is_some()).map_or(0, |i| i + 1);
    let needed = (n.min(day_slots) * 3).div_ceil(4);
    if covered < needed {
        return Err(format!(
            "weather covers {covered} of {n} slots; at least {needed} are needed"
        ));
    }
    let gaps = pv[..covered].iter().filter(|p| p.is_none()).count();
    if gaps > covered / 4 {
        return Err(format!("no weather for {gaps} of the first {covered} slots"));
    }
    Ok((covered, gaps))
}

/// Load history without the hours a house cannot have consumed: more than the
/// grid connection, the battery and the solar panels can deliver together (or
/// not a finite number). Such hours come from meter glitches, like a counter
/// reset, and one of them distorts the profile's mean for weeks. Returns the
/// kept history and the number of hours left out.
fn plausible_load(req: &PlanRequest) -> (Vec<(i64, f64)>, usize) {
    let limit_w =
        req.grid.max_import_w + req.battery.max_discharge_w + req.planes.iter().map(|p| p.pdc0).sum::<f64>();
    let kept: Vec<(i64, f64)> = req
        .load_history
        .iter()
        .copied()
        .filter(|&(_, w)| w.is_finite() && w <= limit_w)
        .collect();
    let ignored = req.load_history.len() - kept.len();
    (kept, ignored)
}

pub fn plan(req: &PlanRequest) -> Result<PlanResponse> {
    req.battery.validate()?;
    req.grid.validate()?;
    if req.modes.is_empty() {
        return Err(Error::Request("no modes defined".into()));
    }
    let mut names = HashSet::new();
    if let Some(m) = req.modes.iter().find(|m| !names.insert(m.name.as_str())) {
        return Err(Error::Request(format!("duplicate mode name '{}'", m.name)));
    }
    if req.step_s <= 0 || req.step_s % 900 != 0 {
        return Err(Error::Request("step_s must be a positive multiple of 900".into()));
    }
    if req.horizon_h > MAX_HORIZON_H || i64::from(req.horizon_h) * 3600 < req.step_s {
        return Err(Error::Request(format!(
            "horizon_h must cover at least one slot and be at most {MAX_HORIZON_H}"
        )));
    }
    if !(req.tariff.a.is_finite() && req.tariff.b.is_finite()) {
        return Err(Error::Request("tariff: a and b must be numbers".into()));
    }
    if !(req.export.a.is_finite() && req.export.b.is_finite()) {
        return Err(Error::Request("export: a and b must be numbers".into()));
    }
    // A fixed import price (a = 0) says nothing about the wholesale price, so
    // it only goes with an export price that doesn't follow it either.
    if req.tariff.a == 0.0 && req.export.a != 0.0 {
        return Err(Error::Request(
            "tariff: a can only be 0 when export.a is 0 too: the export price follows the wholesale \
             price, which is derived from the import price"
                .into(),
        ));
    }
    if !req.soc_wh.is_finite() {
        return Err(Error::Request("soc_wh must be a number".into()));
    }
    validate_planes(&req.planes).map_err(Error::Request)?;
    let tz: Tz = req
        .timezone
        .parse()
        .map_err(|_| Error::Request(format!("unknown time zone '{}'", req.timezone)))?;
    let country = match req.country.as_str() {
        "nl" => Country::Netherlands,
        _ => Country::None,
    };
    let mut warnings = Vec::new();
    let step = req.step_s;
    let start = req.now - req.now.rem_euclid(step);
    let horizon = (i64::from(req.horizon_h) * 3600 / step) as usize;
    let dt_h = step as f64 / 3600.0;

    // PV forecast per slot.
    let weather = fetch_weather(req)?;
    let mut pv: Vec<Option<f64>> = (0..horizon)
        .map(|i| slot_pv(req, &weather, start + i as i64 * step, step))
        .collect();
    let pv_days = pv_days(req, &weather, tz, start, step);
    // Plan as far as the weather reaches: a tail model that is missing must
    // not cost the plan for the days the other models do cover.
    let day_slots = (24 * 3600 / step) as usize;
    let (n, pv_gaps) = weather_cover(&pv, day_slots).map_err(Error::Weather)?;
    pv.truncate(n);
    if n < horizon {
        warnings.push(format!(
            "weather reaches {n} of {horizon} slots ahead; the plan ends there"
        ));
    }
    if pv_gaps > 0 {
        warnings.push(format!("no weather for {pv_gaps} slots; PV assumed 0 there"));
    }

    // Load forecast (hourly profile, applied to each slot of the hour).
    let (load_history, load_ignored) = plausible_load(req);
    if load_ignored > 0 {
        warnings.push(format!(
            "ignored {load_ignored} load hours above the physical limit"
        ));
    }
    if load_history.is_empty() {
        return Err(Error::Request("load_history is empty".into()));
    }
    let load_fc = ProfileForecaster::new(&load_history, tz, country, ProfileOptions::default());
    let mean_load = load_history.iter().map(|x| x.1).sum::<f64>() / load_history.len() as f64;
    let mut load_fallback = 0;
    // Corrected for temperature when the host passed the temperatures of the load history.
    let this_hour = start - start.rem_euclid(3600);
    let load_correction = LoadCorrection::fit(req, &weather, &load_fc, &load_history, this_hour);
    let (mut load_corrected, mut load_uncorrected) = (0usize, 0usize);
    // One load forecast per hour, shared by the hour's slots: the value, and whether
    // it is the profile (corrected or not) or, without a profile, nothing.
    let mut last_load: Option<(i64, Option<(f64, bool)>)> = None;
    let mut hour_load = |hour: i64| match last_load {
        Some((h, v)) if h == hour => v,
        _ => {
            let corrected = load_correction
                .as_ref()
                .filter(|c| c.active())
                .and_then(|c| c.forecast(&load_fc, hour));
            let v = match corrected {
                Some(w) => Some((w, true)),
                None => load_fc.forecast(hour).map(|w| (w, false)),
            };
            last_load = Some((hour, v));
            v
        }
    };

    // Prices: published where known, else forecast wholesale through the tariff:
    // the similar-day profile, corrected for wind and solar when that has done better
    // lately, and anchored to the latest wholesale prices.
    let price_fc = (!req.wholesale_history.is_empty()).then(|| {
        let (past, ahead) = match &req.price_drivers {
            Some(d) => (Drivers::from_rows(&d.past), Drivers::from_rows(&d.ahead)),
            None => (Drivers::default(), Drivers::default()),
        };
        WholesaleForecaster::new(&req.wholesale_history, past, ahead, tz, req.now)
    });
    let (mut forecast_slots, mut corrected_slots, mut published_slots) = (0usize, 0usize, 0usize);
    let mut first_forecast_hour = None;
    // One wholesale forecast per hour, shared by the hour's slots.
    let mut last_hour: Option<(i64, Option<(f64, bool)>)> = None;
    let mut hour_fc = |hour: i64| match last_hour {
        Some((h, v)) if h == hour => v,
        _ => {
            let v = price_fc.as_ref().and_then(|f| f.forecast(hour));
            last_hour = Some((hour, v));
            v
        }
    };
    // `validate` rejects `tariff.a == 0` with `export.a != 0`, so this always has a price.
    let export_from = |import: f64| {
        req.export
            .from_import(import, &req.tariff)
            .unwrap_or(req.export.b)
    };
    // The mean of the published prices: the known ones and the published wholesale ones.
    let published_imports: Vec<f64> = req
        .known_prices
        .iter()
        .map(|p| p.import)
        .chain(
            req.published_wholesale
                .iter()
                .map(|p| req.tariff.price(p.wholesale)),
        )
        .collect();
    let mean_known = (!published_imports.is_empty())
        .then(|| published_imports.iter().sum::<f64>() / published_imports.len() as f64);
    let mut price_fallback = 0;

    let mut inputs = Vec::with_capacity(n);
    let mut known_flags = Vec::with_capacity(n);
    for (i, pv_w) in pv.iter().enumerate() {
        let t = start + i as i64 * step;
        let hour = t - t.rem_euclid(3600);
        let load = match hour_load(hour) {
            Some((w, corrected)) => {
                load_corrected += usize::from(corrected);
                load_uncorrected += usize::from(!corrected);
                w
            }
            None => {
                load_fallback += 1;
                mean_load
            }
        };
        let known = req.known_prices.iter().find(|p| p.start <= t && t < p.end);
        // Without a known price, a published wholesale price through the tariff.
        let published = known
            .is_none()
            .then(|| req.published_wholesale.iter().find(|p| p.start <= t && t < p.end))
            .flatten();
        match (known, published) {
            (None, None) => forecast_slots += 1,
            (None, Some(_)) => published_slots += 1,
            _ => {}
        }
        let import = match (known, published) {
            (Some(p), _) => p.import,
            (None, Some(p)) => req.tariff.price(p.wholesale),
            (None, None) => match hour_fc(hour) {
                Some((w, corrected)) => {
                    corrected_slots += usize::from(corrected);
                    first_forecast_hour.get_or_insert(hour);
                    req.tariff.price(w)
                }
                None => {
                    price_fallback += 1;
                    mean_known
                        .ok_or_else(|| Error::Request("no known prices and no wholesale history".into()))?
                }
            },
        };
        known_flags.push(known.is_some() || published.is_some());
        inputs.push(SlotInput {
            load_w: load,
            pv_w: pv_w.unwrap_or(0.0),
            import_price: import,
            // From the wholesale price itself where it was published, as the review does.
            export_price: published.map_or_else(
                || export_from(import),
                |p| req.export.a * p.wholesale + req.export.b,
            ),
            min_soc_wh: None,
        });
    }
    if load_fallback > 0 {
        warnings.push(format!(
            "load profile missing for {load_fallback} slots; used the historical mean"
        ));
    }
    let load_temperature = load_correction.as_ref().map(|c| LoadTemperature {
        heating_w_per_degree: c.correction.beta_heat,
        cooling_w_per_degree: c.correction.beta_cool,
        slots: load_corrected,
    });
    if load_correction.as_ref().is_some_and(LoadCorrection::active) && load_uncorrected > 0 {
        warnings.push(format!(
            "no temperature for {load_uncorrected} slots or their reference days; load not corrected there"
        ));
    }
    if price_fallback > 0 {
        warnings.push(format!(
            "no price forecast for {price_fallback} slots; used the mean known price"
        ));
    }
    let mut price_forecast = price_forecast(
        price_fc.as_ref(),
        req.price_drivers.is_some(),
        forecast_slots,
        corrected_slots,
        price_fallback,
        &mut warnings,
    );
    price_forecast.published_slots = published_slots;
    price_forecast.anchor_offset = price_fc
        .as_ref()
        .and_then(WholesaleForecaster::anchor)
        .zip(first_forecast_hour)
        .map(|(anchor, hour)| anchor.at(hour));

    let terminal = terminal_value(&inputs, &req.battery);
    let plan = optimize(&Problem {
        slots: &inputs,
        dt_h,
        modes: &req.modes,
        battery: &req.battery,
        grid: &req.grid,
        soc0_wh: req.soc_wh,
        terminal_value_per_kwh: terminal,
        soc_step_wh: 100.0,
        full_charge: req.full_charge.map(|f| FullCharge {
            from_h: (f.from - start) as f64 / 3600.0,
            due_h: (f.due - start) as f64 / 3600.0,
            hold_h: FULL_CHARGE_HOLD_H,
        }),
    });
    let full_charge = req.full_charge.map(|f| FullChargePlan {
        from: f.from,
        due: f.due,
        planned_end: plan.full_charge.map(|i| start + (i as i64 + 1) * step),
    });
    let slots: Vec<SlotPlan> = plan
        .slots
        .iter()
        .zip(&inputs)
        .zip(&known_flags)
        .enumerate()
        .map(|(i, ((p, inp), &known))| SlotPlan {
            start: start + i as i64 * step,
            mode: req.modes[p.mode].name.clone(),
            soc_pct: 100.0 * p.soc_wh / req.battery.capacity_wh,
            battery_w: p.battery_w,
            grid_w: p.grid_w,
            pv_w: inp.pv_w,
            load_w: inp.load_w,
            import_price: inp.import_price,
            export_price: inp.export_price,
            price_known: known,
        })
        .collect();
    let day_slots = day_slots.min(n);
    let kwh = |f: &dyn Fn(&SlotInput) -> f64| inputs[..day_slots].iter().map(f).sum::<f64>() * dt_h / 1000.0;
    Ok(PlanResponse {
        version: env!("CARGO_PKG_VERSION").into(),
        summary: PlanSummary {
            mode_now: slots.first().map(|s| s.mode.clone()).unwrap_or_default(),
            cost: plan.cost,
            pv_kwh_24h: kwh(&|s| s.pv_w),
            pv_kwh_today: pv_days.today,
            pv_kwh_today_remaining: pv_days.today_remaining,
            pv_kwh_tomorrow: pv_days.tomorrow,
            pv_kwh_day_after: pv_days.day_after,
            load_kwh_24h: kwh(&|s| s.load_w),
            terminal_value_per_kwh: terminal,
        },
        slots,
        pv_hourly: pv_hourly(req, &weather, tz, start, start + n as i64 * step),
        price_forecast: Some(price_forecast),
        load_temperature,
        full_charge,
        warnings,
    })
}

/// What the plan's unpublished prices came from, with a warning when the
/// wind/solar drivers were given but did not reach every forecast slot.
fn price_forecast(
    fc: Option<&WholesaleForecaster>,
    with_drivers: bool,
    slots: usize,
    corrected: usize,
    fallback: usize,
    warnings: &mut Vec<String>,
) -> PriceForecast {
    let check = fc.and_then(WholesaleForecaster::check);
    let method = if slots == 0 {
        PriceMethod::Published
    } else if fallback == slots {
        PriceMethod::MeanKnown
    } else if fc.map(WholesaleForecaster::method) == Some(Method::Regression) {
        PriceMethod::Regression
    } else {
        PriceMethod::Profile
    };
    if method == PriceMethod::Regression && corrected < slots - fallback {
        warnings.push(format!(
            "no wind/solar forecast for {} price slots; used the price profile there",
            slots - fallback - corrected
        ));
    }
    if with_drivers && check.is_none() && slots > 0 && fc.is_some() {
        warnings.push(
            "too little wind/solar history for the price correction yet; used the price profile".into(),
        );
    }
    PriceForecast {
        method,
        slots,
        published_slots: 0,
        check_days: check.map(|c| c.days),
        profile_mae: check.map(|c| c.profile_mae),
        regression_mae: check.map(|c| c.regression_mae),
        anchor_offset: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExportTariff, KnownPrice, Location, PublishedPrice};
    use chrono::TimeZone;
    use vulpes_core::{BatteryParams, Behaviour, GridLimits, ModeDef};
    use vulpes_price::LinearTariff;
    use vulpes_solar::PlaneParams;

    fn request(now: i64) -> PlanRequest {
        let m = |n: &str, b| ModeDef {
            name: n.into(),
            behaviour: b,
            pv_curtail: false,
            no_export: false,
        };
        // Clear-sky-ish synthetic weather every 15 minutes for two days.
        let weather = (0..(2 * 96))
            .map(|k| {
                let t = now - now.rem_euclid(900) + k * 900;
                let s = sun_position((t + 450) as f64, 52.0, 5.0);
                let cz = s.zenith.to_radians().cos().max(0.0);
                let dni = if cz > 0.0 {
                    800.0 * (-0.15 / cz.max(0.05)).exp()
                } else {
                    0.0
                };
                WeatherSlot {
                    start: t,
                    ghi: dni * cz + 80.0 * cz,
                    dni,
                    dhi: 80.0 * cz,
                    temp_air: 12.0,
                    wind_speed: 3.0,
                }
            })
            .collect();
        PlanRequest {
            now,
            step_s: 900,
            horizon_h: 24,
            location: Location { lat: 52.0, lon: 5.0 },
            timezone: "Europe/Amsterdam".into(),
            country: "nl".into(),
            battery: BatteryParams {
                capacity_wh: 10_000.0,
                max_charge_w: 3000.0,
                max_discharge_w: 3000.0,
                charge_eff: 0.95,
                discharge_eff: 0.95,
                min_soc: 0.1,
                max_soc: 1.0,
                wear_cost_per_kwh: 0.02,
            },
            grid: GridLimits {
                max_import_w: 17_000.0,
                max_export_w: 17_000.0,
            },
            modes: vec![
                m("Charging", Behaviour::GridSetpoint { w: 3000.0 }),
                m("Grid", Behaviour::NoDischarge),
                m("Net Zero", Behaviour::SelfConsume),
                m("Discharging", Behaviour::GridSetpoint { w: -3000.0 }),
            ],
            soc_wh: 5000.0,
            planes: vec![PlaneParams::new(180.0, 35.0, 3000.0, 2800.0)],
            weather_models: vec![],
            weather_tail_model: None,
            load_history: (0..(24 * 30))
                .map(|h| (now - 30 * 86_400 + h * 3600, 400.0))
                .collect(),
            known_prices: (0..24)
                .map(|h| {
                    let s = now - now.rem_euclid(3600) + h * 3600;
                    KnownPrice {
                        start: s,
                        end: s + 3600,
                        import: if h < 6 { 0.10 } else { 0.40 },
                    }
                })
                .collect(),
            published_wholesale: vec![],
            tariff: LinearTariff { a: 1.21, b: 0.13 },
            export: ExportTariff { a: 1.21, b: 0.0 },
            wholesale_history: vec![],
            price_drivers: None,
            weather: Some(weather),
            full_charge: None,
            temperature_history: vec![],
        }
    }

    #[test]
    fn produces_a_full_plan_offline() {
        let now = 1_781_000_000; // mid-June 2026
        let resp = plan(&request(now)).unwrap();
        assert_eq!(resp.slots.len(), 96);
        assert!(resp.summary.pv_kwh_24h > 5.0, "{:?}", resp.summary);
        assert!((resp.summary.load_kwh_24h - 9.6).abs() < 0.5);
        assert!(resp.slots.iter().all(|s| s.price_known));
        assert!(resp.slots.iter().all(|s| (10.0..=100.0).contains(&s.soc_pct)));
        // Cheap first hours, expensive later, and a sunny morning: the battery
        // fills from solar alone, so "Charging" (a tie once it is full) is not planned.
        let cheap = &resp.slots[..24];
        assert!(cheap.iter().all(|s| s.mode != "Charging"), "{cheap:?}");
        assert!(cheap.iter().all(|s| s.grid_w <= 1e-6), "{cheap:?}");
        assert!(cheap.last().unwrap().soc_pct > 99.9, "{cheap:?}");
        // Without sun it charges from the grid in the cheap hours.
        let mut dark = request(now);
        for w in dark.weather.as_mut().unwrap() {
            (w.ghi, w.dni, w.dhi) = (0.0, 0.0, 0.0);
        }
        let resp = plan(&dark).unwrap();
        assert!(
            resp.slots[..24]
                .iter()
                .any(|s| s.mode == "Charging" && s.battery_w > 0.0),
            "{:?}",
            &resp.slots[..24]
        );
    }

    #[test]
    fn planes_on_a_shared_inverter_clip_together() {
        let mut r = request(1_781_000_000);
        // East and west, each 3 kWp; separate 2 kW inverters vs one shared 2 kW inverter.
        r.planes = vec![
            PlaneParams::new(90.0, 35.0, 3000.0, 2000.0),
            PlaneParams::new(270.0, 35.0, 3000.0, 2000.0),
        ];
        let separate = plan(&r).unwrap();
        for p in &mut r.planes {
            p.inverter = Some(0);
        }
        let shared = plan(&r).unwrap();
        let peak = |resp: &PlanResponse| resp.slots.iter().map(|s| s.pv_w).fold(0.0, f64::max);
        assert!(peak(&separate) > 2000.0, "{}", peak(&separate));
        assert!(peak(&shared) <= 2000.0 + 1e-9, "{}", peak(&shared));
        assert!(shared.summary.pv_kwh_24h < separate.summary.pv_kwh_24h);
        r.planes[1].ac_max = 2500.0;
        let err = plan(&r).unwrap_err().to_string();
        assert!(err.contains("same ac_max"), "{err}");
    }

    #[test]
    fn json_roundtrip_and_errors() {
        let req = request(1_781_000_000);
        let out = crate::plan_json(&serde_json::to_string(&req).unwrap()).unwrap();
        let resp: PlanResponse = serde_json::from_str(&out).unwrap();
        assert_eq!(resp.slots.len(), 96);
        let mut bad = req.clone();
        bad.load_history.clear();
        assert!(plan(&bad).is_err());
        let mut bad = req;
        bad.timezone = "Mars/Olympus".into();
        assert!(plan(&bad).is_err());
    }

    /// serde_json writes NaN and infinity as null: no nulls in a plan, except
    /// the day figures that are null by design when the weather doesn't cover a
    /// day, the price check without enough history and the anchor without a
    /// forecast slot (an anchor itself is always finite).
    fn assert_no_nan(out: &str) {
        let mut v: serde_json::Value = serde_json::from_str(out).unwrap();
        for k in [
            "pv_kwh_today",
            "pv_kwh_today_remaining",
            "pv_kwh_tomorrow",
            "pv_kwh_day_after",
        ] {
            v["summary"].as_object_mut().unwrap().remove(k);
        }
        // The price check is null by design with too little history.
        if let Some(pf) = v["price_forecast"].as_object_mut() {
            for k in ["check_days", "profile_mae", "regression_mae", "anchor_offset"] {
                pf.remove(k);
            }
        }
        // Null by design without a temperature history.
        if v["load_temperature"].is_null() {
            v.as_object_mut().unwrap().remove("load_temperature");
        }
        // Null by design when no full charge was asked for.
        if v["full_charge"].is_null() {
            v.as_object_mut().unwrap().remove("full_charge");
        }
        assert!(!v.to_string().contains("null"), "{out}");
    }

    /// Clear-sky-ish weather every quarter hour in `[from, to)`.
    fn clear_sky(from: i64, to: i64) -> HashMap<i64, WeatherSlot> {
        let mut out = HashMap::new();
        let mut t = from - from.rem_euclid(900);
        while t < to {
            let s = sun_position((t + 450) as f64, 52.0, 5.0);
            let cz = s.zenith.to_radians().cos().max(0.0);
            let dni = if cz > 0.0 {
                800.0 * (-0.15 / cz.max(0.05)).exp()
            } else {
                0.0
            };
            out.insert(
                t,
                WeatherSlot {
                    start: t,
                    ghi: dni * cz + 80.0 * cz,
                    dni,
                    dhi: 80.0 * cz,
                    temp_air: 12.0,
                    wind_speed: 3.0,
                },
            );
            t += 900;
        }
        out
    }

    const AMS: Tz = chrono_tz::Europe::Amsterdam;

    fn local(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
        AMS.with_ymd_and_hms(y, m, d, h, min, 0)
            .earliest()
            .unwrap()
            .timestamp()
    }

    /// Energy of the slots in `[a, b)` summed by hand from `slot_pv`.
    fn by_hand(req: &PlanRequest, w: &HashMap<i64, WeatherSlot>, a: i64, b: i64) -> f64 {
        (0..)
            .map(|k| a + k * 900)
            .take_while(|t| *t < b)
            .map(|t| slot_pv(req, w, t, 900).unwrap_or(0.0) * 0.25)
            .sum::<f64>()
            / 1000.0
    }

    #[test]
    fn pv_days_sum_the_local_days() {
        let now = local(2026, 6, 10, 13, 7);
        let req = request(now);
        let start = now - now.rem_euclid(900);
        let w = clear_sky(local(2026, 6, 9, 0, 0), local(2026, 6, 14, 0, 0));
        let d = pv_days(&req, &w, AMS, start, 900);
        let close = |a: Option<f64>, b: f64| (a.unwrap() - b).abs() < 1e-9;
        assert!(close(
            d.today,
            by_hand(&req, &w, local(2026, 6, 10, 0, 0), local(2026, 6, 11, 0, 0))
        ));
        assert!(close(
            d.today_remaining,
            by_hand(&req, &w, start, local(2026, 6, 11, 0, 0))
        ));
        assert!(close(
            d.tomorrow,
            by_hand(&req, &w, local(2026, 6, 11, 0, 0), local(2026, 6, 12, 0, 0))
        ));
        assert!(close(
            d.day_after,
            by_hand(&req, &w, local(2026, 6, 12, 0, 0), local(2026, 6, 13, 0, 0))
        ));
        // Today is what has passed plus what remains, and a clear June day yields something.
        let past = by_hand(&req, &w, local(2026, 6, 10, 0, 0), start);
        assert!(close(d.today, past + d.today_remaining.unwrap()));
        assert!(d.today.unwrap() > 5.0 && d.today_remaining.unwrap() > 0.0);
    }

    #[test]
    fn pv_days_around_local_midnight() {
        let w = clear_sky(local(2026, 6, 9, 0, 0), local(2026, 6, 14, 0, 0));
        let before = local(2026, 6, 10, 23, 50);
        let b = pv_days(&request(before), &w, AMS, before - before.rem_euclid(900), 900);
        assert_eq!(b.today_remaining, Some(0.0), "the sun is down");
        let after = local(2026, 6, 11, 0, 5);
        let a = pv_days(&request(after), &w, AMS, after - after.rem_euclid(900), 900);
        assert_eq!(a.today, b.tomorrow, "after midnight, tomorrow became today");
        assert_eq!(
            a.today, a.today_remaining,
            "nothing of the new day has passed in the dark"
        );
    }

    #[test]
    fn pv_days_on_dst_days_have_23_and_25_hours() {
        for (y, m, d, slots) in [(2026, 3, 29, 92), (2026, 10, 25, 100)] {
            let (a, b) = (local(y, m, d, 0, 0), local(y, m, d + 1, 0, 0));
            assert_eq!((b - a) / 900, slots);
            let now = a + 600;
            let req = request(now);
            let w = clear_sky(a - 86_400, b + 3 * 86_400);
            let days = pv_days(&req, &w, AMS, now - now.rem_euclid(900), 900);
            assert!(
                (days.today.unwrap() - by_hand(&req, &w, a, b)).abs() < 1e-9,
                "{y}-{m}-{d}"
            );
        }
    }

    #[test]
    fn pv_days_east_of_utc_need_weather_from_before_utc_midnight() {
        // Tokyo, 13:00 local on 10 June = 04:00 UTC. The sun rose around 19:30 UTC the day before.
        let tz = chrono_tz::Asia::Tokyo;
        let now = tz.with_ymd_and_hms(2026, 6, 10, 13, 0, 0).unwrap().timestamp();
        let mut req = request(now);
        req.location = Location {
            lat: 35.7,
            lon: 139.7,
        };
        let utc_midnight = now - now.rem_euclid(86_400);
        // A forecast from UTC midnight misses the morning: today is unknown, the rest is not.
        let d = pv_days(
            &req,
            &clear_sky(utc_midnight, utc_midnight + 4 * 86_400),
            tz,
            now,
            900,
        );
        assert_eq!(d.today, None);
        assert!(d.today_remaining.is_some() && d.tomorrow.is_some());
        // With one past day, as the engine requests it, the whole local day is covered.
        let w = clear_sky(utc_midnight - 86_400, utc_midnight + 4 * 86_400);
        let d = pv_days(&req, &w, tz, now, 900);
        assert!(d.today.unwrap() >= d.today_remaining.unwrap());
        assert!(d.tomorrow.is_some() && d.day_after.is_some());
    }

    #[test]
    fn pv_days_without_weather() {
        let now = local(2026, 6, 10, 13, 7);
        let req = request(now);
        let start = now - now.rem_euclid(900);
        // Weather from UTC midnight: the local hour before it is dark, so today still counts.
        let utc_midnight = DateTime::from_timestamp(start, 0)
            .unwrap()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let w = clear_sky(utc_midnight, local(2026, 6, 12, 15, 0));
        let d = pv_days(&req, &w, AMS, start, 900);
        assert!(d.today.is_some() && d.tomorrow.is_some());
        // The weather ends in the afternoon of the day after: that day is unknown.
        assert_eq!(d.day_after, None);
        // No weather at all: nothing is known, but nothing panics either.
        let none = pv_days(&req, &HashMap::new(), AMS, start, 900);
        assert_eq!(
            (none.today, none.today_remaining, none.tomorrow, none.day_after),
            (None, None, None, None)
        );
    }

    /// A request at `now` with clear-sky weather over `[from, to)`.
    fn request_with_weather(now: i64, from: i64, to: i64) -> PlanRequest {
        let mut r = request(now);
        r.weather = Some(clear_sky(from, to).into_values().collect());
        r
    }

    #[test]
    fn pv_hourly_covers_today_from_local_midnight_to_the_end_of_the_plan() {
        // 13:07: the current hour is under way and still one complete entry.
        let now = local(2026, 6, 10, 13, 7);
        let (from, to) = (local(2026, 6, 9, 0, 0), local(2026, 6, 14, 0, 0));
        let r = request_with_weather(now, from, to);
        let w = clear_sky(from, to);
        let resp = plan(&r).unwrap();
        let h = &resp.pv_hourly;
        let midnight = local(2026, 6, 10, 0, 0);
        assert_eq!(h[0].0, midnight);
        assert!(h.windows(2).all(|p| p[1].0 - p[0].0 == 3600), "contiguous hours");
        assert!(h.iter().all(|&(_, wh)| wh.is_finite() && wh >= 0.0));
        // The plan ends at 13:00 the next day, and so do the hours.
        let last_slot_end = resp.slots.last().unwrap().start + 900;
        assert_eq!(last_slot_end, local(2026, 6, 11, 13, 0));
        assert_eq!(h.last().unwrap().0 + 3600, last_slot_end);
        // Today's hours add up to the day figure.
        let today: f64 = h.iter().take(24).map(|x| x.1).sum();
        assert!((today - resp.summary.pv_kwh_today.unwrap() * 1000.0).abs() < 1e-6);
        // Each hour is the sum of its quarter hours: past, current and planned.
        for &(t, wh) in h {
            assert!((wh - by_hand(&r, &w, t, t + 3600) * 1000.0).abs() < 1e-9);
        }
        // A planned hour is the mean power of its four slots.
        let at = |t: i64| h.iter().find(|x| x.0 == t).unwrap().1;
        let slots = &resp.slots[4..8];
        assert_eq!(slots[0].start, local(2026, 6, 10, 14, 0));
        let mean = slots.iter().map(|s| s.pv_w).sum::<f64>() / 4.0;
        assert!((at(slots[0].start) - mean).abs() < 1e-9 && mean > 100.0);
        assert_eq!(at(midnight), 0.0, "dark");
    }

    #[test]
    fn pv_hourly_on_dst_days_has_23_and_25_hours() {
        for (y, m, d, hours) in [(2026, 3, 29, 23), (2026, 10, 25, 25)] {
            let (a, b) = (local(y, m, d, 0, 0), local(y, m, d + 1, 0, 0));
            let now = a + 600;
            let req = request(now);
            let w = clear_sky(a - 86_400, b + 86_400);
            let h = pv_hourly(&req, &w, AMS, now - now.rem_euclid(900), b);
            assert_eq!(h.len(), hours, "{y}-{m}-{d}");
            assert_eq!((h[0].0, h.last().unwrap().0 + 3600), (a, b));
            let sum: f64 = h.iter().map(|x| x.1).sum();
            assert!((sum - by_hand(&req, &w, a, b) * 1000.0).abs() < 1e-6);
        }
    }

    #[test]
    fn pv_hourly_follows_local_hours_in_a_half_hour_time_zone() {
        let tz = chrono_tz::Asia::Kolkata;
        let midnight = tz.with_ymd_and_hms(2026, 6, 10, 0, 0, 0).unwrap().timestamp();
        let now = midnight + 13 * 3600 + 420;
        let req = request(now);
        let w = clear_sky(midnight - 86_400, midnight + 3 * 86_400);
        let h = pv_hourly(&req, &w, tz, now - now.rem_euclid(900), midnight + 86_400);
        assert_eq!(h.len(), 24);
        assert_eq!(h[0].0, midnight);
        assert!(h.iter().all(|x| x.0.rem_euclid(3600) == 1800), "UTC half hours");
    }

    #[test]
    fn pv_hourly_leaves_out_daylight_hours_without_weather() {
        let now = local(2026, 6, 10, 13, 7);
        let req = request(now);
        let start = now - now.rem_euclid(900);
        let (midnight, end) = (local(2026, 6, 10, 0, 0), local(2026, 6, 11, 0, 0));
        // Weather from UTC midnight (02:00 local): the dark hours before it count as 0.
        let mut w = clear_sky(midnight + 2 * 3600, end);
        // One quarter hour at noon is missing: that hour has no value.
        w.remove(&local(2026, 6, 10, 12, 15));
        let h = pv_hourly(&req, &w, AMS, start, end);
        assert_eq!(h.len(), 23);
        assert_eq!(h[..2], [(midnight, 0.0), (midnight + 3600, 0.0)]);
        assert!(h.iter().all(|x| x.0 != local(2026, 6, 10, 12, 0)));
        assert!(h.iter().any(|x| x.0 == local(2026, 6, 10, 11, 0) && x.1 > 100.0));
        // No weather at all: only the dark hours are known, as 0.
        let none = pv_hourly(&req, &HashMap::new(), AMS, start, end);
        assert!(!none.is_empty() && none.len() < 12);
        assert!(none.iter().all(|x| x.1 == 0.0));
        // Nothing before the end of the first hour, and no panic on an odd range.
        assert!(pv_hourly(&req, &w, AMS, start, midnight + 3599).is_empty());
        assert!(pv_hourly(&req, &w, AMS, start, midnight - 86_400).is_empty());
    }

    #[test]
    fn pv_hourly_with_an_hourly_step_still_sums_quarter_hours() {
        let now = local(2026, 6, 10, 13, 7);
        let (from, to) = (local(2026, 6, 9, 0, 0), local(2026, 6, 14, 0, 0));
        let mut r = request_with_weather(now, from, to);
        let quarter = plan(&r).unwrap().pv_hourly;
        r.step_s = 3600;
        let hourly = plan(&r).unwrap().pv_hourly;
        assert_eq!(hourly, quarter);
    }

    #[test]
    fn plan_summary_has_the_day_figures() {
        let now = 1_781_000_000;
        let resp = plan(&request(now)).unwrap();
        // The test weather starts now (a June morning) and covers two days: the rest
        // of today and tomorrow are known; the whole of today and the day after are not.
        let s = &resp.summary;
        assert!(s.pv_kwh_today_remaining.unwrap() > 0.0 && s.pv_kwh_tomorrow.unwrap() > 0.0);
        assert_eq!((s.pv_kwh_today, s.pv_kwh_day_after), (None, None));
    }

    fn ws(start: i64, ghi: f64) -> WeatherSlot {
        WeatherSlot {
            start,
            ghi,
            dni: 2.0 * ghi,
            dhi: 0.5 * ghi,
            temp_air: 10.0,
            wind_speed: 2.0,
        }
    }

    #[test]
    fn average_models_uses_complete_models_only() {
        let s = |model: &str, var: &str, pts: Vec<(i64, f64)>| WeatherSeries {
            model: model.into(),
            var: var.into(),
            points: pts,
        };
        let mut series = Vec::new();
        for (k, var) in WEATHER_VARS.iter().enumerate() {
            series.push(s("a", var, vec![(0, 10.0 * (k + 1) as f64), (900, 1.0)]));
            // Model b lacks wind at t=900, so only model a counts there.
            let pts = if *var == "wind_speed_10m" {
                vec![(0, 30.0 * (k + 1) as f64)]
            } else {
                vec![(0, 30.0 * (k + 1) as f64), (900, 5.0)]
            };
            series.push(s("b", var, pts));
        }
        series.push(s("a", "cloud_cover", vec![(0, 99.0)])); // ignored
        let w = average_models(series);
        assert_eq!(w.len(), 2);
        let t0 = w[&0];
        assert_eq!(
            (t0.ghi, t0.dni, t0.dhi, t0.temp_air, t0.wind_speed),
            (20.0, 40.0, 60.0, 80.0, 100.0)
        );
        assert_eq!(w[&900].ghi, 1.0);
        assert!(average_models(Vec::new()).is_empty());
    }

    #[test]
    fn forecast_days_cover_the_horizon_from_any_hour_of_today() {
        assert_eq!(forecast_days(84), 5);
        assert_eq!(forecast_days(24), 3);
        assert_eq!(forecast_days(1), 2);
        // From 23:00 UTC the horizon still fits in the days fetched.
        for h in [1, 24, 36, 84, 168] {
            assert!(u32::from(forecast_days(h)) * 24 >= h + 23, "{h}");
        }
        assert_eq!(forecast_days(MAX_HORIZON_H), 12);
        assert_eq!(forecast_days(1000), 16, "Open-Meteo offers 16 days at most");
    }

    #[test]
    fn fetched_weather_comes_in_time_order() {
        let w: HashMap<i64, WeatherSlot> = [ws(1800, 3.0), ws(0, 1.0), ws(900, 2.0)]
            .into_iter()
            .map(|x| (x.start, x))
            .collect();
        let starts: Vec<i64> = in_order(w).iter().map(|s| s.start).collect();
        assert_eq!(starts, [0, 900, 1800]);
        assert!(in_order(HashMap::new()).is_empty());
    }

    /// The host fetches the forecast once and passes it to each plan as JSON: a plan
    /// on weather that went through JSON is the plan on the weather itself.
    #[test]
    fn a_plan_on_weather_passed_as_json_is_the_same_plan() {
        let req = request(1_781_000_000);
        let direct = plan(&req).unwrap();
        let fetched: HashMap<i64, WeatherSlot> = req
            .weather
            .as_ref()
            .unwrap()
            .iter()
            .map(|s| (s.start, *s))
            .collect();
        let json = serde_json::to_string(&in_order(fetched)).unwrap();
        let mut cached = req.clone();
        cached.weather = Some(serde_json::from_str(&json).unwrap());
        let again = plan(&cached).unwrap();
        assert_eq!(
            serde_json::to_string(&direct).unwrap(),
            serde_json::to_string(&again).unwrap()
        );
    }

    #[test]
    fn weather_request_defaults_and_checks() {
        let r: WeatherRequest = serde_json::from_str(r#"{"location": {"lat": 52.0, "lon": 5.0}}"#).unwrap();
        let plan_defaults = request(0);
        assert_eq!(r.horizon_h, 84);
        // The same models as a plan request without them, so the plan gets the forecast it would fetch.
        let p: PlanRequest = {
            let mut v = serde_json::to_value(&plan_defaults).unwrap();
            let o = v.as_object_mut().unwrap();
            o.remove("weather_models");
            o.remove("weather_tail_model");
            serde_json::from_value(v).unwrap()
        };
        assert_eq!(r.weather_models, p.weather_models);
        assert_eq!(r.weather_tail_model, p.weather_tail_model);
        // A misspelled key must not silently fetch the default.
        assert!(
            serde_json::from_str::<WeatherRequest>(
                r#"{"location": {"lat": 52.0, "lon": 5.0}, "horizon": 24}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<WeatherRequest>("{}").is_err(),
            "location is required"
        );
        // An invalid horizon is refused before any request goes out.
        for horizon_h in [0, MAX_HORIZON_H + 1] {
            let bad = WeatherRequest {
                horizon_h,
                ..r.clone()
            };
            let err = weather(&bad).unwrap_err();
            assert!(matches!(err, Error::Request(_)), "{err}");
            assert!(err.to_string().contains("horizon_h must be 1 to 240"), "{err}");
        }
    }

    #[test]
    fn tail_model_only_fills_slots_the_regular_models_lack() {
        let model = |name: &str, pts: Vec<(i64, f64)>| -> Vec<WeatherSeries> {
            WEATHER_VARS
                .iter()
                .map(|var| WeatherSeries {
                    model: name.into(),
                    var: (*var).into(),
                    points: pts.clone(),
                })
                .collect()
        };
        let series = || {
            let mut s = model("near", vec![(0, 10.0), (900, 20.0)]);
            s.extend(model("far", vec![(0, 100.0), (900, 200.0), (1800, 300.0)]));
            s
        };
        // The tail is not averaged in where a regular model has the slot.
        let w = with_tail(series(), Some("far"));
        assert_eq!((w[&0].ghi, w[&900].ghi, w[&1800].ghi), (10.0, 20.0, 300.0));
        assert_eq!(w[&1800].start, 1800);
        // Without a tail, every model is a regular one.
        let w = with_tail(series(), None);
        assert_eq!((w[&0].ghi, w[&900].ghi, w[&1800].ghi), (55.0, 110.0, 300.0));
        // A tail that returned nothing leaves the regular models as they are.
        let w = with_tail(model("near", vec![(0, 10.0)]), Some("far"));
        assert_eq!((w.len(), w[&0].ghi), (1, 10.0));
        // Only the tail answered: it covers everything.
        let w = with_tail(model("far", vec![(0, 100.0)]), Some("far"));
        assert_eq!((w.len(), w[&0].ghi), (1, 100.0));
        assert!(with_tail(Vec::new(), Some("far")).is_empty());
    }

    #[test]
    fn weather_for_averages_quarter_hours_within_the_step() {
        let w: HashMap<i64, WeatherSlot> = [ws(0, 100.0), ws(900, 300.0)]
            .into_iter()
            .map(|x| (x.start, x))
            .collect();
        assert_eq!(weather_for(&w, 0, 900).unwrap().len(), 1);
        let hour = weather_for(&w, 0, 3600).unwrap();
        assert_eq!(hour.len(), 2, "missing quarters are skipped");
        assert!(weather_for(&w, 7200, 3600).is_none());
    }

    #[test]
    fn invalid_requests_are_rejected() {
        let base = request(1_781_000_000);
        let check = |mut f: Box<dyn FnMut(&mut PlanRequest)>, want: &str| {
            let mut r = base.clone();
            f(&mut r);
            let err = plan(&r).expect_err(want).to_string();
            assert!(err.contains(want), "{want}: got '{err}'");
        };
        check(Box::new(|r| r.modes.clear()), "no modes");
        check(Box::new(|r| r.step_s = 0), "multiple of 900");
        check(Box::new(|r| r.step_s = 600), "multiple of 900");
        check(Box::new(|r| r.battery.capacity_wh = 0.0), "invalid battery");
        check(Box::new(|r| r.grid.max_export_w = -1.0), "invalid grid limits");
        check(
            Box::new(|r| r.grid.max_import_w = f64::NAN),
            "invalid grid limits",
        );
        check(
            Box::new(|r| r.modes[1].name = r.modes[0].name.clone()),
            "duplicate mode name 'Charging'",
        );
        // No slot at all used to panic on the terminal value.
        check(Box::new(|r| r.horizon_h = 0), "horizon_h");
        check(
            Box::new(|r| (r.step_s, r.horizon_h) = (7200, 1)),
            "horizon_h must cover at least one slot",
        );
        check(Box::new(|r| r.horizon_h = MAX_HORIZON_H + 1), "at most 240");
        // a = 0 with an export price that follows wholesale used to divide by zero.
        check(Box::new(|r| r.tariff.a = 0.0), "tariff: a can only be 0");
        check(Box::new(|r| r.tariff.a = f64::NAN), "tariff: a and b");
        check(Box::new(|r| r.tariff.b = f64::NAN), "tariff: a and b");
        check(Box::new(|r| r.export.a = f64::INFINITY), "export: a and b");
        check(Box::new(|r| r.soc_wh = f64::NAN), "soc_wh");
        check(
            Box::new(|r| r.timezone = "Nowhere/City".into()),
            "unknown time zone",
        );
        check(Box::new(|r| r.load_history.clear()), "load_history is empty");
        check(
            Box::new(|r| r.weather = Some(Vec::new())),
            "weather covers 0 of 96 slots",
        );
        check(
            Box::new(|r| {
                r.known_prices.clear();
                r.wholesale_history.clear();
            }),
            "no known prices",
        );
    }

    #[test]
    fn invalid_json_is_a_request_error() {
        assert!(matches!(crate::plan_json("{"), Err(Error::Request(_))));
        assert!(matches!(
            crate::plan_json(r#"{"now": 1}"#),
            Err(Error::Request(_))
        ));
    }

    #[test]
    fn unknown_request_keys_are_rejected() {
        let mut json = serde_json::to_value(request(1_781_000_000)).unwrap();
        // A misspelled `horizon_h` would otherwise silently plan the default horizon.
        json["horizon"] = 24.into();
        let err = crate::plan_json(&json.to_string()).unwrap_err().to_string();
        assert!(err.contains("unknown field `horizon`"), "{err}");
        // Also inside the engine's own nested objects. The former net metering
        // switch would otherwise be dropped and export priced differently.
        let nested = |path: &[&str], key: &str| {
            let mut json = serde_json::to_value(request(1_781_000_000)).unwrap();
            let mut at = &mut json;
            for p in path {
                at = if let Ok(i) = p.parse::<usize>() {
                    &mut at[i]
                } else {
                    &mut at[*p]
                };
            }
            at[key] = true.into();
            let err = crate::plan_json(&json.to_string()).unwrap_err();
            assert!(matches!(err, Error::Request(_)), "{err}");
            assert!(
                err.to_string().contains(&format!("unknown field `{key}`")),
                "{err}"
            );
        };
        nested(&["export"], "net_metering");
        nested(&["location"], "altitude");
        nested(&["known_prices", "0"], "export");
        nested(&["weather", "0"], "cloud_cover");
    }

    #[test]
    fn the_longest_horizon_and_a_single_slot_are_accepted() {
        let mut r = request(1_781_000_000);
        r.horizon_h = MAX_HORIZON_H;
        // The fixture has two days of weather: repeat its first day over the whole horizon.
        let day: Vec<WeatherSlot> = r.weather.as_ref().unwrap()[..96].to_vec();
        r.weather = Some(
            (0..i64::from(MAX_HORIZON_H) / 24)
                .flat_map(|d| {
                    day.iter().map(move |w| WeatherSlot {
                        start: w.start + d * 86_400,
                        ..*w
                    })
                })
                .collect(),
        );
        let resp = plan(&r).unwrap();
        assert_eq!(resp.slots.len(), 4 * MAX_HORIZON_H as usize);
        (r.step_s, r.horizon_h) = (3600, 1);
        assert_eq!(plan(&r).unwrap().slots.len(), 1);
    }

    #[test]
    fn negative_prices_and_soc_at_the_limits_give_finite_plans() {
        let now = 1_781_000_000;
        for soc_wh in [0.0, 1000.0, 10_000.0, 20_000.0] {
            let mut r = request(now);
            r.soc_wh = soc_wh;
            r.grid.max_export_w = 0.0;
            for (h, p) in r.known_prices.iter_mut().enumerate() {
                p.import = if h % 2 == 0 { -0.20 } else { 0.0 };
            }
            let out = crate::plan_json(&serde_json::to_string(&r).unwrap()).unwrap();
            assert_no_nan(&out);
            let resp: PlanResponse = serde_json::from_str(&out).unwrap();
            assert_eq!(resp.slots.len(), 96);
            assert!(resp.slots.iter().all(|s| s.grid_w >= -1e-9), "export limit 0");
            assert!(resp.slots.iter().all(|s| (10.0..=100.0).contains(&s.soc_pct)));
        }
    }

    #[test]
    fn slots_start_on_the_step_boundary() {
        let now = 1_781_000_000 + 7 * 60; // 7 minutes into a quarter hour
        let resp = plan(&request(now)).unwrap();
        assert_eq!(resp.slots[0].start, now - now.rem_euclid(900));
        assert!(resp.slots.windows(2).all(|w| w[1].start - w[0].start == 900));
        assert_eq!(resp.summary.mode_now, resp.slots[0].mode);
        assert_eq!(resp.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn hourly_steps() {
        let mut r = request(1_781_000_000);
        r.step_s = 3600;
        let resp = plan(&r).unwrap();
        assert_eq!(resp.slots.len(), 24);
        assert!(resp.slots.windows(2).all(|w| w[1].start - w[0].start == 3600));
    }

    #[test]
    fn weather_cover_ends_at_the_last_slot_with_weather() {
        let pv = |have: &[bool]| -> Vec<Option<f64>> { have.iter().map(|&h| h.then_some(1.0)).collect() };
        let run = |with: usize, without: usize| pv(&[vec![true; with], vec![false; without]].concat());
        // Fully covered, and a tail without weather: three and a half days, two covered.
        assert_eq!(weather_cover(&run(336, 0), 96), Ok((336, 0)));
        assert_eq!(weather_cover(&run(192, 144), 96), Ok((192, 0)));
        // Three quarters of the first day is the least to plan on.
        assert_eq!(weather_cover(&run(72, 264), 96), Ok((72, 0)));
        let err = weather_cover(&run(71, 265), 96).unwrap_err();
        assert_eq!(err, "weather covers 71 of 336 slots; at least 72 are needed");
        // A horizon shorter than a day needs three quarters of itself.
        assert_eq!(weather_cover(&run(3, 1), 96), Ok((3, 0)));
        assert!(weather_cover(&run(2, 2), 96).is_err());
        assert_eq!(weather_cover(&run(1, 0), 96), Ok((1, 0)));
        // Gaps before the end are counted, up to a quarter of the covered slots.
        let mut gaps = run(96, 0);
        gaps[..24].fill(None);
        assert_eq!(weather_cover(&gaps, 96), Ok((96, 24)));
        gaps[24] = None;
        let err = weather_cover(&gaps, 96).unwrap_err();
        assert_eq!(err, "no weather for 25 of the first 96 slots");
        // No weather at all, and no slots at all.
        assert!(weather_cover(&run(0, 96), 96).is_err());
        assert_eq!(weather_cover(&[], 96), Ok((0, 0)));
    }

    #[test]
    fn the_plan_ends_where_the_weather_ends() {
        let mut r = request(1_781_000_000);
        let start = r.now - r.now.rem_euclid(900);
        let cut = start + 90 * 900; // drop the last 6 of 96 slots
        r.weather.as_mut().unwrap().retain(|w| w.start < cut);
        let resp = plan(&r).unwrap();
        assert_eq!(resp.slots.len(), 90);
        assert!(
            resp.warnings
                .iter()
                .any(|w| w.contains("weather reaches 90 of 96 slots")),
            "{:?}",
            resp.warnings
        );
    }

    #[test]
    fn a_missing_tail_model_shortens_the_plan_instead_of_failing_it() {
        // The default horizon with two days of weather, as when the tail model
        // returns nothing: this used to fail on "no weather for 144 of 336 slots".
        let mut r = request(1_781_000_000);
        r.horizon_h = 84;
        let resp = plan(&r).unwrap();
        assert_eq!(resp.slots.len(), 192);
        assert!(
            resp.warnings
                .iter()
                .any(|w| w.contains("weather reaches 192 of 336 slots")),
            "{:?}",
            resp.warnings
        );
        assert!(resp.summary.cost.is_finite() && resp.summary.pv_kwh_24h > 5.0);
        // With the full horizon covered there is no such warning.
        r.horizon_h = 48;
        let full = plan(&r).unwrap();
        assert_eq!(full.slots.len(), 192);
        assert!(
            full.warnings.iter().all(|w| !w.contains("weather")),
            "{:?}",
            full.warnings
        );
    }

    #[test]
    fn gaps_in_the_weather_warn_and_assume_no_pv() {
        let mut r = request(1_781_000_000);
        let start = r.now - r.now.rem_euclid(900);
        let gap = start + 40 * 900..start + 46 * 900;
        r.weather.as_mut().unwrap().retain(|w| !gap.contains(&w.start));
        let resp = plan(&r).unwrap();
        assert_eq!(resp.slots.len(), 96);
        assert!(
            resp.warnings.iter().any(|w| w.contains("no weather for 6 slots")),
            "{:?}",
            resp.warnings
        );
        assert!(resp.slots[40..46].iter().all(|s| s.pv_w == 0.0));
    }

    #[test]
    fn a_fixed_import_price_plans_with_a_fixed_export_price() {
        // Import a = 0: the price is b whatever the market does. Export a = 0
        // too, as after migrating a fixed-price setup that had net metering.
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6);
        r.wholesale_history = (0..(24 * 30))
            .map(|h| (r.now - 30 * 86_400 + h * 3600, 0.10))
            .collect();
        r.tariff = LinearTariff { a: 0.0, b: 0.30 };
        r.export = ExportTariff { a: 0.0, b: 0.30 };
        let out = crate::plan_json(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_no_nan(&out);
        let resp: PlanResponse = serde_json::from_str(&out).unwrap();
        assert!(resp.slots.iter().any(|s| s.price_known) && resp.slots.iter().any(|s| !s.price_known));
        for s in &resp.slots {
            assert_eq!(s.export_price, 0.30, "{s:?}");
            if !s.price_known {
                assert_eq!(s.import_price, 0.30, "{s:?}");
            }
        }
        // An export price that follows the market cannot be derived from it.
        r.export.a = 1.0;
        let err = plan(&r).unwrap_err().to_string();
        assert!(err.contains("tariff: a can only be 0"), "{err}");
    }

    #[test]
    fn unpublished_prices_come_from_wholesale_through_the_tariff() {
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6); // the first 6 hours are published
        r.wholesale_history = (0..(24 * 30))
            .map(|h| (r.now - 30 * 86_400 + h * 3600, 0.10))
            .collect();
        let resp = plan(&r).unwrap();
        let later = &resp.slots[6 * 4..];
        assert!(later.iter().all(|s| !s.price_known));
        for s in later {
            assert!((s.import_price - (1.21 * 0.10 + 0.13)).abs() < 1e-9, "{s:?}");
            // Export = export_a × wholesale + export_b.
            assert!((s.export_price - 1.21 * 0.10).abs() < 1e-9, "{s:?}");
        }
        assert!(resp.slots[..6 * 4].iter().all(|s| s.price_known));
        assert!(resp.warnings.is_empty(), "{:?}", resp.warnings);
    }

    /// 90 days of wholesale prices that drop with the wind, the wind index
    /// per day, and a request with the first 6 hours published.
    fn windy_request() -> PlanRequest {
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6);
        let start = r.now - r.now.rem_euclid(3600) - 90 * 86_400;
        let wind = |t: i64| ((t / 86_400 * 7) % 5) as f64 / 4.0;
        let hours: Vec<i64> = (0..(24 * 94)).map(|h| start + h * 3600).collect();
        r.wholesale_history = hours
            .iter()
            .copied()
            .filter(|&t| t < r.now)
            .map(|t| (t, 0.20 - 0.15 * wind(t)))
            .collect();
        let rows: Vec<_> = hours.iter().map(|&t| (t, Some(wind(t)), Some(0.0))).collect();
        r.price_drivers = Some(crate::PriceDrivers {
            past: rows.iter().copied().filter(|x| x.0 < r.now).collect(),
            ahead: rows.iter().copied().filter(|x| x.0 >= r.now).collect(),
        });
        r
    }

    #[test]
    fn wind_corrects_unpublished_prices() {
        let r = windy_request();
        let resp = plan(&r).unwrap();
        let pf = resp.price_forecast.clone().unwrap();
        assert_eq!(pf.method, PriceMethod::Regression, "{pf:?}");
        assert_eq!(pf.slots, resp.slots.iter().filter(|s| !s.price_known).count());
        assert!(pf.regression_mae.unwrap() < pf.profile_mae.unwrap(), "{pf:?}");
        assert_eq!(pf.check_days, Some(vulpes_price::wholesale::CHECK_DAYS as usize));
        // Unpublished slots follow the wind forecast: close to 0.20 − 0.15 × wind.
        let ahead = &r.price_drivers.as_ref().unwrap().ahead;
        for s in resp.slots.iter().filter(|s| !s.price_known) {
            let hour = s.start - s.start.rem_euclid(3600);
            let w = ahead.iter().find(|x| x.0 == hour).unwrap().1.unwrap();
            let expected = 1.21 * (0.20 - 0.15 * w) + 0.13;
            assert!((s.import_price - expected).abs() < 0.01, "{s:?} vs {expected}");
        }
        assert!(resp.warnings.is_empty(), "{:?}", resp.warnings);
    }

    #[test]
    fn without_drivers_the_profile_prices_unpublished_slots() {
        let mut r = windy_request();
        r.price_drivers = None;
        let resp = plan(&r).unwrap();
        let pf = resp.price_forecast.unwrap();
        assert_eq!(pf.method, PriceMethod::Profile);
        assert_eq!((pf.check_days, pf.profile_mae), (None, None));
        assert!(resp.warnings.is_empty(), "{:?}", resp.warnings);
        // Same plan as an empty driver set.
        let mut empty = windy_request();
        empty.price_drivers = Some(crate::PriceDrivers::default());
        let e = plan(&empty).unwrap();
        let prices = |slots: &[SlotPlan]| slots.iter().map(|s| s.import_price).collect::<Vec<_>>();
        assert_eq!(prices(&e.slots), prices(&resp.slots));
    }

    #[test]
    fn missing_ahead_drivers_fall_back_per_slot_with_a_warning() {
        let mut r = windy_request();
        let d = r.price_drivers.as_mut().unwrap();
        let cut = r.now + 12 * 3600;
        d.ahead.retain(|x| x.0 < cut);
        // Past rows beyond `now` are not there either, so later hours have no wind.
        let resp = plan(&r).unwrap();
        assert_eq!(resp.price_forecast.unwrap().method, PriceMethod::Regression);
        assert!(
            resp.warnings
                .iter()
                .any(|w| w.contains("no wind/solar forecast for")),
            "{:?}",
            resp.warnings
        );
    }

    #[test]
    fn short_driver_history_warns_and_uses_the_profile() {
        let mut r = windy_request();
        let keep = r.now - 10 * 86_400;
        r.price_drivers.as_mut().unwrap().past.retain(|x| x.0 >= keep);
        let resp = plan(&r).unwrap();
        assert_eq!(resp.price_forecast.unwrap().method, PriceMethod::Profile);
        assert!(
            resp.warnings
                .iter()
                .any(|w| w.contains("too little wind/solar history")),
            "{:?}",
            resp.warnings
        );
    }

    #[test]
    fn published_wholesale_fills_the_slots_without_a_known_price() {
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6); // the sensor has the first 6 hours
        let hour0 = r.known_prices[0].start;
        let sensor_end = r.known_prices[5].end;
        // Published quarter hours from hour 4 to hour 12: the sensor wins where both exist.
        let w = |q: i64| 0.05 + 0.01 * (q % 4) as f64;
        r.published_wholesale = (16..48)
            .map(|q| PublishedPrice {
                start: hour0 + q * 900,
                end: hour0 + q * 900 + 900,
                wholesale: w(q),
            })
            .collect();
        let published_end = hour0 + 48 * 900;
        r.wholesale_history = (0..(24 * 30))
            .map(|h| (r.now - 30 * 86_400 + h * 3600, 0.10))
            .collect();
        let resp = plan(&r).unwrap();
        for s in &resp.slots {
            if s.start < sensor_end {
                assert!(
                    s.price_known && s.import_price == 0.10,
                    "the sensor's price: {s:?}"
                );
            } else if s.start < published_end {
                let q = (s.start - hour0) / 900;
                assert!(s.price_known, "{s:?}");
                assert!((s.import_price - (1.21 * w(q) + 0.13)).abs() < 1e-12, "{s:?}");
                assert!((s.export_price - 1.21 * w(q)).abs() < 1e-12, "{s:?}");
            } else {
                assert!(!s.price_known, "forecast: {s:?}");
                assert!((s.import_price - (1.21 * 0.10 + 0.13)).abs() < 1e-9, "{s:?}");
            }
        }
        let pf = resp.price_forecast.unwrap();
        let first = resp.slots[0].start;
        let sensor_slots = ((sensor_end - first) / 900) as usize;
        assert_eq!(pf.published_slots, 24, "hours 6 to 12, per quarter");
        assert_eq!(pf.slots, resp.slots.len() - sensor_slots - 24);
        assert!(resp.warnings.is_empty(), "{:?}", resp.warnings);
    }

    #[test]
    fn published_hours_alone_plan_without_known_prices_or_history() {
        let mut r = request(1_781_000_000);
        let hour0 = r.known_prices[0].start;
        r.known_prices.clear();
        r.published_wholesale = (0..12)
            .map(|h| PublishedPrice {
                start: hour0 + h * 3600,
                end: hour0 + h * 3600 + 3600,
                wholesale: if h < 6 { 0.0 } else { 0.20 },
            })
            .collect();
        // Every quarter of a published hour has its price; later slots use the mean
        // published price, since there is no wholesale history to forecast from.
        let resp = plan(&r).unwrap();
        let mean = (1.21 * 0.10) + 0.13;
        for s in &resp.slots {
            if s.start < hour0 + 6 * 3600 {
                assert!(s.price_known && (s.import_price - 0.13).abs() < 1e-12, "{s:?}");
            } else if s.start < hour0 + 12 * 3600 {
                assert!(
                    s.price_known && (s.import_price - (1.21 * 0.20 + 0.13)).abs() < 1e-12,
                    "{s:?}"
                );
            } else {
                assert!(!s.price_known && (s.import_price - mean).abs() < 1e-9, "{s:?}");
            }
        }
        assert_eq!(resp.price_forecast.unwrap().method, PriceMethod::MeanKnown);
        // Without any price at all, still an error.
        r.published_wholesale.clear();
        assert!(plan(&r).is_err());
    }

    #[test]
    fn published_wholesale_json_round_trip() {
        let mut r = request(1_781_000_000);
        r.published_wholesale = vec![PublishedPrice {
            start: 0,
            end: 900,
            wholesale: -0.01,
        }];
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            json["published_wholesale"],
            serde_json::json!([{"start": 0, "end": 900, "wholesale": -0.01}])
        );
        let back: PlanRequest = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.published_wholesale, r.published_wholesale);
        // Requests from before it still parse; unknown keys inside it are rejected.
        let mut old = json.clone();
        old.as_object_mut().unwrap().remove("published_wholesale");
        assert!(
            serde_json::from_value::<PlanRequest>(old)
                .unwrap()
                .published_wholesale
                .is_empty()
        );
        let mut bad = json;
        bad["published_wholesale"][0]["import"] = 0.2.into();
        assert!(crate::plan_json(&bad.to_string()).is_err());
        // And the response counts the published slots.
        let resp: serde_json::Value = serde_json::from_str(
            &crate::plan_json(&serde_json::to_string(&request(1_781_000_000)).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(resp["price_forecast"]["published_slots"], 0);
    }

    #[test]
    fn all_prices_published_needs_no_forecast() {
        let mut r = request(1_781_000_000);
        let resp = plan(&r).unwrap();
        let pf = resp.price_forecast.unwrap();
        assert_eq!((pf.method, pf.slots), (PriceMethod::Published, 0));
        assert_eq!(pf.anchor_offset, None);
        // Also with a wholesale history whose level moved: no slot is forecast.
        r.wholesale_history = risen_history(&r);
        let pf = plan(&r).unwrap().price_forecast.unwrap();
        assert_eq!((pf.slots, pf.anchor_offset), (0, None));
    }

    /// 30 days of wholesale prices up to the end of the first 6 (published)
    /// hours: 0.10, and 0.15 over the last two days.
    fn risen_history(r: &PlanRequest) -> Vec<(i64, f64)> {
        let end = r.now - r.now.rem_euclid(3600) + 6 * 3600;
        (1..=(24 * 30))
            .map(|h| end - h * 3600)
            .map(|t| (t, if t >= end - 2 * 86_400 { 0.15 } else { 0.10 }))
            .collect()
    }

    #[test]
    fn forecast_prices_connect_to_the_latest_wholesale_price() {
        // The market rose two days ago: the profile is still close to 0.10,
        // the latest published hours are at 0.15.
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6);
        r.wholesale_history = risen_history(&r);
        let resp = plan(&r).unwrap();
        let pf = resp.price_forecast.clone().unwrap();
        let offset = pf.anchor_offset.expect("an anchor");
        assert!(offset > 0.03 && offset < 0.05, "{offset}");
        let forecast = &resp.slots[6 * 4..];
        assert!(forecast.iter().all(|s| !s.price_known));
        let at_latest_level = 1.21 * 0.15 + 0.13;
        // The first forecast hour continues at the level of the latest prices,
        assert!(
            (forecast[0].import_price - at_latest_level).abs() < 0.005,
            "{} vs {at_latest_level}",
            forecast[0].import_price
        );
        // and from there the forecast returns towards the profile.
        let last = forecast.last().unwrap().import_price;
        assert!(last < forecast[0].import_price - 0.01, "{last}");
        for s in forecast {
            let p = s.import_price;
            assert!(p > 1.21 * 0.10 + 0.13 && p < at_latest_level + 1e-9, "{s:?}");
        }
        assert!(
            forecast
                .iter()
                .all(|s| s.import_price.is_finite() && s.export_price.is_finite())
        );
        // Without the rise there is nothing to add.
        r.wholesale_history.iter_mut().for_each(|x| x.1 = 0.10);
        let pf = plan(&r).unwrap().price_forecast.unwrap();
        assert!(pf.anchor_offset.unwrap().abs() < 1e-12);
    }

    #[test]
    fn anchor_offset_json_round_trip() {
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6);
        r.wholesale_history = risen_history(&r);
        let json = serde_json::to_string(&r).unwrap();
        let resp: serde_json::Value = serde_json::from_str(&crate::plan_json(&json).unwrap()).unwrap();
        let offset = resp["price_forecast"]["anchor_offset"].as_f64().unwrap();
        assert!(offset > 0.03, "{offset}");
        let back: PlanResponse = serde_json::from_value(resp.clone()).unwrap();
        assert_eq!(back.price_forecast.unwrap().anchor_offset, Some(offset));
        // A response from before the field parses without it.
        let mut old = resp;
        old["price_forecast"]
            .as_object_mut()
            .unwrap()
            .remove("anchor_offset");
        let old: PlanResponse = serde_json::from_value(old).unwrap();
        assert_eq!(old.price_forecast.unwrap().anchor_offset, None);
        // No wholesale history: the mean known price, and no anchor.
        r.wholesale_history.clear();
        let resp: serde_json::Value =
            serde_json::from_str(&crate::plan_json(&serde_json::to_string(&r).unwrap()).unwrap()).unwrap();
        assert!(resp["price_forecast"]["anchor_offset"].is_null());
    }

    #[test]
    fn price_drivers_json_round_trip() {
        let r = windy_request();
        let json = serde_json::to_string(&r).unwrap();
        let back: PlanRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.price_drivers, r.price_drivers);
        let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
        v["price_drivers"] = serde_json::json!({"past": [[0, 0.5, null]], "ahed": []});
        let err = crate::plan_json(&v.to_string()).unwrap_err().to_string();
        assert!(err.contains("ahed"), "{err}");
        v["price_drivers"] = serde_json::json!({"past": [[0, 0.5, null]]});
        let back: PlanRequest = serde_json::from_str(&v.to_string()).unwrap();
        assert_eq!(back.price_drivers.unwrap().past, vec![(0, Some(0.5), None)]);
        // The response says how prices were forecast.
        let resp: serde_json::Value = serde_json::from_str(&crate::plan_json(&json).unwrap()).unwrap();
        assert_eq!(resp["price_forecast"]["method"], "regression");
        let mut old = resp.clone();
        old.as_object_mut().unwrap().remove("price_forecast");
        let parsed: PlanResponse = serde_json::from_value(old).unwrap();
        assert_eq!(
            parsed.price_forecast, None,
            "responses of older engines still parse"
        );
    }

    #[test]
    fn without_wholesale_history_unknown_prices_use_the_mean_known_price() {
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6); // all at 0.10
        let resp = plan(&r).unwrap();
        assert!(
            resp.slots[6 * 4..]
                .iter()
                .all(|s| (s.import_price - 0.10).abs() < 1e-12)
        );
        assert!(
            resp.warnings
                .iter()
                .any(|w| w.contains("used the mean known price")),
            "{:?}",
            resp.warnings
        );
    }

    #[test]
    fn export_tariff_equal_to_import_pays_the_import_price() {
        // Net metering: export a/b are the import a/b. That holds for published
        // prices (first 6 hours) and for forecast ones alike.
        let mut r = request(1_781_000_000);
        r.known_prices.truncate(6);
        r.wholesale_history = (0..(24 * 30))
            .map(|h| (r.now - 30 * 86_400 + h * 3600, 0.10))
            .collect();
        r.export = ExportTariff {
            a: r.tariff.a,
            b: r.tariff.b,
        };
        let resp = plan(&r).unwrap();
        assert!(resp.slots.iter().any(|s| s.price_known) && resp.slots.iter().any(|s| !s.price_known));
        for s in &resp.slots {
            assert!((s.export_price - s.import_price).abs() < 1e-12, "{s:?}");
        }
    }

    #[test]
    fn terminal_value_is_the_median_price_after_wear_and_discharge_losses() {
        let resp = plan(&request(1_781_000_000)).unwrap();
        // 6 hours at 0.10 and 18 at 0.40: the median is 0.40. Discharging the
        // energy later costs half the wear of 0.02 per kWh cycled.
        assert!((resp.summary.terminal_value_per_kwh - (0.40 - 0.01) * 0.95).abs() < 1e-12);
    }

    #[test]
    fn short_load_history_falls_back_to_the_mean_with_a_warning() {
        let mut r = request(1_781_000_000);
        r.load_history = vec![(r.now - 3 * 3600, 600.0), (r.now - 2 * 3600, 200.0)];
        let resp = plan(&r).unwrap();
        assert!(
            resp.warnings.iter().any(|w| w.contains("load profile missing")),
            "{:?}",
            resp.warnings
        );
        // Hours with history on an earlier day use it; all other hours use the mean.
        let at = |h: i64| {
            let t = r.now - r.now.rem_euclid(3600) + h * 3600;
            resp.slots.iter().find(|s| s.start == t).unwrap().load_w
        };
        assert_eq!((at(21), at(22)), (600.0, 200.0));
        assert!(resp.slots.iter().filter(|s| s.load_w == 400.0).count() >= 22 * 4);
    }

    #[test]
    fn impossible_load_hours_are_ignored_with_a_warning() {
        let clean = request(1_781_000_000);
        let base = plan(&clean).unwrap();
        assert!(!base.warnings.iter().any(|w| w.contains("physical limit")));
        // A meter glitch: 500 kW for one hour, a week ago. The limit is 17 + 3 + 3 = 23 kW.
        let mut r = clean.clone();
        let glitch = r.load_history.len() - 7 * 24;
        r.load_history[glitch].1 = 500_000.0;
        r.load_history[glitch + 1].1 = f64::NAN;
        let resp = plan(&r).unwrap();
        assert!(
            resp.warnings
                .iter()
                .any(|w| w == "ignored 2 load hours above the physical limit"),
            "{:?}",
            resp.warnings
        );
        assert!(resp.slots.iter().all(|s| s.load_w == 400.0), "{:?}", resp.slots);
        // A heavy but possible hour stays in.
        let mut r = clean.clone();
        r.load_history[glitch].1 = 23_000.0;
        let resp = plan(&r).unwrap();
        assert!(!resp.warnings.iter().any(|w| w.contains("physical limit")));
        assert!(resp.slots.iter().any(|s| s.load_w > 400.0));
        // Nothing plausible left: the same error as an empty history.
        let mut r = clean;
        r.load_history = vec![(r.now - 3600, 1e9)];
        assert!(
            plan(&r)
                .unwrap_err()
                .to_string()
                .contains("load_history is empty")
        );
    }

    /// The JSON the Home Assistant integration sends (`coordinator._request`):
    /// optional fields left out, tuples as arrays, integer numbers.
    #[test]
    fn integration_request_shape_parses_with_defaults() {
        let json = serde_json::json!({
            "now": 1_781_000_000,
            "horizon_h": 36,
            "location": {"lat": 52.0, "lon": 5.0},
            "timezone": "Europe/Amsterdam",
            "country": "nl",
            "battery": {"capacity_wh": 10000, "max_charge_w": 3000, "max_discharge_w": 3000,
                        "charge_eff": 0.95, "discharge_eff": 0.95, "min_soc": 0.1, "max_soc": 1.0,
                        "wear_cost_per_kwh": 0.02},
            "grid": {"max_import_w": 17250, "max_export_w": 17250},
            "modes": [{"name": "charge", "behaviour": {"type": "grid_setpoint", "w": 3000}, "pv_curtail": false},
                      {"name": "charge:pv_off", "behaviour": {"type": "grid_setpoint", "w": 3000}, "pv_curtail": true},
                      {"name": "hold:no_export", "behaviour": {"type": "no_discharge"}, "pv_curtail": false,
                       "no_export": true}],
            "soc_wh": 5000,
            "planes": [{"azimuth": 180, "tilt": 35, "pdc0": 3000, "ac_max": 2800, "label": "extra fields are ignored"}],
            "load_history": [[1_780_996_400, 400.0]],
            "known_prices": [{"start": 1_780_999_200, "end": 1_781_002_800, "import": 0.25}],
            "tariff": {"a": 1.21, "b": 0.13},
            "export": {"a": 1.0, "b": -0.02},
            "wholesale_history": [[1_780_996_400, 0.1]]
        });
        let r: PlanRequest = serde_json::from_value(json).unwrap();
        assert_eq!((r.step_s, r.horizon_h), (900, 36));
        assert_eq!(
            r.weather_models,
            vec!["knmi_harmonie_arome_netherlands", "icon_d2"]
        );
        assert_eq!(r.weather_tail_model.as_deref(), Some("ecmwf_ifs025"));
        assert!(r.weather.is_none());
        assert_eq!(r.load_history, vec![(1_780_996_400, 400.0)]);
        assert!(r.modes[1].pv_curtail);
        assert!(!r.modes[0].no_export && r.modes[2].no_export);
        assert_eq!((r.export.a, r.export.b), (1.0, -0.02));
        assert_eq!(r.planes[0].inverter_eff, 0.965);
    }

    /// The fields the integration reads from the response.
    #[test]
    fn response_json_fields() {
        let resp = plan(&request(1_781_000_000)).unwrap();
        let v = serde_json::to_value(&resp).unwrap();
        let keys = |v: &serde_json::Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(
            keys(&v),
            [
                "full_charge",
                "load_temperature",
                "price_forecast",
                "pv_hourly",
                "slots",
                "summary",
                "version",
                "warnings"
            ]
        );
        // Hours as `[hour_start, Wh]` pairs; the round trip keeps them, and a
        // response from before the field parses with none.
        let first = &v["pv_hourly"][0];
        assert!(first[0].is_i64() && first[1].is_f64(), "{first}");
        let back: PlanResponse = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(back, resp);
        let mut old = v.clone();
        old.as_object_mut().unwrap().remove("pv_hourly");
        let old: PlanResponse = serde_json::from_value(old).unwrap();
        assert!(old.pv_hourly.is_empty());
        assert_eq!(
            keys(&v["summary"]),
            [
                "cost",
                "load_kwh_24h",
                "mode_now",
                "pv_kwh_24h",
                "pv_kwh_day_after",
                "pv_kwh_today",
                "pv_kwh_today_remaining",
                "pv_kwh_tomorrow",
                "terminal_value_per_kwh"
            ]
        );
        assert_eq!(
            keys(&v["slots"][0]),
            [
                "battery_w",
                "export_price",
                "grid_w",
                "import_price",
                "load_w",
                "mode",
                "price_known",
                "pv_w",
                "soc_pct",
                "start"
            ]
        );
        assert!(resp.summary.cost.is_finite());
    }

    /// A house that heats: 30 days of hourly load that is 40 W higher per °C below 12,
    /// the temperatures of those days (4 to 12 °C, another level each UTC day), and a
    /// weather forecast of `forecast_temp` °C.
    fn heated_request(forecast_temp: f64) -> PlanRequest {
        let mut r = request(1_781_000_000);
        let temp = |t: i64| 4.0 + ((t.div_euclid(86_400) * 7) % 9) as f64;
        let this_hour = r.now - r.now.rem_euclid(3600);
        let hours = (1..=30 * 24).rev().map(|k| this_hour - k * 3600);
        r.load_history = hours
            .clone()
            .map(|t| (t, 300.0 + 40.0 * (12.0 - temp(t))))
            .collect();
        r.temperature_history = hours.map(|t| (t, temp(t))).collect();
        for w in r.weather.as_mut().unwrap() {
            w.temp_air = forecast_temp;
        }
        r
    }

    fn temperature_warnings(resp: &PlanResponse) -> Vec<&String> {
        resp.warnings
            .iter()
            .filter(|w| w.contains("temperature"))
            .collect()
    }

    #[test]
    fn a_cold_forecast_raises_the_load_of_a_house_that_heats() {
        // Freezing point: 12 °C below the heating base, colder than any day in the history.
        let r = heated_request(0.0);
        let resp = plan(&r).unwrap();
        let fit = resp.load_temperature.unwrap();
        assert!((fit.heating_w_per_degree - 40.0).abs() < 1.0, "{fit:?}");
        assert_eq!((fit.cooling_w_per_degree, fit.slots), (0.0, 96));
        assert!(temperature_warnings(&resp).is_empty(), "{:?}", resp.warnings);
        // 300 W plus 40 W for each of the 12 degrees, whatever the reference days were.
        for s in &resp.slots {
            assert!((s.load_w - 780.0).abs() < 15.0, "{s:?}");
        }
        // The plain profile only knows the days it has seen: 300 to 620 W.
        let mut plain = r.clone();
        plain.temperature_history.clear();
        let without = plan(&plain).unwrap();
        assert_eq!(without.load_temperature, None);
        assert!(without.slots.iter().all(|s| s.load_w < 625.0));
        assert!(resp.summary.load_kwh_24h > without.summary.load_kwh_24h + 5.0);
        // A forecast as mild as the warmest days: less load than the profile says.
        let mild = plan(&heated_request(12.0)).unwrap();
        for s in &mild.slots {
            assert!((s.load_w - 300.0).abs() < 10.0, "{s:?}");
        }
        assert_no_nan(&serde_json::to_string(&resp).unwrap());
    }

    #[test]
    fn a_house_that_does_not_follow_the_temperature_keeps_its_profile() {
        // Never colder than 12 °C or warmer than 18 °C: nothing to learn a slope from.
        let mut r = heated_request(15.0);
        for (t, temp) in &mut r.temperature_history {
            *temp = 13.0 + (t.div_euclid(86_400) % 5) as f64;
        }
        let resp = plan(&r).unwrap();
        assert_eq!(
            resp.load_temperature,
            Some(LoadTemperature {
                heating_w_per_degree: 0.0,
                cooling_w_per_degree: 0.0,
                slots: 0
            })
        );
        assert!(temperature_warnings(&resp).is_empty(), "{:?}", resp.warnings);
        let mut plain = r.clone();
        plain.temperature_history.clear();
        assert_eq!(plan(&plain).unwrap().slots, resp.slots);
    }

    #[test]
    fn a_load_history_of_a_few_days_is_not_corrected_yet() {
        // A new install: five days of load. The slope a fit would find is not trusted yet.
        let mut r = heated_request(0.0);
        let since = r.now - 5 * 86_400;
        r.load_history.retain(|&(t, _)| t >= since);
        let resp = plan(&r).unwrap();
        assert_eq!(
            resp.load_temperature,
            Some(LoadTemperature {
                heating_w_per_degree: 0.0,
                cooling_w_per_degree: 0.0,
                slots: 0
            })
        );
        assert!(temperature_warnings(&resp).is_empty(), "{:?}", resp.warnings);
        let mut plain = r.clone();
        plain.temperature_history.clear();
        assert_eq!(plan(&plain).unwrap().slots, resp.slots);
        // With ten days it is.
        let mut r = heated_request(0.0);
        let since = r.now - 10 * 86_400;
        r.load_history.retain(|&(t, _)| t >= since);
        assert!(plan(&r).unwrap().load_temperature.unwrap().heating_w_per_degree > 30.0);
    }

    #[test]
    fn a_reference_day_without_a_temperature_leaves_its_hour_uncorrected_with_a_warning() {
        let mut r = heated_request(0.0);
        // Yesterday at the hour that starts five hours from now: a reference day of that hour.
        let this_hour = r.now - r.now.rem_euclid(3600);
        let target = this_hour + 5 * 3600;
        r.temperature_history.retain(|&(t, _)| t != target - 86_400);
        // And a value that is not a number counts as missing too: the hour after it.
        let not_a_number = target + 3600 - 86_400;
        for h in r.temperature_history.iter_mut().filter(|h| h.0 == not_a_number) {
            h.1 = f64::NAN;
        }
        let resp = plan(&r).unwrap();
        assert_eq!(resp.load_temperature.unwrap().slots, 96 - 8);
        assert_eq!(
            temperature_warnings(&resp),
            ["no temperature for 8 slots or their reference days; load not corrected there"]
        );
        for s in &resp.slots {
            let uncorrected = (target..target + 7200).contains(&s.start);
            assert_eq!(s.load_w < 625.0, uncorrected, "{s:?}");
        }
        assert_no_nan(&serde_json::to_string(&resp).unwrap());
    }

    #[test]
    fn the_weather_of_the_plan_fills_the_hours_after_the_temperature_history() {
        // The history was fetched a day ago, so it ends a day before the load does. The
        // plan's weather reaches back to yesterday and has those hours.
        let mut r = heated_request(0.0);
        let this_hour = r.now - r.now.rem_euclid(3600);
        let temp_of: HashMap<i64, f64> = r.temperature_history.iter().copied().collect();
        r.temperature_history.retain(|&(t, _)| t < this_hour - 86_400);
        let stale = plan(&r).unwrap();
        assert!(!temperature_warnings(&stale).is_empty(), "{:?}", stale.warnings);
        let past: Vec<WeatherSlot> = (1..=96)
            .map(|k| this_hour - k * 900)
            .map(|t| WeatherSlot {
                start: t,
                ghi: 0.0,
                dni: 0.0,
                dhi: 0.0,
                temp_air: temp_of[&(t - t.rem_euclid(3600))],
                wind_speed: 3.0,
            })
            .collect();
        r.weather.as_mut().unwrap().extend(past);
        let resp = plan(&r).unwrap();
        assert!(temperature_warnings(&resp).is_empty(), "{:?}", resp.warnings);
        assert_eq!(resp.load_temperature.unwrap().slots, 96);
        assert_eq!(resp.slots, plan(&heated_request(0.0)).unwrap().slots);
    }

    #[test]
    fn temperature_history_json_round_trip() {
        let r = heated_request(0.0);
        let json = serde_json::to_string(&r).unwrap();
        let back: PlanRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.temperature_history, r.temperature_history);
        let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["temperature_history"][0].is_array());
        // Optional: a request without it plans on the plain profile.
        v.as_object_mut().unwrap().remove("temperature_history");
        let out = crate::plan_json(&v.to_string()).unwrap();
        let resp: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(resp["load_temperature"].is_null());
        // The response's figures, and a response from an engine that had none.
        let out = crate::plan_json(&json).unwrap();
        let mut resp: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(resp["load_temperature"]["slots"], 96);
        assert!(resp["load_temperature"]["heating_w_per_degree"].as_f64().unwrap() > 39.0);
        assert_eq!(resp["load_temperature"]["cooling_w_per_degree"], 0.0);
        let parsed: PlanResponse = serde_json::from_value(resp.clone()).unwrap();
        assert_eq!(parsed.load_temperature.unwrap().slots, 96);
        resp.as_object_mut().unwrap().remove("load_temperature");
        let old: PlanResponse = serde_json::from_value(resp).unwrap();
        assert_eq!(old.load_temperature, None);
    }

    #[test]
    fn hourly_temperature_averages_the_models_and_fills_from_the_tail() {
        let series = |model: &str, var: &str, points: Vec<(i64, f64)>| WeatherSeries {
            model: model.into(),
            var: var.into(),
            points,
        };
        let quarters = |from: i64, n: i64, v: f64| (0..n).map(|k| (from + k * 900, v)).collect::<Vec<_>>();
        let all = vec![
            // Model a: the first hour, half of the second, and a value that is not a number.
            series(
                "a",
                TEMPERATURE_VAR,
                [quarters(0, 6, 10.0), vec![(5400, f64::NAN)]].concat(),
            ),
            series("b", TEMPERATURE_VAR, quarters(0, 8, 14.0)),
            // The tail model has four hours, the last one short of a quarter.
            series("tail", TEMPERATURE_VAR, quarters(0, 15, 20.0)),
            series("a", "wind_speed_10m", quarters(0, 16, 99.0)),
        ];
        assert_eq!(
            hourly_temperature(all.clone(), Some("tail")),
            // Both models; then a for half the hour (12, 12, 14, 14); then the tail alone.
            vec![(0, 12.0), (3600, 13.0), (7200, 20.0)]
        );
        // Without a tail model it is one of the models.
        let merged = hourly_temperature(all, None);
        assert_eq!(merged.len(), 3);
        assert!((merged[0].1 - 44.0 / 3.0).abs() < 1e-12, "{merged:?}");
        assert!(hourly_temperature(Vec::new(), Some("tail")).is_empty());
    }

    #[test]
    fn a_full_charge_is_planned_when_asked_for() {
        let now = 1_781_000_000;
        let mut req = request(now);
        req.planes = vec![]; // no sun: only the grid can fill the battery
        req.known_prices = vec![crate::KnownPrice {
            start: now - 3600,
            end: now + 3 * 86_400,
            import: 0.30,
        }];
        let plain = plan(&req).unwrap();
        assert_eq!(plain.full_charge, None);
        assert!(plain.slots.iter().all(|s| s.soc_pct < 99.0));

        let ask = crate::FullChargeRequest {
            from: now - 86_400,
            due: now,
        };
        req.full_charge = Some(ask);
        let full = plan(&req).unwrap();
        let f = full.full_charge.unwrap();
        assert_eq!((f.from, f.due), (ask.from, ask.due));
        let end = f.planned_end.expect("room for it within the day");
        let held: Vec<_> = full
            .slots
            .iter()
            .filter(|s| s.start >= end - 3600 && s.start < end)
            .collect();
        assert_eq!(held.len(), 4);
        assert!(held.iter().all(|s| s.soc_pct > 99.99), "{held:?}");

        // Due after the plan: nothing changes, and the response says it has no moment yet.
        req.full_charge = Some(crate::FullChargeRequest {
            from: now + 86_400,
            due: now + 2 * 86_400,
        });
        let later = plan(&req).unwrap();
        assert_eq!(later.slots, plain.slots);
        assert_eq!(later.full_charge.unwrap().planned_end, None);
        let text = serde_json::to_string(&later).unwrap();
        assert_eq!(serde_json::from_str::<PlanResponse>(&text).unwrap(), later);
        assert!(
            serde_json::from_str::<crate::FullChargeRequest>(r#"{"from": 1, "due": 2, "x": 3}"#).is_err()
        );
    }
}
