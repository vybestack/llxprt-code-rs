//! Admission policy, independent of worker attachment and of session identity.
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub stable_id: String,
    pub runtime: String,
    pub vram_mib: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allocation {
    pub run: String,
    pub epoch: u64,
    pub device: Option<Device>,
}

pub fn allocate(
    run: &str,
    epoch: u64,
    devices: &[Device],
    busy: &[Allocation],
    gpu: Option<(&str, u64)>,
) -> Result<Allocation, &'static str> {
    let device = if let Some((runtime, minimum)) = gpu {
        Some(
            devices
                .iter()
                .find(|d| {
                    !d.stable_id.is_empty()
                        && d.runtime == runtime
                        && d.vram_mib >= minimum
                        && !busy
                            .iter()
                            .filter_map(|a| a.device.as_ref())
                            .any(|held| held.stable_id == d.stable_id)
                })
                .ok_or("gpu_unavailable")?
                .clone(),
        )
    } else {
        None
    };
    Ok(Allocation {
        run: run.into(),
        epoch,
        device,
    })
}
/// Administrative budgets, not measurements of host utilization. V1 charges
/// the complete set to one durable claim; aliases never have their own pools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capacity {
    cpu_seconds: u64,
    ram_mib: u64,
    file_bytes: u64,
    writers: u64,
    environments: u64,
}
impl Capacity {
    pub const WRITER: Self = Self {
        cpu_seconds: 2,
        ram_mib: 64,
        file_bytes: 4096,
        writers: 1,
        environments: 1,
    };
    pub fn remaining(self, used: Self) -> Option<Self> {
        Some(Self {
            cpu_seconds: self.cpu_seconds.checked_sub(used.cpu_seconds)?,
            ram_mib: self.ram_mib.checked_sub(used.ram_mib)?,
            file_bytes: self.file_bytes.checked_sub(used.file_bytes)?,
            writers: self.writers.checked_sub(used.writers)?,
            environments: self.environments.checked_sub(used.environments)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclusive_compatible_devices_only() {
        let devices = ["a", "b"].map(|id| Device {
            stable_id: id.into(),
            runtime: "cuda".into(),
            vram_mib: 24576,
        });
        let request = |run, held: &[Allocation], runtime, min| {
            allocate(run, 7, &devices, held, Some((runtime, min)))
        };
        let a = request("first", &[], "cuda", 8192).unwrap();
        let b = request("second", std::slice::from_ref(&a), "cuda", 8192).unwrap();
        assert_ne!(a.device, b.device);
        assert!(request("third", &[a, b], "cuda", 1).is_err());
        assert!(request("wrong", &[], "metal", 1).is_err());
        assert!(request("large", &[], "cuda", 24577).is_err());
        assert!(allocate("cpu", 8, &[], &[], None).is_ok());
    }
}
