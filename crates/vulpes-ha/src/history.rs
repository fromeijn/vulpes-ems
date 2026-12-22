//! The integration's history file: from Home Assistant data to the engine's
//! record request, agreement with the user's mode entity counted from the
//! stored slots (so it survives restarts), the diagnostics export, and the
//! redacted settings for the diagnostics download.

use crate::cfg::{Cfg, obj, req_num, round_to, str_list, truthy, ts_pairs};
use crate::inputs::{energy_rows, hourly_sums, load_groups, load_series, soc_value};
use crate::modes::{join_mode, mode_of_state, split_mode};
use crate::settings::{
    CONF_BATTERY_CHARGE, CONF_BATTERY_DISCHARGE, CONF_GRID_EXPORT, CONF_GRID_IMPORT, CONF_SOLAR_ENERGY,
};
use crate::solar_form::{CONF_PLANES, fits_form};
use crate::time::zone;
use crate::{Error, Result};
use serde_json::{Map, Value, json};
use vulpes_core::PlanSlotRecord;
use vulpes_engine::history as engine;
use vulpes_engine::history::{EnergyHours, ExportRequest, RecordPlan, RecordRequest, RecordSlot};

/// Days of history the diagnostics download includes.
pub const EXPORT_DAYS: i64 = 35;

/// The plan of the coordinator (Vulpes modes with flags) as the engine records it.
fn record_plan(plan: &Value) -> Option<RecordPlan> {
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
    let slots = plan
        .get("slots")?
        .as_array()?
        .iter()
        .filter_map(|s| {
            let mode = s.get("mode")?.as_str()?;
            Some(RecordSlot {
                start: s.get("start")?.as_i64()?,
                mode: join_mode(mode, truthy(s.get("pv_off")), truthy(s.get("no_export"))),
                pv_w: n(s, "pv_w")?,
                load_w: n(s, "load_w")?,
                import_price: n(s, "import_price")?,
                export_price: n(s, "export_price")?,
                price_known: truthy(s.get("price_known")),
            })
        })
        .collect();
    Some(RecordPlan {
        planned_at: plan.get("planned_at")?.as_i64()?,
        terminal_value_per_kwh: plan
            .get("summary")
            .and_then(|s| n(s, "terminal_value_per_kwh"))
            .unwrap_or(0.0),
        slots,
    })
}

/// The user's mode entity as a Vulpes mode: the mapped mode, `""` for a
/// state that maps to none, `None` without an entity or while it is unknown.
fn user_mode(cfg: &Cfg, state: Option<&str>) -> Option<String> {
    let state = state.filter(|s| !matches!(*s, "unknown" | "unavailable"))?;
    Some(mode_of_state(cfg, state).unwrap_or_default())
}

/// Build the engine's record request from what the coordinator has: `cfg`,
/// `now`, `timezone`, the `plan` (the last one that succeeded, or null), the SOC
/// state `soc_state`, the mode entity's `mode_state`, `active`, the
/// `last_command` and `last_error` of the control script, the energy
/// `stats`, the `wholesale` history and the `price_drivers_past` rows.
pub fn record_request(req: &Value) -> Result<RecordRequest> {
    let cfg = obj(req, "cfg")?;
    let now = req_num(req, "now")? as i64;
    let tz = zone(req.get("timezone").and_then(Value::as_str).unwrap_or("UTC"));
    let stats = energy_rows(req, "stats")?;
    let group = |key: &str| hourly_sums(&str_list(cfg, key), &stats);
    let active = truthy(req.get("active"));
    let command_ok = req
        .get("last_command")
        .is_some_and(|c| c.is_object() && !truthy(c.get("fallback")));
    let error = req
        .get("last_error")
        .and_then(Value::as_str)
        .is_some_and(|e| !e.is_empty());
    let has_entity = cfg
        .get("mode_entity")
        .and_then(Value::as_str)
        .is_some_and(|e| !e.is_empty());
    Ok(RecordRequest {
        now,
        // After a failed planning run the plan is an earlier one. Control follows it while
        // it is fresh, so the slot is recorded from it; a stale plan counts as no plan.
        plan: req
            .get("plan")
            .filter(|p| crate::control::is_fresh(p, now as f64))
            .and_then(record_plan),
        soc_pct: soc_value(req.get("soc_state").and_then(Value::as_str)),
        active,
        followed: active && command_ok && !error,
        user_mode: if has_entity {
            user_mode(cfg, req.get("mode_state").and_then(Value::as_str))
        } else {
            None
        },
        energy: EnergyHours {
            grid_import: group(CONF_GRID_IMPORT),
            grid_export: group(CONF_GRID_EXPORT),
            solar: group(CONF_SOLAR_ENERGY),
            battery_charge: group(CONF_BATTERY_CHARGE),
            battery_discharge: group(CONF_BATTERY_DISCHARGE),
        },
        load: load_series(&load_groups(cfg), &stats),
        wholesale: ts_pairs(req, "wholesale"),
        price_drivers_past: crate::request::driver_rows(req, "price_drivers_past")
            .map(|(t, (wind, solar))| (t, wind, solar))
            .collect(),
        temperature_history: ts_pairs(req, "temperature_history"),
        day_start: vulpes_engine::time::day_start(now, tz),
    })
}

/// Whether the user's mode entity agreed with the plan in one slot: it showed
/// the planned Vulpes mode (flags aside). `None` without a planned mode or a
/// known entity state.
pub fn slot_agrees(slot: &PlanSlotRecord) -> Option<bool> {
    Some(split_mode(slot.mode.as_deref()?).0 == slot.user_mode.as_deref()?)
}

/// Agreement of the user's mode entity with the plan over `slots`: (compared, agreed).
pub fn agreement(slots: &[PlanSlotRecord]) -> (usize, usize) {
    let compared: Vec<bool> = slots.iter().filter_map(slot_agrees).collect();
    (compared.len(), compared.iter().filter(|a| **a).count())
}

/// The share of compared slots that agreed (%, one decimal); `None` before any were compared.
pub fn agreement_pct(compared: usize, agreed: usize) -> Option<f64> {
    (compared > 0).then(|| round_to(100.0 * agreed as f64 / compared as f64, 1))
}

/// Record a tick in the history file at `path`; returns today's agreement (with
/// the share in %, null before anything was compared), whether the current slot
/// agrees, the newest hour of energy data and the end of it, and warnings.
pub fn record_ha(path: &str, req: &Value) -> Result<Value> {
    let request = record_request(req)?;
    let resp = engine::record_file(path, &request).map_err(|e| Error::Message(format!("history: {e}")))?;
    let (compared, agreed) = agreement(&resp.today);
    let pct = agreement_pct(compared, agreed);
    let slot = request.now - request.now.rem_euclid(900);
    let now = resp.today.iter().find(|s| s.ts == slot).and_then(slot_agrees);
    Ok(json!({
        "agreement_today": {"compared": compared, "agreed": agreed, "pct": pct},
        "agrees_now": now,
        "newest_energy_ts": resp.newest_energy_ts,
        "energy_until": resp.newest_energy_ts.map(|t| t + 3600),
        "forecasts_written": resp.forecasts_written,
        "full_charge": resp.full_charge,
        "warnings": resp.warnings,
    }))
}

/// The last [`EXPORT_DAYS`] of history for the diagnostics download. `req` holds `now`.
pub fn export_ha(path: &str, req: &Value) -> Result<Value> {
    let now = req_num(req, "now")? as i64;
    let e = engine::export_file(
        path,
        &ExportRequest {
            from: now - EXPORT_DAYS * 86_400,
            to: now + 86_400,
        },
    )
    .map_err(|e| Error::Message(format!("history: {e}")))?;
    Ok(serde_json::to_value(e)?)
}

/// The fetched history kept in the file at `path` (created when missing), for
/// the coordinator's caches at startup: `{"wholesale": [[hour, price]...],
/// "price_drivers_past": [[hour, wind, solar]...], "temperature_history":
/// [[hour, °C]...]}`, the prices within the wholesale window at `now` and the
/// temperature within its own, so a restart only fetches the hours after them.
/// `full_charge` says when the battery was last full; it goes into the plan request.
/// `req` holds `now`.
pub fn cache_ha(path: &str, req: &Value) -> Result<Value> {
    let now = req_num(req, "now")?;
    let (_, _, prices_from) = crate::request::wholesale_window(now)?;
    let (_, _, temperature_from) = crate::request::temperature_window(now)?;
    let cache = engine::cache_file(path, now as i64, prices_from, temperature_from)
        .map_err(|e| Error::Message(format!("history: {e}")))?;
    Ok(serde_json::to_value(cache)?)
}

/// Review the history file at `path` with the current settings: savings,
/// forecast quality, control and the review's checks. `req` holds `cfg`,
/// `now` and `timezone`.
pub fn review_ha(path: &str, req: &Value) -> Result<Value> {
    let cfg = obj(req, "cfg")?;
    let nonempty = |k: &str| !str_list(cfg, k).is_empty();
    let planes = cfg
        .get(CONF_PLANES)
        .and_then(Value::as_array)
        .is_some_and(|p| !p.is_empty());
    let request = json!({
        "now": req_num(req, "now")? as i64,
        "timezone": req.get("timezone").and_then(Value::as_str).unwrap_or("UTC"),
        "battery": crate::request::battery_json(cfg)?,
        "grid": crate::request::grid_json(cfg)?,
        "modes": crate::modes::engine_modes(cfg)?,
        "tariff": {"a": crate::cfg::num(cfg, "tariff_a")?, "b": crate::cfg::num(cfg, "tariff_b")?},
        "export": {"a": crate::cfg::num(cfg, "export_a")?, "b": crate::cfg::num(cfg, "export_b")?},
        "has_export": nonempty(CONF_GRID_EXPORT),
        "has_solar": nonempty(CONF_SOLAR_ENERGY),
        "has_battery": nonempty(CONF_BATTERY_CHARGE) && nonempty(CONF_BATTERY_DISCHARGE),
        "has_pv": planes,
        "full_charge_days": crate::settings::full_charge_days(cfg),
    });
    let raw = vulpes_engine::review::review_json(path, &request.to_string())
        .map_err(|e| Error::Message(format!("review: {e}")))?;
    Ok(serde_json::from_str(&raw)?)
}

/// Keys whose values name the user's entities, scripts or mode names.
const PRIVATE_KEYS: [&str; 10] = [
    "soc_entity",
    "price_entity",
    "mode_entity",
    "control_script",
    "mode_map",
    CONF_GRID_IMPORT,
    CONF_GRID_EXPORT,
    CONF_SOLAR_ENERGY,
    CONF_BATTERY_CHARGE,
    CONF_BATTERY_DISCHARGE,
];

/// Settings for the diagnostics download: entity ids, the script and mode
/// names redacted (lists keep their length), the solar planes reduced to a
/// count and total capacity.
pub fn redact_settings(cfg: &Cfg) -> Value {
    let mut out = Map::new();
    for (k, v) in cfg {
        let value = if k == CONF_PLANES {
            let planes = v.as_array().cloned().unwrap_or_default();
            let wp: f64 = planes
                .iter()
                .filter_map(|p| p.get("pdc0").and_then(Value::as_f64))
                .sum();
            json!({"count": planes.len(), "total_wp": wp, "form": fits_form(&planes),
                   "string_sensors": planes.iter().filter(|p| truthy(p.get("power_entity"))).count()})
        } else if PRIVATE_KEYS.contains(&k.as_str()) {
            match v {
                Value::Array(a) => Value::Array(vec![json!("**REDACTED**"); a.len()]),
                Value::Object(o) => o
                    .keys()
                    .map(|m| (m.clone(), json!("**REDACTED**")))
                    .collect::<Map<_, _>>()
                    .into(),
                Value::Null => Value::Null,
                Value::String(s) if s.is_empty() => json!(""),
                _ => json!("**REDACTED**"),
            }
        } else {
            v.clone()
        };
        out.insert(k.clone(), value);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_794_139_200; // 2026-11-08 12:00 UTC

    fn cfg() -> Value {
        json!({
            "grid_import": ["sensor.i"], "grid_export": ["sensor.e"], "solar_energy": ["sensor.s"],
            "mode_entity": "input_select.m", "mode_map": {"hold": "Grid", "charge": "Charging"},
            "soc_entity": "sensor.soc", "control_script": "script.x", "capacity_kwh": 10,
            "planes": [{"azimuth": 180, "tilt": 30, "pdc0": 3000, "ac_max": 3000, "power_entity": "sensor.pv"},
                       {"azimuth": 90, "tilt": 30, "pdc0": 1500, "ac_max": 3000}]
        })
    }

    fn plan() -> Value {
        let slots: Vec<Value> = (0..8)
            .map(|k| {
                json!({"start": T0 + 900 * k, "mode": "hold", "pv_off": false, "no_export": k % 2 == 1,
                            "pv_w": 100.0, "load_w": 300.0, "import_price": 0.2, "export_price": 0.05,
                            "price_known": true, "soc_pct": 50.0, "battery_w": 0.0, "grid_w": 200.0})
            })
            .collect();
        json!({"planned_at": T0, "slots": slots, "summary": {"terminal_value_per_kwh": 0.19, "mode_now": "hold"}})
    }

    fn request(now: i64) -> Value {
        let rows = |v: f64| -> Vec<Value> { (0..3).map(|h| json!([T0 - 3600 * (3 - h), v])).collect() };
        json!({
            "cfg": cfg(), "now": now as f64 + 0.4, "timezone": "Europe/Amsterdam", "plan": plan(),
            "soc_state": "61", "mode_state": "Grid", "active": true,
            "last_command": {"mode": "hold", "fallback": false}, "last_error": null,
            "stats": {"sensor.i": rows(0.5), "sensor.e": rows(0.1), "sensor.s": rows(1.0)},
            "wholesale": [[T0 - 3600, 0.1]],
            "price_drivers_past": [[T0 - 7200, 0.5, null], [T0 - 3600, 0.6, 0.2], ["bad"]],
            "temperature_history": [[T0 - 7200, 4.5], [T0 - 3600, 4.0], ["bad"]]
        })
    }

    #[test]
    fn request_from_home_assistant_data() {
        let r = record_request(&request(T0 + 1000)).unwrap();
        assert_eq!(r.now, T0 + 1000);
        assert_eq!(r.soc_pct, Some(61.0));
        assert!(r.active && r.followed);
        assert_eq!(r.user_mode.as_deref(), Some("hold"));
        let p = r.plan.unwrap();
        assert_eq!(
            (p.planned_at, p.terminal_value_per_kwh, p.slots.len()),
            (T0, 0.19, 8)
        );
        assert_eq!(
            p.slots[1].mode, "hold:no_export",
            "flags join back into the engine name"
        );
        assert_eq!(r.energy.grid_import.len(), 3);
        assert_eq!(r.energy.solar[0].1, 1.0);
        assert!(r.energy.battery_charge.is_empty());
        // Load = import + solar − export = 1.4 kWh per hour.
        assert!(r.load.iter().all(|(_, w)| (w - 1400.0).abs() < 1e-9));
        assert_eq!(r.wholesale, [(T0 - 3600, 0.1)]);
        assert_eq!(
            r.price_drivers_past,
            [(T0 - 7200, Some(0.5), None), (T0 - 3600, Some(0.6), Some(0.2))]
        );
        assert_eq!(r.temperature_history, [(T0 - 7200, 4.5), (T0 - 3600, 4.0)]);
        // Local midnight in Amsterdam (UTC+1 in November).
        assert_eq!(r.day_start, Some(T0 - 13 * 3600));
    }

    #[test]
    fn followed_and_user_mode_edge_cases() {
        let mut v = request(T0);
        v["last_command"]["fallback"] = json!(true);
        assert!(!record_request(&v).unwrap().followed);
        let mut v = request(T0);
        v["last_error"] = json!("boom");
        assert!(!record_request(&v).unwrap().followed);
        let mut v = request(T0);
        v["active"] = json!(false);
        assert!(!record_request(&v).unwrap().followed);
        let mut v = request(T0);
        v["mode_state"] = json!("Weird");
        assert_eq!(
            record_request(&v).unwrap().user_mode.as_deref(),
            Some(""),
            "unmapped disagrees"
        );
        v["mode_state"] = json!("unavailable");
        assert_eq!(record_request(&v).unwrap().user_mode, None);
        v["cfg"]["mode_entity"] = Value::Null;
        v["mode_state"] = json!("Grid");
        assert_eq!(
            record_request(&v).unwrap().user_mode,
            None,
            "no entity, no comparison"
        );
        v["plan"] = Value::Null;
        assert!(record_request(&v).unwrap().plan.is_none());
    }

    /// After failed planning runs the coordinator still holds the last plan that succeeded.
    /// Control follows it while it is fresh, and the slot record says so.
    #[test]
    fn an_earlier_plan_is_recorded_while_control_follows_it() {
        let stale_after = crate::control::STALE_AFTER_S as i64;
        let mut p = plan();
        p["slots"] = Value::Array(
            (0..stale_after / 900 + 4)
                .map(|k| {
                    json!({"start": T0 + 900 * k, "mode": "charge", "pv_off": false, "no_export": false,
                           "pv_w": 0.0, "load_w": 300.0, "import_price": 0.2, "export_price": 0.05,
                           "price_known": true})
                })
                .collect(),
        );
        let at = |now: i64| {
            let mut v = request(now);
            v["plan"] = p.clone();
            record_request(&v).unwrap()
        };
        // Two quarter hours after the plan was made: still the plan that control follows.
        let r = at(T0 + 1800 + 20);
        assert_eq!(r.plan.as_ref().map(|p| p.planned_at), Some(T0));
        let mut store = vulpes_core::Store::open_in_memory().unwrap();
        vulpes_engine::history::record(&mut store, &r).unwrap();
        let slot = &store.plan_slots(T0 + 1800, T0 + 2700).unwrap()[0];
        assert_eq!(slot.mode.as_deref(), Some("charge"));
        assert!(slot.followed);
        // Too old to follow: the safe command went out, and the slot has no plan.
        assert!(at(T0 + stale_after).plan.is_some());
        assert!(at(T0 + stale_after + 1).plan.is_none());
    }

    #[test]
    fn agreement_counts_slots_with_a_plan_and_a_known_state() {
        let rec = |mode: Option<&str>, user: Option<&str>| PlanSlotRecord {
            mode: mode.map(String::from),
            user_mode: user.map(String::from),
            ..Default::default()
        };
        let slots = [
            rec(Some("hold:no_export"), Some("hold")),
            rec(Some("charge"), Some("hold")),
            rec(Some("charge"), Some("")),
            rec(None, Some("hold")),
            rec(Some("hold"), None),
        ];
        assert_eq!(agreement(&slots), (3, 1));
        assert_eq!(agreement(&[]), (0, 0));
        let one: Vec<Option<bool>> = slots.iter().map(slot_agrees).collect();
        assert_eq!(one, [Some(true), Some(false), Some(false), None, None]);
        assert_eq!(agreement_pct(3, 1), Some(33.3));
        assert_eq!(agreement_pct(3, 2), Some(66.7));
        assert_eq!(agreement_pct(0, 0), None);
    }

    #[test]
    fn agreement_survives_reopening_the_file() {
        let dir = std::env::temp_dir().join(format!("vulpes-ha-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("e").join("vulpes.db");
        let path = path.to_str().unwrap();
        let first = record_ha(path, &request(T0 + 20)).unwrap();
        assert_eq!(
            first["agreement_today"],
            json!({"compared": 1, "agreed": 1, "pct": 100.0})
        );
        assert_eq!(first["agrees_now"], json!(true));
        let mut v = request(T0 + 920);
        v["mode_state"] = json!("Charging");
        let second = record_ha(path, &v).unwrap();
        assert_eq!(
            second["agreement_today"],
            json!({"compared": 2, "agreed": 1, "pct": 50.0})
        );
        assert_eq!(second["agrees_now"], json!(false));
        assert_eq!(second["newest_energy_ts"], json!(T0 - 3600));
        assert_eq!(second["energy_until"], json!(T0));
        let export = export_ha(path, &json!({"now": T0 + 1000})).unwrap();
        assert_eq!(export["plan_slots"].as_array().unwrap().len(), 2);
        // The fetched history comes back for the caches, each limited to its window.
        let cache = cache_ha(path, &json!({"now": T0 + 1000})).unwrap();
        assert_eq!(
            cache,
            json!({"wholesale": [[T0 - 3600, 0.1]],
                   "price_drivers_past": [[T0 - 7200, 0.5, null], [T0 - 3600, 0.6, 0.2]],
                   "temperature_history": [[T0 - 7200, 4.5], [T0 - 3600, 4.0]],
                   "full_charge": {"last_full": null, "failed_at": null}})
        );
        // The temperature window is shorter than the wholesale window.
        let days = crate::request::TEMPERATURE_HISTORY_DAYS + 1;
        let after = cache_ha(path, &json!({"now": T0 + days * 86_400})).unwrap();
        assert_eq!(after["temperature_history"], json!([]));
        assert_eq!(after["wholesale"], json!([[T0 - 3600, 0.1]]));
        let later = cache_ha(path, &json!({"now": T0 + 100 * 86_400})).unwrap();
        assert_eq!(
            later,
            json!({"wholesale": [], "price_drivers_past": [], "temperature_history": [],
                "full_charge": {"last_full": null, "failed_at": null}})
        );
        assert!(cache_ha(path, &json!({})).is_err());
        assert!(
            cache_ha("", &json!({"now": T0}))
                .unwrap_err()
                .to_string()
                .starts_with("history:")
        );
        assert!(
            record_ha("", &request(T0))
                .unwrap_err()
                .to_string()
                .starts_with("history:")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_from_settings() {
        let dir = std::env::temp_dir().join(format!("vulpes-ha-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("vulpes.db");
        let path = path.to_str().unwrap();
        let mut c = cfg();
        for (k, v) in [
            ("max_charge_w", 3000.0),
            ("max_discharge_w", 3000.0),
            ("min_soc", 10.0),
            ("max_soc", 100.0),
            ("max_import_w", 17250.0),
            ("max_export_w", 17250.0),
            ("charge_w", 3000.0),
            ("charge_eff", 0.95),
            ("discharge_eff", 0.95),
            ("wear_cost", 0.02),
            ("tariff_a", 1.21),
            ("tariff_b", 0.13),
            ("export_a", 1.0),
            ("export_b", 0.0),
        ] {
            c[k] = json!(v);
        }
        record_ha(
            path,
            &json!({"cfg": c, "now": T0, "timezone": "Europe/Amsterdam", "plan": plan()}),
        )
        .unwrap();
        let out = review_ha(
            path,
            &json!({"cfg": c, "now": T0 + 3600, "timezone": "Europe/Amsterdam"}),
        )
        .unwrap();
        assert_eq!(out["windows"]["days_7"]["days"], json!(0));
        let coverage = out["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["check"] == "coverage")
            .unwrap();
        assert!(
            coverage["detail"].as_str().unwrap().contains("battery"),
            "{coverage}"
        );
        c.as_object_mut().unwrap().remove("wear_cost");
        assert!(review_ha(path, &json!({"cfg": c, "now": T0, "timezone": "UTC"})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacted_settings_keep_numbers_and_shapes() {
        let r = redact_settings(cfg().as_object().unwrap());
        assert_eq!(r["grid_import"], json!(["**REDACTED**"]));
        assert_eq!(r["soc_entity"], "**REDACTED**");
        assert_eq!(
            r["mode_map"],
            json!({"hold": "**REDACTED**", "charge": "**REDACTED**"})
        );
        assert_eq!(r["capacity_kwh"], json!(10));
        assert_eq!(
            r["planes"],
            json!({"count": 2, "total_wp": 4500.0, "form": false, "string_sensors": 1})
        );
        assert!(!r.to_string().contains("sensor."), "{r}");
    }
}
