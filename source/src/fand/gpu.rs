//! NVIDIA GPU fans through NVML (#186).
//!
//! `Gpu` is the slice of NVML the helper uses: `NvmlGpu` over the shared loader (`nvml.rs`),
//! and a fake in the tests.

use super::Backend;
use super::control::{FanKind, FanReading, Sensor, SensorClass};
use crate::nvml::{Api, Nvml};
use std::io;

/// `NVML_FAN_POLICY_MANUAL`; 0 is the driver's own temperature control.
pub const POLICY_MANUAL: u32 = 1;

#[derive(Clone, Debug, PartialEq)]
pub struct GpuFan {
    /// The card's PCI bus id, as `/proc/driver/nvidia/gpus` lists it, e.g. `0000:01:00.0`: stable across boots, unlike an index.
    pub pci: String,
    pub fan: u32,
    /// The lowest speed the card lets a user set (`nvmlDeviceGetMinMaxFanSpeed`), in %.
    pub min: u8,
}

pub trait Gpu {
    fn fans(&mut self) -> io::Result<Vec<GpuFan>>;
    /// The GPU core temperature in °C.
    fn temperature(&mut self, pci: &str) -> io::Result<u32>;
    /// RPM, or the speed in % where the card has no RPM read.
    fn speed(&mut self, pci: &str, fan: u32) -> io::Result<u32>;
    /// The fan control policy and the target speed in %.
    fn policy_and_target(&mut self, pci: &str, fan: u32) -> io::Result<(u32, u32)>;
    /// `nvmlDeviceSetFanSpeed_v2`: also switches the fan to manual.
    fn set_speed(&mut self, pci: &str, fan: u32, percent: u32) -> io::Result<()>;
    /// `nvmlDeviceSetDefaultFanSpeed_v2`: back to the driver's own control.
    fn set_default(&mut self, pci: &str, fan: u32) -> io::Result<()>;
}

/// The real cards, through NVML. GPUs are the ones `/proc/driver/nvidia/gpus` lists.
pub struct NvmlGpu<N = Nvml> {
    nvml: N,
    /// The GPUs listed when the fans were read, and those fans: read again only when the list
    /// changes (at boot the driver may still be adding GPUs).
    fans: Option<(Vec<String>, Vec<GpuFan>)>,
    /// Per fan, whether it has an RPM read; decided at its first read, so one fan's readings
    /// are never a mix of RPM and %.
    rpm: std::collections::BTreeMap<(String, u32), bool>,
    /// GPUs whose fan list failed, each noted once.
    noted: std::collections::BTreeSet<String>,
}

impl NvmlGpu {
    /// `NotFound` without the NVIDIA driver's NVML.
    pub fn load() -> io::Result<NvmlGpu> {
        Ok(NvmlGpu::new(crate::nvml::load()?))
    }
}

/// What takes more than passing a call on, over any `Api`, so tests run it on a fake.
impl<N: Api> NvmlGpu<N> {
    fn new(nvml: N) -> Self {
        NvmlGpu {
            nvml,
            fans: None,
            rpm: Default::default(),
            noted: Default::default(),
        }
    }

    /// The fans of the cards `gpus`.
    fn fans_of(&mut self, gpus: Vec<String>) -> Vec<GpuFan> {
        if let Some((of, fans)) = &self.fans
            && *of == gpus
        {
            return fans.clone();
        }
        let mut out = Vec::new();
        // one GPU's error skips that GPU only; the list is kept once every GPU has answered
        let mut all = true;
        for pci in gpus.clone() {
            let n = match self.nvml.num_fans(&pci) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Unsupported => 0, // fanless
                Err(e) => {
                    if self.noted.insert(pci.clone()) {
                        eprintln!("rgbgui-fand: GPU {pci} skipped for now: {e}");
                    }
                    all = false;
                    continue;
                }
            };
            // unknown: the hard floor (30 %) applies, and a write below the card's own minimum
            // fails, which releases the fan
            let min = self.nvml.min_max_fan_duty(&pci).map_or(0, |(lo, _)| lo);
            out.extend((0..n).map(|fan| GpuFan {
                pci: pci.clone(),
                fan,
                min: u8::try_from(min.min(100)).unwrap_or(100),
            }));
        }
        if all {
            self.fans = Some((gpus, out.clone()));
        }
        out
    }

    /// RPM, or % where the card has no RPM read.
    fn rpm_or_duty(&mut self, pci: &str, fan: u32) -> io::Result<u32> {
        let key = (pci.to_string(), fan);
        if self.rpm.get(&key) != Some(&false) {
            match self.nvml.fan_rpm(pci, fan) {
                Ok(v) => {
                    self.rpm.insert(key, true);
                    return Ok(v);
                }
                // only a missing RPM read falls back to %; any other error is an unreadable fan
                Err(e)
                    if e.kind() == io::ErrorKind::Unsupported && !self.rpm.contains_key(&key) =>
                {
                    self.rpm.insert(key, false);
                }
                Err(e) => return Err(e),
            }
        }
        self.nvml.fan_duty(pci, fan)
    }
}

impl Gpu for NvmlGpu {
    fn fans(&mut self) -> io::Result<Vec<GpuFan>> {
        let dir = std::path::Path::new(crate::devices::fans::NVIDIA_GPUS);
        Ok(self.fans_of(crate::devices::fans::gpus(dir)))
    }
    fn temperature(&mut self, pci: &str) -> io::Result<u32> {
        self.nvml.temperature(pci)
    }
    fn speed(&mut self, pci: &str, fan: u32) -> io::Result<u32> {
        self.rpm_or_duty(pci, fan)
    }
    fn policy_and_target(&mut self, pci: &str, fan: u32) -> io::Result<(u32, u32)> {
        Ok((
            self.nvml.fan_policy(pci, fan)?,
            self.nvml.target_fan_duty(pci, fan)?,
        ))
    }
    fn set_speed(&mut self, pci: &str, fan: u32, percent: u32) -> io::Result<()> {
        self.nvml.set_fan_duty(pci, fan, percent)
    }
    fn set_default(&mut self, pci: &str, fan: u32) -> io::Result<()> {
        self.nvml.set_default_fan_duty(pci, fan)
    }
}

pub struct Nvidia<G: Gpu> {
    gpu: G,
}

impl<G: Gpu> Nvidia<G> {
    pub fn new(gpu: G) -> Self {
        Nvidia { gpu }
    }
}

/// `nvml@<pci>/fanN` to the card and fan index.
fn parse(id: &str) -> io::Result<(&str, u32)> {
    id.strip_prefix("nvml@")
        .and_then(|rest| rest.rsplit_once("/fan"))
        .and_then(|(pci, n)| Some((pci, n.parse().ok()?)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{id}: not a GPU fan")))
}

impl<G: Gpu> Backend for Nvidia<G> {
    fn owns(&self, id: &str) -> bool {
        id.starts_with("nvml@")
    }

    fn fans(&mut self) -> Vec<(String, FanKind)> {
        self.gpu
            .fans()
            .unwrap_or_default()
            .into_iter()
            .map(|f| {
                (
                    format!("nvml@{}/fan{}", f.pci, f.fan),
                    FanKind::Gpu { card_min: f.min },
                )
            })
            .collect()
    }

    fn sensors(&mut self) -> Vec<Sensor> {
        let mut cards: Vec<String> = self
            .gpu
            .fans()
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.pci)
            .collect();
        cards.dedup();
        cards
            .into_iter()
            .map(|pci| Sensor {
                celsius: self.gpu.temperature(&pci).ok().map(|t| t as f32),
                id: format!("nvml@{pci}/temp"),
                class: SensorClass::Gpu,
            })
            .collect()
    }

    /// Someone else drives the fan when its policy is no longer manual, or its target isn't
    /// the speed we last set.
    fn read(&mut self, id: &str, last: Option<u8>) -> io::Result<FanReading> {
        let (pci, fan) = parse(id)?;
        let (policy, target) = self.gpu.policy_and_target(pci, fan)?;
        let foreign =
            last.is_some_and(|d| policy != POLICY_MANUAL || target.abs_diff(u32::from(d)) > 1);
        Ok(FanReading {
            speed: self.gpu.speed(pci, fan).ok(),
            foreign,
        })
    }

    fn save(&mut self, id: &str) -> io::Result<String> {
        parse(id)?;
        Ok("default".into())
    }

    fn set(&mut self, id: &str, duty: u8) -> io::Result<()> {
        let (pci, fan) = parse(id)?;
        self.gpu.set_speed(pci, fan, u32::from(duty.min(100)))
    }

    fn restore(&mut self, id: &str, saved: &str) -> io::Result<()> {
        let (pci, fan) = parse(id)?;
        if saved != "default" {
            return Err(io::Error::other(format!("{id}: bad saved state {saved:?}")));
        }
        self.gpu.set_default(pci, fan)
    }

    fn automatic(&mut self, id: &str) -> io::Result<bool> {
        let (pci, fan) = parse(id)?;
        Ok(self.gpu.policy_and_target(pci, fan)?.0 != POLICY_MANUAL)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A fake card with two fans whose speed follows the duty (RPM = 30 × %), and a log of
    /// every write. `stuck` makes writes have no effect; `fail` makes every call fail.
    #[derive(Clone, Default)]
    pub(crate) struct FakeGpu {
        pub(crate) s: Rc<RefCell<FakeState>>,
    }

    #[derive(Default)]
    pub(crate) struct FakeState {
        pub(crate) temp: u32,
        /// Per fan: (policy, target %).
        pub(crate) fans: [(u32, u32); 2],
        pub(crate) writes: Vec<String>,
        pub(crate) stuck: bool,
        pub(crate) fail: bool,
        /// Only `set_default` fails.
        pub(crate) fail_default: bool,
        /// Only `speed` fails.
        pub(crate) fail_speed: bool,
        /// `set_default` works, but the fan still reads as before.
        pub(crate) slow_default: bool,
    }

    pub(crate) const PCI: &str = "0000:01:00.0";

    impl FakeGpu {
        pub(crate) fn new(temp: u32) -> FakeGpu {
            let g = FakeGpu::default();
            g.s.borrow_mut().temp = temp;
            g.s.borrow_mut().fans = [(0, 40), (0, 40)];
            g
        }
        fn check(&self) -> io::Result<()> {
            match self.s.borrow().fail {
                true => Err(io::Error::other("NVML_ERROR_GPU_IS_LOST")),
                false => Ok(()),
            }
        }
    }

    impl Gpu for FakeGpu {
        fn fans(&mut self) -> io::Result<Vec<GpuFan>> {
            self.check()?;
            Ok((0..2)
                .map(|fan| GpuFan {
                    pci: PCI.into(),
                    fan,
                    min: 30,
                })
                .collect())
        }
        fn temperature(&mut self, _: &str) -> io::Result<u32> {
            self.check()?;
            Ok(self.s.borrow().temp)
        }
        fn speed(&mut self, _: &str, fan: u32) -> io::Result<u32> {
            self.check()?;
            if self.s.borrow().fail_speed {
                return Err(io::Error::other("NVML_ERROR_UNKNOWN"));
            }
            Ok(30 * self.s.borrow().fans[fan as usize].1)
        }
        fn policy_and_target(&mut self, _: &str, fan: u32) -> io::Result<(u32, u32)> {
            self.check()?;
            Ok(self.s.borrow().fans[fan as usize])
        }
        fn set_speed(&mut self, pci: &str, fan: u32, percent: u32) -> io::Result<()> {
            self.check()?;
            let mut s = self.s.borrow_mut();
            s.writes
                .push(format!("SetFanSpeed_v2({pci}, {fan}, {percent})"));
            if !s.stuck {
                s.fans[fan as usize] = (POLICY_MANUAL, percent);
            }
            Ok(())
        }
        fn set_default(&mut self, pci: &str, fan: u32) -> io::Result<()> {
            self.check()?;
            let mut s = self.s.borrow_mut();
            if s.fail_default {
                return Err(io::Error::other("NVML_ERROR_UNKNOWN"));
            }
            s.writes
                .push(format!("SetDefaultFanSpeed_v2({pci}, {fan})"));
            if !s.slow_default {
                s.fans[fan as usize] = (0, 40);
            }
            Ok(())
        }
    }

    #[test]
    fn gpu_fans_are_named_by_pci_id_and_read_back() {
        let g = FakeGpu::new(50);
        let mut n = Nvidia::new(g.clone());
        let fans = n.fans();
        assert_eq!(
            fans[1],
            (format!("nvml@{PCI}/fan1"), FanKind::Gpu { card_min: 30 })
        );
        assert_eq!(n.sensors()[0].id, format!("nvml@{PCI}/temp"));
        assert_eq!(n.sensors().len(), 1);
        let id = &fans[0].0;
        n.set(id, 55).unwrap();
        assert_eq!(
            n.read(id, Some(55)).unwrap(),
            FanReading {
                speed: Some(1650),
                foreign: false
            }
        );
        let saved = n.save(id).unwrap();
        n.restore(id, &saved).unwrap();
        assert_eq!(
            g.s.borrow().writes,
            [
                format!("SetFanSpeed_v2({PCI}, 0, 55)"),
                format!("SetDefaultFanSpeed_v2({PCI}, 0)")
            ]
        );
        assert!(n.restore(id, "enable=2").is_err());
        assert!(!n.owns("it8689@it87.2624/pwm1") && n.owns(id));
    }

    #[test]
    fn a_policy_back_to_auto_or_another_target_is_someone_else() {
        let g = FakeGpu::new(50);
        let mut n = Nvidia::new(g.clone());
        let id = format!("nvml@{PCI}/fan0");
        n.set(&id, 60).unwrap();
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 75);
        assert!(n.read(&id, Some(60)).unwrap().foreign);
        g.s.borrow_mut().fans[0] = (0, 60);
        assert!(n.read(&id, Some(60)).unwrap().foreign);
        assert!(!n.read(&id, None).unwrap().foreign);
    }

    /// NVML with a card of two fans ("a") and another one ("b").
    struct FakeNvml {
        /// Card "b"'s number of fans.
        b: Result<u32, io::ErrorKind>,
        rpm: Result<u32, io::ErrorKind>,
    }
    impl Api for FakeNvml {
        fn name(&self, _: &str) -> io::Result<String> {
            unreachable!()
        }
        fn temperature(&self, _: &str) -> io::Result<u32> {
            unreachable!()
        }
        fn num_fans(&self, gpu: &str) -> io::Result<u32> {
            if gpu == "a" { Ok(2) } else { Ok(self.b?) }
        }
        fn min_max_fan_duty(&self, _: &str) -> io::Result<(u32, u32)> {
            Ok((35, 100))
        }
        fn fan_duty(&self, _: &str, _: u32) -> io::Result<u32> {
            Ok(40)
        }
        fn fan_rpm(&self, _: &str, _: u32) -> io::Result<u32> {
            Ok(self.rpm?)
        }
    }

    #[test]
    fn each_cards_fans_are_listed_whatever_the_other_answers() {
        let list = |g: &mut NvmlGpu<FakeNvml>| -> Vec<_> {
            let fans = g.fans_of(vec!["a".into(), "b".into()]);
            fans.into_iter().map(|f| (f.pci, f.fan, f.min)).collect()
        };
        let a = [("a".to_string(), 0, 35), ("a".to_string(), 1, 35)];
        let mut g = NvmlGpu::new(FakeNvml {
            b: Err(io::ErrorKind::Other),
            rpm: Ok(0),
        });
        assert_eq!(list(&mut g), a);
        // not kept while a card hasn't answered
        g.nvml.b = Ok(1);
        assert_eq!(list(&mut g)[..2], a);
        assert_eq!(list(&mut g)[2..], [("b".to_string(), 0, 35)]);
        // kept from then on
        g.nvml.b = Err(io::ErrorKind::Other);
        assert_eq!(list(&mut g).len(), 3);
        // a fanless card has answered, too
        let mut g = NvmlGpu::new(FakeNvml {
            b: Err(io::ErrorKind::Unsupported),
            rpm: Ok(0),
        });
        assert_eq!(list(&mut g), a);
        assert!(g.fans.is_some());
    }

    #[test]
    fn a_fans_speeds_are_all_rpm_or_all_percent() {
        let unsupported = Err(io::ErrorKind::Unsupported);
        let mut g = NvmlGpu::new(FakeNvml {
            b: Ok(0),
            rpm: Ok(1200),
        });
        assert_eq!(g.rpm_or_duty("a", 0).unwrap(), 1200);
        g.nvml.rpm = unsupported;
        assert!(g.rpm_or_duty("a", 0).is_err(), "not 40 %");
        // a fan without an RPM read stays on %
        assert_eq!(g.rpm_or_duty("a", 1).unwrap(), 40);
        g.nvml.rpm = Ok(1200);
        assert_eq!(g.rpm_or_duty("a", 1).unwrap(), 40);
        assert_eq!(g.rpm_or_duty("a", 0).unwrap(), 1200);
        // any other error decides nothing
        g.nvml.rpm = Err(io::ErrorKind::Other);
        assert!(g.rpm_or_duty("b", 0).is_err());
        g.nvml.rpm = Ok(900);
        assert_eq!(g.rpm_or_duty("b", 0).unwrap(), 900);
    }

    /// #195's first live step, run by the user who watches and listens, through the stack the
    /// helper ships: `Nvidia::new(NvmlGpu::load())`. GPU `0000:01:00.0`'s fan 0 goes to 100 %
    /// with the backend's `set` for 10 s (read every 0.5 s, to show whether the speed ramps or
    /// jumps), then back to the driver's default with the backend's `restore` (the helper's
    /// release path). The hand-back guard exists the moment the write succeeds, and also runs
    /// on a panic, Ctrl-C, Ctrl-\\, SIGTERM or SIGHUP. Writes need root with CAP_SYS_ADMIN.
    /// Passed on 2026-12-24 on an RTX 4060 Ti: the speed ramps (2990 RPM after 5 s, 3379 after
    /// 10 s), and the hand-back works. Fan 1 was tried through the
    /// helper on 2026-12-30.
    ///
    /// `RGBGUI_FAN_STEP=read`: the read-only phase only (for the unit's sandbox, step (d)).
    /// `RGBGUI_FAN_STEP=restore`: only hand the fan back, for a one-line fix.
    ///
    /// `RGBGUI_LIVE_WRITE=fand::gpu::tests::fan_live <test binary> fand::gpu::tests::fan_live --exact --ignored --nocapture`
    #[test]
    #[ignore]
    fn fan_live() {
        use crate::fand::Backend;
        use std::io::Write as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        if !crate::devices::live_write_opt_in("fand::gpu::tests::fan_live") {
            return;
        }
        static STOP: AtomicBool = AtomicBool::new(false);
        extern "C" fn on_signal(_: libc::c_int) {
            STOP.store(true, Ordering::SeqCst);
        }
        // an interrupt ends the watch early (or stops before the write), and the guard still
        // hands the fan back
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            // SAFETY: a handler that only stores to an atomic; sigaction is zero-initialised.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(sig, &action, std::ptr::null_mut());
            }
        }
        // never panics on a closed stdout: the hand-back must still run
        fn say(text: &str) {
            let _ = writeln!(io::stdout(), "{text}");
        }
        const GPU: &str = "0000:01:00.0";
        const FAN: u32 = 0;
        let id = format!("nvml@{GPU}/fan{FAN}");
        let step = std::env::var("RGBGUI_FAN_STEP").unwrap_or_default();
        // a mistyped mode must never fall through to the write
        assert!(
            matches!(step.as_str(), "" | "read" | "restore"),
            "RGBGUI_FAN_STEP={step:?}: use read, restore or nothing; nothing written"
        );

        // the shipped stack: everything the helper itself reads and writes goes through here
        let mut fans = Nvidia::new(NvmlGpu::load().expect("NVML"));
        // a second, read-only handle for the printed diagnostics (policy, target, duty, RPM)
        let diag = crate::nvml::load().expect("NVML");
        let show = |when: &str| {
            say(&format!(
                "{when}: policy {:?}, target {:?} %, duty {:?} %, rpm {:?}, {:?} °C",
                diag.fan_policy(GPU, FAN).ok(),
                diag.target_fan_duty(GPU, FAN).ok(),
                diag.fan_duty(GPU, FAN).ok(),
                diag.fan_rpm(GPU, FAN).ok(),
                diag.temperature(GPU).ok(),
            ))
        };
        // the emergency hand-back first, before anything that could stop it: it needs only the
        // handle and the backend's restore
        if step == "restore" {
            say(&format!(
                "hand back: restore({id}, \"default\") -> nvmlDeviceSetDefaultFanSpeed_v2({GPU}, {FAN})"
            ));
            say(&format!("-> {:?}", fans.restore(&id, "default")));
            show("after");
            assert_eq!(
                diag.fan_policy(GPU, FAN).ok(),
                Some(0),
                "not back to the driver's control"
            );
            return;
        }
        let offered = fans.fans();
        say(&format!("offered: {offered:?}"));
        say(&format!("sensors: {:?}", fans.sensors()));
        say(&format!("read {id}: {:?}", fans.read(&id, None)));
        // offered with the card's own minimum (GetMinMaxFanSpeed), which the floor builds on
        let card_min = diag
            .min_max_fan_duty(GPU)
            .ok()
            .map(|(lo, _)| lo.min(100) as u8);
        let kind = offered.iter().find(|(f, _)| *f == id).map(|(_, k)| *k);
        assert!(kind.is_some(), "{id} not offered");
        if let Some(min) = card_min {
            assert_eq!(kind, Some(FanKind::Gpu { card_min: min }), "{id}");
        }
        show("before");
        if step == "read" {
            return;
        }
        let saved = fans.save(&id).expect("save");
        if STOP.load(Ordering::SeqCst) {
            say("interrupted before the write: nothing written");
            return;
        }

        /// Hands the fan back first, then reports; runs on every way out once the write took.
        struct HandBack<'a> {
            fans: &'a mut Nvidia<NvmlGpu>,
            id: &'a str,
            saved: &'a str,
        }
        impl Drop for HandBack<'_> {
            fn drop(&mut self) {
                let r = self.fans.restore(self.id, self.saved);
                let _ = writeln!(
                    io::stdout(),
                    "hand back: nvmlDeviceSetDefaultFanSpeed_v2 -> {r:?}"
                );
            }
        }

        say(&format!(
            "write: set({id}, 100) -> nvmlDeviceSetFanSpeed_v2({GPU}, {FAN}, 100)"
        ));
        match fans.set(&id, 100) {
            Ok(()) => {
                let back = HandBack {
                    fans: &mut fans,
                    id: &id,
                    saved: &saved,
                };
                say("-> ok");
                let start = std::time::Instant::now();
                for _ in 0..20 {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    if STOP.load(Ordering::SeqCst) {
                        say("interrupted: handing the fan back now");
                        break;
                    }
                    show(&format!("{:4.1} s", start.elapsed().as_secs_f32()));
                }
                drop(back);
                for _ in 0..6 {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    show(&format!("{:4.1} s", start.elapsed().as_secs_f32()));
                }
                assert_eq!(
                    diag.fan_policy(GPU, FAN).ok(),
                    Some(0),
                    "not back to the driver's control"
                );
            }
            Err(e) => {
                say(&format!("-> refused: {e}"));
                // a refusal after switching to manual would leave it manual: check, and hand back
                match diag.fan_policy(GPU, FAN).ok() {
                    Some(0) => say("policy reads 0 (automatic): nothing changed"),
                    policy => {
                        say(&format!("policy reads {policy:?}: handing the fan back"));
                        say(&format!("-> {:?}", fans.restore(&id, &saved)));
                        assert_eq!(
                            diag.fan_policy(GPU, FAN).ok(),
                            Some(0),
                            "not back to the driver's control"
                        );
                    }
                }
                show("after the refused write");
            }
        }
    }
}
