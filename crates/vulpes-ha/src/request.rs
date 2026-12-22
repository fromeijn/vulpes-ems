//! From Home Assistant data to an engine call and back: the plan every 15
//! minutes, solar calibration, and when to refresh wholesale prices.

use crate::cfg::{Cfg, as_f64, num, obj, req_num, ts_pairs};
use crate::inputs::KnownPrice;
use crate::inputs::{
    attribute_pairs, energy_rows, hourly_series, load_groups, load_series, parse_price_attributes, soc_value,
    total_power,
};
use crate::modes::{engine_modes, split_mode};
use crate::settings::{BillingInterval, CONF_SOC_ENTITY, billing_interval, full_charge_days};
use crate::solar_form::{CONF_PLANES, CONF_POWER_ENTITY, engine_planes};
use crate::time::zone;
use crate::{Error, Result};
use chrono::{DateTime, Days, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use vulpes_price::tariff::TariffSample;

/// Days of load history the load forecast learns from (`vulpes_load::HISTORY_DAYS`, which
/// the replay uses too).
pub const LOAD_HISTORY_DAYS: i64 = vulpes_load::HISTORY_DAYS;
/// Days of wholesale price history for forecasting unpublished prices
/// (`vulpes_price::wholesale::HISTORY_DAYS`, which the replay uses too).
pub const WHOLESALE_HISTORY_DAYS: i64 = vulpes_price::wholesale::HISTORY_DAYS;
/// Planning horizon.
pub const HORIZON_HOURS: u32 = 84;
/// Days of PV history a calibration run uses.
pub const CALIBRATION_HISTORY_DAYS: i64 = 120;
/// Wholesale prices are fetched again after this long.
pub const WHOLESALE_REFRESH_S: f64 = 6.0 * 3600.0;
/// Tomorrow's day-ahead prices are published around noon, market time: from
/// this hour on they are fetched until the cache has them.
pub const TOMORROW_FROM_HOUR: u32 = 13;
/// How often to try again for tomorrow's prices until they are there.
pub const TOMORROW_RETRY_S: f64 = 1800.0;
/// The NL day-ahead market's own time zone, for "today" and "tomorrow".
const MARKET_TZ: &str = "Europe/Amsterdam";
/// The day-ahead weather history at the price reference points is fetched
/// again after this long: it gains one day per day.
pub const PRICE_DRIVERS_PAST_REFRESH_S: f64 = 24.0 * 3600.0;
/// The weather forecast at the price reference points is fetched again after
/// this long, like the wholesale prices.
pub const PRICE_DRIVERS_AHEAD_REFRESH_S: f64 = 6.0 * 3600.0;
/// The weather forecast for the plan is fetched again after this long: the
/// models bring a new run about once an hour, and the plans in between run on
/// the cached forecast, without the network.
pub const WEATHER_REFRESH_S: f64 = 3600.0;
/// A cached weather forecast older than this is not planned on any more: by
/// then it no longer reaches the end of the horizon, and its nearest hours
/// have long been replaced by better ones.
pub const WEATHER_MAX_AGE_S: f64 = 24.0 * 3600.0;
/// Days of temperature history kept for the load forecast's temperature correction: the
/// load history and a day more, so every hour of load has its temperature, also where a
/// reference day lies an hour earlier across a change of the clock.
pub const TEMPERATURE_HISTORY_DAYS: i64 = LOAD_HISTORY_DAYS + 1;
/// The temperature history is fetched again after this long. It need not be newer:
/// the plan's weather forecast has the hours since yesterday.
pub const TEMPERATURE_REFRESH_S: f64 = 24.0 * 3600.0;
/// A fetch of the temperature history that failed is tried again after this long,
/// not with every plan.
pub const TEMPERATURE_RETRY_S: f64 = 3600.0;
/// After a plan update on request (the `update_plan` action), further requests wait
/// this long and then run once: a price sensor often updates several times in a row.
pub const UPDATE_COOLDOWN_S: f64 = 30.0;
/// Forecast days at the price reference points: the horizon from now, from
/// the start of today (UTC).
pub const PRICE_DRIVERS_AHEAD_DAYS: u32 = HORIZON_HOURS / 24 + 2;
// From any hour of today, the forecast reaches the end of the horizon.
const _: () = assert!(PRICE_DRIVERS_AHEAD_DAYS * 24 >= HORIZON_HOURS + 24);

/// Start of the energy statistics the plan and the source check read:
/// [`LOAD_HISTORY_DAYS`] before `now`, on the whole UTC hour.
pub fn stats_start(now: f64) -> i64 {
    let t = now as i64 - LOAD_HISTORY_DAYS * 86_400;
    t - t.rem_euclid(3600)
}

/// Plan with the Home Assistant inputs. `req` holds `cfg` (the settings),
/// `now` (Unix seconds), `lat`, `lon`, `timezone`, `country`, the SOC state
/// `soc_state`, the price entity's attributes as ordered `price_attributes`
/// pairs with `price_unit`, hourly energy `stats` per statistic, the
/// `wholesale` history, and `price_drivers` (`past` and `ahead` rows from
/// `vulpes_ems.price_drivers`, each null when not fetched). `weather` is the
/// forecast from `vulpes_ems.weather_forecast`, which the integration caches
/// (see [`weather_fetch`]); without it the engine fetches the forecast itself.
/// `temperature_history` is the hourly temperature at the house (see
/// [`temperature_fetch`]); without it the load forecast is the plain profile.
/// `full_charge` is what the history file last said about full charges (see
/// [`full_charge`]); without it none is planned.
///
/// Returns the engine's plan with each slot's mode split into the Vulpes
/// mode and its `pv_off` / `no_export` flags, the same for `summary.mode_now`,
/// plus `inputs` (counts of what went in) and `planned_at`.
pub fn plan_ha(req: &Value) -> Result<Value> {
    let cfg = obj(req, "cfg")?;
    let now = req_num(req, "now")?;
    let tz_name = req.get("timezone").and_then(Value::as_str).unwrap_or("UTC");
    let tz = zone(tz_name);
    let soc_entity = cfg.get(CONF_SOC_ENTITY).and_then(Value::as_str).unwrap_or("");
    let soc_pct = soc_value(req.get("soc_state").and_then(Value::as_str))
        .ok_or_else(|| Error::Message(format!("battery SOC from {soc_entity} is unavailable")))?;
    let known = attribute_pairs(req, "price_attributes")
        .map(|a| parse_price_attributes(&a, req.get("price_unit").and_then(Value::as_str), tz))
        .unwrap_or_default();
    // An hourly contract bills the mean of the hour's quarter-hour prices.
    let known = match billing_interval(cfg) {
        BillingInterval::Hour => known_to_hours(known),
        BillingInterval::Quarter => known,
    };
    let groups = load_groups(cfg);
    if groups.plus.is_empty() && groups.minus.is_empty() {
        return Err(Error::Message("no energy statistics selected".into()));
    }
    let load = load_series(&groups, &energy_rows(req, "stats")?);
    let wholesale = ts_pairs(req, "wholesale");
    let tariff = tariff_fit(&known, &wholesale, num(cfg, "tariff_a")?, num(cfg, "tariff_b")?);
    let mut request = engine_request(cfg, now, soc_pct, &load, &known, &wholesale, req)?;
    request["published_wholesale"] = Value::Array(published_wholesale(cfg, req, &wholesale, now));
    if let Some(w) = req.get("weather").filter(|w| !w.is_null()) {
        request["weather"] = w.clone();
    }
    let temperature = ts_pairs(req, "temperature_history");
    if !temperature.is_empty() {
        request["temperature_history"] = json!(temperature);
    }
    if let Some(f) = full_charge(cfg, req, now as i64, soc_pct) {
        request["full_charge"] = f;
    }
    let drivers = price_drivers(req);
    let driver_hours = drivers
        .as_ref()
        .map_or(0, |d| d["past"].as_array().map_or(0, Vec::len));
    if let Some(d) = drivers {
        request["price_drivers"] = d;
    }
    let raw = vulpes_engine::plan_json(&request.to_string())
        .map_err(|e| Error::Message(format!("planning failed: {e}")))?;
    let mut plan: Value = serde_json::from_str(&raw)?;
    split_plan_modes(&mut plan);
    plan["inputs"] = json!({
        "load_hours": load.len(),
        "known_price_slots": known.len(),
        "published_price_slots": plan["price_forecast"]["published_slots"].as_u64().unwrap_or(0),
        "wholesale_hours": wholesale.len(),
        "price_driver_hours": driver_hours,
        "temperature_hours": temperature.len(),
        "tariff_fit": tariff,
    });
    plan["planned_at"] = json!(now as i64);
    Ok(plan)
}

/// The engine's `full_charge`: the next one is due the set number of days after the
/// last, and counts from a day before that, so a cheap moment just before is used too.
/// `None` when the setting is off, or while the history file has not been read (an
/// unknown last full charge must not start one).
///
/// The plan is made again every quarter hour from the measured SOC. So while the BMS
/// still shows 99 % the full charge stays wanted, and charging goes on until it shows
/// 100 %. A battery that never does is left alone for a day after an attempt
/// (`vulpes_engine::history::full_charge_state`).
fn full_charge(cfg: &Cfg, req: &Value, now: i64, soc_pct: f64) -> Option<Value> {
    const DAY: i64 = 86_400;
    let every = (full_charge_days(cfg)? * DAY as f64) as i64;
    if num(cfg, "max_soc").ok()? < 100.0 {
        return None;
    }
    let state = req.get("full_charge").filter(|v| v.is_object())?;
    let time = |k: &str| state.get(k).and_then(Value::as_i64);
    let last = match soc_pct >= vulpes_engine::history::FULL_SOC_PCT {
        true => Some(now),
        false => time("last_full"),
    };
    let due = last.map_or(now, |t| t + every);
    let mut from = due - DAY;
    if let Some(failed) = time("failed_at").filter(|_| last != Some(now)) {
        from = from.max(failed + vulpes_engine::history::FULL_CHARGE_PAUSE_S);
    }
    Some(json!({"from": from, "due": due}))
}

/// The tariff the price sensor itself follows: `import = a · wholesale + b`,
/// fitted on the hours that have both a sensor price for the whole hour (the
/// mean of its quarter hours) and a wholesale price. With it, how far the
/// settings' tariff (`a`, `b`) is off: the mean absolute difference between
/// the two over those hours, which is the error of the prices Vulpes derives
/// through the settings.
///
/// Returns `{a, b, rms_error, hours, settings_diff}`, or null with fewer than
/// two such hours or wholesale prices that don't vary. The health check
/// `tariff` reads it (`health.rs`); nothing in the plan uses it.
pub fn tariff_fit(known: &[KnownPrice], wholesale: &[(i64, f64)], a: f64, b: f64) -> Value {
    // Price × seconds and seconds per hour: an hour counts when it is covered in full.
    let mut hours: BTreeMap<i64, (f64, i64)> = BTreeMap::new();
    for p in known.iter().filter(|p| p.end > p.start && p.import.is_finite()) {
        let mut hour = p.start - p.start.rem_euclid(3600);
        while hour < p.end {
            let seconds = p.end.min(hour + 3600) - p.start.max(hour);
            let e = hours.entry(hour).or_default();
            e.0 += p.import * seconds as f64;
            e.1 += seconds;
            hour += 3600;
        }
    }
    let wholesale: BTreeMap<i64, f64> = wholesale.iter().copied().filter(|w| w.1.is_finite()).collect();
    let samples: Vec<TariffSample> = hours
        .iter()
        .filter(|(_, (_, seconds))| *seconds == 3600)
        .filter_map(|(hour, (sum, _))| {
            Some(TariffSample {
                energy_kwh: 1.0,
                wholesale: *wholesale.get(hour)?,
                cost: sum / 3600.0,
            })
        })
        .collect();
    let Some(fit) = vulpes_price::tariff::fit(&samples) else {
        return Value::Null;
    };
    let diff = samples
        .iter()
        .map(|s| (a * s.wholesale + b - fit.tariff.price(s.wholesale)).abs())
        .sum::<f64>()
        / samples.len() as f64;
    let out = [fit.tariff.a, fit.tariff.b, fit.rms_error, diff];
    if out.iter().any(|v| !v.is_finite()) {
        return Value::Null;
    }
    json!({
        "a": fit.tariff.a,
        "b": fit.tariff.b,
        "rms_error": fit.rms_error,
        "hours": fit.samples,
        "settings_diff": diff,
    })
}

/// Hourly means of the known prices that are shorter than an hour; hourly
/// and longer prices stay as they are. In time order.
pub fn known_to_hours(known: Vec<KnownPrice>) -> Vec<KnownPrice> {
    let mut out = Vec::with_capacity(known.len());
    let mut hours: BTreeMap<i64, (f64, usize)> = BTreeMap::new();
    for p in known {
        if p.end - p.start >= 3600 {
            out.push(p);
        } else {
            let e = hours.entry(p.start - p.start.rem_euclid(3600)).or_default();
            e.0 += p.import;
            e.1 += 1;
        }
    }
    out.extend(hours.into_iter().map(|(h, (sum, n))| KnownPrice {
        start: h,
        end: h + 3600,
        import: sum / n as f64,
    }));
    out.sort_by_key(|p| p.start);
    out
}

/// `[start, end, price]` rows under `key`; malformed rows are skipped.
fn period_rows(req: &Value, key: &str) -> Vec<(i64, i64, f64)> {
    req.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let r = r.as_array()?;
            let num = |i: usize| r.get(i).and_then(as_f64);
            Some((num(0)? as i64, num(1)? as i64, num(2)?))
        })
        .collect()
}

/// The engine's `published_wholesale`: the published prices still to come,
/// for the slots the price sensor doesn't cover. With quarter-hour billing
/// the fetched quarter hours (`published`) come first, then the hourly
/// wholesale prices for what they don't cover; with hourly billing the hourly
/// ones. Only with EnergyZero as the wholesale source.
fn published_wholesale(cfg: &Cfg, req: &Value, wholesale: &[(i64, f64)], now: f64) -> Vec<Value> {
    if cfg.get("wholesale_source").and_then(Value::as_str) != Some("energyzero") {
        return Vec::new();
    }
    let quarters = match billing_interval(cfg) {
        BillingInterval::Quarter => period_rows(req, "published"),
        BillingInterval::Hour => Vec::new(),
    };
    let hours = wholesale.iter().map(|&(t, p)| (t, t + 3600, p));
    quarters
        .into_iter()
        .chain(hours)
        .filter(|&(s, e, p)| e > s && e as f64 > now && p.is_finite())
        .map(|(s, e, w)| json!({"start": s, "end": e, "wholesale": w}))
        .collect()
}

/// The engine's `price_drivers` from the cached rows: `None` when neither
/// part has been fetched.
fn price_drivers(req: &Value) -> Option<Value> {
    let d = req.get("price_drivers")?;
    let rows = |k: &str| d.get(k).filter(|v| v.is_array()).cloned();
    let (past, ahead) = (rows("past"), rows("ahead"));
    if past.is_none() && ahead.is_none() {
        return None;
    }
    Some(json!({"past": past.unwrap_or(json!([])), "ahead": ahead.unwrap_or(json!([]))}))
}

/// The engine `PlanRequest` JSON from settings and inputs.
fn engine_request(
    cfg: &Cfg,
    now: f64,
    soc_pct: f64,
    load: &[(i64, f64)],
    known: &[crate::inputs::KnownPrice],
    wholesale: &[(i64, f64)],
    req: &Value,
) -> Result<Value> {
    let cap_wh = num(cfg, "capacity_kwh")? * 1000.0;
    let planes = cfg
        .get(CONF_PLANES)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(json!({
        "now": now as i64,
        "horizon_h": HORIZON_HOURS,
        // Rounded to ~1 km in the core before any external request.
        "location": {"lat": req_num(req, "lat")?, "lon": req_num(req, "lon")?},
        "timezone": req.get("timezone").and_then(Value::as_str).unwrap_or("UTC"),
        "country": req.get("country").and_then(Value::as_str).unwrap_or("").to_lowercase(),
        "battery": battery_json(cfg)?,
        "grid": grid_json(cfg)?,
        "modes": engine_modes(cfg)?,
        "soc_wh": soc_pct / 100.0 * cap_wh,
        "planes": engine_planes(&planes),
        "load_history": load,
        "known_prices": known,
        "tariff": {"a": num(cfg, "tariff_a")?, "b": num(cfg, "tariff_b")?},
        "export": {"a": num(cfg, "export_a")?, "b": num(cfg, "export_b")?},
        "wholesale_history": wholesale,
    }))
}

/// The engine's `BatteryParams` from the settings (kWh → Wh, % → fraction).
pub fn battery_json(cfg: &Cfg) -> Result<Value> {
    Ok(json!({
        "capacity_wh": num(cfg, "capacity_kwh")? * 1000.0,
        "max_charge_w": num(cfg, "max_charge_w")?,
        "max_discharge_w": num(cfg, "max_discharge_w")?,
        "charge_eff": num(cfg, "charge_eff")?,
        "discharge_eff": num(cfg, "discharge_eff")?,
        "min_soc": num(cfg, "min_soc")? / 100.0,
        "max_soc": num(cfg, "max_soc")? / 100.0,
        "wear_cost_per_kwh": num(cfg, "wear_cost")?,
    }))
}

/// The engine's `GridLimits` from the settings.
pub fn grid_json(cfg: &Cfg) -> Result<Value> {
    Ok(json!({"max_import_w": num(cfg, "max_import_w")?, "max_export_w": num(cfg, "max_export_w")?}))
}

/// Split each engine mode name into the Vulpes mode and its flags.
fn split_plan_modes(plan: &mut Value) {
    if let Some(slots) = plan.get_mut("slots").and_then(Value::as_array_mut) {
        for s in slots {
            let name = s["mode"].as_str().unwrap_or("").to_string();
            let (mode, pv_off, no_export) = split_mode(&name);
            s["mode"] = json!(mode);
            s["pv_off"] = json!(pv_off);
            s["no_export"] = json!(no_export);
        }
    }
    if let Some(summary) = plan.get_mut("summary") {
        let name = summary["mode_now"].as_str().unwrap_or("").to_string();
        let (mode, pv_off, no_export) = split_mode(&name);
        summary["mode_now"] = json!(mode);
        summary["pv_off_now"] = json!(pv_off);
        summary["no_export_now"] = json!(no_export);
    }
}

/// Calibrate the solar planes from recorder history. `req` holds `cfg`,
/// `lat`, `lon`, `strings` (hourly mean W rows per string power sensor) and
/// `total` (hourly kWh rows per solar energy statistic); optional `weather`
/// and `weather_day_ahead` replace the fetches (tests). Returns the result,
/// with a warning per string sensor without history, and `based_on`: the
/// planes it was computed for.
pub fn calibrate_ha(req: &Value) -> Result<Value> {
    let cfg = obj(req, "cfg")?;
    let planes = cfg
        .get(CONF_PLANES)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if planes.is_empty() {
        return Err(Error::Message("no solar arrays configured".into()));
    }
    let strings: BTreeMap<String, Vec<(i64, f64)>> = energy_rows(req, "strings")?
        .iter()
        .map(|(id, rows)| (id.clone(), hourly_series(rows, 1.0)))
        .collect();
    let energy: BTreeMap<String, Vec<(i64, f64)>> = energy_rows(req, "total")?
        .iter()
        .map(|(id, rows)| (id.clone(), hourly_series(rows, 1.0)))
        .collect();
    let per_plane: Vec<Vec<(i64, f64)>> = planes
        .iter()
        .map(|p| {
            let id = p.get(CONF_POWER_ENTITY).and_then(Value::as_str).unwrap_or("");
            strings.get(id).cloned().unwrap_or_default()
        })
        .collect();
    let any = per_plane.iter().any(|s| !s.is_empty());
    let mut request = json!({
        // Rounded to ~1 km in the core before any external request.
        "location": {"lat": req_num(req, "lat")?, "lon": req_num(req, "lon")?},
        "planes": engine_planes(&planes),
        "strings": if any { json!(per_plane) } else { json!([]) },
        "total": total_power(&energy),
    });
    for key in ["weather", "weather_day_ahead"] {
        if let Some(w) = req.get(key).filter(|w| !w.is_null()) {
            request[key] = w.clone();
        }
    }
    let raw = vulpes_engine::calibrate_json(&request.to_string())
        .map_err(|e| Error::Message(format!("solar calibration failed: {e}")))?;
    let mut result: Value = serde_json::from_str(&raw)?;
    let mut warnings: Vec<Value> = strings
        .iter()
        .filter(|(_, s)| s.is_empty())
        .map(|(id, _)| {
            json!(format!(
                "no hourly statistics for {id}; it needs state_class measurement and some history"
            ))
        })
        .collect();
    warnings.extend(
        result
            .get("warnings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    result["warnings"] = Value::Array(warnings);
    Ok(json!({"result": result, "based_on": engine_planes(&planes)}))
}

/// The wholesale window at `now`: the first and last UTC date to hold, and
/// the start of the first date in Unix seconds.
pub(crate) fn wholesale_window(now: f64) -> Result<(NaiveDate, NaiveDate, i64)> {
    let t: DateTime<Utc> = DateTime::from_timestamp(now as i64, 0)
        .ok_or_else(|| Error::Message("'now' is out of range".into()))?;
    let start = (t - Duration::days(WHOLESALE_HISTORY_DAYS)).date_naive();
    let end = (t + Duration::days(1)).date_naive();
    Ok((start, end, start.and_time(NaiveTime::MIN).and_utc().timestamp()))
}

/// Whether to fetch wholesale prices now, and for which UTC dates: every
/// [`WHOLESALE_REFRESH_S`], and every [`TOMORROW_RETRY_S`] while tomorrow's
/// prices are due (from [`TOMORROW_FROM_HOUR`] market time on, until the cache
/// has them): they are also the published prices the plan uses where the
/// price sensor has none. A cache that reaches back to the start of
/// the window only needs the dates from its last hour on; otherwise the whole
/// window up to tomorrow is fetched. `req` holds `cfg`, `now`, `fetched_at`
/// (Unix seconds of the last successful fetch, or null) and `cached_from` and
/// `cached_until` (the first and last cached hour, or null when there is none).
/// The fetched prices go to [`wholesale_merge`] with the cache.
pub fn wholesale_fetch(req: &Value) -> Result<Value> {
    let cfg = obj(req, "cfg")?;
    let now = req_num(req, "now")?;
    if cfg.get("wholesale_source").and_then(Value::as_str) != Some("energyzero") {
        return Ok(json!({"fetch": false}));
    }
    let until = req.get("cached_until").and_then(as_f64).map(|t| t as i64);
    if let Some(at) = req.get("fetched_at").and_then(as_f64)
        && now - at < WHOLESALE_REFRESH_S
        && !(tomorrow_due(now, until, 3600) && now - at >= TOMORROW_RETRY_S)
    {
        return Ok(json!({"fetch": false}));
    }
    let (window, end, window_ts) = wholesale_window(now)?;
    let start = fetch_start(req, ("cached_from", "cached_until"), (window, window_ts), end);
    Ok(json!({"fetch": true, "start": start.to_string(), "end": end.to_string()}))
}

/// Whether tomorrow's prices are due: from [`TOMORROW_FROM_HOUR`] market time
/// on, while the cache (its last period starts at `cached_until` and lasts
/// `step` seconds) ends before the end of tomorrow.
fn tomorrow_due(now: f64, cached_until: Option<i64>, step: i64) -> bool {
    let tz = zone(MARKET_TZ);
    let Some(local) = DateTime::from_timestamp(now as i64, 0).map(|t| t.with_timezone(&tz)) else {
        return false;
    };
    let end = local
        .date_naive()
        .checked_add_days(Days::new(2))
        .and_then(|d| vulpes_engine::time::local_time(tz, d, 0));
    local.hour() >= TOMORROW_FROM_HOUR && end.is_some_and(|end| cached_until.is_none_or(|u| u + step < end))
}

/// Whether to fetch the published quarter-hour prices now, and around which
/// market day. Only with EnergyZero and quarter-hour billing; hourly billing
/// uses the hourly wholesale prices. Due without a cache or when it doesn't
/// cover now, every [`TOMORROW_RETRY_S`] while tomorrow is due, else every
/// [`WHOLESALE_REFRESH_S`]. `req` holds `cfg`, `now`, `fetched_at` (the last
/// successful fetch, or null) and `cached_from` and `cached_until` (the
/// first and last cached quarter hour, or null). The result's `today` and
/// `quarter` go to `vulpes_ems.energyzero_published`.
pub fn published_fetch(req: &Value) -> Result<Value> {
    let cfg = obj(req, "cfg")?;
    let now = req_num(req, "now")?;
    if cfg.get("wholesale_source").and_then(Value::as_str) != Some("energyzero")
        || billing_interval(cfg) != BillingInterval::Quarter
    {
        return Ok(json!({"fetch": false}));
    }
    let cached = |key: &str| req.get(key).and_then(as_f64).map(|t| t as i64);
    let (from, until) = (cached("cached_from"), cached("cached_until"));
    let covers_now = from
        .zip(until)
        .is_some_and(|(f, u)| f as f64 <= now && now < (u + 900) as f64);
    let due = match req.get("fetched_at").and_then(as_f64) {
        None => true,
        Some(_) if !covers_now => true,
        Some(at) => {
            now - at >= WHOLESALE_REFRESH_S || (tomorrow_due(now, until, 900) && now - at >= TOMORROW_RETRY_S)
        }
    };
    if !due {
        return Ok(json!({"fetch": false}));
    }
    let today = DateTime::from_timestamp(now as i64, 0)
        .ok_or_else(|| Error::Message("'now' is out of range".into()))?
        .with_timezone(&zone(MARKET_TZ))
        .date_naive();
    Ok(json!({"fetch": true, "today": today.to_string(), "quarter": true}))
}

/// The first date to fetch up to `end`: with a cache (its first and last hour
/// under `keys`) that reaches back to the start of the window, the date of its
/// last hour; otherwise the whole window from its first date.
fn fetch_start(
    req: &Value,
    keys: (&str, &str),
    (window, window_ts): (NaiveDate, i64),
    end: NaiveDate,
) -> NaiveDate {
    let cached = |key: &str| req.get(key).and_then(as_f64).map(|t| t as i64);
    match (cached(keys.0), cached(keys.1)) {
        (Some(from), Some(until)) if from <= window_ts => {
            DateTime::from_timestamp(until, 0).map_or(window, |t| t.date_naive().clamp(window, end))
        }
        _ => window,
    }
}

/// The cached wholesale prices (`cached`) with the fetched ones (`fetched`)
/// merged in, both `[hour, price]` pairs: a fetched price replaces a cached
/// one, and hours before the window at `now` are dropped. In time order.
pub fn wholesale_merge(req: &Value) -> Result<Value> {
    let (_, _, window_ts) = wholesale_window(req_num(req, "now")?)?;
    let mut prices: BTreeMap<i64, f64> = ts_pairs(req, "cached").into_iter().collect();
    prices.extend(ts_pairs(req, "fetched"));
    Ok(Value::Array(
        prices.range(window_ts..).map(|(t, p)| json!([t, p])).collect(),
    ))
}

/// Whether to fetch the weather forecast for the plan now. `req` holds `now`,
/// `lat` and `lon`, `fetched_at` (Unix seconds of the last successful fetch,
/// or null) and `cached_for` (the `request` of that fetch, or null).
///
/// Returns `request`, which goes to `vulpes_ems.weather_forecast` as is;
/// `fetch`, true when there is no forecast for this request yet or it is
/// [`WEATHER_REFRESH_S`] old; and `cache_usable`, whether the cached forecast
/// may be planned on when this fetch fails: it is for this request and at
/// most [`WEATHER_MAX_AGE_S`] old. A cache for another request (the location
/// changed) counts as no cache.
pub fn weather_fetch(req: &Value) -> Result<Value> {
    let now = req_num(req, "now")?;
    let request = json!({
        // Rounded to ~1 km in the core before any external request.
        "location": {"lat": req_num(req, "lat")?, "lon": req_num(req, "lon")?},
        "horizon_h": HORIZON_HOURS,
    });
    let age = req
        .get("fetched_at")
        .and_then(as_f64)
        .filter(|_| req.get("cached_for") == Some(&request))
        .map(|at| now - at);
    Ok(json!({
        "fetch": age.is_none_or(|a| a >= WEATHER_REFRESH_S),
        "cache_usable": age.is_some_and(|a| a <= WEATHER_MAX_AGE_S),
        "request": request,
    }))
}

/// The temperature history window at `now`: the first UTC date to hold, today's
/// date, and the start of the first date in Unix seconds.
pub(crate) fn temperature_window(now: f64) -> Result<(NaiveDate, NaiveDate, i64)> {
    let t: DateTime<Utc> = DateTime::from_timestamp(now as i64, 0)
        .ok_or_else(|| Error::Message("'now' is out of range".into()))?;
    let start = (t - Duration::days(TEMPERATURE_HISTORY_DAYS)).date_naive();
    Ok((
        start,
        t.date_naive(),
        start.and_time(NaiveTime::MIN).and_utc().timestamp(),
    ))
}

/// Whether to fetch the temperature history at the house now, and for which UTC
/// dates: once every [`TEMPERATURE_REFRESH_S`], and after a fetch that failed not
/// before [`TEMPERATURE_RETRY_S`] has passed. `req` holds `now`, `lat` and `lon`,
/// `fetched_at` and `tried_at` (Unix seconds of the last successful fetch and of the
/// last attempt, or null), `cached_from` and `cached_until` (the first and last hour
/// of the cached history, or null) and `cached_for` (the `location` of the fetch the
/// cache came from, or null when it came from the history file).
///
/// A cache that reaches back to the start of the window only needs the dates from its
/// last hour on; a cache for another location is fetched anew over the whole window,
/// at once. The result's `request` goes to `vulpes_ems.temperature_history` as is;
/// what it fetches goes to [`temperature_merge`] with the cache.
pub fn temperature_fetch(req: &Value) -> Result<Value> {
    let now = req_num(req, "now")?;
    // Rounded to ~1 km in the core before any external request.
    let location = json!({"lat": req_num(req, "lat")?, "lon": req_num(req, "lon")?});
    let moved = req
        .get("cached_for")
        .is_some_and(|l| !l.is_null() && *l != location);
    let since = |key: &str| req.get(key).and_then(as_f64).map(|at| now - at);
    let due = moved || since("fetched_at").is_none_or(|age| age >= TEMPERATURE_REFRESH_S);
    if !due || since("tried_at").is_some_and(|age| age < TEMPERATURE_RETRY_S) {
        return Ok(json!({"fetch": false}));
    }
    let (window, today, window_ts) = temperature_window(now)?;
    let start = match moved {
        true => window,
        false => fetch_start(req, ("cached_from", "cached_until"), (window, window_ts), today),
    };
    Ok(json!({
        "fetch": true,
        "request": {"location": location, "start": start.to_string(), "end": today.to_string()},
    }))
}

/// The cached temperature history (`cached`) with the fetched one (`fetched`) merged
/// in, both `[hour, °C]` pairs: a fetched hour replaces a cached one. Hours before the
/// window at `now` are dropped, and so are hours that have not ended yet: the weather
/// service gives the whole of today, and the rest of it is a forecast, which the plan
/// has a newer one of. In time order.
pub fn temperature_merge(req: &Value) -> Result<Value> {
    let now = req_num(req, "now")?;
    let (_, _, window_ts) = temperature_window(now)?;
    let mut hours: BTreeMap<i64, f64> = ts_pairs(req, "cached").into_iter().collect();
    hours.extend(ts_pairs(req, "fetched"));
    Ok(Value::Array(
        hours
            .range(window_ts..)
            .filter(|&(&t, v)| (t + 3600) as f64 <= now && v.is_finite())
            .map(|(t, v)| json!([t, v]))
            .collect(),
    ))
}

/// Whether to fetch weather at the price reference points now, and what:
/// the day-ahead history over the wholesale window once a day, the forecast
/// every [`PRICE_DRIVERS_AHEAD_REFRESH_S`]. Only with EnergyZero prices: the
/// points are chosen for the Dutch market. `req` holds `cfg`, `now`,
/// `past_fetched_at` and `ahead_fetched_at` (Unix seconds of the last
/// successful fetch of each part, or null), and `past_cached_from` and
/// `past_cached_until` (the first and last hour of the cached history, or
/// null). As for the wholesale prices, a cache that reaches back to the start
/// of the window only needs the dates from its last hour on. The result's
/// `request` goes to `vulpes_ems.price_drivers` as is; the history it fetches
/// goes to [`price_drivers_merge`] with the cache.
pub fn price_drivers_fetch(req: &Value) -> Result<Value> {
    let cfg = obj(req, "cfg")?;
    let now = req_num(req, "now")?;
    if cfg.get("wholesale_source").and_then(Value::as_str) != Some("energyzero") {
        return Ok(json!({"fetch": false}));
    }
    let due = |key: &str, every: f64| req.get(key).and_then(as_f64).is_none_or(|at| now - at >= every);
    let t: DateTime<Utc> = DateTime::from_timestamp(now as i64, 0)
        .ok_or_else(|| Error::Message("'now' is out of range".into()))?;
    let mut request = serde_json::Map::new();
    if due("past_fetched_at", PRICE_DRIVERS_PAST_REFRESH_S) {
        let (window, _, window_ts) = wholesale_window(now)?;
        let today = t.date_naive();
        let start = fetch_start(
            req,
            ("past_cached_from", "past_cached_until"),
            (window, window_ts),
            today,
        );
        request.insert(
            "past".into(),
            json!({"start": start.to_string(), "end": today.to_string()}),
        );
    }
    if due("ahead_fetched_at", PRICE_DRIVERS_AHEAD_REFRESH_S) {
        request.insert("ahead_days".into(), json!(PRICE_DRIVERS_AHEAD_DAYS));
    }
    if request.is_empty() {
        return Ok(json!({"fetch": false}));
    }
    Ok(json!({"fetch": true, "request": request}))
}

/// The cached history of the price drivers (`cached`) with the fetched one
/// (`fetched`) merged in, both `[hour, wind, solar]` rows (an index may be
/// null): a fetched row replaces a cached one, and hours before the wholesale
/// window at `now` are dropped. In time order.
pub fn price_drivers_merge(req: &Value) -> Result<Value> {
    let (_, _, window_ts) = wholesale_window(req_num(req, "now")?)?;
    let mut rows: BTreeMap<i64, (Option<f64>, Option<f64>)> = driver_rows(req, "cached").collect();
    rows.extend(driver_rows(req, "fetched"));
    Ok(Value::Array(
        rows.range(window_ts..)
            .map(|(t, (w, s))| json!([t, w, s]))
            .collect(),
    ))
}

/// `[hour, wind, solar]` rows under `key`; malformed rows are skipped, and a
/// non-numeric index counts as missing.
pub(crate) fn driver_rows<'a>(
    req: &'a Value,
    key: &str,
) -> impl Iterator<Item = (i64, (Option<f64>, Option<f64>))> + 'a {
    req.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let row = row.as_array()?;
            let t = row.first().and_then(as_f64)?;
            let index = |i: usize| row.get(i).and_then(as_f64).filter(|v| v.is_finite());
            Some((t as i64, (index(1), index(2))))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: f64 = 1_781_000_000.0; // mid-June 2026

    #[test]
    fn statistics_start_on_the_hour_load_history_days_back() {
        // 1_781_000_000 = 2026-06-09 10:13:20 UTC.
        let start = stats_start(T0);
        assert_eq!(start.rem_euclid(3600), 0);
        assert_eq!(start, 1_781_000_000 - 800 - LOAD_HISTORY_DAYS * 86_400);
        assert_eq!(
            stats_start(3600.0 * 1_000_000.0),
            3_600_000_000 - LOAD_HISTORY_DAYS * 86_400
        );
    }

    fn cfg() -> Value {
        json!({
            "soc_entity": "sensor.soc", "price_entity": "sensor.price",
            "grid_import": ["sensor.import"], "grid_export": ["sensor.export"],
            "capacity_kwh": 10.0, "max_charge_w": 3000, "max_discharge_w": 3000,
            "charge_eff": 0.95, "discharge_eff": 0.95, "min_soc": 10, "max_soc": 100, "wear_cost": 0.02,
            "max_import_w": 17250, "max_export_w": 17250,
            "tariff_a": 1.21, "tariff_b": 0.13, "export_a": 1.0, "export_b": 0.0,
            "charge_w": 3000, "pv_curtail": true,
            "planes": [{"azimuth": 180, "tilt": 35, "pdc0": 4000, "ac_max": 3600, "inverter": 0, "power_entity": "sensor.pv"}]
        })
    }

    fn weather(start: f64, hours: usize) -> Value {
        let slots: Vec<Value> = (0..hours * 4)
            .map(|i| {
                let t = start - start % 900.0 + 900.0 * i as f64;
                let h = ((t / 3600.0) % 24.0 + 24.0) % 24.0;
                let sun = (std::f64::consts::PI * (h - 4.0) / 16.0).sin().max(0.0);
                json!({"start": t as i64, "ghi": 800.0 * sun, "dni": 500.0 * sun, "dhi": 150.0 * sun, "temp_air": 20.0, "wind_speed": 2.0})
            })
            .collect();
        Value::Array(slots)
    }

    fn stats() -> Value {
        let start = T0 - T0 % 3600.0 - 14.0 * 86_400.0;
        let rows = |v: f64| -> Vec<Value> {
            (0..14 * 24)
                .map(|i| json!([start + 3600.0 * f64::from(i), v]))
                .collect()
        };
        json!({"sensor.import": rows(0.4), "sensor.export": rows(0.0)})
    }

    fn request() -> Value {
        let prices: Vec<Value> = (0..24).map(|h| json!({"start": T0 - T0 % 3600.0 + 3600.0 * f64::from(h), "price": 0.2 + 0.01 * f64::from(h)})).collect();
        json!({
            "cfg": cfg(), "now": T0, "lat": 52.0, "lon": 5.0, "timezone": "Europe/Amsterdam", "country": "NL",
            "soc_state": "55", "price_attributes": [["today", prices], ["friendly_name", "Price"]], "price_unit": "EUR/kWh",
            "stats": stats(), "wholesale": [], "weather": weather(T0, 96)
        })
    }

    #[test]
    fn published_prices_fill_in_when_the_sensor_has_none() {
        let mut r = request();
        let hour0 = (T0 - T0 % 3600.0) as i64;
        r["price_attributes"] = json!([["friendly_name", "Price"]]);
        r["cfg"]["wholesale_source"] = json!("energyzero");
        // 30 days of history, today and tomorrow included, per hour.
        r["wholesale"] = json!(
            (-30 * 24..36)
                .map(|h| json!([hour0 + h * 3600, 0.10]))
                .collect::<Vec<_>>()
        );
        let plan = plan_ha(&r).unwrap();
        assert_eq!(plan["inputs"]["known_price_slots"], 0);
        // From the current slot to the end of the 36 published hours, per quarter hour.
        let first = plan["slots"][0]["start"].as_i64().unwrap();
        let published = (hour0 + 36 * 3600 - first) / 900;
        assert_eq!(plan["inputs"]["published_price_slots"], json!(published));
        let s0 = &plan["slots"][0];
        assert_eq!(s0["price_known"], true);
        assert!(
            (s0["import_price"].as_f64().unwrap() - (1.21 * 0.10 + 0.13)).abs() < 1e-9,
            "{s0}"
        );
        // Without EnergyZero nothing is published: every price is forecast.
        r["cfg"]["wholesale_source"] = json!("none");
        r["price_attributes"] = request()["price_attributes"].clone();
        let plan = plan_ha(&r).unwrap();
        assert_eq!(plan["inputs"]["published_price_slots"], 0);
    }

    #[test]
    fn hourly_billing_plans_on_hourly_means_of_quarter_prices() {
        let mut r = request();
        let hour0 = T0 - T0 % 3600.0;
        // Quarter-hour prices alternating 0.10 / 0.30: an hourly mean of 0.20.
        let quarters: Vec<Value> = (0..96)
            .map(|q| json!({"start": hour0 + 900.0 * f64::from(q), "price": if q % 2 == 0 { 0.10 } else { 0.30 }}))
            .collect();
        r["price_attributes"] = json!([["today", quarters]]);
        r["cfg"]["billing_interval"] = json!("hour");
        let plan = plan_ha(&r).unwrap();
        assert_eq!(plan["inputs"]["known_price_slots"], 24);
        let known: Vec<f64> = plan["slots"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["price_known"] == true)
            .map(|s| s["import_price"].as_f64().unwrap())
            .collect();
        assert!(
            !known.is_empty() && known.iter().all(|p| (p - 0.20).abs() < 1e-12),
            "{known:?}"
        );
        // Per quarter hour they're used as they come.
        r["cfg"]["billing_interval"] = json!("quarter");
        let plan = plan_ha(&r).unwrap();
        assert_eq!(plan["inputs"]["known_price_slots"], 96);
    }

    /// Wholesale price of hour `h`: varies from hour to hour, negative now and then.
    fn wholesale_of(h: i64) -> f64 {
        0.02 * ((h * 7).rem_euclid(11)) as f64 - 0.02
    }

    /// `hours` hours of sensor prices at `a × wholesale + b` in steps of
    /// `step` seconds, spread within the hour around its mean, and the hourly
    /// wholesale prices.
    fn tariff_inputs(hours: i64, step: i64, a: f64, b: f64) -> (Vec<KnownPrice>, Vec<(i64, f64)>) {
        let hour0 = (T0 - T0 % 3600.0) as i64;
        let per_hour = 3600 / step;
        let known = (0..hours * per_hour)
            .map(|k| {
                let (h, q) = (k / per_hour, k % per_hour);
                // Around the hour's mean: the spread over the steps sums to zero.
                let spread = 0.01 * (q as f64 - (per_hour - 1) as f64 / 2.0);
                KnownPrice {
                    start: hour0 + k * step,
                    end: hour0 + (k + 1) * step,
                    import: a * wholesale_of(h) + b + spread,
                }
            })
            .collect();
        let wholesale = (0..hours).map(|h| (hour0 + h * 3600, wholesale_of(h))).collect();
        (known, wholesale)
    }

    #[test]
    fn tariff_fit_recovers_the_tariff_the_sensor_follows() {
        for step in [900, 3600] {
            let (known, wholesale) = tariff_inputs(48, step, 1.21, 0.1357);
            assert!(wholesale.iter().any(|w| w.1 < 0.0), "a negative price is in");
            // Settings with the default b: every derived price is 0.0057 too low.
            let fit = tariff_fit(&known, &wholesale, 1.21, 0.13);
            let num = |k: &str| fit[k].as_f64().unwrap();
            assert!(
                (num("a") - 1.21).abs() < 1e-9 && (num("b") - 0.1357).abs() < 1e-9,
                "{fit}"
            );
            assert!(num("rms_error") < 1e-9, "{fit}");
            assert_eq!(fit["hours"], 48);
            assert!((num("settings_diff") - 0.0057).abs() < 1e-9, "{fit}");
            // Matching settings differ by nothing.
            let fit = tariff_fit(&known, &wholesale, 1.21, 0.1357);
            assert!(fit["settings_diff"].as_f64().unwrap() < 1e-9, "{fit}");
        }
        // Errors in a and b that cancel on average still count: the difference is absolute.
        let (known, wholesale) = tariff_inputs(48, 3600, 1.21, 0.1357);
        let mean = wholesale.iter().map(|w| w.1).sum::<f64>() / 48.0;
        let fit = tariff_fit(&known, &wholesale, 1.71, 0.1357 - 0.5 * mean);
        assert!(fit["settings_diff"].as_f64().unwrap() > 0.01, "{fit}");
        // A fixed price is a tariff with a = 0.
        let fixed: Vec<KnownPrice> = known.iter().map(|p| KnownPrice { import: 0.30, ..*p }).collect();
        let fit = tariff_fit(&fixed, &wholesale, 0.0, 0.30);
        let num = |k: &str| fit[k].as_f64().unwrap();
        assert!(num("a").abs() < 1e-9 && (num("b") - 0.30).abs() < 1e-9 && num("settings_diff") < 1e-9);
    }

    #[test]
    fn tariff_fit_needs_whole_hours_with_a_wholesale_price() {
        let (known, wholesale) = tariff_inputs(24, 900, 1.21, 0.1357);
        assert_eq!(tariff_fit(&[], &wholesale, 1.21, 0.13), Value::Null);
        assert_eq!(tariff_fit(&known, &[], 1.21, 0.13), Value::Null);
        // No hour in common.
        let elsewhere: Vec<(i64, f64)> = wholesale.iter().map(|&(t, w)| (t + 90 * 86_400, w)).collect();
        assert_eq!(tariff_fit(&known, &elsewhere, 1.21, 0.13), Value::Null);
        // One hour is no line, and neither are wholesale prices that don't vary.
        assert_eq!(tariff_fit(&known[..4], &wholesale, 1.21, 0.13), Value::Null);
        let flat: Vec<(i64, f64)> = wholesale.iter().map(|&(t, _)| (t, 0.10)).collect();
        assert_eq!(tariff_fit(&known, &flat, 1.21, 0.13), Value::Null);
        // An hour with a quarter missing is left out; so is a price that isn't a number.
        let mut gap = known.clone();
        gap.remove(5);
        gap[40].import = f64::NAN;
        let fit = tariff_fit(&gap, &wholesale, 1.21, 0.13);
        assert_eq!(fit["hours"], 22);
        assert!((fit["b"].as_f64().unwrap() - 0.1357).abs() < 1e-9, "{fit}");
        // A price that spans two hours counts for both.
        let hour0 = known[0].start;
        let mut blocks = vec![KnownPrice {
            start: hour0,
            end: hour0 + 7200,
            import: 0.25,
        }];
        blocks.extend(known[8..].iter().copied());
        assert_eq!(tariff_fit(&blocks, &wholesale, 1.21, 0.13)["hours"], 24);
        // Wholesale prices that aren't numbers are skipped.
        let mut holes = wholesale.clone();
        holes[3].1 = f64::NAN;
        let fit = tariff_fit(&known, &holes, 1.21, 0.13);
        assert_eq!(fit["hours"], 23);
        assert!(
            fit.as_object()
                .unwrap()
                .values()
                .all(|v| v.as_f64().is_some_and(f64::is_finite))
        );
    }

    #[test]
    fn plan_reports_the_tariff_the_price_sensor_follows() {
        let mut r = request();
        assert_eq!(
            plan_ha(&r).unwrap()["inputs"]["tariff_fit"],
            Value::Null,
            "no wholesale prices"
        );
        let hour0 = (T0 - T0 % 3600.0) as i64;
        let w = |h: i64| 0.10 + 0.01 * (h.rem_euclid(5)) as f64;
        r["wholesale"] = json!(
            (-30 * 24..24)
                .map(|h| json!([hour0 + h * 3600, w(h)]))
                .collect::<Vec<_>>()
        );
        let prices: Vec<Value> = (0..24)
            .map(|h| json!({"start": hour0 + h * 3600, "price": 1.21 * w(h) + 0.1357}))
            .collect();
        r["price_attributes"] = json!([["today", prices]]);
        let plan = plan_ha(&r).unwrap();
        let fit = &plan["inputs"]["tariff_fit"];
        assert_eq!(fit["hours"], 24);
        assert!((fit["a"].as_f64().unwrap() - 1.21).abs() < 1e-6, "{fit}");
        assert!((fit["b"].as_f64().unwrap() - 0.1357).abs() < 1e-6, "{fit}");
        assert!(
            (fit["settings_diff"].as_f64().unwrap() - 0.0057).abs() < 1e-6,
            "{fit}"
        );
        // It only reports: the plan's forecast prices still go through the settings.
        r["cfg"]["tariff_b"] = json!(0.1357);
        let matching = plan_ha(&r).unwrap();
        assert!(
            matching["inputs"]["tariff_fit"]["settings_diff"]
                .as_f64()
                .unwrap()
                < 1e-6
        );
    }

    #[test]
    fn plans_offline_and_splits_modes() {
        let plan = plan_ha(&request()).unwrap();
        assert_eq!(plan["planned_at"], json!(T0 as i64));
        assert_eq!(plan["inputs"]["load_hours"], json!(14 * 24));
        assert_eq!(plan["inputs"]["known_price_slots"], json!(24));
        let slots = plan["slots"].as_array().unwrap();
        assert!(!slots.is_empty());
        for s in slots {
            let mode = s["mode"].as_str().unwrap();
            assert!(!mode.contains(':'), "{mode}");
            assert!(s["pv_off"].is_boolean() && s["no_export"].is_boolean());
        }
        // The hourly solar forecast passes through for the Energy dashboard.
        let hours = plan["pv_hourly"].as_array().unwrap();
        assert!(!hours.is_empty());
        assert!(
            hours
                .iter()
                .all(|h| h[0].as_i64().unwrap() % 3600 == 0 && h[1].is_f64())
        );
        assert!(plan["summary"]["pv_off_now"].is_boolean());
        assert!(!plan["summary"]["mode_now"].as_str().unwrap().contains(':'));
    }

    #[test]
    fn errors_in_the_order_the_coordinator_reported_them() {
        let mut r = request();
        r["soc_state"] = json!("unavailable");
        r["cfg"]["grid_import"] = json!([]);
        r["cfg"]["grid_export"] = json!([]);
        assert_eq!(
            plan_ha(&r).unwrap_err().to_string(),
            "battery SOC from sensor.soc is unavailable"
        );
        r["soc_state"] = json!("50");
        assert_eq!(
            plan_ha(&r).unwrap_err().to_string(),
            "no energy statistics selected"
        );
        let mut r = request();
        r["stats"] = json!({});
        let err = plan_ha(&r).unwrap_err().to_string();
        assert!(
            err.starts_with("planning failed: invalid request: load_history is empty"),
            "{err}"
        );
    }

    #[test]
    fn engine_request_converts_units_and_strips_local_keys() {
        let c = cfg();
        let req = engine_request(c.as_object().unwrap(), T0, 50.0, &[], &[], &[], &request()).unwrap();
        assert_eq!(req["battery"]["capacity_wh"], json!(10_000.0));
        assert_eq!(req["battery"]["min_soc"], json!(0.1));
        assert_eq!(req["soc_wh"], json!(5000.0));
        assert_eq!(req["country"], "nl");
        assert!(req["planes"][0].get("power_entity").is_none());
        let names: Vec<&str> = req["modes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"charge:pv_off"));
        let mut missing = c.as_object().unwrap().clone();
        missing.remove("wear_cost");
        assert!(engine_request(&missing, T0, 50.0, &[], &[], &[], &request()).is_err());
    }

    #[test]
    fn wholesale_window_and_refresh() {
        let c = json!({"wholesale_source": "energyzero"});
        let now = 1_794_139_200.0; // 2026-11-08 12:00 UTC
        assert_eq!(
            wholesale_fetch(&json!({"cfg": c, "now": now, "fetched_at": null})).unwrap(),
            json!({"fetch": true, "start": "2026-08-10", "end": "2026-11-09"})
        );
        // 13:00 in Amsterdam: with tomorrow cached, every 6 hours.
        let tomorrow_last = 1_794_261_600.0; // 2026-11-09 23:00 local, the last hour of tomorrow
        let fetch = |at: f64, until: Value| {
            wholesale_fetch(&json!({"cfg": c, "now": now, "fetched_at": at, "cached_until": until})).unwrap()
                ["fetch"]
                .clone()
        };
        assert_eq!(fetch(now - 3600.0, json!(tomorrow_last)), false);
        assert_eq!(fetch(now - WHOLESALE_REFRESH_S, json!(tomorrow_last)), true);
        // Without tomorrow, every half hour from 13:00 on.
        assert_eq!(fetch(now - TOMORROW_RETRY_S, json!(tomorrow_last - 3600.0)), true);
        assert_eq!(
            fetch(now - TOMORROW_RETRY_S + 1.0, json!(tomorrow_last - 3600.0)),
            false
        );
        assert_eq!(fetch(now - TOMORROW_RETRY_S, Value::Null), true);
        // Before 13:00 tomorrow isn't due yet.
        let morning = now - 2.0 * 3600.0;
        let early = wholesale_fetch(
            &json!({"cfg": c, "now": morning, "fetched_at": morning - 3600.0, "cached_until": now}),
        )
        .unwrap();
        assert_eq!(early["fetch"], false);
        let none = json!({"wholesale_source": "none"});
        assert_eq!(
            wholesale_fetch(&json!({"cfg": none, "now": now})).unwrap(),
            json!({"fetch": false})
        );
    }

    #[test]
    fn tomorrow_is_due_from_13_market_time_until_cached() {
        let one = 1_794_139_200.0; // 2026-11-08 12:00 UTC = 13:00 in Amsterdam
        let last_quarter = 1_794_264_300; // 2026-11-09 23:45 local
        assert!(!tomorrow_due(one - 1.0, None, 900), "12:59");
        assert!(tomorrow_due(one, None, 900));
        assert!(tomorrow_due(one, Some(last_quarter - 900), 900));
        assert!(!tomorrow_due(one, Some(last_quarter), 900));
        assert!(
            !tomorrow_due(one, Some(last_quarter - 2700), 3600),
            "the last hour, hourly"
        );
        // Summer time: 13:00 in Amsterdam is 11:00 UTC.
        let summer = 1_781_002_800.0; // 2026-06-09 11:00 UTC
        assert!(tomorrow_due(summer, None, 900));
        assert!(!tomorrow_due(summer - 1.0, None, 900));
    }

    #[test]
    fn published_quarters_are_fetched_with_quarter_billing_only() {
        let c = json!({"wholesale_source": "energyzero"});
        let now = 1_794_139_200.0; // 13:00 in Amsterdam
        let today_start = 1_794_092_400.0; // 2026-11-08 00:00 local
        let tomorrow_last = 1_794_264_300.0;
        let fetch = |cfg: &Value, at: Value, from: Value, until: Value| {
            published_fetch(&json!({"cfg": cfg, "now": now, "fetched_at": at,
                                    "cached_from": from, "cached_until": until}))
            .unwrap()
        };
        let null = Value::Null;
        assert_eq!(
            fetch(&c, null.clone(), null.clone(), null.clone()),
            json!({"fetch": true, "today": "2026-11-08", "quarter": true})
        );
        // A cache with tomorrow: every 6 hours.
        let cached =
            |at: f64| fetch(&c, json!(at), json!(today_start), json!(tomorrow_last))["fetch"].clone();
        assert_eq!(cached(now - 3600.0), false);
        assert_eq!(cached(now - WHOLESALE_REFRESH_S), true);
        // Tomorrow missing after 13:00: every half hour.
        let today_only =
            |at: f64| fetch(&c, json!(at), json!(today_start), json!(now + 10.0 * 3600.0))["fetch"].clone();
        assert_eq!(today_only(now - TOMORROW_RETRY_S), true);
        assert_eq!(today_only(now - 60.0), false);
        // A cache that doesn't cover now (yesterday's): at once.
        assert_eq!(
            fetch(
                &c,
                json!(now - 60.0),
                json!(today_start - 86_400.0),
                json!(today_start - 900.0)
            )["fetch"],
            true
        );
        // Hourly billing or another source: never.
        let hourly = json!({"wholesale_source": "energyzero", "billing_interval": "hour"});
        assert_eq!(
            fetch(&hourly, null.clone(), null.clone(), null.clone()),
            json!({"fetch": false})
        );
        let none = json!({"wholesale_source": "none"});
        assert_eq!(
            fetch(&none, null.clone(), null.clone(), null),
            json!({"fetch": false})
        );
        assert!(published_fetch(&json!({"cfg": c})).is_err());
    }

    #[test]
    fn hourly_billing_averages_finer_prices() {
        let p = |start: i64, len: i64, import: f64| KnownPrice {
            start,
            end: start + len,
            import,
        };
        let h = 3600;
        let known = vec![
            p(h, 900, 0.10),
            p(h + 900, 900, 0.20),
            p(h + 1800, 900, 0.30),
            p(h + 2700, 900, 0.40),
            p(0, h, 0.5),
            p(2 * h, 900, 0.6),
        ];
        let hours = known_to_hours(known);
        assert_eq!(hours.len(), 3);
        assert_eq!(
            (hours[0].start, hours[0].end, hours[0].import),
            (0, h, 0.5),
            "hourly stays"
        );
        assert_eq!((hours[1].start, hours[1].end), (h, 2 * h));
        assert!((hours[1].import - 0.25).abs() < 1e-12);
        // An hour with only some quarters: the mean of those.
        assert_eq!(
            (hours[2].start, hours[2].end, hours[2].import),
            (2 * h, 3 * h, 0.6)
        );
        assert!(known_to_hours(vec![]).is_empty());
    }

    #[test]
    fn published_wholesale_follows_the_billing_interval() {
        let now = 1_794_139_200.0;
        let h = now as i64;
        let wholesale = vec![(h - 3600, 0.5), (h, 0.10), (h + 3600, 0.12)];
        let req =
            json!({"published": [[h, h + 900, 0.08], [h + 900, h + 1800, 0.09], [h - 900, h, 0.7], ["bad"]]});
        let quarter = json!({"wholesale_source": "energyzero"});
        let list = published_wholesale(quarter.as_object().unwrap(), &req, &wholesale, now);
        // The quarters first, then the hours for what they don't cover; nothing that has ended.
        assert_eq!(
            list,
            vec![
                json!({"start": h, "end": h + 900, "wholesale": 0.08}),
                json!({"start": h + 900, "end": h + 1800, "wholesale": 0.09}),
                json!({"start": h, "end": h + 3600, "wholesale": 0.10}),
                json!({"start": h + 3600, "end": h + 7200, "wholesale": 0.12}),
            ]
        );
        let hour = json!({"wholesale_source": "energyzero", "billing_interval": "hour"});
        assert_eq!(
            published_wholesale(hour.as_object().unwrap(), &req, &wholesale, now).len(),
            2
        );
        let none = json!({"wholesale_source": "none", "billing_interval": "hour"});
        assert!(published_wholesale(none.as_object().unwrap(), &req, &wholesale, now).is_empty());
    }

    #[test]
    fn wholesale_fetches_only_the_days_after_the_cache() {
        let c = json!({"wholesale_source": "energyzero"});
        let now = 1_794_139_200.0; // 2026-11-08 12:00 UTC
        let window_ts = 1_786_320_000.0; // 2026-08-10 00:00 UTC
        let fetch = |from: Value, until: Value| {
            wholesale_fetch(&json!({"cfg": c, "now": now, "fetched_at": null,
                "cached_from": from, "cached_until": until}))
            .unwrap()["start"]
                .clone()
        };
        // The cache reaches back to the window and up to the last hour of
        // 2026-11-08: fetch that day and tomorrow only.
        assert_eq!(
            fetch(json!(window_ts - 86_400.0), json!(1_794_178_800.0)),
            "2026-11-08"
        );
        assert_eq!(fetch(json!(window_ts), json!(1_794_178_800.0)), "2026-11-08");
        // Up to tomorrow already: tomorrow again (it may have been partial).
        assert_eq!(fetch(json!(window_ts), json!(1_794_261_600.0)), "2026-11-09");
        // A cache that ended days ago fills the gap.
        assert_eq!(fetch(json!(window_ts), json!(1_793_750_400.0)), "2026-11-04");
        // Too short (a gap at the start), too old, or empty: the whole window.
        assert_eq!(
            fetch(json!(window_ts + 3600.0), json!(1_794_178_800.0)),
            "2026-08-10"
        );
        assert_eq!(
            fetch(
                json!(window_ts - 99.0 * 86_400.0),
                json!(window_ts - 9.0 * 86_400.0)
            ),
            "2026-08-10"
        );
        assert_eq!(fetch(json!(null), json!(null)), "2026-08-10");
        assert_eq!(fetch(json!(window_ts), json!(null)), "2026-08-10");
    }

    #[test]
    fn wholesale_merge_replaces_and_trims() {
        let now = 1_794_139_200.0; // window from 2026-08-10 00:00 UTC
        let w = 1_786_320_000_i64;
        let merged = wholesale_merge(&json!({
            "now": now,
            "cached": [[w - 3600, 0.5], [w, 0.10], [w + 3600, 0.11], [w + 7200, 0.12]],
            "fetched": [[w + 7200, 0.22], [w + 10_800, 0.13]],
        }))
        .unwrap();
        assert_eq!(
            merged,
            json!([[w, 0.10], [w + 3600, 0.11], [w + 7200, 0.22], [w + 10_800, 0.13]])
        );
        assert_eq!(
            wholesale_merge(&json!({"now": now, "cached": [], "fetched": []})).unwrap(),
            json!([])
        );
        // Missing lists count as empty; a missing `now` is an error.
        assert_eq!(
            wholesale_merge(&json!({"now": now, "fetched": [[w, 0.1]]})).unwrap(),
            json!([[w, 0.1]])
        );
        assert!(wholesale_merge(&json!({"cached": []})).is_err());
    }

    #[test]
    fn weather_is_fetched_once_an_hour_and_the_cache_bridges_failures() {
        let now = 1_794_139_200.0;
        let ask = |fetched_at: Value, cached_for: Value| {
            weather_fetch(&json!({
                "now": now, "lat": 52.1, "lon": 5.2, "fetched_at": fetched_at, "cached_for": cached_for,
            }))
            .unwrap()
        };
        // Nothing cached: fetch, and there is nothing to fall back on.
        let first = ask(Value::Null, Value::Null);
        assert_eq!(
            first,
            json!({
                "fetch": true, "cache_usable": false,
                "request": {"location": {"lat": 52.1, "lon": 5.2}, "horizon_h": HORIZON_HOURS},
            })
        );
        // The request parses as the engine's `WeatherRequest`.
        let parsed: vulpes_engine::WeatherRequest = serde_json::from_value(first["request"].clone()).unwrap();
        assert_eq!((parsed.location.lat, parsed.horizon_h), (52.1, HORIZON_HOURS));
        let request = first["request"].clone();
        let state = |age: f64| {
            let r = ask(json!(now - age), request.clone());
            (r["fetch"] == true, r["cache_usable"] == true)
        };
        // The plans of the next three quarter hours run on the cache.
        assert_eq!(state(0.0), (false, true));
        assert_eq!(state(2700.0), (false, true));
        assert_eq!(state(WEATHER_REFRESH_S - 1.0), (false, true));
        // After an hour it is fetched again; when that fails, the cache still serves.
        assert_eq!(state(WEATHER_REFRESH_S), (true, true));
        assert_eq!(state(WEATHER_MAX_AGE_S), (true, true));
        assert_eq!(state(WEATHER_MAX_AGE_S + 1.0), (true, false));
        // A cache for another location is no cache.
        let moved = json!({"location": {"lat": 48.0, "lon": 11.0}, "horizon_h": HORIZON_HOURS});
        let r = ask(json!(now - 60.0), moved);
        assert_eq!((&r["fetch"], &r["cache_usable"]), (&json!(true), &json!(false)));
        // A fetch time without the request it was for doesn't count either.
        let r = ask(json!(now - 60.0), Value::Null);
        assert_eq!((&r["fetch"], &r["cache_usable"]), (&json!(true), &json!(false)));
        // The cached request compares equal after a trip through JSON text (Python keeps it).
        let text: Value = serde_json::from_str(&request.to_string()).unwrap();
        let r = ask(json!(now - 60.0), text);
        assert_eq!((&r["fetch"], &r["cache_usable"]), (&json!(false), &json!(true)));
        // Missing inputs are errors, not a silent fetch somewhere else.
        assert!(weather_fetch(&json!({"now": now, "lat": 52.1})).is_err());
        assert!(weather_fetch(&json!({"lat": 52.1, "lon": 5.2})).is_err());
    }

    /// 2026-11-08 12:00 UTC.
    const NOON: f64 = 1_794_139_200.0;

    fn temperature_request(extra: Value) -> Value {
        let mut r = json!({"now": NOON, "lat": 52.1234, "lon": 5.5678});
        r.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        r
    }

    #[test]
    fn temperature_history_is_fetched_over_the_load_window_at_first() {
        // No cache: the 61 days up to today, in one request.
        let first = temperature_fetch(&temperature_request(json!({}))).unwrap();
        assert_eq!(
            first,
            json!({"fetch": true, "request": {
                "location": {"lat": 52.1234, "lon": 5.5678}, "start": "2026-09-08", "end": "2026-11-08"}})
        );
        // The request is what the engine's fetch takes.
        let parsed: vulpes_engine::TemperatureRequest =
            serde_json::from_value(first["request"].clone()).unwrap();
        assert_eq!(parsed.start.to_string(), "2026-09-08");
        let (start, today, window_ts) = temperature_window(NOON).unwrap();
        assert_eq!(
            (start.to_string(), today.to_string()),
            ("2026-09-08".into(), "2026-11-08".into())
        );
        assert_eq!(window_ts, 1_788_825_600); // 2026-09-08 00:00 UTC
        // The window reaches back before the first hour of load, a day to spare.
        assert!(window_ts + 86_400 <= stats_start(NOON) && stats_start(NOON) < window_ts + 2 * 86_400);
        assert!(temperature_fetch(&json!({"now": NOON})).is_err(), "no location");
        assert!(
            temperature_fetch(&json!({"lat": 52.0, "lon": 5.0})).is_err(),
            "no now"
        );
    }

    #[test]
    fn temperature_history_is_fetched_once_a_day_from_the_end_of_the_cache() {
        let (_, _, window_ts) = temperature_window(NOON).unwrap();
        let cached = json!({"cached_from": window_ts - 86_400, "cached_until": NOON - 26.0 * 3600.0});
        let with = |extra: Value| {
            let mut r = temperature_request(cached.clone());
            r.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            temperature_fetch(&r).unwrap()
        };
        // From the history file after a restart: only the days since its last hour.
        let dates = |v: &Value| (v["request"]["start"].clone(), v["request"]["end"].clone());
        assert_eq!(
            dates(&with(json!({}))),
            (json!("2026-11-07"), json!("2026-11-08"))
        );
        // Fetched less than a day ago: nothing to do. A day ago: again.
        assert_eq!(
            with(json!({"fetched_at": NOON - 3600.0})),
            json!({"fetch": false})
        );
        let again = with(json!({"fetched_at": NOON - TEMPERATURE_REFRESH_S}));
        assert_eq!(dates(&again), (json!("2026-11-07"), json!("2026-11-08")));
        // A cache that starts after the window (a new install part-way, or a gap at the
        // start) is fetched over the whole window.
        let short =
            temperature_request(json!({"cached_from": window_ts + 3600, "cached_until": NOON - 3600.0}));
        assert_eq!(
            temperature_fetch(&short).unwrap()["request"]["start"],
            json!("2026-09-08")
        );
        // A cache that ends before the window starts is no use either.
        let old = temperature_request(json!({"cached_from": 0, "cached_until": window_ts - 30 * 86_400}));
        assert_eq!(
            temperature_fetch(&old).unwrap()["request"]["start"],
            json!("2026-09-08")
        );
    }

    #[test]
    fn a_failed_temperature_fetch_is_retried_after_an_hour() {
        let tried =
            |ago: f64| temperature_fetch(&temperature_request(json!({"tried_at": NOON - ago}))).unwrap();
        assert_eq!(tried(900.0), json!({"fetch": false}));
        assert_eq!(tried(TEMPERATURE_RETRY_S)["fetch"], json!(true));
        // Also when the last success is more than a day old.
        let stale =
            temperature_request(json!({"fetched_at": NOON - 3.0 * 86_400.0, "tried_at": NOON - 900.0}));
        assert_eq!(temperature_fetch(&stale).unwrap(), json!({"fetch": false}));
    }

    #[test]
    fn another_location_fetches_the_whole_temperature_history_anew() {
        let (_, _, window_ts) = temperature_window(NOON).unwrap();
        let cache = |cached_for: Value| {
            temperature_request(json!({
                "fetched_at": NOON - 3600.0, "cached_from": window_ts, "cached_until": NOON - 3600.0,
                "cached_for": cached_for,
            }))
        };
        let here = json!({"lat": 52.1234, "lon": 5.5678});
        assert_eq!(temperature_fetch(&cache(here)).unwrap(), json!({"fetch": false}));
        // From the history file the location is not known: the cache is kept.
        assert_eq!(
            temperature_fetch(&cache(Value::Null)).unwrap(),
            json!({"fetch": false})
        );
        let moved = temperature_fetch(&cache(json!({"lat": 51.0, "lon": 4.0}))).unwrap();
        assert_eq!(moved["fetch"], json!(true));
        assert_eq!(moved["request"]["start"], json!("2026-09-08"));
        assert_eq!(
            moved["request"]["location"],
            json!({"lat": 52.1234, "lon": 5.5678})
        );
    }

    #[test]
    fn temperature_merge_replaces_trims_and_keeps_only_hours_that_ended() {
        let (_, _, window_ts) = temperature_window(NOON).unwrap();
        let now = NOON + 1800.0; // 12:30
        let noon = NOON as i64;
        let merged = temperature_merge(&json!({
            "now": now,
            "cached": [[window_ts - 3600, 9.0], [window_ts, 8.0], [noon - 7200, 5.0], [noon - 3600, 5.5]],
            // The fetch corrects 11:00 and brings the rest of today, which is a forecast.
            "fetched": [[noon - 3600, 6.0], [noon, 6.5], [noon + 3600, 7.0], ["bad"], [noon - 10_800, null]],
        }))
        .unwrap();
        assert_eq!(
            merged,
            json!([[window_ts, 8.0], [noon - 7200, 5.0], [noon - 3600, 6.0]])
        );
        // An hour counts from the moment it has ended.
        let at_one = temperature_merge(&json!({"now": NOON + 3600.0, "fetched": [[noon, 6.5]]})).unwrap();
        assert_eq!(at_one, json!([[noon, 6.5]]));
        assert_eq!(temperature_merge(&json!({"now": now})).unwrap(), json!([]));
        assert!(temperature_merge(&json!({"cached": []})).is_err());
        // The result goes back in as the cache, and to the plan, unchanged.
        let again = temperature_merge(&json!({"now": now, "cached": merged.clone()})).unwrap();
        assert_eq!(again, merged);
    }

    #[test]
    fn plan_passes_the_temperature_history_on() {
        let mut r = request();
        let plain = plan_ha(&r).unwrap();
        assert_eq!(plain["inputs"]["temperature_hours"], json!(0));
        assert!(plain["load_temperature"].is_null());
        let hour = T0 as i64 - (T0 as i64).rem_euclid(3600);
        let rows: Vec<Value> = (1..=48).map(|k| json!([hour - k * 3600, 10.0])).collect();
        r["temperature_history"] = json!(rows);
        let plan = plan_ha(&r).unwrap();
        assert_eq!(plan["inputs"]["temperature_hours"], json!(48));
        assert_eq!(
            plan["load_temperature"],
            json!({"heating_w_per_degree": 0.0, "cooling_w_per_degree": 0.0, "slots": 0})
        );
        // Rows that are no pairs of numbers are left out, and nothing at all is no history.
        r["temperature_history"] = json!([["x", 1.0], [hour, "warm"], null]);
        assert_eq!(plan_ha(&r).unwrap()["inputs"]["temperature_hours"], json!(0));
        r["temperature_history"] = Value::Null;
        assert!(plan_ha(&r).unwrap()["load_temperature"].is_null());
    }

    #[test]
    fn price_drivers_history_only_fetches_after_the_cache() {
        let c = json!({"wholesale_source": "energyzero"});
        let now = 1_794_139_200.0; // 2026-11-08 12:00 UTC, window from 2026-08-10
        let w = 1_786_320_000.0;
        let past = |from: Value, until: Value| {
            price_drivers_fetch(&json!({
                "cfg": c, "now": now, "ahead_fetched_at": now,
                "past_cached_from": from, "past_cached_until": until,
            }))
            .unwrap()["request"]["past"]
                .clone()
        };
        let range = |start: &str| json!({"start": start, "end": "2026-11-08"});
        // A cache from the window start on: from the date of its last hour.
        assert_eq!(
            past(json!(w), json!(now - 86_400.0 - 3600.0)),
            range("2026-11-07")
        );
        assert_eq!(past(json!(w - 86_400.0), json!(now)), range("2026-11-08"));
        // No cache, or one that starts after the window: the whole window.
        assert_eq!(past(Value::Null, Value::Null), range("2026-08-10"));
        assert_eq!(past(json!(w + 3600.0), json!(now)), range("2026-08-10"));
        // A cache that ended before the window: clamped to it.
        assert_eq!(
            past(json!(w - 400.0 * 86_400.0), json!(w - 200.0 * 86_400.0)),
            range("2026-08-10")
        );
        // The cache doesn't make the history due: once a day as before.
        let not_due = price_drivers_fetch(&json!({
            "cfg": c, "now": now, "past_fetched_at": now - 3600.0, "ahead_fetched_at": now,
            "past_cached_from": w, "past_cached_until": now,
        }))
        .unwrap();
        assert_eq!(not_due, json!({"fetch": false}));
    }

    #[test]
    fn price_drivers_merge_replaces_and_trims() {
        let now = 1_794_139_200.0;
        let w = 1_786_320_000_i64;
        let merged = price_drivers_merge(&json!({
            "now": now,
            "cached": [[w - 3600, 0.5, 0.1], [w, 0.4, null], [w + 3600, 0.3, 0.2], "junk", [w + 7200]],
            "fetched": [[w + 3600, 0.35, 0.25], [w + 7200, null, 0.3]],
        }))
        .unwrap();
        assert_eq!(
            merged,
            json!([[w, 0.4, null], [w + 3600, 0.35, 0.25], [w + 7200, null, 0.3]])
        );
        assert_eq!(price_drivers_merge(&json!({"now": now})).unwrap(), json!([]));
        assert!(price_drivers_merge(&json!({"cached": []})).is_err());
        // The merged rows are what the plan request takes as `price_drivers.past`.
        let rows: Vec<vulpes_price::wholesale::DriverRow> = serde_json::from_value(merged).unwrap();
        assert_eq!(rows[0], (w, Some(0.4), None));
    }

    #[test]
    fn price_drivers_history_daily_and_forecast_every_six_hours() {
        let c = json!({"wholesale_source": "energyzero"});
        let now = 1_794_139_200.0; // 2026-11-08 12:00 UTC
        let fetch = |past: Value, ahead: Value| {
            price_drivers_fetch(
                &json!({"cfg": c, "now": now, "past_fetched_at": past, "ahead_fetched_at": ahead}),
            )
            .unwrap()
        };
        assert_eq!(
            fetch(Value::Null, Value::Null),
            json!({"fetch": true, "request": {"past": {"start": "2026-08-10", "end": "2026-11-08"}, "ahead_days": 5}})
        );
        assert_eq!(
            fetch(json!(now - 3600.0), json!(now - 3600.0)),
            json!({"fetch": false})
        );
        assert_eq!(
            fetch(json!(now - 3600.0), json!(now - PRICE_DRIVERS_AHEAD_REFRESH_S)),
            json!({"fetch": true, "request": {"ahead_days": 5}})
        );
        assert_eq!(
            fetch(json!(now - PRICE_DRIVERS_PAST_REFRESH_S), json!(now)),
            json!({"fetch": true, "request": {"past": {"start": "2026-08-10", "end": "2026-11-08"}}})
        );
        let none = json!({"wholesale_source": "none"});
        assert_eq!(
            price_drivers_fetch(&json!({"cfg": none, "now": now})).unwrap(),
            json!({"fetch": false})
        );
        // The request is what the engine's fetch takes.
        let req = fetch(Value::Null, Value::Null)["request"].to_string();
        let parsed: vulpes_engine::price_drivers::DriversRequest = serde_json::from_str(&req).unwrap();
        assert_eq!(parsed.ahead_days, Some(5));
    }

    #[test]
    fn plan_passes_the_price_drivers_on() {
        // Nothing fetched yet: no drivers, the profile alone.
        let plan = plan_ha(&request()).unwrap();
        assert_eq!(plan["inputs"]["price_driver_hours"], json!(0));
        let mut r = request();
        r["price_drivers"] = json!({"past": null, "ahead": null});
        assert_eq!(price_drivers(&r), None);
        r["price_drivers"] = json!({"past": [[0, 0.5, 0.1], [3600, null, 0.2]], "ahead": null});
        assert_eq!(
            price_drivers(&r),
            Some(json!({"past": [[0, 0.5, 0.1], [3600, null, 0.2]], "ahead": []}))
        );
        let plan = plan_ha(&r).unwrap();
        assert_eq!(plan["inputs"]["price_driver_hours"], json!(2));
        // A malformed row is the engine's to reject, with a message.
        r["price_drivers"] = json!({"past": [["x"]], "ahead": []});
        assert!(plan_ha(&r).unwrap_err().to_string().contains("planning failed"));
    }

    #[test]
    fn calibration_needs_planes() {
        let err = calibrate_ha(&json!({"cfg": {}, "lat": 52.0, "lon": 5.0})).unwrap_err();
        assert_eq!(err.to_string(), "no solar arrays configured");
    }

    #[test]
    fn the_next_full_charge_follows_from_the_last() {
        const DAY: i64 = 86_400;
        let now = 1_794_139_200;
        let cfg = json!({"full_charge_days": 7, "max_soc": 100});
        let ask = |cfg: &Value, state: Value, soc: f64| {
            full_charge(cfg.as_object().unwrap(), &json!({"full_charge": state}), now, soc)
        };
        let state = |last: Value, failed: Value| json!({"last_full": last, "failed_at": failed});
        // Seven days after the last one; a day earlier counts too.
        let last = now - 3 * DAY;
        assert_eq!(
            ask(&cfg, state(json!(last), Value::Null), 60.0),
            Some(json!({"from": last + 6 * DAY, "due": last + 7 * DAY}))
        );
        // None on record: due now.
        assert_eq!(
            ask(&cfg, state(Value::Null, Value::Null), 99.0),
            Some(json!({"from": now - DAY, "due": now}))
        );
        // Full right now, before it was recorded.
        assert_eq!(
            ask(&cfg, state(Value::Null, json!(now - 900)), 100.0),
            Some(json!({"from": now + 6 * DAY, "due": now + 7 * DAY}))
        );
        // A failed attempt rests for a day; the due date stays, so it is not forgotten.
        assert_eq!(
            ask(&cfg, state(json!(now - 7 * DAY), json!(now - 900)), 99.0),
            Some(json!({"from": now - 900 + DAY, "due": now}))
        );
        // Off, not possible, or the history not read yet.
        let known = state(Value::Null, Value::Null);
        assert_eq!(ask(&json!({"max_soc": 100}), known.clone(), 60.0), None);
        assert_eq!(
            ask(&json!({"full_charge_days": 7, "max_soc": 90}), known, 60.0),
            None
        );
        assert_eq!(ask(&cfg, Value::Null, 60.0), None);
    }
}
