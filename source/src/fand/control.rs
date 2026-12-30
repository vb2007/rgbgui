//! The fan helper's rules as one pure step: readings and the time in, writes out (#186).
//!
//! The rules are the design on #75 §3. Every case the helper can't be sure of ends in one of
//! two places: the fan goes back to its firmware (`Release`), or it goes to 100 %. Heat counts
//! only for the fans that can cool it: a graphics card's fan heeds its own card alone (#481).
//! The clock is passed in (seconds), so the 5, 10 and 30 s rules are tested without sleeping.

use std::collections::BTreeMap;

/// Hard floors (§3.1). The user can raise a fan's floor, never lower it.
pub const FLOOR: u8 = 30;
pub const FLOOR_CPU_OR_PUMP: u8 = 40;
/// Failsafe exit: every limited sensor the fan heeds is this far below its limit (°C), for this
/// long (s).
const COOL_MARGIN: f32 = 10.0;
const COOL_FOR: f64 = 30.0;
/// Prove-writes (§3.6): how long a fan gets to react, and how much it must change.
const PROVE_FOR: f64 = 5.0;
const REACTS: f32 = 0.1;
/// A follow test is only meaningful well below full speed.
const FOLLOW_BELOW: u8 = 90;
/// What a fan is slowed to for that test if its curve stays above.
const FOLLOW_AT: u8 = 60;
/// Stall (§3.4): 0 RPM at this duty or more, for this long, after having spun.
const STALL_FOR: f64 = 5.0;
/// Rate limits (§3.7).
const WRITE_EVERY: f64 = 1.0;
const MAX_STEP_DOWN: u8 = 10;
const HYSTERESIS: f32 = 2.0;
/// A tick isn't exactly 1 s apart; a write due "1 s later" mustn't miss by a millisecond.
const SLACK: f64 = 0.05;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorClass {
    Cpu,
    Gpu,
    Board,
    Nvme,
    /// No failsafe limit (a network adapter, an ACPI zone).
    Other,
}

impl SensorClass {
    /// The failsafe limit (§3.2), below the parts' own: Intel TjMax is 100 °C.
    pub fn limit(self) -> Option<f32> {
        match self {
            SensorClass::Cpu => Some(90.0),
            SensorClass::Gpu | SensorClass::Board => Some(85.0),
            SensorClass::Nvme => Some(75.0),
            SensorClass::Other => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sensor {
    pub id: String,
    pub class: SensorClass,
    /// None when it can't be read.
    pub celsius: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanKind {
    /// `card_min` is the card's own lowest settable speed (`nvmlDeviceGetMinMaxFanSpeed`).
    Gpu {
        card_min: u8,
    },
    Header {
        cpu_or_pump: bool,
    },
}

impl FanKind {
    /// How long after a write a read can show the chip's own value: it87 and nct6775 answer
    /// reads from a cache refreshed every 1.5 s (a write updates the cache at once).
    fn confirm_after(self) -> f64 {
        match self {
            FanKind::Header { .. } => 2.0,
            FanKind::Gpu { .. } => 0.0,
        }
    }

    pub fn floor(self) -> u8 {
        match self {
            FanKind::Gpu { card_min } => card_min.max(FLOOR),
            FanKind::Header { cpu_or_pump: true } => FLOOR_CPU_OR_PUMP,
            FanKind::Header { cpu_or_pump: false } => FLOOR,
        }
    }

    /// Whether a hot `sensor` sends the fan `id` to full speed (#481). A graphics card's fan
    /// cools only its own card (`nvml@<card>/…`); a header's may cool anything in the case.
    fn heeds(self, id: &str, sensor: &str) -> bool {
        match self {
            FanKind::Gpu { .. } => id.split('/').next() == sensor.split('/').next(),
            FanKind::Header { .. } => true,
        }
    }
}

/// What the backend read for one controlled fan this tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FanReading {
    /// RPM (or, on a GPU without an RPM read, its speed in %). None when unreadable.
    pub speed: Option<u32>,
    /// Someone else changed the fan's mode or duty since our last write (§3.5).
    pub foreign: bool,
}

/// Temperature (°C) to duty (%), linear between points, flat beyond the ends.
#[derive(Clone, Debug, PartialEq)]
pub struct Curve(Vec<(f32, u8)>);

impl Curve {
    pub fn new(mut points: Vec<(f32, u8)>) -> Result<Curve, String> {
        if points.is_empty() || points.len() > 16 {
            return Err("a curve needs 1 to 16 points".into());
        }
        if let Some((t, d)) = points
            .iter()
            .find(|(t, d)| !(0.0..=120.0).contains(t) || *d > 100)
        {
            return Err(format!(
                "point {t} °C, {d} % is out of range (0–120 °C, 0–100 %)"
            ));
        }
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        if points.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err("two points at the same temperature".into());
        }
        Ok(Curve(points))
    }

    pub fn points(&self) -> &[(f32, u8)] {
        &self.0
    }

    pub fn duty(&self, t: f32) -> u8 {
        let p = &self.0;
        let (first, last) = (p[0], p[p.len() - 1]);
        if t <= first.0 {
            return first.1;
        }
        if t >= last.0 {
            return last.1;
        }
        let i = p.iter().position(|(pt, _)| *pt > t).unwrap_or(p.len() - 1);
        let ((t0, d0), (t1, d1)) = (p[i - 1], p[i]);
        let d = f32::from(d0) + (f32::from(d1) - f32::from(d0)) * (t - t0) / (t1 - t0);
        d.round() as u8
    }
}

/// What the user asked for one fan.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    /// The sensor id the curve reads.
    pub sensor: String,
    pub curve: Curve,
    /// The user's floor; the hard floor wins when it's higher.
    pub floor: u8,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Set(String, u8),
    /// Back to the firmware's control, by the saved state (§4).
    Release(String, String),
    /// As `Release`, but the reason can pass, and then the fan may be taken again (#561).
    Pause(String, String),
    /// Someone else took the fan: stop without writing, and keep no restore for it (§3.5).
    Forget(String, String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    /// §3.6, first half: 100 % for `PROVE_FOR`, and the speed should rise from `baseline`.
    ProveFull {
        baseline: Option<u32>,
        since: Option<f64>,
    },
    /// §3.6, second half: the curve's duty for `PROVE_FOR`, and the speed should follow.
    ProveFollow {
        since: f64,
        full: u32,
        rose: bool,
    },
    Running,
}

#[derive(Clone, Debug)]
pub struct Fan {
    pub kind: FanKind,
    pub setting: Setting,
    pub phase: Phase,
    /// The duty last written.
    pub duty: Option<u8>,
    pub speed: Option<u32>,
    last_write: f64,
    last_step: f64,
    /// The curve's input after hysteresis.
    used: Option<f32>,
    spun: bool,
    zero_since: Option<f64>,
    /// A read since our last write showed that write in place.
    pub confirmed: bool,
    /// Some while the failsafe holds the fan at 100 %; the time all it heeds became cool.
    failsafe: Option<Option<f64>>,
}

impl Fan {
    fn floor(&self) -> u8 {
        self.setting.floor.max(self.kind.floor())
    }

    /// §3.2, by the sensors in `limited` that this fan (`id`) heeds.
    fn failsafe_step(
        &mut self,
        id: &str,
        now: f64,
        limited: &BTreeMap<String, f32>,
        sensors: &[Sensor],
    ) {
        let kind = self.kind;
        let heeded = limited
            .iter()
            .filter(|(s, _)| kind.heeds(id, s))
            .map(|(id, limit)| {
                let t = sensors.iter().find(|s| s.id == *id).and_then(|s| s.celsius);
                (*limit, t)
            });
        let hot = heeded
            .clone()
            .any(|(limit, t)| t.is_some_and(|t| t >= limit));
        // an unreadable sensor can't show it has cooled down
        let cool = heeded
            .clone()
            .all(|(limit, t)| t.is_some_and(|t| t <= limit - COOL_MARGIN));
        self.failsafe = match (self.failsafe, hot, cool) {
            (_, true, _) => Some(None),
            (Some(_), false, false) => Some(None),
            (Some(None), false, true) => Some(Some(now)),
            (Some(Some(since)), false, true) if now - since >= COOL_FOR => None,
            (state, _, _) => state,
        };
    }
}

#[derive(Default)]
pub struct Controller {
    fans: BTreeMap<String, Fan>,
    /// Every sensor with a failsafe limit seen so far: one that vanishes counts as unreadable.
    limited: BTreeMap<String, f32>,
}

impl Controller {
    /// Takes a fan under control. Nothing is written until the next tick, which starts the
    /// write proof at 100 %.
    pub fn enable(&mut self, id: &str, kind: FanKind, setting: Setting) {
        let fan = Fan {
            kind,
            setting,
            phase: Phase::ProveFull {
                baseline: None,
                since: None,
            },
            duty: None,
            speed: None,
            last_write: f64::NEG_INFINITY,
            last_step: f64::INFINITY,
            used: None,
            spun: false,
            zero_since: None,
            confirmed: false,
            failsafe: None,
        };
        self.fans.insert(id.into(), fan);
    }

    /// A new curve for a fan already controlled keeps its proof.
    pub fn update(&mut self, id: &str, setting: Setting) -> bool {
        self.fans.get_mut(id).map(|f| f.setting = setting).is_some()
    }

    pub fn release(&mut self, id: &str, why: &str) -> Option<Action> {
        self.fans
            .remove(id)
            .map(|_| Action::Release(id.into(), why.into()))
    }

    pub fn release_all(&mut self, why: &str) -> Vec<Action> {
        let ids: Vec<String> = self.fans.keys().cloned().collect();
        ids.iter().filter_map(|id| self.release(id, why)).collect()
    }

    pub fn fans(&self) -> &BTreeMap<String, Fan> {
        &self.fans
    }

    /// Whether everything the fan `id` heeds can be read and is as cool as the end of the failsafe
    /// asks for (§3.2): a fan taken again no longer knows that it was in one.
    pub fn cool_enough(&self, id: &str, kind: FanKind, sensors: &[Sensor]) -> bool {
        let mut heeded = (self.limited.iter()).filter(|(s, _)| kind.heeds(id, s));
        heeded.all(|(s, limit)| {
            let t = sensors.iter().find(|x| x.id == *s).and_then(|x| x.celsius);
            t.is_some_and(|t| t <= *limit - COOL_MARGIN)
        })
    }

    /// Whether the failsafe holds any fan at 100 %.
    pub fn in_failsafe(&self) -> bool {
        self.fans.values().any(|f| f.failsafe.is_some())
    }

    /// One loop. `fans` holds a reading for each controlled fan; a missing one is unreadable.
    pub fn tick(
        &mut self,
        now: f64,
        sensors: &[Sensor],
        fans: &BTreeMap<String, FanReading>,
    ) -> Vec<Action> {
        for s in sensors {
            if let Some(limit) = s.class.limit() {
                self.limited.insert(s.id.clone(), limit);
            }
        }
        let mut out = Vec::new();
        let ids: Vec<String> = self.fans.keys().cloned().collect();
        for id in ids {
            let reading = fans.get(&id).copied();
            let input = sensors
                .iter()
                .find(|s| s.id == self.fans[&id].setting.sensor)
                .and_then(|s| s.celsius);
            let fan = self.fans.get_mut(&id).unwrap();
            // whatever its curve follows: with the card's own temperature gone, nothing would
            // notice that the card is too hot
            let watched = match fan.kind {
                FanKind::Gpu { .. } => sensors
                    .iter()
                    .any(|s| fan.kind.heeds(&id, &s.id) && s.celsius.is_some()),
                FanKind::Header { .. } => true,
            };
            let input = input.filter(|_| watched);
            fan.failsafe_step(&id, now, &self.limited, sensors);
            match step(fan, now, reading, input) {
                Ok(Some(duty)) => out.push(Action::Set(id, duty)),
                Ok(None) => {}
                Err(Stop::Release(why)) => {
                    self.fans.remove(&id);
                    out.push(Action::Release(id, why));
                }
                Err(Stop::Pause(why)) => {
                    self.fans.remove(&id);
                    out.push(Action::Pause(id, why));
                }
                Err(Stop::Forget(why)) => {
                    self.fans.remove(&id);
                    out.push(Action::Forget(id, why));
                }
            }
        }
        out
    }
}

enum Stop {
    Release(String),
    Pause(String),
    Forget(String),
}

/// One fan's step: the duty to write now, if any.
fn step(
    fan: &mut Fan,
    now: f64,
    reading: Option<FanReading>,
    input: Option<f32>,
) -> Result<Option<u8>, Stop> {
    let reading = reading.ok_or_else(|| Stop::Pause("can't read the fan back".into()))?;
    match (reading.foreign, fan.confirmed) {
        // our own write didn't show up: hand the fan back rather than leave it half-set
        (true, false) => {
            return Err(Stop::Release(
                "its read-back didn't match our write (the write didn't take, or another program changed it straight after)".into(),
            ));
        }
        // §3.5: a header goes back to its saved mode (§4); a GPU fan is left to the other
        // program (D2), since restoring it would fight that program's write
        (true, true) => {
            return Err(match fan.kind {
                FanKind::Header { .. } => Stop::Release(
                    "another program changed this header; handed back to its saved mode".into(),
                ),
                FanKind::Gpu { .. } => Stop::Forget(
                    "another program changed this fan; it was left as that program set it".into(),
                ),
            });
        }
        (false, _) => fan.confirmed |= now - fan.last_write >= fan.kind.confirm_after(),
    }
    let speed = reading
        .speed
        .ok_or_else(|| Stop::Pause("can't read the fan's speed".into()))?;
    fan.speed = Some(speed);
    // §3.3 as amended on #75: unreadable input hands it back; a merely unchanged one doesn't, as
    // whole-degree sensors can't tell a steady idle temperature from a frozen one
    let t = input.ok_or_else(|| Stop::Pause("its temperature can't be read".into()))?;
    // §3.4
    if speed > 0 {
        fan.spun = true;
        fan.zero_since = None;
    } else if fan.spun && fan.duty.is_some_and(|d| d >= FLOOR) {
        let since = *fan.zero_since.get_or_insert(now);
        if now - since >= STALL_FOR {
            return Err(Stop::Release(format!(
                "stalled: 0 RPM at {} % (best effort: NVML may report intended speed)",
                fan.duty.unwrap_or(0)
            )));
        }
    }
    // §3.7 hysteresis: follow a rise at once, a fall only by HYSTERESIS or more
    let used = match fan.used {
        Some(u) if t < u && u - t < HYSTERESIS => u,
        _ => t,
    };
    fan.used = Some(used);
    let curve = fan.setting.curve.duty(used).max(fan.floor()).min(100);
    // time the helper was held up doesn't count for the check: the fan wasn't slowed meanwhile
    let late = (now - fan.last_step - WRITE_EVERY).max(0.0);
    fan.last_step = now;
    if let Phase::ProveFollow { since, .. } = &mut fan.phase {
        *since += late;
    }
    let target = match fan.phase {
        Phase::ProveFull { baseline, since } => {
            if baseline.is_none() {
                fan.phase = Phase::ProveFull {
                    baseline: Some(speed),
                    since,
                };
            }
            match since {
                Some(s) if now - s >= PROVE_FOR => {
                    let base = baseline.unwrap_or(speed) as f32;
                    let rose = speed as f32 > base * (1.0 + REACTS) || (base == 0.0 && speed > 0);
                    fan.phase = Phase::ProveFollow {
                        since: now,
                        full: speed,
                        rose,
                    };
                    curve
                }
                _ => 100,
            }
        }
        Phase::ProveFollow { since, full, rose } => {
            if now - since >= PROVE_FOR {
                let low = fan.duty.is_some_and(|d| d < FOLLOW_BELOW);
                let followed = low && (speed as f32) < full as f32 * (1.0 - REACTS);
                if !(rose || followed) {
                    // so near the top (a high minimum, the failsafe) even a good fan hardly slows
                    let near_top = fan.duty.is_some_and(|d| d > 80);
                    let unknown = "couldn't be checked: it had to stay near full speed";
                    return Err(match near_top {
                        true if fan.failsafe.is_some() => Stop::Pause(unknown.into()),
                        true => Stop::Release(unknown.into()),
                        false => Stop::Release(
                            "writes have no effect on its speed (best effort: NVML may report \
                             intended speed)"
                                .into(),
                        ),
                    });
                }
                fan.phase = Phase::Running;
            }
            match rose || fan.phase == Phase::Running {
                true => curve,
                // it was already about as fast as it goes, as after a restart of the helper:
                // only slowing down can show that writes work, so a high curve waits
                false => curve.min(FOLLOW_AT.max(fan.floor())),
            }
        }
        Phase::Running => curve,
    };
    let target = match fan.failsafe {
        Some(_) => 100,
        None => target,
    };
    // §3.7: down by at most MAX_STEP_DOWN a second and one such write a second at most; up
    // (cooling, the failsafe) at once, whenever the last write was
    let target = match fan.duty {
        Some(d) if target < d => target.max(d.saturating_sub(MAX_STEP_DOWN)),
        _ => target,
    };
    let down = fan.duty.is_some_and(|d| target < d);
    if fan.duty == Some(target) || (down && now - fan.last_write < WRITE_EVERY - SLACK) {
        return Ok(None);
    }
    if let Phase::ProveFull {
        since: None,
        baseline,
    } = fan.phase
    {
        fan.phase = Phase::ProveFull {
            since: Some(now),
            baseline,
        };
    }
    fan.duty = Some(target);
    fan.last_write = now;
    fan.confirmed = false;
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: &str = "nvml@card1/fan0";
    /// That fan's own card.
    const TEMP: &str = "nvml@card1/temp";

    fn curve() -> Curve {
        Curve::new(vec![(70.0, 80), (40.0, 30)]).unwrap()
    }

    fn setting() -> Setting {
        Setting {
            sensor: TEMP.into(),
            curve: curve(),
            floor: 0,
        }
    }

    fn gpu(t: Option<f32>) -> Vec<Sensor> {
        vec![Sensor {
            id: TEMP.into(),
            class: SensorClass::Gpu,
            celsius: t,
        }]
    }

    fn fan(speed: Option<u32>) -> BTreeMap<String, FanReading> {
        BTreeMap::from([(
            F.into(),
            FanReading {
                speed,
                foreign: false,
            },
        )])
    }

    /// `gpu` and one more sensor.
    fn with(id: &str, class: SensorClass, t: Option<f32>) -> Vec<Sensor> {
        let mut s = gpu(Some(50.0));
        s.push(Sensor {
            id: id.into(),
            class,
            celsius: t,
        });
        s
    }

    /// A controller with a graphics card's fan F proven and running at 50 °C (47 %).
    fn running() -> (Controller, f64) {
        running_as(FanKind::Gpu { card_min: 0 })
    }

    fn running_as(kind: FanKind) -> (Controller, f64) {
        let mut c = Controller::default();
        c.enable(F, kind, setting());
        assert_eq!(c.tick(0.0, &gpu(Some(50.0)), &fan(Some(1000))), [set(100)]);
        for t in 1..5 {
            assert_eq!(c.tick(t as f64, &gpu(Some(50.0)), &fan(Some(2000))), []);
        }
        // 5 s at 100 %: the speed rose, so the curve takes over (down 10 a second)
        assert_eq!(c.tick(5.0, &gpu(Some(50.0)), &fan(Some(2000))), [set(90)]);
        let mut now = 5.0;
        for want in [80, 70, 60, 50, 47] {
            now += 1.0;
            assert_eq!(c.tick(now, &gpu(Some(50.0)), &fan(Some(1500))), [set(want)]);
        }
        assert_eq!(c.fans()[F].phase, Phase::Running);
        (c, now)
    }

    fn set(d: u8) -> Action {
        Action::Set(F.into(), d)
    }

    fn released(actions: &[Action]) -> Option<&str> {
        match actions {
            [Action::Release(id, why) | Action::Pause(id, why)] if id == F => Some(why),
            _ => None,
        }
    }

    #[test]
    fn a_curve_interpolates_and_is_flat_beyond_its_ends() {
        let c = curve();
        assert_eq!(
            [c.duty(0.0), c.duty(40.0), c.duty(55.0), c.duty(70.0)],
            [30, 30, 55, 80]
        );
        assert_eq!(c.duty(110.0), 80);
        assert!(Curve::new(vec![]).is_err());
        assert!(Curve::new(vec![(50.0, 101)]).is_err());
        assert!(Curve::new(vec![(f32::NAN, 50)]).is_err());
        assert!(Curve::new(vec![(50.0, 40), (50.0, 60)]).is_err());
    }

    #[test]
    fn floors_are_30_40_or_the_cards_own_and_the_user_only_raises_them() {
        assert_eq!(FanKind::Header { cpu_or_pump: false }.floor(), 30);
        assert_eq!(FanKind::Header { cpu_or_pump: true }.floor(), 40);
        assert_eq!(FanKind::Gpu { card_min: 45 }.floor(), 45);
        assert_eq!(FanKind::Gpu { card_min: 0 }.floor(), 30);
        let (mut c, now) = running();
        // a curve of 0 % still writes the floor
        let zero = Setting {
            curve: Curve::new(vec![(0.0, 0)]).unwrap(),
            ..setting()
        };
        assert!(c.update(F, zero.clone()));
        assert_eq!(
            c.tick(now + 1.0, &gpu(Some(50.0)), &fan(Some(900))),
            [set(37)]
        );
        assert_eq!(
            c.tick(now + 2.0, &gpu(Some(50.0)), &fan(Some(900))),
            [set(30)]
        );
        assert_eq!(c.tick(now + 3.0, &gpu(Some(50.0)), &fan(Some(900))), []);
        assert!(c.update(F, Setting { floor: 60, ..zero }));
        assert_eq!(
            c.tick(now + 4.0, &gpu(Some(50.0)), &fan(Some(900))),
            [set(60)]
        );
    }

    #[test]
    fn the_failsafe_goes_to_100_at_once_and_holds_until_30_s_cool() {
        let (mut c, now) = running();
        assert_eq!(
            c.tick(now + 1.0, &gpu(Some(85.0)), &fan(Some(1500))),
            [set(100)]
        );
        assert!(c.in_failsafe());
        // 80 °C isn't 10 below the limit: still held
        assert_eq!(c.tick(now + 2.0, &gpu(Some(80.0)), &fan(Some(2000))), []);
        let mut t = now + 3.0;
        while t < now + 3.0 + 30.0 {
            assert_eq!(c.tick(t, &gpu(Some(75.0)), &fan(Some(2000))), [], "{t}");
            t += 1.0;
        }
        // 30 s at 75 °C: back to the curve, stepping down
        assert_eq!(c.tick(t, &gpu(Some(75.0)), &fan(Some(2000))), [set(90)]);
        assert!(!c.in_failsafe());
    }

    #[test]
    fn the_failsafe_cool_timer_restarts_when_a_sensor_warms_or_goes_unreadable() {
        let header = FanKind::Header { cpu_or_pump: false };
        let (mut c, now) = running_as(header);
        c.tick(now + 1.0, &gpu(Some(90.0)), &fan(Some(1500)));
        let other = |t| with("nvme@nvme0/temp1", SensorClass::Nvme, t);
        for i in 0..25 {
            c.tick(now + 2.0 + i as f64, &other(Some(40.0)), &fan(Some(2000)));
        }
        c.tick(now + 27.0, &other(None), &fan(Some(2000)));
        for i in 0..29 {
            c.tick(now + 28.0 + i as f64, &other(Some(40.0)), &fan(Some(2000)));
        }
        assert!(c.in_failsafe(), "an unreadable sensor restarted the 30 s");
    }

    /// #481: the card's fan can't cool the processor or another card, a header's may.
    #[test]
    fn a_card_fan_heeds_only_its_own_card_and_a_header_everything() {
        let gpu_fan = FanKind::Gpu { card_min: 0 };
        let header = FanKind::Header { cpu_or_pump: false };
        for (id, class, hot) in [
            ("coretemp@coretemp.0/temp1", SensorClass::Cpu, 95.0),
            ("gigabyte_wmi@wmi/temp3", SensorClass::Board, 96.0),
            ("nvme@nvme0/temp1", SensorClass::Nvme, 80.0),
            ("nvml@card10/temp", SensorClass::Gpu, 95.0),
        ] {
            let (mut c, now) = running_as(gpu_fan);
            for i in 1..5 {
                let out = c.tick(
                    now + i as f64,
                    &with(id, class, Some(hot)),
                    &fan(Some(1500)),
                );
                assert_eq!(out, [], "{id}");
            }
            assert!(!c.in_failsafe(), "{id}");
            let (mut c, now) = running_as(header);
            let out = c.tick(now + 1.0, &with(id, class, Some(hot)), &fan(Some(1500)));
            assert_eq!(out, [set(100)], "{id}");
            assert!(c.in_failsafe(), "{id}");
        }
        // its own card counts also when the curve follows another sensor
        let (mut c, now) = running();
        let cpu = "coretemp@coretemp.0/temp1";
        let follows = Setting {
            sensor: cpu.into(),
            ..setting()
        };
        c.update(F, follows);
        let mut s = with(cpu, SensorClass::Cpu, Some(50.0));
        assert_eq!(c.tick(now + 1.0, &s, &fan(Some(1500))), []);
        s[0].celsius = Some(85.0);
        assert_eq!(c.tick(now + 2.0, &s, &fan(Some(1500))), [set(100)]);
    }

    /// #481: nobody watches a card whose own temperature is gone, so its fan goes back.
    #[test]
    fn a_card_fan_goes_back_when_its_own_card_cant_be_read() {
        let cpu = "coretemp@coretemp.0/temp1";
        let sensors = |own: Option<Option<f32>>| {
            let mut s = with(cpu, SensorClass::Cpu, Some(50.0));
            match own {
                Some(t) => s[0].celsius = t,
                None => _ = s.remove(0),
            }
            s
        };
        for (kind, stays) in [
            (FanKind::Gpu { card_min: 0 }, false),
            (FanKind::Header { cpu_or_pump: false }, true),
        ] {
            for gone in [Some(None), None] {
                let (mut c, now) = running_as(kind);
                let follows = Setting {
                    sensor: cpu.into(),
                    ..setting()
                };
                c.update(F, follows);
                let own = sensors(Some(Some(50.0)));
                assert_eq!(c.tick(now + 1.0, &own, &fan(Some(1500))), []);
                let out = c.tick(now + 2.0, &sensors(gone), &fan(Some(1500)));
                match stays {
                    true => assert_eq!(out, [], "{gone:?}"),
                    false => assert!(
                        released(&out).is_some_and(|w| w.contains("temperature can't be read")),
                        "{gone:?}: {out:?}"
                    ),
                }
                assert_eq!(c.fans().contains_key(F), stays, "{gone:?}");
            }
        }
    }

    #[test]
    fn a_hot_card_sends_only_its_own_fans_to_full_speed() {
        const F2: &str = "nvml@card2/fan0";
        const TEMP2: &str = "nvml@card2/temp";
        let (mut c, now) = running();
        let second = Setting {
            sensor: TEMP2.into(),
            ..setting()
        };
        c.enable(F2, FanKind::Gpu { card_min: 0 }, second);
        let mut speeds = fan(Some(1500));
        speeds.insert(F2.into(), speeds[F]);
        let hot = with(TEMP2, SensorClass::Gpu, Some(90.0));
        for i in 1..20 {
            // the second fan's speed rises, so its writes are proven
            speeds.get_mut(F2).unwrap().speed = Some(1500 + 100 * i);
            c.tick(now + f64::from(i), &hot, &speeds);
        }
        assert!(c.in_failsafe());
        let duties = [F, F2].map(|id| c.fans()[id].duty);
        assert_eq!(duties, [Some(47), Some(100)]);
        // no longer in the failsafe once the fan it held is released
        c.release(F2, "test");
        assert!(!c.in_failsafe());
    }

    #[test]
    fn a_fan_whose_speed_never_reacts_is_released() {
        let mut c = Controller::default();
        c.enable(F, FanKind::Gpu { card_min: 0 }, setting());
        let mut out = Vec::new();
        for t in 0..20 {
            out = c.tick(t as f64, &gpu(Some(50.0)), &fan(Some(1000)));
            if !out.is_empty() && !matches!(out[0], Action::Set(..)) {
                break;
            }
        }
        assert!(released(&out).unwrap().contains("no effect"), "{out:?}");
        assert!(c.fans().is_empty());
    }

    #[test]
    fn a_fan_already_at_full_speed_proves_itself_by_slowing_down() {
        let mut c = Controller::default();
        c.enable(F, FanKind::Gpu { card_min: 0 }, setting());
        for t in 0..=5 {
            c.tick(t as f64, &gpu(Some(50.0)), &fan(Some(2000)));
        }
        for t in 6..=10 {
            c.tick(t as f64, &gpu(Some(50.0)), &fan(Some(1200)));
        }
        assert_eq!(c.fans()[F].phase, Phase::Running);
    }

    /// #409: "Full speed" taken back by a helper that has just restarted. The fan still runs at
    /// the top, so nothing can rise, and the curve alone would never let it slow down.
    #[test]
    fn a_full_speed_curve_is_proven_on_a_fan_that_still_runs_at_the_top() {
        let full = Setting {
            curve: Curve::new(vec![(0.0, 100)]).unwrap(),
            ..setting()
        };
        // how fast the fan follows its duty: a slow one, and one that ignores it
        let (stuck, unknown) = ("writes have no effect", "couldn't be checked");
        for (follows, card_min, stop) in [
            (0.15, 30, None),
            (0.15, 75, None),
            (0.0, 30, Some(stuck)),
            (0.15, 88, Some(unknown)),
            (0.15, 95, Some(unknown)),
        ] {
            let mut c = Controller::default();
            c.enable(F, FanKind::Gpu { card_min }, full.clone());
            let (mut rpm, mut duty, mut lowest, mut why) = (3379.0, 100, 100, None);
            for t in 0..=14 {
                let out = c.tick(t as f64, &gpu(Some(45.0)), &fan(Some(rpm as u32)));
                why = why.or(released(&out).map(String::from));
                if let [Action::Set(_, d)] = out[..] {
                    (duty, lowest) = (d, lowest.min(d));
                }
                rpm += (3379.0 * duty as f32 / 100.0 - rpm) * follows;
            }
            assert_eq!(lowest, FOLLOW_AT.max(card_min), "never below the floor");
            match stop {
                None => {
                    assert_eq!(why, None);
                    assert_eq!(c.fans()[F].phase, Phase::Running);
                    assert_eq!(duty, 100, "back at its curve");
                }
                Some(s) => assert!(why.unwrap().starts_with(s), "minimum {card_min}"),
            }
        }
    }

    /// #561: rounds that come late during the check don't make a healthy fan look stuck.
    #[test]
    fn a_check_that_was_held_up_takes_longer() {
        for (follows, stays) in [(0.15, true), (0.0, false)] {
            for held in 5..=10 {
                let mut c = Controller::default();
                c.enable(F, FanKind::Gpu { card_min: 30 }, setting());
                let (mut rpm, mut duty, mut why) = (3379.0, 100, None);
                for t in 0..=16 {
                    let now = if t > held { t + 3 } else { t };
                    let out = c.tick(now.into(), &gpu(Some(45.0)), &fan(Some(rpm as u32)));
                    why = why.or(released(&out).map(String::from));
                    if let [Action::Set(_, d)] = out[..] {
                        duty = d;
                    }
                    rpm += (3379.0 * duty as f32 / 100.0 - rpm) * follows;
                }
                assert_eq!(why.is_none(), stays, "{held}: {why:?}");
            }
        }
    }

    /// The RTX 4060 Ti's fan 0 from standstill, as read in #195's live step. The speed after
    /// 5 s is held, so the slow rise alone has to prove the writes.
    #[test]
    fn a_stopped_fan_that_ramps_up_slowly_is_proven() {
        let mut c = Controller::default();
        c.enable(F, FanKind::Gpu { card_min: 30 }, setting());
        for (t, rpm) in [0, 1473, 1974, 2469, 2776].into_iter().enumerate() {
            let want: &[Action] = if t == 0 { &[set(100)] } else { &[] };
            assert_eq!(c.tick(t as f64, &gpu(Some(38.0)), &fan(Some(rpm))), want);
        }
        for t in 5..=10 {
            let out = c.tick(t as f64, &gpu(Some(38.0)), &fan(Some(2990)));
            assert_eq!(released(&out), None, "{t} s");
        }
        assert_eq!(c.fans()[F].phase, Phase::Running);
    }

    #[test]
    fn a_stall_after_spinning_is_released_after_5_s() {
        let (mut c, now) = running();
        for i in 1..5 {
            assert_eq!(c.tick(now + i as f64, &gpu(Some(50.0)), &fan(Some(0))), []);
        }
        let out = c.tick(now + 6.0, &gpu(Some(50.0)), &fan(Some(0)));
        assert!(released(&out).unwrap().starts_with("stalled"), "{out:?}");
    }

    #[test]
    fn unreadable_input_and_a_foreign_writer_end_control() {
        let (mut c, now) = running();
        let out = c.tick(now + 1.0, &gpu(None), &fan(Some(1500)));
        assert!(released(&out).unwrap().contains("temperature"));

        let (mut c, now) = running();
        let out = c.tick(now + 1.0, &gpu(Some(50.0)), &fan(None));
        assert!(released(&out).unwrap().contains("speed"));

        let (mut c, now) = running();
        let out = c.tick(now + 1.0, &gpu(Some(50.0)), &BTreeMap::new());
        assert!(released(&out).unwrap().contains("read the fan back"));

        let foreign = BTreeMap::from([(
            F.into(),
            FanReading {
                speed: Some(1500),
                foreign: true,
            },
        )]);
        // right after our write: the write didn't take, so the fan is restored
        let (mut c, now) = running();
        let out = c.tick(now + 1.0, &gpu(Some(50.0)), &foreign);
        assert!(released(&out).unwrap().contains("didn't take"), "{out:?}");
        // after a read confirmed our write: someone else, left alone
        let (mut c, now) = running();
        assert_eq!(c.tick(now + 1.0, &gpu(Some(50.0)), &fan(Some(1500))), []);
        let out = c.tick(now + 2.0, &gpu(Some(50.0)), &foreign);
        assert!(
            matches!(&out[..], [Action::Forget(id, _)] if id == F),
            "{out:?}"
        );
    }

    #[test]
    fn a_header_changed_by_another_program_is_handed_back_not_forgotten() {
        let mut c = Controller::default();
        c.enable(F, FanKind::Header { cpu_or_pump: false }, setting());
        let foreign = BTreeMap::from([(
            F.into(),
            FanReading {
                speed: Some(1500),
                foreign: true,
            },
        )]);
        assert_eq!(c.tick(0.0, &gpu(Some(50.0)), &fan(Some(1000))), [set(100)]);
        // 1 s later the read may still be the chip's cache: it doesn't confirm the write
        c.tick(1.0, &gpu(Some(50.0)), &fan(Some(2000)));
        assert!(!c.fans()[F].confirmed);
        c.tick(2.0, &gpu(Some(50.0)), &fan(Some(2000)));
        assert!(c.fans()[F].confirmed);
        let out = c.tick(3.0, &gpu(Some(50.0)), &foreign);
        assert!(released(&out).unwrap().contains("saved mode"), "{out:?}");
    }

    /// The dropped stale rule (#75 §3.3 amended): a whole-degree cool-down, then a flat idle,
    /// keeps control.
    #[test]
    fn a_cool_down_then_a_steady_idle_keeps_control() {
        let (mut c, mut now) = running();
        for i in 0..=40 {
            now += 1.0;
            let t = (60.0 - (22.0 * i as f32 / 40.0)).round();
            c.tick(now, &gpu(Some(t)), &fan(Some(1500)));
        }
        for _ in 0..300 {
            now += 1.0;
            c.tick(now, &gpu(Some(38.0)), &fan(Some(900)));
        }
        assert_eq!(c.fans()[F].phase, Phase::Running);
        assert_eq!(c.fans()[F].duty, Some(30));
    }

    #[test]
    fn a_vanished_limited_sensor_holds_the_failsafe() {
        let (mut c, now) = running_as(FanKind::Header { cpu_or_pump: false });
        let with_nvme = |t| with("nvme@nvme0/temp1", SensorClass::Nvme, Some(t));
        c.tick(now + 1.0, &with_nvme(80.0), &fan(Some(1500)));
        assert!(c.in_failsafe());
        for i in 2..60 {
            c.tick(now + i as f64, &gpu(Some(50.0)), &fan(Some(2000)));
        }
        assert!(
            c.in_failsafe(),
            "the drive vanished: it can't show it cooled down"
        );
        for i in 60..95 {
            c.tick(now + i as f64, &with_nvme(40.0), &fan(Some(2000)));
        }
        assert!(!c.in_failsafe());
    }

    #[test]
    fn hysteresis_holds_a_small_fall_and_follows_any_rise() {
        let (mut c, now) = running();
        assert_eq!(c.tick(now + 1.0, &gpu(Some(48.5)), &fan(Some(1500))), []);
        assert_eq!(
            c.tick(now + 2.0, &gpu(Some(52.0)), &fan(Some(1500))),
            [set(50)]
        );
        assert_eq!(
            c.tick(now + 3.0, &gpu(Some(50.0)), &fan(Some(1500))),
            [set(47)]
        );
    }

    #[test]
    fn at_most_one_write_down_a_second_and_up_at_once() {
        let (mut c, now) = running();
        // a late tick wrote 47 % half a second ago: the failsafe's 100 % still goes out now
        assert_eq!(
            c.tick(now + 0.5, &gpu(Some(85.0)), &fan(Some(1500))),
            [set(100)]
        );
        // stepping down waits a second after the last write
        let (mut c, now) = running();
        let cooler = Setting {
            curve: Curve::new(vec![(0.0, 0)]).unwrap(),
            ..setting()
        };
        c.update(F, cooler);
        assert_eq!(c.tick(now + 0.5, &gpu(Some(50.0)), &fan(Some(1500))), []);
        assert_eq!(
            c.tick(now + 1.0, &gpu(Some(50.0)), &fan(Some(1500))),
            [set(37)]
        );
    }

    /// Every way a fan leaves control: no path ends with the fan still at a written duty
    /// and nobody watching it.
    #[test]
    fn every_error_ends_in_release_forget_or_full_speed() {
        type Case = (&'static str, Option<f32>, Option<FanReading>);
        let ok = |speed| {
            Some(FanReading {
                speed,
                foreign: false,
            })
        };
        let cases: [Case; 5] = [
            ("unreadable temperature", None, ok(Some(1500))),
            ("unreadable speed", Some(50.0), ok(None)),
            ("no reading", Some(50.0), None),
            ("stall", Some(50.0), ok(Some(0))),
            ("hot", Some(95.0), ok(Some(1500))),
        ];
        for (name, t, reading) in cases {
            let (mut c, now) = running();
            let readings: BTreeMap<_, _> =
                reading.map(|r| (F.to_string(), r)).into_iter().collect();
            let mut all = Vec::new();
            for i in 1..=8 {
                all.extend(c.tick(now + i as f64, &gpu(t), &readings));
            }
            let ended = all.iter().any(|a| {
                matches!(
                    a,
                    Action::Release(..) | Action::Pause(..) | Action::Forget(..)
                ) || *a == set(100)
            });
            assert!(ended, "{name}: {all:?}");
            if c.fans().contains_key(F) {
                assert_eq!(c.fans()[F].duty, Some(100), "{name}");
            }
        }
    }
}
