//! PyO3 bindings: the Python module `vulpes_ems._core`.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use vulpes_core::TimeGrid;

/// Start of the 15-minute slot containing `now` (Unix seconds).
#[pyfunction]
fn quarter_hour_floor(now: i64) -> PyResult<i64> {
    TimeGrid::aligned(now, TimeGrid::QUARTER_HOUR, 1)
        .map(|g| g.start)
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Plan from a JSON `PlanRequest`; returns a JSON `PlanResponse`.
/// Runs without the GIL (it may fetch weather). CPU time is tens of ms on a
/// desktop core and up to about a second on a Raspberry Pi 4-class board,
/// growing with battery size and the number of modes.
#[pyfunction]
fn plan(py: Python<'_>, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_engine::plan_json(&request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Calibrate solar planes from a JSON `CalibrateRequest`; returns a JSON
/// `CalibrateResponse`. Runs without the GIL (it fetches archived weather).
/// With string measurements the grid search takes seconds of CPU on a desktop
/// core and one to two minutes on a Raspberry Pi 4-class board.
#[pyfunction]
fn calibrate_solar(py: Python<'_>, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_engine::calibrate_json(&request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Run a Home Assistant adapter op (`vulpes_ha::OPS`) on a JSON request;
/// returns its JSON result. Pure and fast (microseconds), so it keeps the GIL.
#[pyfunction]
fn ha(op: &str, request_json: &str) -> PyResult<String> {
    vulpes_ha::call(op, request_json).map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Plan from Home Assistant inputs (settings, SOC state, price attributes,
/// energy statistics); returns the plan with Vulpes modes. Runs without the
/// GIL (it may fetch weather).
#[pyfunction]
fn plan_ha(py: Python<'_>, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_ha::plan_ha_json(&request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Calibrate the solar planes from Home Assistant statistics; returns the
/// result and the planes it is based on. Runs without the GIL (it fetches
/// archived weather).
#[pyfunction]
fn calibrate_ha(py: Python<'_>, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_ha::calibrate_ha_json(&request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Record a 15-minute tick in the history file at `db_path` (created with its
/// folder); returns agreement and data freshness. Runs without the GIL (disk I/O).
#[pyfunction]
fn record_ha(py: Python<'_>, db_path: String, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_ha::record_ha_json(&db_path, &request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// The price history kept in the file at `db_path` (wholesale prices and the
/// price drivers' history), to fill the cache at startup. Runs without the
/// GIL (disk I/O).
#[pyfunction]
fn history_cache(py: Python<'_>, db_path: String, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_ha::history_cache_json(&db_path, &request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Review the history file at `db_path` with the current settings: savings,
/// forecast quality and control. Runs without the GIL (disk I/O).
#[pyfunction]
fn review_ha(py: Python<'_>, db_path: String, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_ha::review_ha_json(&db_path, &request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// The recent history from the file at `db_path`, for the diagnostics download.
/// Runs without the GIL (disk I/O).
#[pyfunction]
fn export_history(py: Python<'_>, db_path: String, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_ha::export_history_json(&db_path, &request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Hourly NL day-ahead wholesale prices `(hour_start, EUR/kWh excl. VAT)` from
/// EnergyZero for an inclusive date range `YYYY-MM-DD`.
#[pyfunction]
fn energyzero_hourly(py: Python<'_>, start: String, end: String) -> PyResult<Vec<(i64, f64)>> {
    let parse = |s: &str| {
        s.parse::<chrono::NaiveDate>()
            .map_err(|e| PyValueError::new_err(format!("bad date '{s}': {e}")))
    };
    let (start, end) = (parse(&start)?, parse(&end)?);
    py.detach(|| vulpes_sources::energyzero::fetch_hourly(start, end))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Published NL day-ahead wholesale prices `(start, end, EUR/kWh excl. VAT)`
/// from EnergyZero around the market day `today` (`YYYY-MM-DD`, as
/// `vulpes_ems.ha("published_fetch", …)` returns it): tomorrow and today once
/// tomorrow is published, else today and yesterday; per 15 minutes when
/// `quarter`, else per hour. Runs without the GIL (network).
#[pyfunction]
fn energyzero_published(py: Python<'_>, today: String, quarter: bool) -> PyResult<Vec<(i64, i64, f64)>> {
    let today = today
        .parse::<chrono::NaiveDate>()
        .map_err(|e| PyValueError::new_err(format!("bad date '{today}': {e}")))?;
    py.detach(|| vulpes_sources::energyzero::fetch_published(today, quarter))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// The weather forecast for the plan from a JSON `WeatherRequest` (as
/// `vulpes_ems.ha("weather_fetch", …)` returns it); returns the JSON list of
/// weather slots that `plan_ha` and `plan` take as `weather`. Runs without
/// the GIL (one request to Open-Meteo).
#[pyfunction]
fn weather_forecast(py: Python<'_>, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_engine::weather_json(&request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// The hourly air temperature of past days from a JSON `TemperatureRequest` (as
/// `vulpes_ems.ha("temperature_fetch", …)` returns it); returns the JSON list of
/// `[hour, °C]` pairs that goes to `vulpes_ems.ha("temperature_merge", …)` and, merged,
/// to `plan_ha` as `temperature_history`. Runs without the GIL (one request to Open-Meteo).
#[pyfunction]
fn temperature_history(py: Python<'_>, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_engine::temperature_history_json(&request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Wind and solar at the price reference points from a JSON `DriversRequest`
/// (as `vulpes_ems.ha("price_drivers_fetch", …)` returns it); returns a JSON
/// `DriversResponse`. Runs without the GIL (it fetches weather, one request
/// per reference point and part).
#[pyfunction]
fn price_drivers(py: Python<'_>, request_json: String) -> PyResult<String> {
    py.detach(|| vulpes_engine::price_drivers::fetch_json(&request_json))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_function(wrap_pyfunction!(quarter_hour_floor, m)?)?;
    m.add_function(wrap_pyfunction!(plan, m)?)?;
    m.add_function(wrap_pyfunction!(calibrate_solar, m)?)?;
    m.add_function(wrap_pyfunction!(energyzero_hourly, m)?)?;
    m.add_function(wrap_pyfunction!(price_drivers, m)?)?;
    m.add_function(wrap_pyfunction!(weather_forecast, m)?)?;
    m.add_function(wrap_pyfunction!(temperature_history, m)?)?;
    m.add_function(wrap_pyfunction!(ha, m)?)?;
    m.add_function(wrap_pyfunction!(plan_ha, m)?)?;
    m.add_function(wrap_pyfunction!(calibrate_ha, m)?)?;
    m.add_function(wrap_pyfunction!(record_ha, m)?)?;
    m.add_function(wrap_pyfunction!(review_ha, m)?)?;
    m.add_function(wrap_pyfunction!(history_cache, m)?)?;
    m.add_function(wrap_pyfunction!(energyzero_published, m)?)?;
    m.add_function(wrap_pyfunction!(export_history, m)?)?;
    Ok(())
}
