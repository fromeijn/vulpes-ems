"""Tests for the Python bindings (`vulpes_ems`), run against the built module.

Build it first with `maturin develop -m crates/vulpes-py/Cargo.toml`; the tests
are skipped when the module is not installed. No network access is needed.
"""

from datetime import date
import json

import pytest

vulpes_ems = pytest.importorskip("vulpes_ems")

NOW = 1_781_000_000  # mid-June 2026, 10:13:20 UTC


def _request(**overrides):
    start = NOW - NOW % 900
    req = {
        "now": NOW,
        "horizon_h": 2,
        "location": {"lat": 52.0, "lon": 5.0},
        "timezone": "Europe/Amsterdam",
        "country": "nl",
        "battery": {
            "capacity_wh": 10000,
            "max_charge_w": 3000,
            "max_discharge_w": 3000,
            "charge_eff": 0.95,
            "discharge_eff": 0.95,
            "min_soc": 0.1,
            "max_soc": 1.0,
            "wear_cost_per_kwh": 0.02,
        },
        "grid": {"max_import_w": 17250, "max_export_w": 17250},
        "modes": [
            {"name": "charge", "behaviour": {"type": "grid_setpoint", "w": 3000}},
            {"name": "self_consume", "behaviour": {"type": "self_consume"}},
        ],
        "soc_wh": 5000,
        "planes": [{"azimuth": 180, "tilt": 35, "pdc0": 3000, "ac_max": 2800}],
        "load_history": [[start - h * 3600 - (start % 3600), 400.0] for h in range(1, 24 * 7)],
        "known_prices": [{"start": start - 3600, "end": start + 4 * 3600, "import": 0.25}],
        "tariff": {"a": 1.21, "b": 0.13},
        "export": {"a": 1.21, "b": 0.0},
        # Weather supplied by the caller, so nothing is fetched.
        "weather": [
            {"start": start + k * 900, "ghi": 500, "dni": 600, "dhi": 150, "temp_air": 15, "wind_speed": 2}
            for k in range(8)
        ],
    }
    req.update(overrides)
    return req


def test_version_matches_package():
    from importlib.metadata import version

    from packaging.version import Version

    # `__version__` is the Cargo version (`0.7.0-rc.1`), the package's the PEP 440 form
    # (`0.7.0rc1`): the same version, spelled differently for pre-releases.
    assert Version(vulpes_ems.__version__) == Version(version("vulpes-ems"))


def test_quarter_hour_floor():
    assert vulpes_ems.quarter_hour_floor(NOW) == NOW - NOW % 900
    assert vulpes_ems.quarter_hour_floor(900) == 900
    assert vulpes_ems.quarter_hour_floor(899) == 0


def test_plan_returns_a_response():
    resp = json.loads(vulpes_ems.plan(json.dumps(_request())))
    assert len(resp["slots"]) == 8
    assert resp["slots"][0]["start"] == NOW - NOW % 900
    assert resp["summary"]["mode_now"] in ("charge", "self_consume")
    assert all(s["price_known"] for s in resp["slots"])
    assert resp["version"] == vulpes_ems.__version__
    # Every price is published: nothing is forecast, so nothing is anchored.
    assert resp["price_forecast"]["method"] == "published"
    assert resp["price_forecast"]["anchor_offset"] is None
    # The hourly solar forecast for the Energy dashboard: [hour_start, Wh] pairs.
    assert resp["pv_hourly"]
    for start, wh in resp["pv_hourly"]:
        assert isinstance(start, int) and start % 3600 == 0
        assert wh >= 0


def test_plan_blocks_export_when_it_costs_money():
    start = NOW - NOW % 900
    modes = [
        {"name": "self_consume", "behaviour": {"type": "self_consume"}},
        {"name": "self_consume:no_export", "behaviour": {"type": "self_consume"}, "no_export": True},
    ]

    def plan(export):
        req = _request(
            modes=modes,
            soc_wh=10000,  # full: the solar surplus can only go to the grid
            # 0.05 import at a = 1.21, b = 0.13 means a negative wholesale price.
            known_prices=[{"start": start - 3600, "end": start + 4 * 3600, "import": 0.05}],
            export=export,
        )
        return json.loads(vulpes_ems.plan(json.dumps(req)))

    blocked = plan({"a": 1.0, "b": 0.0})
    assert all(s["mode"] == "self_consume:no_export" for s in blocked["slots"]), blocked["slots"]
    assert all(s["grid_w"] >= -1e-6 for s in blocked["slots"])
    # Export tariff equal to the import tariff (net metering): export pays 0.05.
    paid = plan({"a": 1.21, "b": 0.13})
    assert all(s["mode"] == "self_consume" for s in paid["slots"])


def test_plan_with_fixed_import_and_export_prices():
    fixed = _request(tariff={"a": 0, "b": 0.30}, export={"a": 0, "b": 0.07})
    plan = json.loads(vulpes_ems.plan(json.dumps(fixed)))
    assert {s["export_price"] for s in plan["slots"]} == {0.07}


def test_plan_ends_where_the_weather_ends():
    # The request has 8 quarter hours of weather and asks for 10: enough to plan on.
    req = _request(horizon_h=3)
    last = req["weather"][-1]
    req["weather"] += [{**last, "start": last["start"] + 900 * k} for k in (1, 2)]
    plan = json.loads(vulpes_ems.plan(json.dumps(req)))
    assert len(plan["slots"]) == 10
    assert any("weather reaches 10 of 12 slots" in w for w in plan["warnings"])
    # With 8 of 12 it is too little, and the error says so.
    with pytest.raises(ValueError, match="weather covers 8 of 12 slots"):
        vulpes_ems.plan(json.dumps(_request(horizon_h=3)))


@pytest.mark.parametrize(
    "payload",
    [
        "{",
        json.dumps({"now": 1}),
        json.dumps(_request(modes=[])),
        json.dumps(_request(timezone="Nowhere/City")),
        json.dumps(_request(horizon_h=0)),  # no slots: used to panic in the engine
        json.dumps(_request(horizon=24)),  # a misspelled key
        json.dumps(_request(tariff={"a": 0, "b": 0.13})),  # export a is not 0
        json.dumps(_request(export={"net_metering": True, "a": 1.0, "b": 0.0})),  # a key from before 0.4.0
        json.dumps(_request(weather=[])),
    ],
)
def test_plan_errors_raise_value_error(payload):
    with pytest.raises(ValueError):
        vulpes_ems.plan(payload)


def test_price_now_for_the_energy_dashboard():
    start = NOW - NOW % 900
    plan = {"slots": [
        {"start": start, "import_price": 0.31, "export_price": 0.12, "price_known": True},
        {"start": start + 900, "import_price": 0.25, "export_price": 0.10, "price_known": False},
    ]}
    assert ha("price_now", plan=plan, now=NOW) == {"import": 0.31, "export": 0.12}
    assert ha("price_now", plan=plan, now=start + 900) == {"import": None, "export": None}
    assert ha("price_now", plan=None, now=NOW) == {"import": None, "export": None}


def test_published_prices_fetch_plan():
    """Quarter-hour billing (the default) fetches; the date is checked before any request."""
    fetch = ha("published_fetch", cfg={"wholesale_source": "energyzero"}, now=NOW, fetched_at=None)
    assert fetch["fetch"] is True and fetch["quarter"] is True
    assert len(fetch["today"]) == 10
    hourly = {"wholesale_source": "energyzero", "billing_interval": "hour"}
    assert ha("published_fetch", cfg=hourly, now=NOW, fetched_at=None) == {"fetch": False}
    with pytest.raises(ValueError, match="bad date"):
        vulpes_ems.energyzero_published("21-11-2026", True)


def test_weather_forecast_checks_its_request_before_fetching():
    # Invalid requests fail without the network.
    with pytest.raises(ValueError, match="horizon_h"):
        vulpes_ems.weather_forecast(json.dumps({"location": {"lat": 52.0, "lon": 5.0}, "horizon_h": 0}))
    with pytest.raises(ValueError, match="invalid request"):
        vulpes_ems.weather_forecast(json.dumps({"location": {"lat": 52.0}}))
    with pytest.raises(ValueError):
        vulpes_ems.weather_forecast("not json")
    # Nothing cached: fetch, with a request the engine accepts, and nothing to fall back on.
    first = ha("weather_fetch", now=NOW, lat=52.0, lon=5.0, fetched_at=None, cached_for=None)
    assert first == {
        "fetch": True,
        "cache_usable": False,
        "request": {"location": {"lat": 52.0, "lon": 5.0}, "horizon_h": ha("constants")["horizon_hours"]},
    }
    # The request as Python keeps it counts as the cached one: the next quarter hours don't fetch.
    kept = json.loads(json.dumps(first["request"]))
    again = ha("weather_fetch", now=NOW + 900, lat=52.0, lon=5.0, fetched_at=NOW, cached_for=kept)
    assert (again["fetch"], again["cache_usable"]) == (False, True)
    hour_later = ha("weather_fetch", now=NOW + 3600, lat=52.0, lon=5.0, fetched_at=NOW, cached_for=kept)
    assert (hour_later["fetch"], hour_later["cache_usable"]) == (True, True)
    moved = ha("weather_fetch", now=NOW + 900, lat=48.0, lon=11.0, fetched_at=NOW, cached_for=kept)
    assert (moved["fetch"], moved["cache_usable"]) == (True, False)


def test_temperature_history_checks_its_request_before_fetching():
    # Invalid requests fail without the network.
    location = {"lat": 52.0, "lon": 5.0}
    with pytest.raises(ValueError, match="start 2026-11-03 is after end"):
        vulpes_ems.temperature_history(json.dumps({"location": location, "start": "2026-11-03", "end": "2026-11-01"}))
    with pytest.raises(ValueError, match="invalid request"):
        vulpes_ems.temperature_history(json.dumps({"location": location}))
    with pytest.raises(ValueError):
        vulpes_ems.temperature_history("not json")
    # Nothing cached: the load history's days and one more, up to today (NOW is 2026-06-09).
    days = ha("constants")["load_history_days"] + 1
    first = ha("temperature_fetch", now=NOW, lat=52.0, lon=5.0, fetched_at=None, tried_at=None,
               cached_from=None, cached_until=None, cached_for=None)
    assert first["fetch"] is True
    assert first["request"]["location"] == location
    start, end = (date.fromisoformat(first["request"][k]) for k in ("start", "end"))
    assert (end.isoformat(), (end - start).days) == ("2026-06-09", days)
    # What was fetched and merged is the cache: within the day nothing more is fetched.
    hour = NOW - NOW % 3600
    merged = ha("temperature_merge", now=NOW, cached=[[hour - 7200, 14.0]],
                fetched=[[hour - 7200, 15.0], [hour - 3600, 16.0], [hour, 17.0]])
    assert merged == [[hour - 7200, 15.0], [hour - 3600, 16.0]], "the running hour has not ended"
    kept = json.loads(json.dumps(first["request"]["location"]))
    cache = {"cached_from": merged[0][0] - days * 86400, "cached_until": merged[-1][0], "cached_for": kept}
    same_day = ha("temperature_fetch", now=NOW + 900, lat=52.0, lon=5.0, fetched_at=NOW, tried_at=NOW, **cache)
    assert same_day == {"fetch": False}
    next_day = ha("temperature_fetch", now=NOW + 86400, lat=52.0, lon=5.0, fetched_at=NOW, tried_at=NOW, **cache)
    assert next_day["request"] == {"location": location, "start": "2026-06-09", "end": "2026-06-10"}
    # A failed attempt waits an hour; another location starts over at once.
    failed = ha("temperature_fetch", now=NOW + 900, lat=52.0, lon=5.0, fetched_at=None, tried_at=NOW, **cache)
    assert failed == {"fetch": False}
    moved = ha("temperature_fetch", now=NOW + 7200, lat=48.0, lon=11.0, fetched_at=NOW, tried_at=NOW, **cache)
    assert moved["request"]["start"] == start.isoformat()


def test_price_drivers_without_a_request_fetches_nothing():
    # Nothing asked: no network, both parts null.
    assert json.loads(vulpes_ems.price_drivers("{}")) == {"past": None, "ahead": None}
    with pytest.raises(ValueError, match="ahead_days"):
        vulpes_ems.price_drivers(json.dumps({"ahead_days": 0}))
    with pytest.raises(ValueError, match="after end"):
        vulpes_ems.price_drivers(json.dumps({"past": {"start": "2026-11-03", "end": "2026-11-01"}}))
    with pytest.raises(ValueError):
        vulpes_ems.price_drivers("not json")
    # What the fetch op asks for is a valid request.
    fetch = ha(
        "price_drivers_fetch",
        cfg={"wholesale_source": "energyzero"},
        now=NOW,
        past_fetched_at=NOW,
        ahead_fetched_at=NOW,
    )
    assert fetch == {"fetch": False}


def test_energyzero_rejects_bad_dates_before_any_request():
    with pytest.raises(ValueError, match="bad date"):
        vulpes_ems.energyzero_hourly("2026-13-01", "2026-01-02")
    with pytest.raises(ValueError, match="bad date"):
        vulpes_ems.energyzero_hourly("2026-01-01", "tomorrow")


def test_calibrate_solar_with_supplied_weather():
    # Two days of flat weather and a total that matches nothing in particular:
    # too few clear hours, so the planes come back unchanged with a warning.
    start = NOW - NOW % 86_400
    weather = [
        {"start": start + k * 900, "ghi": 300, "dni": 200, "dhi": 150, "temp_air": 15, "wind_speed": 2}
        for k in range(2 * 96)
    ]
    planes = [{"azimuth": 90, "tilt": 30, "pdc0": 3000, "ac_max": 4000, "inverter": 0, "power_entity": "sensor.x"}]
    req = {
        "location": {"lat": 52.0, "lon": 5.0},
        "planes": planes,
        "total": [[start + h * 3600, 500.0] for h in range(48)],
        "weather": weather,
        "weather_day_ahead": weather,
    }
    resp = json.loads(vulpes_ems.calibrate_solar(json.dumps(req)))
    assert resp["version"] == vulpes_ems.__version__
    assert resp["planes"][0]["azimuth"] == 90 and resp["planes"][0]["inverter"] == 0
    assert "power_entity" not in resp["planes"][0]
    assert resp["fits"][0]["method"] == "unchanged"
    assert any("clear hours" in w for w in resp["warnings"])


@pytest.mark.parametrize(
    "payload",
    [
        "{",
        json.dumps({"location": {"lat": 52.0, "lon": 5.0}, "planes": []}),
        json.dumps({"location": {"lat": 52.0, "lon": 5.0}, "planes": [{"azimuth": 1, "tilt": 2, "pdc0": 3, "ac_max": 4}]}),
    ],
)
def test_calibrate_solar_errors_raise_value_error(payload):
    with pytest.raises(ValueError):
        vulpes_ems.calibrate_solar(payload)


# --- the Home Assistant adapter: vulpes_ems.ha, plan_ha, calibrate_ha -------------------


def ha(op, **request):
    return json.loads(vulpes_ems.ha(op, json.dumps(request)))


HA_CFG = {
    "soc_entity": "sensor.soc",
    "price_entity": "sensor.price",
    "grid_import": ["sensor.import"],
    "grid_export": ["sensor.export"],
    "capacity_kwh": 10.0,
    "max_charge_w": 3000,
    "max_discharge_w": 3000,
    "charge_eff": 0.95,
    "discharge_eff": 0.95,
    "min_soc": 11,
    "max_soc": 100,
    "wear_cost": 0.02,
    "max_import_w": 17250,
    "max_export_w": 17250,
    "tariff_a": 1.21,
    "tariff_b": 0.13,
    "export_a": 1.0,
    "export_b": 0.0,
    "charge_w": 3000,
    "planes": [{"azimuth": 180, "tilt": 35, "pdc0": 3000, "ac_max": 2800, "inverter": 0, "power_entity": "sensor.pv"}],
    "solar_energy": ["sensor.pv_energy"],
}


def test_every_ha_op_answers():
    """One call per op, so a routing or JSON mistake in the bindings shows up here."""
    plan = {"planned_at": NOW, "slots": [{"start": NOW - NOW % 900, "mode": "charge", "pv_off": False,
                                          "no_export": False, "grid_w": 2999.6, "battery_w": -1200.4}]}
    prices = [["today", [{"start": NOW, "price": 0.2}]]]
    stats = {"sensor.import": [[NOW - NOW % 3600, 0.5]], "sensor.export": [[NOW - NOW % 3600, 0.0]]}
    calls = {
        "constants": {},
        "error_keys": {},
        "settings": {"data": HA_CFG, "options": {}},
        "migrate": {"cfg": HA_CFG, "version": 3},
        "enabled_modes": {"cfg": HA_CFG},
        "mode_map": {"cfg": HA_CFG, "input": {"charge": "Charging"}},
        "check_battery": {"cfg": HA_CFG},
        "check_tariff": {"cfg": HA_CFG},
        "check_modes": {"cfg": HA_CFG, "mode_options": None},
        "check_sources": {"cfg": HA_CFG, "soc_state": "50", "price_attributes": prices, "stats": stats},
        "dashboard_defaults": {"prefs": None},
        "energy_ids": {"cfg": HA_CFG},
        "command": {"cfg": HA_CFG, "plan": plan, "now": NOW},
        "safe_command": {"cfg": HA_CFG, "now": NOW, "fallback": False},
        "control_state": {"active": True, "last": {"fallback": False}, "error": None},
        "price_now": {"plan": plan, "now": NOW},
        "script_result": {"cmd": {"mode": "hold"}, "error": None, "timed_out": False, "failures": 0, "now": NOW},
        "stats_start": {"now": NOW},
        "plane_from_array": {"array": {"direction": "s", "tilt": 35, "kwp": 3}, "inverter_w": 2800, "existing": None},
        "form_defaults": {"planes": HA_CFG["planes"]},
        "fits_form": {"planes": HA_CFG["planes"]},
        "engine_planes": {"planes": HA_CFG["planes"]},
        "parse_planes": {"text": json.dumps(HA_CFG["planes"])},
        "apply_proposal": {"planes": HA_CFG["planes"], "result": {"planes": HA_CFG["planes"]}},
        "summarize": {"planes": HA_CFG["planes"], "result": {"planes": HA_CFG["planes"]}},
        "calibration_view": {"cfg": HA_CFG, "stored": {}, "running": False, "error": False},
        "calibration_message": {"cfg": HA_CFG, "result": {"planes": HA_CFG["planes"]}},
        "calibration_inputs": {"cfg": HA_CFG},
        "wholesale_fetch": {"cfg": {"wholesale_source": "energyzero"}, "now": NOW, "fetched_at": None},
        "wholesale_merge": {"now": NOW, "cached": [[NOW - 3600, 0.1]], "fetched": [[NOW, 0.2]]},
        "weather_fetch": {"now": NOW, "lat": 52.0, "lon": 5.0, "fetched_at": None, "cached_for": None},
        "temperature_fetch": {"now": NOW, "lat": 52.0, "lon": 5.0, "fetched_at": None, "tried_at": None},
        "temperature_merge": {"now": NOW, "cached": [[NOW - 7200, 4.0]], "fetched": [[NOW - 3600, 5.0]]},
        "price_drivers_fetch": {
            "cfg": {"wholesale_source": "energyzero"},
            "now": NOW,
            "past_fetched_at": None,
            "ahead_fetched_at": None,
            "past_cached_from": None,
            "past_cached_until": None,
        },
        "price_drivers_merge": {"now": NOW, "cached": [[NOW - 3600, 0.5, None]], "fetched": [[NOW, 0.4, 0.2]]},
        "published_fetch": {
            "cfg": {"wholesale_source": "energyzero"},
            "now": NOW,
            "fetched_at": None,
            "cached_from": None,
            "cached_until": None,
        },
        "known_prices": {"price_attributes": prices, "price_unit": "EUR/kWh", "timezone": "UTC"},
        "load_series": {"cfg": HA_CFG, "stats": stats},
    }
    for op, request in calls.items():
        ha(op, **request)
    assert ha("constants")["config_version"] == 3
    assert ha("constants")["script_timeout_s"] == 60
    assert ha("constants")["update_cooldown_s"] == 30
    with pytest.raises(ValueError, match="unknown op"):
        vulpes_ems.ha("no_such_op", "{}")


def test_script_variables_are_an_api():
    """The exact variables and types the control script gets (docs/control.md)."""
    start = NOW - NOW % 900
    plan = {"planned_at": NOW, "slots": [{"start": start, "mode": "charge", "pv_off": False, "no_export": False,
                                          "grid_w": 2999.6, "battery_w": -1200.4}]}
    cmd = ha("command", cfg=HA_CFG, plan=plan, now=NOW)
    assert cmd == {
        "mode": "charge",
        "pv_off": False,
        "no_export": False,
        "power_control": "grid_setpoint",
        "power_w": 3000,
        "soc_min": 11.0,
        "soc_max": 100.0,
        "planned_grid_w": 3000,
        "planned_battery_w": -1200,
        "fallback": False,
        "until": "2026-06-09T10:15:00+00:00",
    }
    assert isinstance(cmd["power_w"], int) and isinstance(cmd["soc_min"], float)
    # A plan from before a failed run is followed while it is fresh; a stale one is not.
    earlier = {**plan, "planned_at": NOW - 900}
    assert ha("command", cfg=HA_CFG, plan=earlier, now=NOW) == cmd
    stale = {**plan, "planned_at": NOW - ha("constants")["stale_after_s"] - 1}
    for unusable in (stale, None):
        safe = ha("command", cfg=HA_CFG, plan=unusable, now=NOW)
        assert (safe["mode"], safe["fallback"], safe["planned_grid_w"]) == ("self_consume", True, None)


def test_plan_ha_offline():
    start = NOW - NOW % 900
    weather = [
        {"start": start + k * 900, "ghi": 500, "dni": 600, "dhi": 150, "temp_air": 15, "wind_speed": 2}
        for k in range(96 * 4)
    ]
    hour = NOW - NOW % 3600
    stats = {
        "sensor.import": [[hour - h * 3600, 0.4] for h in range(1, 24 * 7)],
        "sensor.export": [[hour - h * 3600, 0.0] for h in range(1, 24 * 7)],
    }
    request = {
        "cfg": {**HA_CFG, "pv_curtail": True, "solar_energy": []},
        "now": NOW + 0.5,
        "lat": 52.0,
        "lon": 5.0,
        "timezone": "Europe/Amsterdam",
        "country": "NL",
        "soc_state": "55",
        "price_attributes": [["today", [{"start": hour + h * 3600, "price": 0.25} for h in range(24)]]],
        "price_unit": "EUR/kWh",
        "stats": stats,
        "wholesale": [],
        "price_drivers": {"past": None, "ahead": None},
        "weather": weather,
        # A mild week: the load shows no heating or cooling to correct for.
        "temperature_history": [[hour - h * 3600, 15.0] for h in range(1, 24 * 7)],
    }
    plan = json.loads(vulpes_ems.plan_ha(json.dumps(request)))
    assert plan["planned_at"] == NOW
    assert plan["load_temperature"] == {"heating_w_per_degree": 0.0, "cooling_w_per_degree": 0.0, "slots": 0}
    assert plan["inputs"] == {
        "load_hours": 24 * 7 - 1,
        "known_price_slots": 24,
        "published_price_slots": 0,
        "wholesale_hours": 0,
        "price_driver_hours": 0,
        "temperature_hours": 24 * 7 - 1,
        # No wholesale prices to compare the price sensor with.
        "tariff_fit": None,
    }
    # No wholesale history: the hours after the published ones take the mean known price.
    assert plan["price_forecast"]["method"] == "mean_known"
    assert all(":" not in s["mode"] and isinstance(s["pv_off"], bool) for s in plan["slots"])
    for key in ("pv_kwh_today", "pv_kwh_today_remaining", "pv_kwh_tomorrow", "pv_kwh_day_after"):
        assert key in plan["summary"], key
    # Regular full charges: planned when the history says when the last one was.
    assert plan["full_charge"] is None
    full = {**request, "cfg": {**request["cfg"], "full_charge_days": 7}, "full_charge": {"last_full": None, "failed_at": None}}
    full = json.loads(vulpes_ems.plan_ha(json.dumps(full)))["full_charge"]
    assert full["due"] == NOW and full["planned_end"] > NOW
    with pytest.raises(ValueError, match="battery SOC from sensor.soc is unavailable"):
        vulpes_ems.plan_ha(json.dumps({**request, "soc_state": "unavailable"}))
    with pytest.raises(ValueError, match="planning failed"):
        vulpes_ems.plan_ha(json.dumps({**request, "stats": {}}))


def test_calibrate_ha_offline():
    start = NOW - NOW % 86_400
    weather = [
        {"start": start + k * 900, "ghi": 300, "dni": 200, "dhi": 150, "temp_air": 15, "wind_speed": 2}
        for k in range(2 * 96)
    ]
    request = {
        "cfg": HA_CFG,
        "lat": 52.0,
        "lon": 5.0,
        "strings": {"sensor.pv": []},
        "total": {"sensor.pv_energy": [[start + h * 3600, 0.5] for h in range(48)]},
        "weather": weather,
        "weather_day_ahead": weather,
    }
    out = json.loads(vulpes_ems.calibrate_ha(json.dumps(request)))
    assert out["based_on"] == [{k: v for k, v in HA_CFG["planes"][0].items() if k != "power_entity"}]
    assert out["result"]["warnings"][0].startswith("no hourly statistics for sensor.pv")
    with pytest.raises(ValueError, match="no solar arrays configured"):
        vulpes_ems.calibrate_ha(json.dumps({**request, "cfg": {}}))


def test_record_and_export_history(tmp_path):
    db = str(tmp_path / "entry" / "vulpes.db")
    start = NOW - NOW % 900
    plan = {
        "planned_at": NOW,
        "summary": {"terminal_value_per_kwh": 0.2, "mode_now": "hold"},
        "slots": [
            {"start": start + 900 * k, "mode": "hold", "pv_off": False, "no_export": False, "pv_w": 100.0,
             "load_w": 300.0, "import_price": 0.2, "export_price": 0.05, "price_known": True}
            for k in range(8)
        ],
    }
    hour = NOW - NOW % 3600
    request = {
        "cfg": {**HA_CFG, "mode_entity": "input_select.m", "mode_map": {"hold": "Grid"}},
        "now": NOW + 0.5,
        "timezone": "Europe/Amsterdam",
        "plan": plan,
        "soc_state": "60",
        "mode_state": "Grid",
        "active": True,
        "last_command": {"fallback": False},
        "last_error": None,
        "stats": {"sensor.import": [[hour - 3600, 0.5]], "sensor.export": [[hour - 3600, 0.0]],
                  "sensor.pv_energy": [[hour - 3600, 1.0]]},
        "wholesale": [[hour - 3600, 0.1]],
        "price_drivers_past": [[hour - 7200, 0.5, None], [hour - 3600, 0.6, 0.2]],
        "temperature_history": [[hour - 7200, 14.5], [hour - 3600, 15.0]],
    }
    out = json.loads(vulpes_ems.record_ha(db, json.dumps(request)))
    assert out["agreement_today"] == {"compared": 1, "agreed": 1, "pct": 100.0}
    assert out["agrees_now"] is True
    assert out["newest_energy_ts"] == hour - 3600
    assert out["energy_until"] == hour
    history = json.loads(vulpes_ems.export_history(db, json.dumps({"now": NOW})))
    assert history["plan_slots"][0]["mode"] == "hold" and history["plan_slots"][0]["followed"] is True
    assert history["samples"]["soc"] == [[start, 60.0]]
    assert history["forecasts"]["pv_w"]
    cache = json.loads(vulpes_ems.history_cache(db, json.dumps({"now": NOW})))
    assert cache == {
        "wholesale": [[hour - 3600, 0.1]],
        "price_drivers_past": [[hour - 7200, 0.5, None], [hour - 3600, 0.6, 0.2]],
        "temperature_history": [[hour - 7200, 14.5], [hour - 3600, 15.0]],
        "full_charge": {"last_full": None, "failed_at": None},
    }
    empty = json.loads(vulpes_ems.history_cache(str(tmp_path / "new" / "vulpes.db"), json.dumps({"now": NOW})))
    assert empty == {
        "wholesale": [],
        "price_drivers_past": [],
        "temperature_history": [],
        "full_charge": {"last_full": None, "failed_at": None},
    }
    with pytest.raises(ValueError, match="history"):
        vulpes_ems.history_cache("", json.dumps({"now": NOW}))
    redacted = ha("redact_settings", cfg=request["cfg"])
    assert "sensor." not in json.dumps(redacted)
    with pytest.raises(ValueError, match="history"):
        vulpes_ems.record_ha("", json.dumps(request))


def test_review_history(tmp_path):
    db = str(tmp_path / "vulpes.db")
    cfg = {**HA_CFG, "wholesale_source": "none"}
    vulpes_ems.record_ha(db, json.dumps({"cfg": cfg, "now": NOW, "timezone": "Europe/Amsterdam"}))
    out = json.loads(vulpes_ems.review_ha(db, json.dumps({"cfg": cfg, "now": NOW, "timezone": "Europe/Amsterdam"})))
    assert set(out["windows"]) == {"yesterday", "days_7", "days_30"}
    assert out["windows"]["days_7"]["saved_actual"] is None, "not enough days yet"
    assert out["totals"] == {"since": None, "saved_actual": None, "saved_plan": None}
    assert {c["check"] for c in out["checks"]} >= {"load_forecast", "solar_forecast", "soc_tracking", "coverage"}
    with pytest.raises(ValueError, match="missing setting"):
        vulpes_ems.review_ha(db, json.dumps({"cfg": {}, "now": NOW}))


def test_script_result_and_stats_start():
    """What the coordinator keeps after a script run, and where the statistics start."""
    out = ha("script_result", cmd={"mode": "hold"}, error="boom", timed_out=False, failures=2, now=NOW)
    assert out["last_command"]["mode"] == "hold"
    assert out["last_command"]["sent"].endswith("+00:00")
    assert (out["last_error"], out["script_failures"]) == ("boom", 3)
    ok = ha("script_result", cmd={"mode": "hold"}, error=None, timed_out=False, failures=3, now=NOW)
    assert (ok["last_error"], ok["script_failures"]) == (None, 0)
    start = ha("stats_start", now=NOW)
    assert start % 3600 == 0 and NOW - start >= ha("constants")["load_history_days"] * 86400


def test_health_op():
    out = ha("health", cfg={"wholesale_source": "none"}, now=NOW, timezone="UTC", refresh_ok=True,
             last_success=NOW, soc_state="50", newest_energy_ts=NOW - 7200, weather_fetched_at=NOW - 900,
             price_attributes=[["today", [{"start": NOW - 3600, "price": 0.2}, {"start": NOW, "price": 0.2}]]])
    assert out["status"] == "ok", out
    assert out["problems"] == []
    assert {"check": "tariff", "state": "ok", "detail": ""} in out["checks"]
    assert {"check": "weather", "state": "ok", "detail": ""} in out["checks"]
    assert ha("issue_ids") == ["soc_unavailable", "no_plan", "energy_stopped", "script_failing"]
