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

    /// Attaches baseline activations only when none are set, keeping a caller-provided baseline.
    pub fn with_baseline_activations_if_unset(
        self,
        baseline: impl FnOnce() -> UpgradeActivationOverrides,
    ) -> Self {
        if self.baseline_activations.is_some() {
            return self;
        }
        self.with_baseline_activations(baseline())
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
        self.validate_fork_ladder_monotonicity(schedule)
    }

    /// Rejects signals that would rewrite fork history for the schedule target.
    ///
    /// One case is fail-closed here: changing (moving or clearing) the activation of an upgrade
    /// whose effective activation timestamp has already passed, which would change how blocks at
    /// or after that timestamp are interpreted, diverging restarted or refreshed nodes from the
    /// rest of the network. A signal whose timestamp is already in the past is deliberately
    /// accepted when the target has no conflicting activated history: the contract is the source
    /// of truth, and restarting or freshly syncing nodes must be able to learn activations that
    /// passed while they were offline.
    ///
    /// Schedule application replaces the chain's whole runtime override set, so every baseline
    /// upgrade is inspected, not just the signaled ones: an upgrade omitted from the schedule
    /// reverts to its baseline activation post-apply, which is an implicit clear when a runtime
    /// override for it exists.
    fn validate_no_retroactive_changes(
        &self,
        chain_id: u64,
        schedule: &UpgradeSignalSchedule,
        now: u64,
    ) -> Result<(), UpgradeSignalError> {
        let Some(baseline) = &self.baseline_activations else {
            return Ok(());
        };

        // Signals outside the baseline are not applied by this target, so they cannot rewrite
        // its history and are not iterated here.
        for (upgrade_id, baseline_activation) in &baseline.activations {
            let current = RuntimeUpgradeRegistry::activation(chain_id, *upgrade_id)
                .unwrap_or(*baseline_activation);
            // Post-apply, an omitted upgrade's runtime override is dropped by the registry
            // replace and its activation reverts to the baseline.
            let new = Self::post_apply_activation(schedule, *upgrade_id, *baseline_activation);
            if new == current {
                continue;
            }

            if let Some(activated_timestamp) = current.timestamp()
                && activated_timestamp <= now
            {
                return Err(UpgradeSignalError::retroactive_upgrade_change(
                    *upgrade_id,
                    activated_timestamp,
                    new.timestamp(),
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
    /// activation of every contract-backed execution upgrade the target tracks, in ladder order.
    /// Schedule application replaces the chain's whole runtime override set, so post-apply an
    /// omitted upgrade resolves to its baseline activation — pre-apply registry overrides are
    /// deliberately not consulted because the replace drops them.
    fn validate_fork_ladder_monotonicity(
        &self,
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
            let effective = Self::post_apply_activation(schedule, upgrade_id, baseline_activation);

            match effective.timestamp() {
                Some(timestamp) => {
                    if let Some(unscheduled) = previous_unscheduled {
                        return Err(UpgradeSignalError::non_monotonic_schedule(
                            upgrade_id,
                            timestamp,
                            unscheduled,
                            None,
                        ));
                    }
                    if let Some((previous_id, previous_timestamp)) = previous_scheduled
                        && timestamp < previous_timestamp
                    {
                        return Err(UpgradeSignalError::non_monotonic_schedule(
                            upgrade_id,
                            timestamp,
                            previous_id,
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

    /// Returns an upgrade's effective activation after the schedule replaces the registry:
    /// its signaled activation when present, else the baseline it reverts to.
    fn post_apply_activation(
        schedule: &UpgradeSignalSchedule,
        upgrade_id: BaseUpgrade,
        baseline_activation: UpgradeActivation,
    ) -> UpgradeActivation {
        schedule
            .signals
            .iter()
            .find(|signal| signal.upgrade_id == upgrade_id)
            .map(|signal| UpgradeActivation::from_timestamp(signal.positive_activation_timestamp()))
            .unwrap_or(baseline_activation)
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
    fn accepts_past_activation_for_unscheduled_upgrade() {
        // A restarting or freshly syncing node must be able to learn an activation that passed
        // while it was offline: the contract is the source of truth.
        let chain_id = 9_200_003;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        let validation = UpgradeSignalRuntimeValidation::disabled()
            .with_baseline_activations(azul_baseline(UpgradeActivation::Never));

        assert!(validation.validate_schedule_at(chain_id, &azul_schedule(50), 100).is_ok());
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
    fn rejects_implicit_clear_of_activated_registry_override() {
        let chain_id = 9_200_020;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        RuntimeUpgradeRegistry::set_activation_timestamp(chain_id, BaseUpgrade::Azul, 50);
        let validation = UpgradeSignalRuntimeValidation::disabled().with_baseline_activations(
            ladder_baseline(UpgradeActivation::Never, UpgradeActivation::Never),
        );

        // The schedule omits Azul, so the registry replace would drop its activated override
        // and revert Azul to the baseline `Never` — an implicit retroactive clear.
        assert!(matches!(
            validation.validate_schedule_at(chain_id, &UpgradeSignalSchedule::new(Vec::new()), 100),
            Err(UpgradeSignalError::RetroactiveUpgradeChange {
                activated_timestamp: 50,
                new_activation: None,
                ..
            })
        ));

        RuntimeUpgradeRegistry::clear_chain(chain_id);
    }

    #[test]
    fn ladder_check_ignores_registry_overrides_dropped_by_replace() {
        let chain_id = 9_200_021;
        RuntimeUpgradeRegistry::clear_chain(chain_id);
        // A future Azul override exists, but the schedule omits Azul, so the replace drops it
        // and Azul reverts to the baseline `Never`.
        RuntimeUpgradeRegistry::set_activation_timestamp(chain_id, BaseUpgrade::Azul, 300);
        let validation = UpgradeSignalRuntimeValidation::disabled().with_baseline_activations(
            ladder_baseline(UpgradeActivation::Never, UpgradeActivation::Never),
        );

        // Post-apply, Beryl would be scheduled while its predecessor Azul is unscheduled.
        assert!(matches!(
            validation.validate_schedule_at(chain_id, &beryl_only_schedule(400), 100),
            Err(UpgradeSignalError::NonMonotonicSchedule {
                activation_timestamp: 400,
                previous_activation_timestamp: None,
                ..
            })
        ));

        RuntimeUpgradeRegistry::clear_chain(chain_id);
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
