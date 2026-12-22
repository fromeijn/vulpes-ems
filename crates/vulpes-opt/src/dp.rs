//! Dynamic programming over (slot × discretised state of charge × mode).
//!
//! Backward induction with linear interpolation of the value function between
//! SOC grid points. Costs: import − export revenue + battery wear; the energy
//! left at the end is credited at `terminal_value_per_kwh` (see
//! [`terminal_value`]), so there is no fixed end-SOC target.

use crate::physics::step;
use vulpes_core::{BatteryParams, Behaviour, GridLimits, ModeDef};

/// Forecasts and prices for one slot. Prices in currency/kWh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlotInput {
    pub load_w: f64,
    pub pv_w: f64,
    pub import_price: f64,
    pub export_price: f64,
    /// Minimum SOC (Wh) at the end of this slot (reserve), if any.
    pub min_soc_wh: Option<f64>,
}

impl SlotInput {
    /// Cost of an outcome in this slot (see [`slot_cost`]).
    fn cost(&self, o: &crate::SlotOutcome, dt_h: f64, wear: f64) -> f64 {
        slot_cost(
            o.grid_w,
            o.battery_w,
            self.import_price,
            self.export_price,
            dt_h,
            wear,
        )
    }
}

#[derive(Debug, Clone)]
pub struct Problem<'a> {
    pub slots: &'a [SlotInput],
    pub dt_h: f64,
    pub modes: &'a [ModeDef],
    pub battery: &'a BatteryParams,
    pub grid: &'a GridLimits,
    pub soc0_wh: f64,
    pub terminal_value_per_kwh: f64,
    /// SOC grid resolution (Wh).
    pub soc_step_wh: f64,
    /// A full charge to fit in, if one is wanted.
    pub full_charge: Option<FullCharge>,
}

/// A full charge the plan should fit in: the battery at its maximum SOC with a
/// mode that keeps charging it, for `hold_h` hours on end, so that its BMS
/// finishes absorption and corrects its SOC. Times are in hours from the start
/// of the first slot; a `due_h` in the past is negative.
///
/// It is a preference, not a constraint. From `due_h` on, every slot without it
/// costs a little, and more the longer it is overdue; a plan that ends without
/// it pays [`MISSED_SHARE`] on top. So the plan picks the cheapest moment, and
/// lets a price peak go first.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FullCharge {
    /// A full charge counts from here on.
    pub from_h: f64,
    pub due_h: f64,
    pub hold_h: f64,
}

/// What a day late costs, as a share of the value of a full battery (usable
/// energy × mean import price); this much more for each day it is overdue.
const LATE_SHARE_PER_DAY: f64 = 0.1;
/// What a plan that ends without the due full charge costs, as the same share.
/// The losses of a full charge are well below it, a price peak well above.
const MISSED_SHARE: f64 = 0.5;
/// A mode keeps charging a full battery when it would put at least this share
/// of the maximum charge power into one with room left.
const ABSORB_SHARE: f64 = 0.1;

/// Whether `mode` keeps the charge voltage on a full battery: it would charge
/// if there were room. Holding at full does not, unless there is solar surplus.
pub fn absorbs(
    mode: &ModeDef,
    load_w: f64,
    pv_w: f64,
    battery: &BatteryParams,
    grid: &GridLimits,
    dt_h: f64,
) -> bool {
    let empty = battery.min_soc * battery.capacity_wh;
    let o = step(mode, load_w, pv_w, empty, battery, grid, dt_h);
    battery.max_charge_w > 0.0 && o.battery_w > 0.0 && {
        // A small battery fills within the slot: compare with what fits.
        let room_w = (battery.max_soc - battery.min_soc) * battery.capacity_wh / (battery.charge_eff * dt_h);
        o.battery_w >= ABSORB_SHARE * battery.max_charge_w.min(room_w)
    }
}

/// [`FullCharge`] in slots and money, for one problem.
struct FullChargeCost {
    from: usize,
    hold: usize,
    /// Cost of each slot that ends without the full charge.
    late: Vec<f64>,
    missed: f64,
}

impl FullChargeCost {
    /// `None` when the full charge is not due within the plan.
    fn new(f: &FullCharge, p: &Problem<'_>) -> Option<Self> {
        let n = p.slots.len();
        if n == 0 || f.due_h > n as f64 * p.dt_h {
            return None;
        }
        let b = p.battery;
        let mean_price = p.slots.iter().map(|s| s.import_price.abs()).sum::<f64>() / n as f64;
        let value = (b.max_soc - b.min_soc) * b.capacity_wh / 1000.0 * mean_price;
        let late = (0..n)
            .map(|t| {
                let overdue_h = (t + 1) as f64 * p.dt_h - f.due_h;
                if overdue_h <= 0.0 {
                    return 0.0;
                }
                value * LATE_SHARE_PER_DAY * (1.0 + overdue_h / 24.0) * p.dt_h / 24.0
            })
            .collect();
        Some(Self {
            from: (f.from_h / p.dt_h).ceil().max(0.0) as usize,
            hold: ((f.hold_h / p.dt_h).ceil() as usize).max(1),
            late,
            missed: value * MISSED_SHARE,
        })
    }
}

/// The value function while the full charge is still to be done.
struct Pending {
    cost: FullChargeCost,
    /// Per slot and SOC level.
    value: Vec<Vec<f64>>,
    /// Per slot: a full battery that has absorbed for this many slots on end. The
    /// first entry equals the top SOC level of `value`.
    run: Vec<Vec<f64>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanSlot {
    pub mode: usize,
    pub battery_w: f64,
    pub grid_w: f64,
    pub soc_wh: f64,
    pub cost: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub slots: Vec<PlanSlot>,
    /// Total cost including wear, excluding the terminal credit.
    pub cost: f64,
    /// The slot in which the wanted full charge is complete, if the plan has one.
    pub full_charge: Option<usize>,
}

/// Cost of one slot: grid import at the import price, export credited at the
/// export price, plus battery wear. Powers in W (grid positive = import),
/// prices and wear in currency/kWh. Wear is per kWh cycled: half of it is
/// charged on the AC energy into the battery and half on the AC energy out,
/// so a kWh that goes in and comes out again pays it once. The optimizer, the
/// replay and the review all settle with this one formula.
pub fn slot_cost(
    grid_w: f64,
    battery_w: f64,
    import_price: f64,
    export_price: f64,
    dt_h: f64,
    wear: f64,
) -> f64 {
    let kwh = grid_w * dt_h / 1000.0;
    let energy = if kwh >= 0.0 {
        kwh * import_price
    } else {
        kwh * export_price
    };
    energy + 0.5 * wear * battery_w.abs() * dt_h / 1000.0
}

/// Value per kWh of the energy left in the battery after the horizon: the
/// median import price of the slots, less the wear of discharging it later
/// (half the wear per kWh cycled, see [`slot_cost`]), after discharge losses.
/// Wear takes the value down to zero at most: energy that is not worth
/// discharging stays where it is. Zero without slots.
pub fn terminal_value(slots: &[SlotInput], battery: &BatteryParams) -> f64 {
    let mut prices: Vec<f64> = slots.iter().map(|s| s.import_price).collect();
    prices.sort_by(f64::total_cmp);
    let Some(&median) = prices.get(prices.len() / 2) else {
        return 0.0;
    };
    let after_wear = if median > 0.0 {
        (median - 0.5 * battery.wear_cost_per_kwh).max(0.0)
    } else {
        median
    };
    after_wear * battery.discharge_eff
}

/// Penalty per Wh below the reserve: large enough to dominate any price.
const RESERVE_PENALTY_PER_WH: f64 = 10.0;

/// A battery this close to its maximum SOC is full (Wh).
const FULL_EPS_WH: f64 = 1e-6;

/// Scores closer than this count as equal.
const TIE_EPS: f64 = 1e-9;

/// How much a mode intervenes. Among modes with an equal score the least
/// active one is planned (and among those the first in the list): a full
/// battery gives "charge" and "hold" the same outcome, but if the forecast
/// is off, the passive mode does less harm.
fn activity(mode: &ModeDef) -> u8 {
    let powered = matches!(
        mode.behaviour,
        Behaviour::GridSetpoint { .. } | Behaviour::BatteryPower { .. }
    );
    2 * u8::from(powered) + u8::from(mode.pv_curtail || mode.no_export)
}

/// Load error (W) that settles a tie between equally active modes. Hold and
/// self-consume do the same on a forecast solar surplus, and differ as soon
/// as the house uses more than forecast. Each tied mode is scored again with
/// the load this much higher and this much lower, and the cheaper one is
/// planned: self-consume when the stored energy is worth less than importing
/// now, hold when it is worth more.
const TIE_PROBE_W: f64 = 500.0;

pub fn optimize(p: &Problem<'_>) -> Plan {
    let b = p.battery;
    let (lo, hi) = (b.min_soc * b.capacity_wh, b.max_soc * b.capacity_wh);
    let n = (((hi - lo) / p.soc_step_wh).ceil() as usize).max(1) + 1;
    let level = |i: usize| (lo + i as f64 * (hi - lo) / (n - 1) as f64).min(hi);
    // Value at a continuous SOC by linear interpolation of the next slot's values.
    let interp = |v: &[f64], soc: f64| {
        let x = ((soc - lo) / (hi - lo) * (n - 1) as f64).clamp(0.0, (n - 1) as f64);
        let i = (x.floor() as usize).min(n - 2);
        let f = x - i as f64;
        v[i] * (1.0 - f) + v[i + 1] * f
    };
    let t_len = p.slots.len();
    let mut value = vec![vec![0.0; n]; t_len + 1];
    for (i, v) in value[t_len].iter_mut().enumerate() {
        *v = -(level(i) - lo) / 1000.0 * p.terminal_value_per_kwh;
    }
    let reserve_penalty = |inp: &SlotInput, soc: f64| {
        inp.min_soc_wh
            .map_or(0.0, |r| (r - soc).max(0.0) * RESERVE_PENALTY_PER_WH)
    };
    for t in (0..t_len).rev() {
        let inp = &p.slots[t];
        let (cur, next) = value.split_at_mut(t + 1);
        let next = &next[0];
        for (i, v) in cur[t].iter_mut().enumerate() {
            *v = p
                .modes
                .iter()
                .map(|mode| {
                    let o = step(mode, inp.load_w, inp.pv_w, level(i), b, p.grid, p.dt_h);
                    inp.cost(&o, p.dt_h, b.wear_cost_per_kwh)
                        + reserve_penalty(inp, o.soc_wh)
                        + interp(next, o.soc_wh)
                })
                .fold(f64::INFINITY, f64::min);
        }
    }
    let pending = p
        .full_charge
        .as_ref()
        .and_then(|f| FullChargeCost::new(f, p))
        .map(|cost| {
            let hold = cost.hold;
            let mut open: Vec<Vec<f64>> = vec![vec![0.0; n]; t_len + 1];
            for (v, done) in open[t_len].iter_mut().zip(&value[t_len]) {
                *v = done + cost.missed;
            }
            let mut run = vec![vec![open[t_len][n - 1]; hold]; t_len + 1];
            for t in (0..t_len).rev() {
                let inp = &p.slots[t];
                // The best score from `soc` after `k` absorbing slots at full.
                let best = |soc: f64, k: usize, next: &[f64], next_run: &[f64]| {
                    p.modes
                        .iter()
                        .map(|mode| {
                            let o = step(mode, inp.load_w, inp.pv_w, soc, b, p.grid, p.dt_h);
                            let c =
                                inp.cost(&o, p.dt_h, b.wear_cost_per_kwh) + reserve_penalty(inp, o.soc_wh);
                            let on = t >= cost.from
                                && soc >= hi - FULL_EPS_WH
                                && o.soc_wh >= hi - FULL_EPS_WH
                                && absorbs(mode, inp.load_w, inp.pv_w, b, p.grid, p.dt_h);
                            c + match on {
                                true if k + 1 >= hold => value[t + 1][n - 1],
                                true => cost.late[t] + next_run[k + 1],
                                false => cost.late[t] + interp(next, o.soc_wh),
                            }
                        })
                        .fold(f64::INFINITY, f64::min)
                };
                let (next, next_run) = (&open[t + 1], &run[t + 1]);
                let cur: Vec<f64> = (0..n).map(|i| best(level(i), 0, next, next_run)).collect();
                let mut cur_run = vec![cur[n - 1]];
                cur_run.extend((1..hold).map(|k| best(hi, k, next, next_run)));
                open[t] = cur;
                run[t] = cur_run;
            }
            Pending {
                cost,
                value: open,
                run,
            }
        });
    // Forward pass from the actual (continuous) SOC, choosing the best mode
    // against the value function at each step.
    let mut soc = p.soc0_wh.clamp(lo, hi);
    let mut slots = Vec::with_capacity(t_len);
    let mut total = 0.0;
    // The full charge still to do, the absorbing slots at full so far, and where it was done.
    let mut todo = pending.as_ref();
    let mut held = 0;
    let mut full_charge = None;
    for t in 0..t_len {
        let inp = &p.slots[t];
        // Whether a mode's slot counts towards the full charge.
        let counts = |mode: &ModeDef, load_w: f64, soc_end: f64| {
            todo.is_some_and(|f| t >= f.cost.from)
                && soc >= hi - FULL_EPS_WH
                && soc_end >= hi - FULL_EPS_WH
                && absorbs(mode, load_w, inp.pv_w, b, p.grid, p.dt_h)
        };
        let after = |mode: &ModeDef, load_w: f64, soc_end: f64| match todo {
            None => interp(&value[t + 1], soc_end),
            Some(f) if counts(mode, load_w, soc_end) => match held + 1 {
                k if k >= f.cost.hold => value[t + 1][n - 1],
                k => f.cost.late[t] + f.run[t + 1][k],
            },
            Some(f) => f.cost.late[t] + interp(&f.value[t + 1], soc_end),
        };
        let mut best: Option<(f64, usize, crate::SlotOutcome, f64)> = None;
        let score_at = |mode: &ModeDef, load_w: f64| {
            let o = step(mode, load_w, inp.pv_w, soc, b, p.grid, p.dt_h);
            let c = inp.cost(&o, p.dt_h, b.wear_cost_per_kwh);
            (
                c + reserve_penalty(inp, o.soc_wh) + after(mode, load_w, o.soc_wh),
                o,
                c,
            )
        };
        // Score of a mode when the load forecast is off by the probe, both ways.
        let probe = |mode: &ModeDef| {
            score_at(mode, inp.load_w + TIE_PROBE_W).0 + score_at(mode, (inp.load_w - TIE_PROBE_W).max(0.0)).0
        };
        for (m, mode) in p.modes.iter().enumerate() {
            let (score, o, c) = score_at(mode, inp.load_w);
            let better = best.as_ref().is_none_or(|x| {
                if score < x.0 - TIE_EPS {
                    return true;
                }
                if score > x.0 + TIE_EPS {
                    return false;
                }
                // A tie: the least active mode, then the one that does best
                // when the forecast is off, then the first in the list.
                let (a, a_best) = (activity(mode), activity(&p.modes[x.1]));
                a < a_best || (a == a_best && probe(mode) < probe(&p.modes[x.1]) - TIE_EPS)
            });
            if better {
                best = Some((score, m, o, c));
            }
        }
        let (_, m, o, c) = best.expect("at least one mode");
        total += c;
        held = match counts(&p.modes[m], inp.load_w, o.soc_wh) {
            true => held + 1,
            false => 0,
        };
        if todo.is_some_and(|f| held >= f.cost.hold) {
            full_charge = Some(t);
            todo = None;
        }
        soc = o.soc_wh;
        slots.push(PlanSlot {
            mode: m,
            battery_w: o.battery_w,
            grid_w: o.grid_w,
            soc_wh: o.soc_wh,
            cost: c,
        });
    }
    Plan {
        slots,
        cost: total,
        full_charge,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vulpes_core::Behaviour;

    fn bat(wear: f64) -> BatteryParams {
        BatteryParams {
            capacity_wh: 10_000.0,
            max_charge_w: 3000.0,
            max_discharge_w: 3000.0,
            charge_eff: 0.95,
            discharge_eff: 0.95,
            min_soc: 0.1,
            max_soc: 1.0,
            wear_cost_per_kwh: wear,
        }
    }
    const GRID: GridLimits = GridLimits {
        max_import_w: 17_000.0,
        max_export_w: 17_000.0,
    };
    fn modes() -> Vec<ModeDef> {
        let m = |n: &str, b| ModeDef {
            name: n.into(),
            behaviour: b,
            pv_curtail: false,
            no_export: false,
        };
        vec![
            m("Charging", Behaviour::GridSetpoint { w: 3000.0 }),
            m("Grid", Behaviour::NoDischarge),
            m("Net Zero", Behaviour::SelfConsume),
            m("Discharging", Behaviour::GridSetpoint { w: -3000.0 }),
        ]
    }
    fn slot(load: f64, pv: f64, price: f64) -> SlotInput {
        SlotInput {
            load_w: load,
            pv_w: pv,
            import_price: price,
            export_price: price,
            min_soc_wh: None,
        }
    }
    fn solve(slots: &[SlotInput], soc0: f64, wear: f64, terminal: f64) -> Plan {
        let (b, m) = (bat(wear), modes());
        optimize(&Problem {
            slots,
            dt_h: 1.0,
            modes: &m,
            battery: &b,
            grid: &GRID,
            soc0_wh: soc0,
            terminal_value_per_kwh: terminal,
            soc_step_wh: 100.0,
            full_charge: None,
        })
    }

    /// Quarter-hour slots with a full charge wanted; the plan and its modes.
    fn solve_full(slots: &[SlotInput], soc0: f64, full: FullCharge) -> Plan {
        let (b, m) = (bat(0.02), modes());
        optimize(&Problem {
            slots,
            dt_h: 0.25,
            modes: &m,
            battery: &b,
            grid: &GRID,
            soc0_wh: soc0,
            terminal_value_per_kwh: terminal_value(slots, &b),
            soc_step_wh: 100.0,
            full_charge: Some(full),
        })
    }
    fn hours(n: usize, price: f64) -> Vec<SlotInput> {
        vec![slot(300.0, 0.0, price); n * 4]
    }
    const DUE_NOW: FullCharge = FullCharge {
        from_h: 0.0,
        due_h: 0.0,
        hold_h: 1.0,
    };

    #[test]
    fn a_due_full_charge_is_planned_and_held() {
        // A flat price gives no reason to charge at all.
        let s = hours(24, 0.30);
        assert!(solve(&s, 5000.0, 0.02, 0.2).slots.iter().all(|x| x.mode != 0));
        let plan = solve_full(&s, 5000.0, DUE_NOW);
        let end = plan.full_charge.expect("a full charge in the plan");
        for x in &plan.slots[end - 3..=end] {
            assert_eq!(x.mode, 0, "charging goes on for an hour at full");
            assert!((x.soc_wh - 10_000.0).abs() < 1e-6);
        }
        assert!(
            plan.slots[end + 1..].iter().all(|x| x.mode != 0),
            "and then stops"
        );
    }

    #[test]
    fn a_full_charge_takes_the_cheap_hours() {
        let mut s = hours(6, 0.30);
        s.extend(hours(6, 0.20));
        s.extend(hours(6, 0.30));
        let plan = solve_full(&s, 5000.0, DUE_NOW);
        let end = plan.full_charge.unwrap();
        assert!((24..48).contains(&end), "{end}");
        assert!(plan.slots[..24].iter().all(|x| x.mode != 0));
    }

    #[test]
    fn a_price_peak_goes_before_the_full_charge() {
        // Two hours at full power don't empty the battery: every minute counts.
        let mut s = hours(2, 1.50);
        s.extend(hours(12, 0.30));
        let plan = solve_full(&s, 9900.0, DUE_NOW);
        assert_eq!(plan.slots[0].mode, 3, "discharge in the peak");
        assert!(plan.full_charge.unwrap() >= 8);
    }

    #[test]
    fn a_full_charge_waits_until_it_counts() {
        let s = hours(24, 0.30);
        let from = |from_h| {
            solve_full(&s, 9900.0, FullCharge { from_h, ..DUE_NOW })
                .full_charge
                .unwrap()
        };
        assert_eq!(from(0.0), 4, "one slot to fill, four to hold");
        assert!(from(10.0) >= 43);
        // Not due within the plan: as if it was not asked for.
        let later = FullCharge {
            from_h: 0.0,
            due_h: 24.1,
            hold_h: 1.0,
        };
        let plan = solve_full(&s, 5000.0, later);
        assert_eq!(plan.full_charge, None);
        assert!(plan.slots.iter().all(|x| x.mode != 0));
    }

    #[test]
    fn solar_surplus_can_do_the_full_charge() {
        // Without a charge mode only the sun can fill the battery and hold it there.
        let mut s = hours(4, 0.30);
        s.extend(vec![slot(300.0, 3000.0, 0.30); 24]);
        let (b, m) = (bat(0.02), modes());
        let solve = |slots: &[SlotInput]| {
            optimize(&Problem {
                slots,
                dt_h: 0.25,
                modes: &m[1..3],
                battery: &b,
                grid: &GRID,
                soc0_wh: 8000.0,
                terminal_value_per_kwh: 0.2,
                soc_step_wh: 100.0,
                full_charge: Some(DUE_NOW),
            })
        };
        assert!(solve(&s).full_charge.is_some_and(|t| t > 16));
        // It never gets full: still a plan, with finite costs.
        let dark = solve(&s[..16]);
        assert_eq!(dark.full_charge, None);
        assert!(dark.cost.is_finite());
        assert!(solve(&[]).slots.is_empty());
    }

    #[test]
    fn free_or_negative_prices_keep_the_plan_finite() {
        for price in [0.0, -0.10] {
            let plan = solve_full(&hours(12, price), 5000.0, DUE_NOW);
            assert!(plan.cost.is_finite());
            assert_eq!(plan.slots.len(), 48);
        }
    }

    /// A BMS that shows 99 % until it has absorbed for `absorb` quarter hours on end, on a
    /// plan made again every quarter hour. Returns when it showed 100 %, and the modes.
    fn follow_until_full(
        price: &dyn Fn(usize) -> f64,
        due_h: f64,
        absorb: usize,
    ) -> (Option<usize>, Vec<usize>) {
        let (b, m) = (bat(0.02), modes());
        let (mut soc, mut held, mut taken) = (6000.0_f64, 0, vec![]);
        for t in 0..4 * 72 {
            let slots: Vec<SlotInput> = (t..t + 4 * 48).map(|i| slot(400.0, 0.0, price(i))).collect();
            let at_h = t as f64 / 4.0;
            let plan = optimize(&Problem {
                slots: &slots,
                dt_h: 0.25,
                modes: &m,
                battery: &b,
                grid: &GRID,
                soc0_wh: soc.min(9900.0),
                terminal_value_per_kwh: terminal_value(&slots, &b),
                soc_step_wh: 100.0,
                full_charge: Some(FullCharge {
                    from_h: due_h - 24.0 - at_h,
                    due_h: due_h - at_h,
                    hold_h: 1.0,
                }),
            });
            let mode = plan.slots[0].mode;
            taken.push(mode);
            soc = step(&m[mode], 400.0, 0.0, soc, &b, &GRID, 0.25).soc_wh;
            held = if mode == 0 && soc >= 9999.0 { held + 1 } else { 0 };
            if held >= absorb {
                return (Some(t), taken);
            }
        }
        (None, taken)
    }

    #[test]
    fn charging_goes_on_until_the_bms_shows_full() {
        // Cheap from 1 to 5, a peak from 17 to 21; starting at midnight.
        let price = |i: usize| match (i / 4) % 24 {
            1..5 => 0.20,
            17..21 => 0.40,
            _ => 0.28,
        };
        for due_h in [-48.0, 12.0] {
            for absorb in [2, 8] {
                let (full, modes) = follow_until_full(&price, due_h, absorb);
                let full =
                    full.unwrap_or_else(|| panic!("never full: due {due_h}, absorb {absorb}: {modes:?}"));
                assert!(
                    full as f64 / 4.0 <= due_h.max(0.0) + 30.0,
                    "due {due_h}, absorb {absorb}: {full}"
                );
            }
        }
    }

    #[test]
    fn only_a_charging_mode_absorbs() {
        let (b, m) = (bat(0.0), modes());
        let a = |i: usize, pv: f64| absorbs(&m[i], 300.0, pv, &b, &GRID, 0.25);
        assert!(a(0, 0.0));
        assert!(!a(1, 0.0) && !a(2, 0.0) && !a(3, 0.0));
        assert!(a(1, 2000.0) && a(2, 2000.0));
        // A setpoint below the house load leaves nothing for the battery.
        assert!(!absorbs(&m[0], 4000.0, 0.0, &b, &GRID, 0.25));
    }

    #[test]
    fn arbitrage_when_spread_pays() {
        // Cheap night, expensive evening: charge first, use it later.
        let mut s = vec![slot(300.0, 0.0, 0.10); 3];
        s.extend(vec![slot(1500.0, 0.0, 0.50); 3]);
        let plan = solve(&s, 1000.0, 0.02, 0.0);
        assert_eq!(
            plan.slots[0].mode, 0,
            "should charge in the cheap hours: {plan:?}"
        );
        assert!(
            plan.slots[3..].iter().all(|x| x.grid_w < 1.0),
            "evening should run from the battery"
        );
    }

    #[test]
    fn no_arbitrage_when_spread_is_below_losses() {
        let mut s = vec![slot(300.0, 0.0, 0.30); 3];
        s.extend(vec![slot(1500.0, 0.0, 0.32); 3]);
        let plan = solve(&s, 1000.0, 0.0, 0.0);
        assert!(plan.slots[..3].iter().all(|x| x.mode != 0), "{plan:?}");
    }

    /// Does the plan charge from the grid at 0.20 to cover the load at 0.25?
    /// A kWh charged gives 0.9025 kWh back, so the trade earns 0.0256 per kWh
    /// charged before wear, and costs 0.95 × wear.
    fn charges_on_a_small_spread(wear: f64) -> bool {
        let mut s = vec![slot(300.0, 0.0, 0.20); 3];
        s.extend(vec![slot(1500.0, 0.0, 0.25); 3]);
        solve(&s, 1000.0, wear, 0.0).slots[..3]
            .iter()
            .any(|x| x.mode == 0)
    }

    #[test]
    fn no_arbitrage_when_spread_is_below_losses_and_wear() {
        assert!(charges_on_a_small_spread(0.0), "losses alone leave a margin");
        assert!(!charges_on_a_small_spread(0.04));
    }

    #[test]
    fn wear_counts_once_per_kwh_cycled() {
        // Wear of 0.02 takes 0.019 of the 0.0256 margin. Counted on the way in
        // and again on the way out it was 0.038, and the plan did not trade.
        assert!(charges_on_a_small_spread(0.02));
        // A kWh in and a kWh out pay the wear once between them.
        let cycle =
            slot_cost(0.0, 1000.0, 0.0, 0.0, 1.0, 0.02) + slot_cost(0.0, -1000.0, 0.0, 0.0, 1.0, 0.02);
        assert!((cycle - 0.02).abs() < 1e-12);
    }

    #[test]
    fn terminal_value_is_the_median_price_after_wear_and_losses() {
        let s: Vec<SlotInput> = [0.4, 0.1, 0.3].iter().map(|&p| slot(0.0, 0.0, p)).collect();
        // The median is 0.3; discharging later costs half the wear; 5 % is lost.
        assert!((terminal_value(&s, &bat(0.0)) - 0.3 * 0.95).abs() < 1e-12);
        assert!((terminal_value(&s, &bat(0.02)) - 0.29 * 0.95).abs() < 1e-12);
        // An even count takes the upper of the two middle prices.
        assert!((terminal_value(&s[..2], &bat(0.0)) - 0.4 * 0.95).abs() < 1e-12);
        assert!((terminal_value(&s[1..2], &bat(0.0)) - 0.1 * 0.95).abs() < 1e-12);
    }

    #[test]
    fn terminal_value_edge_cases() {
        assert_eq!(terminal_value(&[], &bat(0.02)), 0.0);
        // Wear above the price: the energy is worth nothing, not less than nothing.
        assert_eq!(terminal_value(&[slot(0.0, 0.0, 0.05)], &bat(0.20)), 0.0);
        // A negative or zero median price is left as it is.
        let negative = terminal_value(&[slot(0.0, 0.0, -0.10)], &bat(0.02));
        assert!((negative + 0.10 * 0.95).abs() < 1e-12);
        assert_eq!(terminal_value(&[slot(0.0, 0.0, 0.0)], &bat(0.02)), 0.0);
    }

    #[test]
    fn terminal_value_keeps_energy_for_later() {
        // Flat cheap prices, but energy is worth more after the horizon: do not dump it.
        let s = vec![slot(500.0, 0.0, 0.20); 4];
        let keep = solve(&s, 9000.0, 0.0, 0.40);
        assert!(keep.slots.iter().all(|x| x.battery_w >= -1e-6), "{keep:?}");
        let spend = solve(&s, 9000.0, 0.0, 0.0);
        assert!(spend.slots.iter().any(|x| x.battery_w < -1.0));
    }

    #[test]
    fn discharge_for_export_stays_within_the_export_limit() {
        // A high price and nothing after the horizon: sell as fast as allowed.
        let s = vec![slot(200.0, 0.0, 0.60); 3];
        let (b, m) = (bat(0.0), modes());
        let solve_with = |max_export_w: f64| {
            optimize(&Problem {
                slots: &s,
                dt_h: 1.0,
                modes: &m,
                battery: &b,
                grid: &GridLimits {
                    max_import_w: 17_000.0,
                    max_export_w,
                },
                soc0_wh: 9000.0,
                terminal_value_per_kwh: 0.0,
                soc_step_wh: 100.0,
                full_charge: None,
            })
        };
        let free = solve_with(17_000.0);
        // The battery's 3 kW less the 200 W load.
        assert!((free.slots[0].grid_w + 2800.0).abs() < 1e-9, "{free:?}");
        let limited = solve_with(800.0);
        assert!(
            limited.slots.iter().all(|x| x.grid_w >= -800.0 - 1e-9),
            "{limited:?}"
        );
        assert!((limited.slots[0].battery_w + 1000.0).abs() < 1e-9, "{limited:?}");
        // Less can be sold, so the limited plan earns less.
        assert!(limited.cost > free.cost);
    }

    #[test]
    fn reserve_is_respected() {
        let mut s = vec![slot(1000.0, 0.0, 0.50); 4];
        for x in &mut s {
            x.min_soc_wh = Some(6000.0);
        }
        let plan = solve(&s, 8000.0, 0.0, 0.0);
        assert!(plan.slots.iter().all(|x| x.soc_wh >= 6000.0 - 1.0), "{plan:?}");
    }

    #[test]
    fn pre_empties_battery_before_sunny_day_with_cheap_midday() {
        // Full battery; expensive evening now, then a sunny low-price midday that refills it.
        let mut s = vec![slot(800.0, 0.0, 0.45); 3]; // evening: expensive
        s.extend(vec![slot(300.0, 0.0, 0.25); 6]); // night
        s.extend(vec![slot(400.0, 4000.0, 0.05); 5]); // sunny cheap midday: 18 kWh surplus
        let plan = solve(&s, 10_000.0, 0.01, 0.20);
        let exported_evening: f64 = plan.slots[..3].iter().map(|x| (-x.grid_w).max(0.0)).sum();
        assert!(
            exported_evening > 1000.0,
            "should export in the expensive evening: {plan:?}"
        );
        assert!(plan.slots.last().unwrap().soc_wh > 9000.0, "refilled by PV");
    }

    #[test]
    fn zero_export_is_chosen_only_when_export_costs_money() {
        let b = bat(0.0);
        let sc = modes()[2].clone();
        let m = vec![
            sc.clone(),
            ModeDef {
                name: "Net Zero:no_export".into(),
                no_export: true,
                ..sc
            },
        ];
        // Full battery, sunny: the surplus goes to the grid unless export is blocked.
        let plan = |export_price: f64| {
            let s = vec![
                SlotInput {
                    export_price,
                    ..slot(500.0, 3000.0, 0.20)
                };
                3
            ];
            optimize(&Problem {
                slots: &s,
                dt_h: 1.0,
                modes: &m,
                battery: &b,
                grid: &GRID,
                soc0_wh: 10_000.0,
                terminal_value_per_kwh: 0.0,
                soc_step_wh: 100.0,
                full_charge: None,
            })
        };
        let negative = plan(-0.05);
        assert!(
            negative.slots.iter().all(|x| x.mode == 1 && x.grid_w == 0.0),
            "{negative:?}"
        );
        assert_eq!(negative.cost, 0.0);
        // Export paid at the (positive) import price: keep exporting.
        let paid = plan(0.20);
        assert!(
            paid.slots.iter().all(|x| x.mode == 0 && x.grid_w < 0.0),
            "{paid:?}"
        );
    }

    #[test]
    fn a_tie_goes_to_the_passive_mode() {
        // Full battery, no sun, flat prices, energy worth keeping: charging from
        // the grid and holding have the same outcome. Plan "hold" (index 1),
        // although "charge" comes first in the list.
        let s = vec![slot(500.0, 0.0, 0.20); 4];
        let plan = solve(&s, 10_000.0, 0.0, 0.40);
        assert!(
            plan.slots.iter().all(|x| x.mode == 1 && x.battery_w == 0.0),
            "{plan:?}"
        );
        // A real difference still wins over the preference: cheap now, dear later.
        let mut s = vec![slot(300.0, 0.0, 0.10); 3];
        s.extend(vec![slot(1500.0, 0.0, 0.50); 3]);
        assert_eq!(solve(&s, 1000.0, 0.02, 0.0).slots[0].mode, 0);
    }

    #[test]
    fn ties_prefer_plain_modes_and_then_list_order() {
        let plain = |b| ModeDef {
            name: "m".into(),
            behaviour: b,
            pv_curtail: false,
            no_export: false,
        };
        let variant = ModeDef {
            no_export: true,
            ..plain(Behaviour::SelfConsume)
        };
        assert!(activity(&plain(Behaviour::Idle)) < activity(&variant));
        assert!(activity(&variant) < activity(&plain(Behaviour::BatteryPower { w: 0.0 })));
        assert_eq!(
            activity(&plain(Behaviour::NoDischarge)),
            activity(&plain(Behaviour::SelfConsume))
        );
        // Night, empty battery: hold and self-consume both do nothing; the first listed wins.
        let b = bat(0.0);
        let m = vec![
            variant,
            plain(Behaviour::NoDischarge),
            plain(Behaviour::SelfConsume),
        ];
        let s = vec![slot(500.0, 0.0, 0.3); 3];
        let plan = optimize(&Problem {
            slots: &s,
            dt_h: 1.0,
            modes: &m,
            battery: &b,
            grid: &GRID,
            soc0_wh: 1000.0,
            terminal_value_per_kwh: 0.0,
            soc_step_wh: 100.0,
            full_charge: None,
        });
        assert!(plan.slots.iter().all(|x| x.mode == 1), "{plan:?}");
    }

    #[test]
    fn empty_horizon_gives_an_empty_plan() {
        let plan = solve(&[], 5000.0, 0.0, 0.0);
        assert!(plan.slots.is_empty() && plan.cost == 0.0);
    }

    #[test]
    fn a_single_mode_is_always_chosen() {
        let (b, m) = (bat(0.0), vec![modes()[2].clone()]);
        let s = vec![slot(500.0, 0.0, 0.3); 4];
        let plan = optimize(&Problem {
            slots: &s,
            dt_h: 1.0,
            modes: &m,
            battery: &b,
            grid: &GRID,
            soc0_wh: 5000.0,
            terminal_value_per_kwh: 0.0,
            soc_step_wh: 100.0,
            full_charge: None,
        });
        assert!(plan.slots.iter().all(|x| x.mode == 0));
    }

    #[test]
    fn plan_cost_is_the_sum_of_slot_costs() {
        let mut s = vec![slot(300.0, 0.0, 0.10); 3];
        s.extend(vec![slot(1500.0, 2000.0, 0.50); 3]);
        let plan = solve(&s, 3000.0, 0.02, 0.2);
        let sum: f64 = plan.slots.iter().map(|x| x.cost).sum();
        assert!((plan.cost - sum).abs() < 1e-9);
    }

    #[test]
    fn slot_cost_settles_import_export_and_wear() {
        // Import 2 kWh at 0.30 with 1 kWh into the battery: half the wear of 0.02 per kWh cycled.
        assert!((slot_cost(2000.0, 1000.0, 0.30, 0.10, 1.0, 0.02) - 0.61).abs() < 1e-12);
        // Export 1 kWh at 0.10 is a credit; discharge wear counts the same as charge.
        assert!((slot_cost(-1000.0, -500.0, 0.30, 0.10, 1.0, 0.02) - (-0.10 + 0.005)).abs() < 1e-12);
        // A quarter hour is a quarter of the energy.
        assert!((slot_cost(2000.0, 0.0, 0.30, 0.10, 0.25, 0.0) - 0.15).abs() < 1e-12);
        // Zero grid power costs nothing, whichever price applies; negative prices flip the sign.
        assert_eq!(slot_cost(0.0, 0.0, 0.30, 0.10, 1.0, 0.0), 0.0);
        assert!((slot_cost(1000.0, 0.0, -0.05, 0.10, 1.0, 0.0) + 0.05).abs() < 1e-12);
        assert!((slot_cost(-1000.0, 0.0, 0.30, -0.05, 1.0, 0.0) - 0.05).abs() < 1e-12);
    }

    #[test]
    fn start_soc_outside_the_limits_is_clamped() {
        let b = bat(0.0);
        let s = vec![slot(0.0, 0.0, 0.3); 2];
        for soc0 in [-500.0, 20_000.0] {
            let plan = solve(&s, soc0, 0.0, 0.0);
            assert!(
                plan.slots
                    .iter()
                    .all(|x| (b.min_soc * b.capacity_wh..=b.capacity_wh).contains(&x.soc_wh))
            );
        }
    }

    #[test]
    fn quarter_hour_slots_scale_costs() {
        let s = vec![slot(1000.0, 0.0, 0.40); 4];
        let (b, m) = (bat(0.0), modes());
        let idle_only = vec![m[1].clone()]; // no discharge: the grid supplies the load
        let p = optimize(&Problem {
            slots: &s,
            dt_h: 0.25,
            modes: &idle_only,
            battery: &b,
            grid: &GRID,
            soc0_wh: 5000.0,
            terminal_value_per_kwh: 0.0,
            soc_step_wh: 100.0,
            full_charge: None,
        });
        // 1 kW for one hour in four quarters at 0.40/kWh.
        assert!((p.cost - 0.40).abs() < 1e-9, "{}", p.cost);
    }

    /// A slot with its own (low) export price, so selling is never the best use.
    fn slot_x(load: f64, pv: f64, import: f64) -> SlotInput {
        SlotInput {
            export_price: 0.05,
            ..slot(load, pv, import)
        }
    }

    #[test]
    fn tie_on_a_surplus_goes_to_self_consume_when_stored_energy_is_worth_less() {
        // Dear now with a forecast solar surplus, cheap later, plenty of charge:
        // hold and self-consume both charge 300 W. If the house uses more,
        // the battery is the cheaper source, so plan self-consume (index 2).
        let mut s = vec![slot_x(500.0, 800.0, 0.60)];
        s.extend(vec![slot_x(500.0, 0.0, 0.20); 3]);
        let plan = solve(&s, 9000.0, 0.0, 0.10);
        assert_eq!(plan.slots[0].mode, 2, "{plan:?}");
        assert_eq!((plan.slots[0].battery_w, plan.slots[0].grid_w), (300.0, 0.0));
    }

    #[test]
    fn tie_on_a_surplus_goes_to_hold_when_stored_energy_is_worth_more() {
        // Cheap now, then more dear load than the full battery can cover:
        // every stored kWh is worth 0.80 later, so a shortfall now is better
        // imported at 0.20. Plan hold (index 1).
        let mut s = vec![slot_x(500.0, 800.0, 0.20)];
        s.extend(vec![slot_x(3000.0, 0.0, 0.80); 4]);
        let plan = solve(&s, 10_000.0, 0.0, 0.0);
        assert_eq!(plan.slots[0].mode, 1, "{plan:?}");
    }

    #[test]
    fn tie_with_an_empty_battery_keeps_the_list_order() {
        // At the minimum SOC neither mode can discharge, whatever the load
        // does: still a tie, so the first in the list (hold).
        let mut s = vec![slot_x(500.0, 800.0, 0.60)];
        s.extend(vec![slot_x(500.0, 0.0, 0.20); 3]);
        let plan = solve(&s, 1000.0, 0.0, 0.10);
        assert_eq!(plan.slots[0].mode, 1, "{plan:?}");
    }

    #[test]
    fn tie_break_does_not_change_the_planned_cost() {
        // Only the name of the mode changes in a tie, never the outcome on the forecast.
        let mut s = vec![slot_x(500.0, 800.0, 0.60)];
        s.extend(vec![slot_x(500.0, 0.0, 0.20); 3]);
        let plan = solve(&s, 9000.0, 0.0, 0.10);
        let hold = step(&modes()[1], 500.0, 800.0, 9000.0, &bat(0.0), &GRID, 1.0);
        assert_eq!(plan.slots[0].soc_wh, hold.soc_wh);
    }
}
