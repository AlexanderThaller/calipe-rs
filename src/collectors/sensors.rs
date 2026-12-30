//! Fans, power draw and thermal pressure of a Mac.
//!
//! Sources: the System Management Controller (keys `FNum`, `FnAc`, `FnMx` and
//! `PSTR`, see `sys/macos/smc.rs`) and the thermal pressure notification. A
//! Mac without fans has no fan metrics. Temperatures are part of the cpu
//! (`temperature = true`) and smart inputs.

use std::time::Duration;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, with = "humantime_serde")]
    pub interval: Option<Duration>,
}

macos_only!(Sensors, "sensors");

#[cfg(target_os = "macos")]
pub use macos::Sensors;

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::Result;
    use metrics::{
        describe_gauge,
        gauge,
    };

    use super::Config;
    use crate::{
        collector::Collector,
        sys::macos::{
            ThermalPressure,
            smc::Smc,
        },
    };

    pub struct Sensors {
        smc: Smc,
        thermal: ThermalPressure,
        /// ASCII digits, as in the keys.
        fans: Vec<u8>,
    }

    impl Sensors {
        pub fn new(_config: &Config) -> Result<Self> {
            let smc = Smc::open()?;
            let fans = smc.read(*b"FNum")?.unwrap_or(0.0);
            Ok(Self {
                thermal: ThermalPressure::new()?,
                fans: (b'0'..=b'9')
                    .take_while(|digit| f64::from(digit - b'0') < fans)
                    .collect(),
                smc,
            })
        }
    }

    impl Collector for Sensors {
        fn name(&self) -> &'static str {
            "sensors"
        }

        fn describe(&self) {
            describe_gauge!("sensors_fan_rpm", "Current fan speed.");
            describe_gauge!("sensors_fan_max_rpm", "Highest speed of the fan.");
            describe_gauge!(
                "sensors_system_power_watts",
                "Power draw of the whole system, smoothed over a few seconds."
            );
            describe_gauge!(
                "sensors_thermal_pressure_level",
                "Thermal pressure: 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping."
            );
        }

        async fn collect(&mut self) -> Result<()> {
            for &digit in &self.fans {
                let fan = || char::from(digit).to_string();
                if let Some(rpm) = self.smc.read([b'F', digit, b'A', b'c'])? {
                    gauge!("sensors_fan_rpm", "fan" => fan()).set(rpm);
                }
                if let Some(rpm) = self.smc.read([b'F', digit, b'M', b'x'])? {
                    gauge!("sensors_fan_max_rpm", "fan" => fan()).set(rpm);
                }
            }
            if let Some(watts) = self.smc.read(*b"PSTR")? {
                gauge!("sensors_system_power_watts").set(watts);
            }
            gauge!("sensors_thermal_pressure_level").set(self.thermal.level()? as f64);
            Ok(())
        }
    }
}
