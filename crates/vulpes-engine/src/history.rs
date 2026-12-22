//! The integration's history: what was forecast and planned, what control
//! did, and what was measured, in a `vulpes-core` store. The file has the
//! same format and series keys as the CLI's `local/<house>/vulpes.db`, so a
//! copy works with `vulpes-cli eval-*` and `replay`.
//!
//! [`record`] runs once per 15-minute tick, and again in the same slot when
//! the plan is updated on request; [`export`] reads a period back
//! for the diagnostics download. Both take an open store, so they are tested
//! on an in-memory one; [`record_file`] and [`export_file`] open the file.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use vulpes_core::store::keys;
use vulpes_core::{ForecastPoint, PlanSlotRecord, SeriesKind, Store};
use vulpes_price::wholesale::DriverRow;

/// Slot length (s).
const SLOT_S: i64 = 900;
/// Forecasts are kept this many hours ahead of their issue time.
pub const FORECAST_LEAD_H: i64 = 48;
/// Vulpes's own forecasts are kept this long (days); the review needs 30.
pub const FORECAST_KEEP_DAYS: i64 = 35;
/// "1 hour ahead" and "24 hours ahead": the first plan of the hour before is
/// issued just after it starts, so the lead is a slot short of the full hour.
pub const LEAD_LATEST_S: i64 = 3600 - SLOT_S;
pub const LEAD_DAY_AHEAD_S: i64 = 24 * 3600 - SLOT_S;
/// Measured series and slot records are kept this long (days): enough for a yearly replay.
pub const HISTORY_KEEP_DAYS: i64 = 400;
/// Measured hourly series are rewritten this far back on each tick, so late
/// or corrected recorder statistics are picked up.
pub const REWRITE_H: i64 = 48;

/// One planned slot as the plan had it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordSlot {
    pub start: i64,
    /// Full engine mode name (`hold:no_export`).
    pub mode: String,
    pub pv_w: f64,
    pub load_w: f64,
    pub import_price: f64,
    pub export_price: f64,
    pub price_known: bool,
}

/// The plan of this tick.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordPlan {
    pub planned_at: i64,
    pub terminal_value_per_kwh: f64,
    pub slots: Vec<RecordSlot>,
}

/// Measured hourly energy per flow (kWh per hour, keyed by hour start).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct EnergyHours {
    pub grid_import: Vec<(i64, f64)>,
    pub grid_export: Vec<(i64, f64)>,
    pub solar: Vec<(i64, f64)>,
    pub battery_charge: Vec<(i64, f64)>,
    pub battery_discharge: Vec<(i64, f64)>,
}

/// What happened this tick. `plan` is absent when planning failed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RecordRequest {
    pub now: i64,
    #[serde(default)]
    pub plan: Option<RecordPlan>,
    /// Measured state of charge (%).
    #[serde(default)]
    pub soc_pct: Option<f64>,
    /// The Active switch was on.
    #[serde(default)]
    pub active: bool,
    /// The control script ran the planned command without error.
    #[serde(default)]
    pub followed: bool,
    /// The Vulpes mode the user's mode entity showed; "" when its state maps
    /// to no mode, absent without a mode entity or when it is unknown.
    #[serde(default)]
    pub user_mode: Option<String>,
    #[serde(default)]
    pub energy: EnergyHours,
    /// Hourly house load excluding the battery (W).
    #[serde(default)]
    pub load: Vec<(i64, f64)>,
    /// Hourly wholesale prices (EUR/kWh).
    #[serde(default)]
    pub wholesale: Vec<(i64, f64)>,
    /// The day-ahead wind and solar indices at the price reference points
    /// (the drivers' history), kept so a restart only fetches what's missing.
    #[serde(default)]
    pub price_drivers_past: Vec<DriverRow>,
    /// Hourly air temperature at the house (°C): the history behind the load
    /// forecast's temperature correction, kept for the same reason.
    #[serde(default)]
    pub temperature_history: Vec<(i64, f64)>,
    /// Start of the local day the response's `today` covers (Unix seconds).
    #[serde(default)]
    pub day_start: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordResponse {
    /// Forecast points written (0 when this hour's forecasts were already there).
    pub forecasts_written: usize,
    /// Start of the newest hour of measured grid energy in the store.
    pub newest_energy_ts: Option<i64>,
    /// The slot records of the local day from `day_start`, up to now.
    pub today: Vec<PlanSlotRecord>,
    /// When the battery was last full, for planning the next full charge.
    pub full_charge: FullChargeState,
    pub warnings: Vec<String>,
}

fn series(
    store: &mut Store,
    key: &str,
    unit: &str,
    kind: SeriesKind,
    step: i64,
    rows: &[(i64, f64)],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    store.ensure_series(key, unit, kind)?;
    store.put_samples(key, step, rows)?;
    Ok(())
}

/// Write the rows of a `Mean` series that are new or differ from the stored
/// value; non-finite values are skipped. Returns the rows written.
fn changed_series(store: &mut Store, key: &str, unit: &str, step: i64, rows: &[(i64, f64)]) -> Result<usize> {
    let rows: Vec<(i64, f64)> = rows.iter().copied().filter(|(_, v)| v.is_finite()).collect();
    let (Some(from), Some(to)) = (rows.iter().map(|r| r.0).min(), rows.iter().map(|r| r.0).max()) else {
        return Ok(0);
    };
    let stored: BTreeMap<i64, f64> = store.samples(key, step, from, to + 1)?.into_iter().collect();
    let changed: Vec<(i64, f64)> = rows
        .into_iter()
        .filter(|(t, v)| stored.get(t) != Some(v))
        .collect();
    series(store, key, unit, SeriesKind::Mean, step, &changed)?;
    Ok(changed.len())
}

/// Hourly means of the plan's slots, for hours all four quarter hours of which are planned.
fn hourly_means(slots: &[RecordSlot], f: impl Fn(&RecordSlot) -> f64) -> BTreeMap<i64, f64> {
    let mut acc: BTreeMap<i64, (f64, usize)> = BTreeMap::new();
    for s in slots {
        let e = acc.entry(s.start - s.start.rem_euclid(3600)).or_insert((0.0, 0));
        e.0 += f(s);
        e.1 += 1;
    }
    acc.into_iter()
        .filter(|(_, (_, n))| *n == (3600 / SLOT_S) as usize)
        .map(|(h, (sum, n))| (h, sum / n as f64))
        .collect()
}

/// A forecast variable read from a planned slot.
type SlotValue = fn(&RecordSlot) -> f64;

/// Write the forecasts of the first plan of an hour: hourly means of PV,
/// load and import price, and whether the price was published, for leads
/// of 1 to [`FORECAST_LEAD_H`] hours.
fn record_forecasts(store: &mut Store, plan: &RecordPlan) -> Result<usize> {
    let hour = plan.planned_at - plan.planned_at.rem_euclid(3600);
    if store
        .latest_issue(keys::VULPES_SOURCE, "pv_w")?
        .is_some_and(|t| t >= hour)
    {
        return Ok(0);
    }
    let horizon = hour + 3600..=hour + FORECAST_LEAD_H * 3600;
    let vars: [(&str, SlotValue); 4] = [
        ("pv_w", |s| s.pv_w),
        ("load_w", |s| s.load_w),
        ("import_price", |s| s.import_price),
        ("price_known", |s| f64::from(u8::from(s.price_known))),
    ];
    let mut n = 0;
    for (var, f) in vars {
        let points: Vec<ForecastPoint> = hourly_means(&plan.slots, f)
            .into_iter()
            .filter(|(h, _)| horizon.contains(h))
            .map(|(valid_ts, value)| ForecastPoint {
                valid_ts,
                issued_ts: plan.planned_at,
                value,
            })
            .collect();
        n += store.put_forecasts(keys::VULPES_SOURCE, var, &points)?;
    }
    Ok(n)
}

fn prune(store: &mut Store, now: i64) -> Result<()> {
    store.prune_forecasts(keys::VULPES_SOURCE, now - FORECAST_KEEP_DAYS * 86_400)?;
    let before = now - HISTORY_KEEP_DAYS * 86_400;
    store.prune_plan_slots(before)?;
    for key in [
        keys::SOC,
        keys::GRID_IMPORT,
        keys::GRID_EXPORT,
        keys::PV_TOTAL,
        keys::BATTERY_CHARGE,
        keys::BATTERY_DISCHARGE,
        keys::LOAD_HOUSE,
        keys::PV_TOTAL_POWER,
        keys::WHOLESALE_NL,
        keys::PRICE_DRIVER_WIND,
        keys::PRICE_DRIVER_SOLAR,
        keys::TEMPERATURE,
    ] {
        store.prune_samples(key, before)?;
    }
    Ok(())
}

/// Record one tick.
pub fn record(store: &mut Store, req: &RecordRequest) -> Result<RecordResponse> {
    let slot = req.now - req.now.rem_euclid(SLOT_S);
    let mut warnings = Vec::new();
    let mut forecasts_written = 0;
    let current = req.plan.as_ref().and_then(|p| {
        p.slots
            .iter()
            .find(|s| s.start <= req.now && req.now < s.start + SLOT_S)
    });
    if let Some(plan) = &req.plan {
        forecasts_written = record_forecasts(store, plan)?;
        if current.is_none() {
            warnings.push("the plan has no slot for now".into());
        }
    }
    store.put_plan_slot(&PlanSlotRecord {
        ts: slot,
        mode: current.map(|s| s.mode.clone()),
        import_price: current.map(|s| s.import_price),
        export_price: current.map(|s| s.export_price),
        terminal_value: req.plan.as_ref().map(|p| p.terminal_value_per_kwh),
        active: req.active,
        followed: req.active && req.followed,
        user_mode: req.user_mode.clone(),
    })?;
    // The first reading of a slot stays: it is the one closest to the slot's start, and a
    // slot is recorded again when the plan is updated on request or Active is turned on.
    if let Some(soc) = req.soc_pct.filter(|s| s.is_finite())
        && store.samples(keys::SOC, SLOT_S, slot, slot + SLOT_S)?.is_empty()
    {
        series(store, keys::SOC, "%", SeriesKind::Mean, SLOT_S, &[(slot, soc)])?;
    }
    let since = req.now - req.now.rem_euclid(3600) - REWRITE_H * 3600;
    let recent = |rows: &[(i64, f64)]| -> Vec<(i64, f64)> {
        rows.iter()
            .copied()
            .filter(|(t, v)| *t >= since && v.is_finite())
            .collect()
    };
    let e = &req.energy;
    for (key, rows) in [
        (keys::GRID_IMPORT, &e.grid_import),
        (keys::GRID_EXPORT, &e.grid_export),
        (keys::PV_TOTAL, &e.solar),
        (keys::BATTERY_CHARGE, &e.battery_charge),
        (keys::BATTERY_DISCHARGE, &e.battery_discharge),
    ] {
        series(store, key, "kWh", SeriesKind::Sum, 3600, &recent(rows))?;
    }
    let pv_power: Vec<(i64, f64)> = recent(&e.solar)
        .into_iter()
        .map(|(t, kwh)| (t, kwh * 1000.0))
        .collect();
    series(
        store,
        keys::PV_TOTAL_POWER,
        "W",
        SeriesKind::Mean,
        3600,
        &pv_power,
    )?;
    series(
        store,
        keys::LOAD_HOUSE,
        "W",
        SeriesKind::Mean,
        3600,
        &recent(&req.load),
    )?;
    // Wholesale prices, the price drivers and the temperature: all of them, so a restart
    // only fetches what's missing. Only new or changed hours are written.
    let hourly = |f: fn(&DriverRow) -> Option<f64>| -> Vec<(i64, f64)> {
        req.price_drivers_past
            .iter()
            .filter_map(|r| f(r).map(|v| (r.0, v)))
            .collect()
    };
    for (key, unit, rows) in [
        (keys::WHOLESALE_NL, "EUR/kWh", req.wholesale.clone()),
        (keys::PRICE_DRIVER_WIND, "", hourly(|r| r.1)),
        (keys::PRICE_DRIVER_SOLAR, "", hourly(|r| r.2)),
        (keys::TEMPERATURE, "°C", req.temperature_history.clone()),
    ] {
        changed_series(store, key, unit, 3600, &rows)?;
    }
    if forecasts_written > 0 {
        prune(store, req.now)?;
    }
    let today = match req.day_start {
        Some(start) => store.plan_slots(start, slot + SLOT_S)?,
        None => Vec::new(),
    };
    Ok(RecordResponse {
        forecasts_written,
        newest_energy_ts: store.last_sample_ts(keys::GRID_IMPORT, 3600)?,
        today,
        full_charge: full_charge_state(store, req.now)?,
        warnings,
    })
}

/// A state of charge reading from here on is a full battery (%). A BMS that counts
/// charge typically shows 99 % until absorption is complete, and 100 % only then.
pub const FULL_SOC_PCT: f64 = 99.5;
/// Charging from this reading on without reaching full is an attempt at a full charge (%).
const NEARLY_FULL_PCT: f64 = 98.0;
/// An attempt this long without a full reading has failed.
pub const FULL_CHARGE_TRY_S: i64 = 3 * 3600;
/// Attempts are counted over this long, and a failed one is not tried again for as long.
pub const FULL_CHARGE_PAUSE_S: i64 = 24 * 3600;
/// How far back the last full charge is looked for: beyond the longest interval.
const FULL_CHARGE_LOOKBACK_S: i64 = 60 * 86_400;

/// The last full charge, from the recorded state of charge.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct FullChargeState {
    /// The last quarter hour that read full; `None` when none did lately.
    pub last_full: Option<i64>,
    /// The end of an attempt that charged for [`FULL_CHARGE_TRY_S`] near full in the last
    /// [`FULL_CHARGE_PAUSE_S`], without a full reading since.
    pub failed_at: Option<i64>,
}

/// [`FullChargeState`] at `now`.
pub fn full_charge_state(store: &Store, now: i64) -> Result<FullChargeState> {
    let soc: BTreeMap<i64, f64> = store
        .samples(keys::SOC, SLOT_S, now - FULL_CHARGE_LOOKBACK_S, now + 1)?
        .into_iter()
        .collect();
    let last_full = soc
        .iter()
        .rev()
        .find(|(_, v)| **v >= FULL_SOC_PCT)
        .map(|(t, _)| *t);
    let since = (now - FULL_CHARGE_PAUSE_S).max(last_full.map_or(i64::MIN, |t| t + 1));
    let tries: Vec<i64> = store
        .plan_slots(since, now + 1)?
        .into_iter()
        .filter(|s| {
            let charge = s.mode.as_deref().and_then(|m| m.split(':').next()) == Some("charge");
            charge && s.active && s.followed && soc.get(&s.ts).is_some_and(|v| *v >= NEARLY_FULL_PCT)
        })
        .map(|s| s.ts)
        .collect();
    let failed = tries.len() as i64 * SLOT_S >= FULL_CHARGE_TRY_S;
    Ok(FullChargeState {
        last_full,
        failed_at: tries.last().filter(|_| failed).map(|t| t + SLOT_S),
    })
}

/// A period to export.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExportRequest {
    pub from: i64,
    pub to: i64,
}

/// The history of a period, for the diagnostics download.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExportResponse {
    pub from: i64,
    pub to: i64,
    pub plan_slots: Vec<PlanSlotRecord>,
    /// Series key → `[start, value]`, with the series' step.
    pub samples: BTreeMap<String, Vec<(i64, f64)>>,
    /// Forecast variable → the forecasts the review scores, `[valid, value]`
    /// at about a day and an hour ahead (the file keeps every issue).
    pub forecasts: BTreeMap<String, ForecastLeads>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ForecastLeads {
    pub day_ahead: Vec<(i64, f64)>,
    pub latest: Vec<(i64, f64)>,
}

/// Read a period of history back.
pub fn export(store: &Store, req: &ExportRequest) -> Result<ExportResponse> {
    let mut samples = BTreeMap::new();
    for (key, step) in [
        (keys::SOC, SLOT_S),
        (keys::GRID_IMPORT, 3600),
        (keys::GRID_EXPORT, 3600),
        (keys::PV_TOTAL, 3600),
        (keys::BATTERY_CHARGE, 3600),
        (keys::BATTERY_DISCHARGE, 3600),
        (keys::LOAD_HOUSE, 3600),
        (keys::WHOLESALE_NL, 3600),
        (keys::TEMPERATURE, 3600),
    ] {
        samples.insert(key.to_string(), store.samples(key, step, req.from, req.to)?);
    }
    let mut forecasts = BTreeMap::new();
    for var in ["pv_w", "load_w", "import_price", "price_known"] {
        let at = |lead| store.forecasts_at_lead(keys::VULPES_SOURCE, var, req.from, req.to, lead);
        forecasts.insert(
            var.to_string(),
            ForecastLeads {
                day_ahead: at(LEAD_DAY_AHEAD_S)?,
                latest: at(LEAD_LATEST_S)?,
            },
        );
    }
    Ok(ExportResponse {
        from: req.from,
        to: req.to,
        plan_slots: store.plan_slots(req.from, req.to)?,
        samples,
        forecasts,
    })
}

/// Open (or create, with its folder) the history store at `path`.
pub fn open(path: &str) -> Result<Store> {
    if path.is_empty() {
        return Err(Error::Request("no history file given".into()));
    }
    if let Some(dir) = Path::new(path).parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::Request(format!("cannot create {}: {e}", dir.display())))?;
    }
    Ok(Store::open(path)?)
}

/// The fetched history kept in the file, in time order: wholesale prices and the
/// drivers' history from one moment on, the temperature at the house from another
/// (each has its own window).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Cache {
    pub wholesale: Vec<(i64, f64)>,
    pub price_drivers_past: Vec<DriverRow>,
    #[serde(default)]
    pub temperature_history: Vec<(i64, f64)>,
    /// When the battery was last full, as of `now`.
    #[serde(default)]
    pub full_charge: FullChargeState,
}

/// Read the fetched history back: the prices and their drivers from `prices_from`
/// on, the temperature from `temperature_from` on, and the last full charge at `now`. An hour with only one of the
/// driver indices keeps the other as `None`.
pub fn cache(store: &Store, now: i64, prices_from: i64, temperature_from: i64) -> Result<Cache> {
    let mut drivers: BTreeMap<i64, (Option<f64>, Option<f64>)> = BTreeMap::new();
    for (t, v) in store.samples(keys::PRICE_DRIVER_WIND, 3600, prices_from, i64::MAX)? {
        drivers.entry(t).or_default().0 = Some(v);
    }
    for (t, v) in store.samples(keys::PRICE_DRIVER_SOLAR, 3600, prices_from, i64::MAX)? {
        drivers.entry(t).or_default().1 = Some(v);
    }
    Ok(Cache {
        wholesale: store.samples(keys::WHOLESALE_NL, 3600, prices_from, i64::MAX)?,
        price_drivers_past: drivers.into_iter().map(|(t, (w, s))| (t, w, s)).collect(),
        temperature_history: store.samples(keys::TEMPERATURE, 3600, temperature_from, i64::MAX)?,
        full_charge: full_charge_state(store, now)?,
    })
}

/// [`cache`] of the history file at `path` (created with its folder when missing,
/// so a new file gives an empty cache).
pub fn cache_file(path: &str, now: i64, prices_from: i64, temperature_from: i64) -> Result<Cache> {
    cache(&open(path)?, now, prices_from, temperature_from)
}

/// Record a tick in the history file at `path` (created with its folder).
pub fn record_file(path: &str, req: &RecordRequest) -> Result<RecordResponse> {
    let mut store = open(path)?;
    let resp = record(&mut store, req)?;
    store.checkpoint()?;
    Ok(resp)
}

/// Export a period of the history file at `path`.
pub fn export_file(path: &str, req: &ExportRequest) -> Result<ExportResponse> {
    export(&open(path)?, req)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3600;
    const T0: i64 = 1_794_139_200; // 2026-11-08 12:00 UTC

    fn slot(start: i64, mode: &str) -> RecordSlot {
        RecordSlot {
            start,
            mode: mode.into(),
            pv_w: 1000.0,
            load_w: 400.0,
            import_price: 0.25,
            export_price: 0.05,
            price_known: start < T0 + 12 * H,
        }
    }

    fn plan(at: i64, hours: i64) -> RecordPlan {
        let start = at - at.rem_euclid(SLOT_S);
        RecordPlan {
            planned_at: at,
            terminal_value_per_kwh: 0.2,
            slots: (0..hours * 4)
                .map(|k| slot(start + k * SLOT_S, "hold:no_export"))
                .collect(),
        }
    }

    fn request(now: i64) -> RecordRequest {
        RecordRequest {
            now,
            plan: Some(plan(now, 84)),
            soc_pct: Some(55.0),
            active: true,
            followed: true,
            user_mode: Some("hold".into()),
            energy: EnergyHours {
                grid_import: (0..72).map(|h| (T0 - 72 * H + h * H, 0.4)).collect(),
                solar: vec![(T0 - H, 1.5)],
                ..Default::default()
            },
            load: vec![(T0 - H, 450.0)],
            wholesale: vec![(T0 - H, 0.1), (T0 + 10 * H, 0.12), (T0 - 100 * H, 0.3)],
            price_drivers_past: vec![(T0 - 100 * H, Some(0.5), Some(0.2)), (T0 - H, Some(0.7), None)],
            temperature_history: vec![(T0 - 50 * H, 4.5), (T0 - H, -1.25)],
            day_start: Some(T0 - 12 * H),
        }
    }

    #[test]
    fn a_tick_writes_slot_soc_energy_and_forecasts() {
        let mut s = Store::open_in_memory().unwrap();
        let resp = record(&mut s, &request(T0 + 20)).unwrap();
        // 48 lead hours × 4 variables.
        assert_eq!(resp.forecasts_written, 4 * 48);
        assert_eq!(resp.newest_energy_ts, Some(T0 - H));
        assert!(resp.warnings.is_empty());
        let slots = s.plan_slots(T0, T0 + SLOT_S).unwrap();
        assert_eq!(
            slots,
            [PlanSlotRecord {
                ts: T0,
                mode: Some("hold:no_export".into()),
                import_price: Some(0.25),
                export_price: Some(0.05),
                terminal_value: Some(0.2),
                active: true,
                followed: true,
                user_mode: Some("hold".into()),
            }]
        );
        assert_eq!(resp.today, slots);
        assert_eq!(s.samples(keys::SOC, SLOT_S, T0, T0 + 1).unwrap(), [(T0, 55.0)]);
        // Only the last 48 hours of energy are (re)written.
        assert_eq!(s.samples(keys::GRID_IMPORT, H, 0, i64::MAX).unwrap().len(), 48);
        assert_eq!(
            s.samples(keys::PV_TOTAL_POWER, H, 0, i64::MAX).unwrap(),
            [(T0 - H, 1500.0)]
        );
        assert_eq!(
            s.samples(keys::LOAD_HOUSE, H, 0, i64::MAX).unwrap(),
            [(T0 - H, 450.0)]
        );
        assert_eq!(
            s.samples(keys::WHOLESALE_NL, H, 0, i64::MAX).unwrap(),
            [(T0 - 100 * H, 0.3), (T0 - H, 0.1), (T0 + 10 * H, 0.12)],
            "all wholesale prices are kept, not only the recent ones"
        );
        assert_eq!(
            s.samples(keys::PRICE_DRIVER_WIND, H, 0, i64::MAX).unwrap(),
            [(T0 - 100 * H, 0.5), (T0 - H, 0.7)]
        );
        assert_eq!(
            s.samples(keys::PRICE_DRIVER_SOLAR, H, 0, i64::MAX).unwrap(),
            [(T0 - 100 * H, 0.2)]
        );
        // Forecasts by lead: the plan issued at 12:00:20 is the "1 hour ahead" forecast of
        // 13:00 (just under an hour) and the "24 hours ahead" one of 12:00 the next day.
        let lead = |h: i64| h * H - SLOT_S;
        assert_eq!(
            s.forecasts_at_lead(keys::VULPES_SOURCE, "pv_w", T0 + H, T0 + 2 * H, lead(1))
                .unwrap(),
            [(T0 + H, 1000.0)]
        );
        assert_eq!(
            s.forecasts_at_lead(
                keys::VULPES_SOURCE,
                "price_known",
                T0 + 24 * H,
                T0 + 25 * H,
                lead(24)
            )
            .unwrap(),
            [(T0 + 24 * H, 0.0)]
        );
        // Not the current hour (lead 0), nothing beyond 48 hours.
        assert!(
            s.forecasts_range(keys::VULPES_SOURCE, "pv_w", T0, T0 + H)
                .unwrap()
                .is_empty()
        );
        assert!(
            s.forecasts_range(keys::VULPES_SOURCE, "pv_w", T0 + 49 * H, i64::MAX)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn forecasts_once_per_hour_and_idempotent_ticks() {
        let mut s = Store::open_in_memory().unwrap();
        assert!(record(&mut s, &request(T0 + 20)).unwrap().forecasts_written > 0);
        // Later ticks in the same hour write no forecasts; the same tick twice changes nothing.
        assert_eq!(
            record(&mut s, &request(T0 + 900 + 20)).unwrap().forecasts_written,
            0
        );
        let before = export(
            &s,
            &ExportRequest {
                from: 0,
                to: i64::MAX,
            },
        )
        .unwrap();
        record(&mut s, &request(T0 + 900 + 20)).unwrap();
        assert_eq!(
            export(
                &s,
                &ExportRequest {
                    from: 0,
                    to: i64::MAX
                }
            )
            .unwrap(),
            before
        );
        // The next hour writes again.
        assert!(record(&mut s, &request(T0 + H + 20)).unwrap().forecasts_written > 0);
    }

    #[test]
    fn a_second_record_in_a_slot_keeps_the_first_soc() {
        let mut s = Store::open_in_memory().unwrap();
        record(&mut s, &request(T0 + 20)).unwrap();
        // The plan is updated on request later in the slot, with another mode and SOC.
        let mut again = request(T0 + 500);
        again.soc_pct = Some(61.0);
        again.plan.as_mut().unwrap().slots[0].mode = "charge".into();
        record(&mut s, &again).unwrap();
        assert_eq!(s.samples(keys::SOC, SLOT_S, 0, i64::MAX).unwrap(), [(T0, 55.0)]);
        // The slot record follows the last plan.
        assert_eq!(
            s.plan_slots(T0, T0 + SLOT_S).unwrap()[0].mode.as_deref(),
            Some("charge")
        );
        // A slot without a reading yet (the sensor was unavailable) takes the later one.
        let mut missing = request(T0 + SLOT_S + 20);
        missing.soc_pct = None;
        record(&mut s, &missing).unwrap();
        let mut late = request(T0 + SLOT_S + 400);
        late.soc_pct = Some(62.0);
        record(&mut s, &late).unwrap();
        assert_eq!(
            s.samples(keys::SOC, SLOT_S, 0, i64::MAX).unwrap(),
            [(T0, 55.0), (T0 + SLOT_S, 62.0)]
        );
    }

    #[test]
    fn a_failed_plan_still_records_control_and_measurements() {
        let mut s = Store::open_in_memory().unwrap();
        let mut r = request(T0 + 20);
        r.plan = None;
        r.followed = false;
        let resp = record(&mut s, &r).unwrap();
        assert_eq!(resp.forecasts_written, 0);
        let slot = &s.plan_slots(T0, T0 + 1).unwrap()[0];
        assert_eq!(
            (slot.mode.as_deref(), slot.active, slot.followed),
            (None, true, false)
        );
        assert_eq!(s.samples(keys::SOC, SLOT_S, T0, T0 + 1).unwrap(), [(T0, 55.0)]);
    }

    #[test]
    fn followed_needs_active_and_a_plan_slot_for_now() {
        let mut s = Store::open_in_memory().unwrap();
        let mut r = request(T0 + 20);
        r.active = false;
        record(&mut s, &r).unwrap();
        assert!(!s.plan_slots(T0, T0 + 1).unwrap()[0].followed);
        let mut late = request(T0 + 20);
        late.plan = Some(plan(T0 - 10 * H, 2));
        let resp = record(&mut s, &late).unwrap();
        assert_eq!(resp.warnings, ["the plan has no slot for now"]);
        assert_eq!(s.plan_slots(T0, T0 + 1).unwrap()[0].mode, None);
    }

    #[test]
    fn empty_tick_and_missing_series() {
        let mut s = Store::open_in_memory().unwrap();
        let r = RecordRequest {
            now: T0,
            plan: None,
            soc_pct: None,
            active: false,
            followed: false,
            user_mode: None,
            energy: EnergyHours::default(),
            load: vec![],
            wholesale: vec![],
            price_drivers_past: vec![],
            temperature_history: vec![],
            day_start: None,
        };
        let resp = record(&mut s, &r).unwrap();
        assert_eq!((resp.newest_energy_ts, resp.today.len()), (None, 0));
        assert_eq!(
            s.plan_slots(T0, T0 + 1).unwrap().len(),
            1,
            "the slot is recorded even so"
        );
    }

    #[test]
    fn old_rows_are_pruned_when_an_hour_starts() {
        let mut s = Store::open_in_memory().unwrap();
        record(&mut s, &request(T0 + 20)).unwrap();
        let later = T0 + 38 * 86_400 + 20;
        record(&mut s, &request(later)).unwrap();
        // Forecasts of the first tick are older than 35 days: gone. Slots and measurements stay.
        assert!(
            s.forecasts_range(keys::VULPES_SOURCE, "pv_w", 0, T0 + 49 * H)
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.plan_slots(T0, T0 + 1).unwrap().len(), 1);
        let temperatures = |s: &Store| s.samples(keys::TEMPERATURE, H, 0, i64::MAX).unwrap().len();
        assert_eq!(temperatures(&s), 2);
        let much_later = T0 + 401 * 86_400 + 20;
        record(&mut s, &request(much_later)).unwrap();
        assert!(s.plan_slots(T0, T0 + 1).unwrap().is_empty());
        assert!(s.samples(keys::SOC, SLOT_S, T0, T0 + 1).unwrap().is_empty());
        assert_eq!(temperatures(&s), 0);
    }

    #[test]
    fn hourly_means_need_whole_hours() {
        let slots: Vec<RecordSlot> = (0..6).map(|k| slot(T0 + k * SLOT_S, "x")).collect();
        let m = hourly_means(&slots, |s| s.pv_w);
        assert_eq!(m.len(), 1, "the second hour has only two quarters");
    }

    #[test]
    fn export_covers_the_period() {
        let mut s = Store::open_in_memory().unwrap();
        record(&mut s, &request(T0 + 20)).unwrap();
        let e = export(
            &s,
            &ExportRequest {
                from: T0,
                to: T0 + 2 * H,
            },
        )
        .unwrap();
        assert_eq!(e.plan_slots.len(), 1);
        assert_eq!(e.samples[keys::SOC], [(T0, 55.0)]);
        assert_eq!(e.forecasts["pv_w"].latest, [(T0 + H, 1000.0)]);
        assert!(
            e.forecasts["pv_w"].day_ahead.is_empty(),
            "issued only an hour ahead"
        );
        assert!(
            e.samples[keys::GRID_IMPORT].is_empty(),
            "measured energy is before the period"
        );
        // The temperature of the period comes along; the fixture's hours are before it.
        assert!(e.samples[keys::TEMPERATURE].is_empty());
        let earlier = ExportRequest {
            from: T0 - 2 * H,
            to: T0,
        };
        assert_eq!(
            export(&s, &earlier).unwrap().samples[keys::TEMPERATURE],
            [(T0 - H, -1.25)]
        );
    }

    #[test]
    fn json_round_trips() {
        let r = request(T0);
        let back: RecordRequest = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
        assert!(serde_json::from_str::<RecordRequest>(r#"{"now": 1, "bogus": 2}"#).is_err());
        let mut s = Store::open_in_memory().unwrap();
        let resp = record(&mut s, &r).unwrap();
        let back: RecordResponse = serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(back, resp);
    }

    #[test]
    fn only_new_or_changed_hours_are_written() {
        let mut s = Store::open_in_memory().unwrap();
        let rows = [(0, 0.1), (H, 0.2), (2 * H, f64::NAN)];
        assert_eq!(
            changed_series(&mut s, keys::WHOLESALE_NL, "EUR/kWh", H, &rows).unwrap(),
            2
        );
        assert_eq!(
            changed_series(&mut s, keys::WHOLESALE_NL, "EUR/kWh", H, &rows).unwrap(),
            0
        );
        let rows = [(0, 0.1), (H, 0.25), (3 * H, 0.3)];
        assert_eq!(
            changed_series(&mut s, keys::WHOLESALE_NL, "EUR/kWh", H, &rows).unwrap(),
            2
        );
        assert_eq!(
            s.samples(keys::WHOLESALE_NL, H, 0, i64::MAX).unwrap(),
            [(0, 0.1), (H, 0.25), (3 * H, 0.3)]
        );
        assert_eq!(
            changed_series(&mut s, keys::WHOLESALE_NL, "EUR/kWh", H, &[]).unwrap(),
            0
        );
    }

    #[test]
    fn the_cache_reads_back_what_was_recorded() {
        let mut s = Store::open_in_memory().unwrap();
        assert_eq!(
            cache(&s, 0, 0, 0).unwrap(),
            Cache::default(),
            "a new file is empty"
        );
        record(&mut s, &request(T0)).unwrap();
        let all = cache(&s, 0, 0, 0).unwrap();
        assert_eq!(
            all.wholesale,
            [(T0 - 100 * H, 0.3), (T0 - H, 0.1), (T0 + 10 * H, 0.12)]
        );
        assert_eq!(
            all.price_drivers_past,
            [(T0 - 100 * H, Some(0.5), Some(0.2)), (T0 - H, Some(0.7), None)]
        );
        assert_eq!(all.temperature_history, [(T0 - 50 * H, 4.5), (T0 - H, -1.25)]);
        // Only an hour with solar alone keeps wind as None.
        s.ensure_series(keys::PRICE_DRIVER_SOLAR, "", SeriesKind::Mean)
            .unwrap();
        s.put_samples(keys::PRICE_DRIVER_SOLAR, H, &[(T0, 0.4)]).unwrap();
        // The prices and the temperature each from their own moment on.
        let recent = cache(&s, 0, T0 - H, T0 - 50 * H).unwrap();
        assert_eq!(recent.wholesale, [(T0 - H, 0.1), (T0 + 10 * H, 0.12)]);
        assert_eq!(
            recent.price_drivers_past,
            [(T0 - H, Some(0.7), None), (T0, None, Some(0.4))]
        );
        assert_eq!(recent.temperature_history, all.temperature_history);
        assert_eq!(
            cache(&s, 0, 0, T0 - H).unwrap().temperature_history,
            [(T0 - H, -1.25)]
        );
        let back: Cache = serde_json::from_str(&serde_json::to_string(&recent).unwrap()).unwrap();
        assert_eq!(back, recent);
        // A cache written before the temperature was kept still parses.
        let old: Cache = serde_json::from_str(r#"{"wholesale": [], "price_drivers_past": []}"#).unwrap();
        assert_eq!(old, Cache::default());
    }

    #[test]
    fn a_corrected_temperature_replaces_the_stored_one() {
        let mut s = Store::open_in_memory().unwrap();
        record(&mut s, &request(T0)).unwrap();
        let mut later = request(T0 + 900);
        // A value that is not a number is not kept.
        later.temperature_history = vec![(T0 - H, -0.5), (T0, 1.0), (T0 + H, f64::NAN)];
        record(&mut s, &later).unwrap();
        assert_eq!(
            cache(&s, 0, 0, 0).unwrap().temperature_history,
            [(T0 - 50 * H, 4.5), (T0 - H, -0.5), (T0, 1.0)]
        );
    }

    #[test]
    fn requests_without_price_drivers_still_parse() {
        let mut v = serde_json::to_value(request(T0)).unwrap();
        v.as_object_mut().unwrap().remove("price_drivers_past");
        v.as_object_mut().unwrap().remove("temperature_history");
        let r: RecordRequest = serde_json::from_value(v).unwrap();
        assert!(r.price_drivers_past.is_empty() && r.temperature_history.is_empty());
        let v = serde_json::to_value(request(T0)).unwrap();
        assert_eq!(v["price_drivers_past"][1], serde_json::json!([T0 - H, 0.7, null]));
        let back: RecordRequest = serde_json::from_value(v).unwrap();
        assert_eq!(back, request(T0));
    }

    #[test]
    fn files_are_created_with_their_folder() {
        let dir = std::env::temp_dir().join(format!("vulpes-history-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("entry").join("vulpes.db");
        let path = path.to_str().unwrap();
        let out = record_file(path, &request(T0)).unwrap();
        assert_eq!(out.forecasts_written, 4 * 48);
        let back = export_file(
            path,
            &ExportRequest {
                from: 0,
                to: i64::MAX,
            },
        )
        .unwrap();
        assert_eq!(back.plan_slots.len(), 1);
        assert_eq!(cache_file(path, 0, 0, 0).unwrap().wholesale.len(), 3);
        assert!(record_file("", &request(T0)).is_err());
        assert!(cache_file("", 0, 0, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store with a SOC reading and a slot record per quarter hour from `T0` on.
    fn soc_store(rows: &[(f64, &str)]) -> Store {
        let mut s = Store::open_in_memory().unwrap();
        for (i, (soc, mode)) in rows.iter().enumerate() {
            let ts = T0 + i as i64 * SLOT_S;
            series(&mut s, keys::SOC, "%", SeriesKind::Mean, SLOT_S, &[(ts, *soc)]).unwrap();
            s.put_plan_slot(&PlanSlotRecord {
                ts,
                mode: Some((*mode).into()),
                active: true,
                followed: true,
                ..Default::default()
            })
            .unwrap();
        }
        s
    }

    #[test]
    fn the_last_full_charge_comes_from_the_soc() {
        let at = |i: i64| T0 + i * SLOT_S;
        let state =
            |rows: &[(f64, &str)]| full_charge_state(&soc_store(rows), at(rows.len() as i64)).unwrap();
        assert_eq!(state(&[]), FullChargeState::default());
        // 99 % is not full: the BMS is still absorbing.
        assert_eq!(state(&[(99.0, "charge"), (98.0, "hold")]).last_full, None);
        let s = state(&[
            (99.0, "charge"),
            (100.0, "charge"),
            (100.0, "hold"),
            (97.0, "discharge"),
        ]);
        assert_eq!(s.last_full, Some(at(2)));
        // Out of reach of the lookback.
        let old = soc_store(&[(100.0, "charge")]);
        assert_eq!(full_charge_state(&old, T0 + 90 * 86_400).unwrap().last_full, None);
    }

    #[test]
    fn an_attempt_that_never_gets_full_fails_after_three_hours() {
        let at = |i: i64| T0 + i * SLOT_S;
        let full_state = |rows: &[(f64, &str)], now: i64| full_charge_state(&soc_store(rows), now).unwrap();
        let mut rows = vec![(99.0, "charge"); 11];
        assert_eq!(full_state(&rows, at(11)).failed_at, None);
        rows.push((99.0, "charge:pv_off"));
        assert_eq!(full_state(&rows, at(12)).failed_at, Some(at(12)));
        // A day later it may be tried again.
        assert_eq!(full_state(&rows, at(12) + FULL_CHARGE_PAUSE_S).failed_at, None);
        // Holding, or charging a battery with room, is no attempt.
        assert_eq!(full_state(&[(99.0, "hold"); 20], at(20)).failed_at, None);
        assert_eq!(full_state(&[(90.0, "charge"); 20], at(20)).failed_at, None);
        // It got there after all.
        rows.push((100.0, "charge"));
        assert_eq!(full_state(&rows, at(13)).failed_at, None);
    }
}
