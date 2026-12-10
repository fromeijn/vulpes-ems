# Load forecasting

## Target

House load excludes the battery:

`load = grid_import − grid_export + pv − battery_net_in`

The terms are energy per step. With hourly data, mean power in W equals energy in Wh.

`vulpes-cli build-load` builds this series:
- Grid series are given in priority order, for example a smart-meter reading first and the supplier's data second. That lets a history switch sources seamlessly.
- When the battery energy counters are missing, a battery power series fills in, with a configurable sign.
- Small negative values from sensor timing jitter are clipped to 0.

The Home Assistant integration builds the same series from hourly statistics. Two kinds of hours are left out, because a single one would distort the profile's mean for weeks:
- an hour where an energy counter went down (a meter reset or a corrected statistic);
- an hour with a load above what the grid connection, the battery and the solar panels can deliver together. The plan then carries a warning.

## Baseline: similar-day profile

Households follow the local clock and calendar, so everything works in local time, including DST.

**Day types** come from the local date: workday, Saturday, and Sunday. Public holidays count as Sunday. Dutch holidays are built in; Easter-based holidays use the computus.

**The forecast for a local hour** is a recency-weighted average of the same local hour on recent days of the same type:
- look back 56 days;
- weights halve every 21 days;
- fall back to all day types when fewer than 2 similar days exist;
- optionally blend in the same window last year.

The default is the weighted **mean**. A weighted median has a lower hourly MAE, but it ignores consumption spikes and so systematically under-forecasts energy. That matters for battery planning.

## Temperature-anomaly correction

A profile already reflects the recent temperature regime. It cannot anticipate a change, such as a cold spell or a heatwave starting tomorrow.

The correction regresses the profile's past errors on how the target hour's cooling and heating demand differs from the reference days the profile used:

- cooling degree-hours: `max(0, T − 18 °C)`
- heating degree-hours: `max(0, 12 °C − T)`

The fit is a non-negative ridge least squares: one slope for heating and one for cooling, in W per °C. More heating or cooling demand never lowers the load, and with few or small anomalies the slopes stay near zero. A house whose load does not follow the temperature gets slopes of zero and keeps its plain profile.

No appliance metering is needed. Temperature-driven loads such as heat pumps and air conditioners are captured through their effect on total load.

### In the planner

Each plan fits the correction on the last 28 days:

1. For each of those hours, the profile's forecast from the days before it is compared with the measured load: the error.
2. The hour's temperature is compared with the temperature on the reference days of that forecast: the anomaly, in degree-hours.
3. The slopes are fitted on these pairs, once there are 7 days of them. In the first days of a load history the profile itself still moves, and a slope fitted on its errors comes out too steep.

The forecast for a coming hour is then the profile plus the slopes times that hour's anomaly: the forecast temperature against the temperature on the hour's reference days. It never goes below zero.

The plan's `load_temperature` holds the two slopes and the number of slots that were corrected.

**The temperatures** are hourly means of the weather models the plan itself uses, so the past and the forecast are comparable:

- for past hours, Open-Meteo's archived short-range forecasts at the house, over the days of the load history and one more;
- for the hours from yesterday on, the plan's own weather forecast, which is fetched every hour.

The integration fetches the past once a day, only from the last known day on, and keeps it in the history file (`weather.temperature`), so a restart only fetches the missing days. A new install fetches the whole window once. A fetch that failed is tried again after an hour; meanwhile the plans run on what is there.

**Without temperatures** the plan uses the plain profile: when the request has no `temperature_history` at all, and for single hours that lack a temperature for themselves or for one of their reference days. The second case gives a plan warning, because it means the history has a gap.

## Evaluation

## Evaluation

`vulpes-cli eval-load` issues the forecast for each local day at the last 12:00 UTC before that day starts, around the time the day-ahead prices come out: 11 hours ahead in the Netherlands, 10 in summer. Only data available at that moment is used, including the data used to fit the correction.

Baselines:
- the last known day at the same hour (roughly what "naive" forecasters do day-ahead);
- the same hour last week.

The temperature correction is scored twice: fitted on every day before the forecast, and fitted on the last 28 days only, as the planner does. For the target day it uses the day-ahead temperature forecast.

It also scores ways to follow a change in level faster than the profile's half-life allows, which the planner does not use:
- a shorter half-life;
- a **level factor**: the measured load of the last days divided by what the profile said for those same hours, applied to the forecast. It can be damped, or held back until the level is clearly off, so a steady house is left alone.

`--weeks even|odd` scores only the days in those ISO weeks: choose on one half, check on the other. `vulpes-cli replay` runs the optimizer with the level factor and with the temperature correction, and prints what each saves per year against the plain profile. The replay fits the correction as the planner does: on the last 28 days, with the 60 days of load history a planner gets. A better score here is worth little when that figure can't be told from zero.

How much the profile gains over these baselines differs from house to house: it depends on how regular the household is and on how much of the load follows the temperature. `vulpes-cli eval-load` scores the profile and both baselines on your own data.

## Planned

- **AC heating submodel:** heating source chosen on temperature and the electricity/gas price ratio. This waits for enough heating-season data.
- **ML residual layer:** parked. The oracle replay (see [optimizer.md](optimizer.md#replay)) shows what a perfect load forecast would save, which is the most a residual model can gain. Run it for the house in question before picking this up.
- **15-minute resolution:** from recorded live data.
