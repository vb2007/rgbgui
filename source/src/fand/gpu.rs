//! NVIDIA GPU fans through NVML (#186).
//!
//! `Gpu` is the slice of NVML the helper uses. The real one wraps the shared loader
//! (`nvml.rs`, rgbgui-b1) once that is on main and its write calls are reviewed; until then
//! only the fake in the tests implements it.

use super::Backend;
use super::control::{FanKind, FanReading, Sensor, SensorClass};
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
            s.fans[fan as usize] = (0, 40);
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
}
