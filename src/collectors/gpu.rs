//! GPU use on macOS (Apple silicon).
//!
//! Like the CPU, the GPU is exported as cumulative seconds and joules instead
//! of a momentary percentage: `rate(gpu_busy_seconds_total[5m])` is the exact
//! utilization, `rate(gpu_energy_joules_total[5m])` the average power in watts.
//!
//! Sources: `IOReport` (private, see `sys/macos/ioreport.rs`), channel `GPUPH`
//! of the GPU performance states, busy being every state but `OFF`, and
//! channel `GPU Energy` of the energy model; the memory is from the GPU
//! driver's statistics in the I/O Registry.

use std::time::Duration;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, with = "humantime_serde")]
    pub interval: Option<Duration>,
}

macos_only!(Gpu, "gpu");

#[cfg(target_os = "macos")]
pub use macos::Gpu;

/// Seconds in any state but `OFF`.
#[cfg(any(target_os = "macos", test))]
fn busy_seconds(states: &[(String, f64)]) -> f64 {
    states
        .iter()
        .filter(|(name, _)| name != "OFF")
        .map(|(_, seconds)| seconds)
        .sum()
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{
        Context,
        Result,
        bail,
    };
    use metrics::{
        describe_gauge,
        gauge,
    };

    use super::{
        Config,
        busy_seconds,
    };
    use crate::{
        collector::Collector,
        sys::macos::{
            gpu_memory_used,
            ioreport::{
                IoReport,
                Value,
            },
        },
    };

    pub struct Gpu {
        states: IoReport,
        energy: Option<IoReport>,
    }

    fn read_busy(states: &IoReport) -> Result<f64> {
        for channel in states.sample()? {
            if channel.name == "GPUPH"
                && let Value::States(states) = channel.value
            {
                return Ok(busy_seconds(&states));
            }
        }
        bail!("no GPU performance states found")
    }

    fn read_energy(energy: &IoReport) -> Result<Option<f64>> {
        Ok(energy
            .sample()?
            .into_iter()
            .find_map(|channel| match channel.value {
                Value::Simple(joules) if channel.name == "GPU Energy" => Some(joules),
                _ => None,
            }))
    }

    impl Gpu {
        pub fn new(_config: &Config) -> Result<Self> {
            let states = IoReport::new("GPU Stats", Some("GPU Performance States"))
                .context("the gpu input needs Apple silicon")?;
            read_busy(&states)?;
            Ok(Self {
                states,
                energy: IoReport::new("Energy Model", None).ok(),
            })
        }
    }

    impl Collector for Gpu {
        fn name(&self) -> &'static str {
            "gpu"
        }

        fn describe(&self) {
            // Gauges, because the metrics crate's counters are integers.
            describe_gauge!(
                "gpu_busy_seconds_total",
                "Time the GPU was powered up. Cumulative; use rate()."
            );
            describe_gauge!(
                "gpu_energy_joules_total",
                "Energy used by the GPU, as estimated by the chip. Cumulative; use rate()."
            );
            describe_gauge!("gpu_memory_used_bytes", "System memory in use by the GPU.");
        }

        async fn collect(&mut self) -> Result<()> {
            gauge!("gpu_busy_seconds_total").set(read_busy(&self.states)?);
            if let Some(energy) = &self.energy
                && let Some(joules) = read_energy(energy)?
            {
                gauge!("gpu_energy_joules_total").set(joules);
            }
            if let Some(bytes) = gpu_memory_used()? {
                gauge!("gpu_memory_used_bytes").set(bytes as f64);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_powered_states() {
        let states = [("OFF", 90.0), ("P1", 6.0), ("P2", 4.0)].map(|(n, s)| (n.to_owned(), s));
        assert!((busy_seconds(&states) - 10.0).abs() < 1e-9);
    }
}
