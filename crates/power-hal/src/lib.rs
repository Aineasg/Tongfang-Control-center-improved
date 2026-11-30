//! Power-profile controller — CPU PL1/PL2/PL4/tau management.
//!
//! Ported from `core/power_controller.py`. Adds independent CPU power-limit
//! control without changing the fan mode. Wraps `EcController` so all writes
//! go through the same safety validation.
//!
//! The WMI active flag (0x9EF bit 0) MUST be set before PL writes, or the
//! firmware's reset routine zeros them within ~1 second —
//! `EcController::set_power_limits` handles this automatically.

use app_config::fan::{MAX_PL1, MAX_PL2, MAX_PL4, MAX_TAU, MIN_PL1, MIN_PL2, MIN_PL4, MIN_TAU};
use ec_hal::{EcController, EcError};

pub struct PowerController<'a> {
    pub ec: &'a mut EcController,
}

impl<'a> PowerController<'a> {
    pub fn new(ec: &'a mut EcController) -> Self {
        Self { ec }
    }

    /// Returns (PL1, PL2, PL4, tau) in watts/seconds.
    pub fn read_current_limits(&self) -> Result<(u8, u8, u8, u8), EcError> {
        self.ec.read_power_limits()
    }

    fn validate(pl1: u8, pl2: u8, pl4: u8, tau: u8) -> Result<(), EcError> {
        if !(MIN_PL1..=MAX_PL1).contains(&pl1) {
            return Err(EcError::Validation(format!("PL1 {pl1}W out of range ({MIN_PL1}-{MAX_PL1})")));
        }
        if !(MIN_PL2..=MAX_PL2).contains(&pl2) {
            return Err(EcError::Validation(format!("PL2 {pl2}W out of range ({MIN_PL2}-{MAX_PL2})")));
        }
        if !(MIN_PL4..=MAX_PL4).contains(&pl4) {
            return Err(EcError::Validation(format!("PL4 {pl4}W out of range ({MIN_PL4}-{MAX_PL4})")));
        }
        if !(MIN_TAU..=MAX_TAU).contains(&tau) {
            return Err(EcError::Validation(format!("tau {tau}s out of range ({MIN_TAU}-{MAX_TAU})")));
        }
        if pl4 < pl2 {
            return Err(EcError::Validation(format!("PL4 ({pl4}W) must be >= PL2 ({pl2}W)")));
        }
        if pl2 < pl1 {
            return Err(EcError::Validation(format!("PL2 ({pl2}W) must be >= PL1 ({pl1}W)")));
        }
        Ok(())
    }

    /// Set arbitrary CPU power limits. All values in watts (tau in seconds).
    pub fn set_custom_limits(&mut self, pl1: u8, pl2: u8, pl4: u8, tau: u8) -> Result<bool, EcError> {
        Self::validate(pl1, pl2, pl4, tau)?;
        log::info!("Setting PL1={pl1}W PL2={pl2}W PL4={pl4}W tau={tau}s");
        self.ec.set_power_limits(pl1, pl2, pl4, tau)
    }

    /// Apply one of the preset profiles: office/balanced/turbo/custom.
    pub fn set_profile(&mut self, name: &str) -> Result<bool, EcError> {
        if app_config::fan::power_profile(name).is_none() {
            return Err(EcError::Validation(format!(
                "unknown profile '{name}'. choose from: {:?}",
                app_config::fan::POWER_PROFILE_NAMES
            )));
        }
        log::info!("Applying power profile: {name}");
        self.ec.apply_power_profile(name)
    }

    /// Set battery charge limit (50-100%) — stops charging at the given
    /// percentage to extend battery lifespan.
    pub fn set_charge_limit(&mut self, percent: u8) -> Result<bool, EcError> {
        self.ec.set_charge_limit(percent)
    }

    pub fn read_charge_limit(&self) -> Result<u8, EcError> {
        self.ec.read_charge_limit()
    }

    pub fn set_gpu_ctgp(&mut self, enable: bool, offset_watts: u8) -> Result<bool, EcError> {
        self.ec.set_gpu_ctgp(enable, offset_watts)
    }

    pub fn is_on_ac(&self) -> bool {
        self.ec.is_on_ac()
    }

    /// Clear the WMI active flag on shutdown, letting firmware revert to
    /// managing PL values based on fan mode.
    pub fn shutdown(&mut self) {
        self.ec.clear_wmi_flag();
    }
}
