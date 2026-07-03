//! Runtime upgrade signal validation.

use std::time::{SystemTime, UNIX_EPOCH};

use alloy_primitives::Address;
use base_common_genesis::{
    BaseUpgrade, RuntimeUpgradeRegistry, UpgradeActivation, UpgradeActivationOverrides,
};

use crate::{UpgradeSignalError, UpgradeSignalSchedule};

/// Runtime schedule validation context shared by execution and consensus refresh paths.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct UpgradeSignalRuntimeValidation {
    /// Whether positive Beryl signals require an execution activation admin address.
    pub require_activation_admin_for_beryl: bool,
    /// Execution activation admin address for the L2 chain, when known.
    pub activation_admin_address: Option<Address>,
    /// Baseline activations of the schedule target, keyed by contract upgrade.
    ///
    /// Entries cover every upgrade the target applies; [`UpgradeActivation::Never`] marks
    /// tracked-but-unscheduled upgrades. When present, a signal may not change an upgrade whose
    /// effective activation (runtime registry override, else baseline) has already passed, and
    /// may not introduce a non-future activation timestamp. `None` disables this retroactive
    /// guard and should only be used by contexts that validate against the schedule target
    /// separately.
    pub baseline_activations: Option<UpgradeActivationOverrides>,
}

impl UpgradeSignalRuntimeValidation {
    /// Creates a validation context with execution-specific checks disabled.
    pub const fn disabled() -> Self {
        Self {
            require_activation_admin_for_beryl: false,
            activation_admin_address: None,
            baseline_activations: None,
        }
    }

    /// Creates a validation context that enforces execution activation admin invariants.
    pub const fn with_activation_admin_address(activation_admin_address: Option<Address>) -> Self {
        Self {
            require_activation_admin_for_beryl: true,
            activation_admin_address,
            baseline_activations: None,
        }
    }

    /// Creates the fail-closed validation context used when no activation admin source is known.
    ///
    /// This requires an activation admin address for positive Beryl signals but has none, so a
    /// positive Beryl signal is rejected rather than applied unguarded.
    pub const fn fail_closed() -> Self {
        Self::with_activation_admin_address(None)
    }

    /// Attaches the baseline activations of the schedule target, enabling the retroactive guard.
    pub fn with_baseline_activations(mut self, baseline: UpgradeActivationOverrides) -> Self {
        self.baseline_activations = Some(baseline);
        self
    }

    /// Validates a schedule before it mutates the process-local runtime registry.
    pub fn validate_schedule(
        &self,
        chain_id: u64,
        schedule: &UpgradeSignalSchedule,
    ) -> Result<(), UpgradeSignalError> {
        self.validate_schedule_at(chain_id, schedule, Self::current_unix_timestamp())
    }

    /// Validates a schedule against an explicit wall-clock unix timestamp.
    ///
    /// Wall-clock time approximates the L2 head timestamp: L2 block timestamps track real time,
    /// so an activation timestamp at or before `now` is treated as already effective.
    pub fn validate_schedule_at(
        &self,
        chain_id: u64,
        schedule: &UpgradeSignalSchedule,
        now: u64,
    ) -> Result<(), UpgradeSignalError> {
        if self.require_activation_admin_for_beryl
            && !matches!(self.activation_admin_address, Some(address) if address != Address::ZERO)
            && schedule.signals.iter().any(|signal| {
                signal.positive_activation_timestamp().is_some()
                    && signal.upgrade_id == BaseUpgrade::Beryl
            })
        {
            return Err(UpgradeSignalError::missing_activation_admin_address(chain_id));
        }

        self.validate_no_retroactive_changes(chain_id, schedule, now)?;
        self.validate_fork_ladder_monotonicity(chain_id, schedule)
    }

    /// Rejects signals that would rewrite fork history for the schedule target.
    ///
    /// Two cases are fail-closed here: changing (moving or clearing) the activation of an
    /// upgrade whose effective activation timestamp has already passed, and introducing an
    /// activation timestamp that is not in the future. Both would change how blocks at or after
    /// the affected timestamp are interpreted, diverging restarted or refreshed nodes from the
    /// rest of the network.
    fn validate_no_retroactive_changes(
        &self,
        chain_id: u64,
        schedule: &UpgradeSignalSchedule,
        now: u64,
    ) -> Result<(), UpgradeSignalError> {
        let Some(baseline) = &self.baseline_activations else {
            return Ok(());
        };

        for signal in &schedule.signals {
            // Upgrades outside the baseline are not applied by this target, so their signals
            // cannot rewrite its history.
            let Some(baseline_activation) = baseline.activation(signal.upgrade_id) else {
                continue;
            };
            let current = RuntimeUpgradeRegistry::activation(chain_id, signal.upgrade_id)
                .unwrap_or(baseline_activation);
            let new = UpgradeActivation::from_timestamp(signal.positive_activation_timestamp());
            if new == current {
                continue;
            }

            if let Some(activated_timestamp) = current.timestamp()
                && activated_timestamp <= now
            {
                return Err(UpgradeSignalError::retroactive_upgrade_change(
                    signal.upgrade_id.contract_id().to_string(),
                    activated_timestamp,
                    new.timestamp(),
                ));
            }

            if let Some(new_timestamp) = new.timestamp()
                && new_timestamp <= now
            {
                return Err(UpgradeSignalError::retroactive_activation_timestamp(
                    signal.upgrade_id.contract_id().to_string(),
                    new_timestamp,
                    now,
                ));
            }
        }

        Ok(())
    }

    /// Rejects schedules whose effective activations are out of fork-ladder order.
    ///
    /// Consensus fork checks cascade (a later active fork implies its predecessors), while
    /// execution fork conditions are independent, so an execution-ladder upgrade that activates
    /// before one of its predecessors — or while a predecessor is unscheduled — makes the two
    /// layers disagree about which forks are active. The check compares the post-apply effective
    /// activation (signal, else runtime registry override, else baseline) of every
    /// contract-backed execution upgrade the target tracks, in ladder order.
    fn validate_fork_ladder_monotonicity(
        &self,
        chain_id: u64,
        schedule: &UpgradeSignalSchedule,
    ) -> Result<(), UpgradeSignalError> {
        let Some(baseline) = &self.baseline_activations else {
            return Ok(());
        };
        // Only police the ladder when the schedule actually touches it; the static config is not
        // this validation's responsibility.
        if !schedule.signals.iter().any(|signal| signal.upgrade_id.is_execution()) {
            return Ok(());
        }

        let mut previous_scheduled: Option<(BaseUpgrade, u64)> = None;
        let mut previous_unscheduled: Option<BaseUpgrade> = None;
        for upgrade_id in BaseUpgrade::CONTRACT_VARIANTS {
            if !upgrade_id.is_execution() {
                continue;
            }
            // Upgrades outside the baseline are not applied by this target.
            let Some(baseline_activation) = baseline.activation(upgrade_id) else {
                continue;
            };
            let effective = schedule
                .signals
                .iter()
                .find(|signal| signal.upgrade_id == upgrade_id)
                .map(|signal| {
                    UpgradeActivation::from_timestamp(signal.positive_activation_timestamp())
                })
                .or_else(|| RuntimeUpgradeRegistry::activation(chain_id, upgrade_id))
                .unwrap_or(baseline_activation);

            match effective.timestamp() {
                Some(timestamp) => {
                    if let Some(unscheduled) = previous_unscheduled {
                        return Err(UpgradeSignalError::non_monotonic_schedule(
                            upgrade_id.contract_id().to_string(),
                            timestamp,
                            unscheduled.contract_id().to_string(),
                            None,
                        ));
                    }
                    if let Some((previous_id, previous_timestamp)) = previous_scheduled
                        && timestamp < previous_timestamp
                    {
                        return Err(UpgradeSignalError::non_monotonic_schedule(
                            upgrade_id.contract_id().to_string(),
                            timestamp,
                            previous_id.contract_id().to_string(),
                            Some(previous_timestamp),
                        ));
                    }
                    previous_scheduled = Some((upgrade_id, timestamp));
                }
                None => previous_unscheduled = Some(upgrade_id),
            }
        }

        Ok(())
    }

    /// Returns the current wall-clock unix timestamp in seconds.
    fn current_unix_timestamp() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
    }
}

impl Default for UpgradeSignalRuntimeValidation {
    fn default() -> Self {
        Self::disabled()
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{U256, address};

    use super::*;
    use crate::{UpgradeSignal, UpgradeSignalSchedule};

    fn beryl_schedule(timestamp: u64) -> UpgradeSignalSchedule {
        UpgradeSignalSchedule::new(vec![UpgradeSignal {
            upgrade_id: BaseUpgrade::Beryl,
            activation_timestamp: timestamp,
            protocol_version: U256::from(7),
            l1_block_number: 1,
        }])
    }

    fn azul_schedule(timestamp: u64) -> UpgradeSignalSchedule {
        UpgradeSignalSchedule::new(vec![UpgradeSignal {
            upgrade_id: BaseUpgrade::Azul,
            activation_timestamp: timestamp,
            protocol_version: U256::from(7),
            l1_block_number: 1,
        }])
    }

    fn azul_baseline(activation: UpgradeActivation) -> UpgradeActivationOverrides {
        let mut baseline = UpgradeActivationOverrides::new();
        baseline.set_activation(BaseUpgrade::Azul, activation);
        baseline
    }

    #[test]
    fn rejects_positive_beryl_schedule_without_activation_admin() {
        let validation = UpgradeSignalRuntimeValidation::with_activation_admin_address(None);

        assert!(matches!(
            validation.validate_schedule(1, &beryl_schedule(42)),
            Err(UpgradeSignalError::MissingActivationAdminAddress { chain_id: 1 })
        ));
    }

    #[test]
    fn rejects_positive_beryl_schedule_with_zero_activation_admin() {
        let validation =
            UpgradeSignalRuntimeValidation::with_activation_admin_address(Some(Address::ZERO));

        assert!(matches!(
            validation.validate_schedule(1, &beryl_schedule(42)),
            Err(UpgradeSignalError::MissingActivationAdminAddress { chain_id: 1 })
        ));
    }

    #[test]
    fn accepts_positive_beryl_schedule_with_nonzero_activation_admin() {
        let validation = UpgradeSignalRuntimeValidation::with_activation_admin_address(Some(
            address!("0000000000000000000000000000000000000001"),
        ));

        assert!(validation.validate_schedule(1, &beryl_schedule(42)).is_ok());
    }

    #[test]
    fn accepts_zero_beryl_schedule_without_activation_admin() {
        let validation = UpgradeSignalRuntimeValidation::with_activation_admin_address(None);

        assert!(validation.validate_schedule(1, &beryl_schedule(0)).is_ok());
    }

    #[test]
    fn retroactive_guard_is_disabled_without_baseline() {
        let validation = UpgradeSignalRuntimeValidation::disabled();

        assert!(validation.validate_schedule_at(9_200_000, &azul_schedule(10), 100).is_ok());
    }

    #[test]
    fn rejects_clearing_an_activated_upgrade() {
        let chain_id = 9_200_001;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(azul_baseline(UpgradeActivation::Timestamp(50)));

        assert!(matches!(
            validation.validate_schedule_at(chain_id, &azul_schedule(0), 100),
            Err(UpgradeSignalError::RetroactiveUpgradeChange {
                activated_timestamp: 50,
                new_activation: None,
                ..
            })
        ));
    }

    #[test]
    fn rejects_moving_an_activated_upgrade() {
        let chain_id = 9_200_002;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(azul_baseline(UpgradeActivation::Timestamp(50)));

        assert!(matches!(
            validation.validate_schedule_at(chain_id, &azul_schedule(200), 100),
            Err(UpgradeSignalError::RetroactiveUpgradeChange {
                activated_timestamp: 50,
                new_activation: Some(200),
                ..
            })
        ));
    }

    #[test]
    fn rejects_non_future_activation_timestamp() {
        let chain_id = 9_200_003;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(azul_baseline(UpgradeActivation::Never));

        assert!(matches!(
            validation.validate_schedule_at(chain_id, &azul_schedule(100), 100),
            Err(UpgradeSignalError::RetroactiveActivationTimestamp {
                new_timestamp: 100,
                now: 100,
                ..
            })
        ));
    }

    #[test]
    fn accepts_unchanged_past_activation() {
        let chain_id = 9_200_004;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(azul_baseline(UpgradeActivation::Timestamp(50)));

        assert!(validation.validate_schedule_at(chain_id, &azul_schedule(50), 100).is_ok());
    }

    #[test]
    fn accepts_future_changes_to_pending_upgrade() {
        let chain_id = 9_200_005;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(azul_baseline(UpgradeActivation::Timestamp(500)));

        // Moving, and clearing, an activation that is still in the future is allowed.
        assert!(validation.validate_schedule_at(chain_id, &azul_schedule(600), 100).is_ok());
        assert!(validation.validate_schedule_at(chain_id, &azul_schedule(0), 100).is_ok());
    }

    #[test]
    fn skips_upgrades_outside_the_baseline() {
        let chain_id = 9_200_006;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(UpgradeActivationOverrides::new());

        // A retroactive Azul signal is ignored because this target does not track Azul.
        assert!(validation.validate_schedule_at(chain_id, &azul_schedule(10), 100).is_ok());
    }

    fn ladder_baseline(
        azul: UpgradeActivation,
        beryl: UpgradeActivation,
    ) -> UpgradeActivationOverrides {
        let mut baseline = UpgradeActivationOverrides::new();
        baseline.set_activation(BaseUpgrade::Azul, azul);
        baseline.set_activation(BaseUpgrade::Beryl, beryl);
        baseline
    }

    fn beryl_only_schedule(timestamp: u64) -> UpgradeSignalSchedule {
        UpgradeSignalSchedule::new(vec![UpgradeSignal {
            upgrade_id: BaseUpgrade::Beryl,
            activation_timestamp: timestamp,
            protocol_version: U256::from(7),
            l1_block_number: 1,
        }])
    }

    #[test]
    fn rejects_activation_before_earlier_fork() {
        let chain_id = 9_200_010;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled().with_baseline_activations(
            ladder_baseline(UpgradeActivation::Timestamp(500), UpgradeActivation::Never),
        );

        assert!(matches!(
            validation.validate_schedule_at(chain_id, &beryl_only_schedule(400), 100),
            Err(UpgradeSignalError::NonMonotonicSchedule {
                activation_timestamp: 400,
                previous_activation_timestamp: Some(500),
                ..
            })
        ));
    }

    #[test]
    fn rejects_activation_while_earlier_fork_is_unscheduled() {
        let chain_id = 9_200_011;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled().with_baseline_activations(
            ladder_baseline(UpgradeActivation::Never, UpgradeActivation::Never),
        );

        assert!(matches!(
            validation.validate_schedule_at(chain_id, &beryl_only_schedule(400), 100),
            Err(UpgradeSignalError::NonMonotonicSchedule {
                activation_timestamp: 400,
                previous_activation_timestamp: None,
                ..
            })
        ));
    }

    #[test]
    fn accepts_ordered_ladder_activations() {
        let chain_id = 9_200_012;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled().with_baseline_activations(
            ladder_baseline(UpgradeActivation::Timestamp(300), UpgradeActivation::Never),
        );

        // Later-or-equal activations along the ladder are fine.
        assert!(validation.validate_schedule_at(chain_id, &beryl_only_schedule(400), 100).is_ok());
        assert!(validation.validate_schedule_at(chain_id, &beryl_only_schedule(300), 100).is_ok());
    }

    #[test]
    fn registry_override_takes_precedence_over_baseline() {
        let chain_id = 9_200_007;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        RuntimeUpgradeRegistry::set_activation_timestamp(chain_id, BaseUpgrade::Azul, 50);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(azul_baseline(UpgradeActivation::Never));

        // The registry says Azul activated at 50, so clearing it is retroactive even though the
        // baseline never scheduled it.
        assert!(matches!(
            validation.validate_schedule_at(chain_id, &azul_schedule(0), 100),
            Err(UpgradeSignalError::RetroactiveUpgradeChange { activated_timestamp: 50, .. })
        ));

        RuntimeUpgradeRegistry::clear_chain(chain_id);
    }
}
