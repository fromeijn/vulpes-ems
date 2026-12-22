use serde::{Deserialize, Serialize};
use vulpes_core::{BatteryParams, GridLimits, ModeDef};
use vulpes_price::LinearTariff;
use vulpes_solar::PlaneParams;

fn default_step() -> i64 {
    900
}
fn default_horizon() -> u32 {
    84
}
fn default_models() -> Vec<String> {
    vec!["knmi_harmonie_arome_netherlands".into(), "icon_d2".into()]
}
fn default_tail_model() -> Option<String> {
    Some("ecmwf_ifs025".into())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub lat: f64,
    pub lon: f64,
}

/// Export pricing: `a · wholesale + b`. Equal to the import tariff's `a` and
/// `b` when export is paid at the import price (net metering).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportTariff {
    pub a: f64,
    pub b: f64,
}

impl ExportTariff {
    /// The export price that goes with an all-in `import` price: the wholesale
    /// price behind it through this tariff. `None` when `tariff.a` is 0 and
    /// this tariff follows the wholesale price, which can't be recovered then.
    pub fn from_import(&self, import: f64, tariff: &LinearTariff) -> Option<f64> {
        if self.a == 0.0 {
            // Fixed export price; `tariff.a` may be 0 here, so don't divide by it.
            return Some(self.b);
        }
        if tariff.a == 0.0 {
            return None;
        }
        let wholesale = (import - tariff.b) / tariff.a;
        Some(self.a * wholesale + self.b)
    }
}

/// A published all-in price for `[start, end)`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownPrice {
    pub start: i64,
    pub end: i64,
    pub import: f64,
}

/// A published wholesale price (currency/kWh, before the tariff) for
/// `[start, end)`: per 15 minutes or per hour, as the contract bills.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedPrice {
    pub start: i64,
    pub end: i64,
    pub wholesale: f64,
}

/// Weather for one slot (start time), when supplied by the caller instead of fetched.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeatherSlot {
    pub start: i64,
    pub ghi: f64,
    pub dni: f64,
    pub dhi: f64,
    pub temp_air: f64,
    pub wind_speed: f64,
}

/// What [`crate::weather`] fetches: the forecast a plan at `location` over
/// `horizon_h` needs. The models default to the plan's, so a plan made with
/// the result is the plan that would have fetched it itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeatherRequest {
    pub location: Location,
    #[serde(default = "default_horizon")]
    pub horizon_h: u32,
    #[serde(default = "default_models")]
    pub weather_models: Vec<String>,
    #[serde(default = "default_tail_model")]
    pub weather_tail_model: Option<String>,
}

/// What [`crate::temperature_history`] fetches: the hourly air temperature at `location`
/// over the UTC days `start` to `end` (both included), for
/// [`PlanRequest::temperature_history`]. The models default to the plan's, so the
/// history and the forecast it is compared with come from the same models.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemperatureRequest {
    pub location: Location,
    pub start: chrono::NaiveDate,
    pub end: chrono::NaiveDate,
    #[serde(default = "default_models")]
    pub weather_models: Vec<String>,
    #[serde(default = "default_tail_model")]
    pub weather_tail_model: Option<String>,
}

/// A full charge to fit into the plan, so that the BMS can finish absorption and
/// correct its state of charge: an hour at the maximum SOC in a mode that keeps
/// charging. It counts from `from` on; from `due` on the plan prefers it more
/// and more (see [`vulpes_opt::FullCharge`]). Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FullChargeRequest {
    pub from: i64,
    pub due: i64,
}

/// The full charge asked for, and when the plan has it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FullChargePlan {
    pub from: i64,
    pub due: i64,
    /// End of the slot in which it is complete; `null` when it is not due within
    /// the plan, or the plan has no room for it.
    pub planned_end: Option<i64>,
}

/// Unknown keys are rejected here and in `location`, `export`, `known_prices`,
/// `published_wholesale` and `weather`, so that a misspelled optional key, or a key from another
/// version like the former `export.net_metering`, cannot silently change the
/// plan. `battery`, `grid`, `modes`, `planes` and `tariff` are types shared
/// with the CLI's files and still accept extra keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanRequest {
    /// Unix seconds; planning starts at the slot containing `now`.
    pub now: i64,
    #[serde(default = "default_step")]
    pub step_s: i64,
    #[serde(default = "default_horizon")]
    pub horizon_h: u32,
    pub location: Location,
    /// IANA time zone, e.g. `Europe/Amsterdam`.
    pub timezone: String,
    /// Public-holiday calendar: `nl` or `none`.
    #[serde(default)]
    pub country: String,
    pub battery: BatteryParams,
    pub grid: GridLimits,
    pub modes: Vec<ModeDef>,
    pub soc_wh: f64,
    pub planes: Vec<PlaneParams>,
    #[serde(default = "default_models")]
    pub weather_models: Vec<String>,
    /// Longer-range weather model for the slots `weather_models` don't reach;
    /// `null` for none.
    #[serde(default = "default_tail_model")]
    pub weather_tail_model: Option<String>,
    /// Hourly house load history `(hour_start, W)`, excluding the battery.
    #[serde(default)]
    pub load_history: Vec<(i64, f64)>,
    /// Hourly air temperature at the house `(hour_start, °C)` over the days of
    /// `load_history`, as [`crate::temperature_history`] returns it. With it the load
    /// forecast is corrected for hours that will be colder or warmer than the days the
    /// profile is built from; without it the plain profile is used.
    #[serde(default)]
    pub temperature_history: Vec<(i64, f64)>,
    #[serde(default)]
    pub known_prices: Vec<KnownPrice>,
    /// Published wholesale prices for the slots `known_prices` doesn't cover:
    /// they go through the tariff like a forecast, but count as known.
    #[serde(default)]
    pub published_wholesale: Vec<PublishedPrice>,
    pub tariff: LinearTariff,
    pub export: ExportTariff,
    /// Hourly wholesale history `(hour_start, EUR/kWh)` for forecasting unpublished prices.
    #[serde(default)]
    pub wholesale_history: Vec<(i64, f64)>,
    /// Wind and solar at the price reference points, for correcting the
    /// wholesale forecast (`price_drivers::fetch`). Without it, or when the
    /// correction did worse than the plain profile lately, the profile is used.
    #[serde(default)]
    pub price_drivers: Option<PriceDrivers>,
    /// The weather forecast per slot start, as [`crate::weather`] returns it: a host
    /// that plans often fetches it once and passes it to each plan. Without it the
    /// plan fetches the forecast from Open-Meteo itself.
    #[serde(default)]
    pub weather: Option<Vec<WeatherSlot>>,
    /// A full charge to fit into the plan; without it the battery is only filled when it pays.
    #[serde(default)]
    pub full_charge: Option<FullChargeRequest>,
}

/// Hourly `(hour_start, wind index, solar index)` rows at the price reference points.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceDrivers {
    /// Day-ahead forecasts of past hours: what the correction learns from.
    #[serde(default)]
    pub past: Vec<vulpes_price::wholesale::DriverRow>,
    /// The latest forecast of the hours to come.
    #[serde(default)]
    pub ahead: Vec<vulpes_price::wholesale::DriverRow>,
}

/// How the unpublished wholesale prices were forecast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceMethod {
    /// Every price in the plan was published.
    Published,
    /// The similar-day profile.
    Profile,
    /// The profile corrected by the wind/solar regression.
    Regression,
    /// No wholesale history: the mean of the published prices.
    MeanKnown,
}

/// The wholesale forecast behind the plan's unpublished prices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriceForecast {
    pub method: PriceMethod,
    /// Slots whose price was forecast.
    pub slots: usize,
    /// Slots priced from `published_wholesale` through the tariff, because
    /// `known_prices` had no price for them.
    #[serde(default)]
    pub published_slots: usize,
    /// The recent check of regression against profile (mean absolute error
    /// per hour, currency/kWh before the tariff); `null` without drivers or
    /// with too little history.
    pub check_days: Option<usize>,
    pub profile_mae: Option<f64>,
    pub regression_mae: Option<f64>,
    /// What the anchor to the latest wholesale prices adds to the first
    /// forecast hour (currency/kWh before the tariff), fading out over the
    /// hours after it; `null` when no slot was forecast from the wholesale
    /// history, or its latest hour has no forecast to compare with.
    #[serde(default)]
    pub anchor_offset: Option<f64>,
}

/// The temperature correction of the load forecast: what an hour that is a degree
/// colder or warmer than its reference days adds to the profile.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoadTemperature {
    /// W per °C below the heating base (12 °C); 0 when the load showed no heating
    /// lately, or there was too little to learn from.
    pub heating_w_per_degree: f64,
    /// W per °C above the cooling base (18 °C); 0 likewise.
    pub cooling_w_per_degree: f64,
    /// Slots whose load was corrected.
    pub slots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SlotPlan {
    pub start: i64,
    pub mode: String,
    pub soc_pct: f64,
    pub battery_w: f64,
    pub grid_w: f64,
    pub pv_w: f64,
    pub load_w: f64,
    pub import_price: f64,
    pub export_price: f64,
    pub price_known: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanSummary {
    pub mode_now: String,
    /// Expected cost over the horizon (excluding the terminal credit).
    pub cost: f64,
    pub pv_kwh_24h: f64,
    /// Solar forecast per local day (kWh, before curtailment): the whole of
    /// today, today from the current slot on, tomorrow and the day after.
    /// `null` when the weather does not cover the daylight of that day.
    pub pv_kwh_today: Option<f64>,
    pub pv_kwh_today_remaining: Option<f64>,
    pub pv_kwh_tomorrow: Option<f64>,
    pub pv_kwh_day_after: Option<f64>,
    pub load_kwh_24h: f64,
    pub terminal_value_per_kwh: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanResponse {
    pub version: String,
    pub summary: PlanSummary,
    pub slots: Vec<SlotPlan>,
    /// Solar forecast per hour `(hour_start, Wh)`, before curtailment: from
    /// local midnight of today, including the hours that have passed, to the
    /// end of the plan. An hour with daylight but no weather is left out.
    #[serde(default)]
    pub pv_hourly: Vec<(i64, f64)>,
    /// How unpublished prices were forecast; `null` from older engines.
    #[serde(default)]
    pub price_forecast: Option<PriceForecast>,
    /// The temperature correction of the load forecast; `null` when the request had no
    /// `temperature_history`.
    #[serde(default)]
    pub load_temperature: Option<LoadTemperature>,
    /// The full charge of the request; `null` when it asked for none.
    #[serde(default)]
    pub full_charge: Option<FullChargePlan>,
    pub warnings: Vec<String>,
}

pub use vulpes_solar::calibrate::Score;

/// Calibrate the PV planes from measured history (see `docs/solar.md`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrateRequest {
    pub location: Location,
    /// Current planes: the starting point, and the baseline the proposal is scored against.
    pub planes: Vec<PlaneParams>,
    /// Per plane, in the same order: hourly mean DC power `(hour_start, W)` of
    /// the string that feeds only that plane. An empty list = not measured.
    #[serde(default)]
    pub strings: Vec<Vec<(i64, f64)>>,
    /// Hourly mean AC power `(hour_start, W)` of the whole PV system.
    #[serde(default)]
    pub total: Vec<(i64, f64)>,
    #[serde(default = "default_models")]
    pub weather_models: Vec<String>,
    /// Short-lead weather for fitting (tests, offline use); otherwise fetched
    /// from the Open-Meteo historical-forecast API.
    #[serde(default)]
    pub weather: Option<Vec<WeatherSlot>>,
    /// Day-ahead weather for scoring; otherwise fetched from the Open-Meteo
    /// previous-runs API (`_previous_day1`).
    #[serde(default)]
    pub weather_day_ahead: Option<Vec<WeatherSlot>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FitMethod {
    /// Orientation and capacity fitted to the plane's own string power.
    String,
    /// Capacity scaled to match the system total; orientation as entered.
    TotalScale,
    /// Not enough data: kept as entered.
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlaneFit {
    pub method: FitMethod,
    /// Clear hours the fit used.
    pub hours: usize,
    /// Fit error on those hours (W).
    pub rmse_w: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrateResponse {
    pub version: String,
    /// Proposed planes, same order as the request.
    pub planes: Vec<PlaneParams>,
    pub fits: Vec<PlaneFit>,
    /// Hourly forecast error of the current and the proposed planes, with
    /// day-ahead weather. `None` without a measurement to score against.
    pub score_current: Option<Score>,
    pub score_proposed: Option<Score>,
    /// Whether the scores are on held-out weeks (fit on even ISO weeks, scored
    /// on odd ones). False when there was too little data to split.
    pub held_out: bool,
    /// Measured data range used, `[from, to)` in Unix seconds.
    pub from: i64,
    pub to: i64,
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_price_from_the_import_price() {
        let tariff = LinearTariff { a: 1.21, b: 0.13 };
        let wholesale = 0.10;
        let import = tariff.price(wholesale);
        let fixed = ExportTariff { a: 0.0, b: 0.07 };
        assert_eq!(fixed.from_import(import, &tariff), Some(0.07));
        let market = ExportTariff { a: 1.0, b: -0.02 };
        let e = market.from_import(import, &tariff).unwrap();
        assert!((e - 0.08).abs() < 1e-12, "{e}");
        // Net metering: export a/b equal import a/b pays the import price.
        let net = ExportTariff {
            a: tariff.a,
            b: tariff.b,
        };
        assert!((net.from_import(import, &tariff).unwrap() - import).abs() < 1e-12);
        // A fixed import price hides the wholesale price.
        let flat = LinearTariff { a: 0.0, b: 0.25 };
        assert_eq!(market.from_import(0.25, &flat), None);
        assert_eq!(fixed.from_import(0.25, &flat), Some(0.07));
    }
}
