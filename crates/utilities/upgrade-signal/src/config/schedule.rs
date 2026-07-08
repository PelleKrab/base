use alloy_primitives::{Address, U256};
use alloy_provider::RootProvider;
use alloy_rpc_types_eth::BlockNumberOrTag;
use base_common_genesis::UpgradeActivationSink;
use tracing::info;
use url::Url;

use super::{UpgradeSignalDefaults, UpgradeSignalMode};
use crate::{
    contract::AlloyUpgradeSignalReader,
    error::UpgradeSignalError,
    metrics::{UpgradeSignalMetricLayer, UpgradeSignalMetrics},
    runtime::{UpgradeSignalRuntimeApplier, UpgradeSignalRuntimeValidation},
    state::UpgradeSignalSchedule,
    version::ProtocolVersion,
};

/// Configuration for reading contract-backed upgrades from an L1 upgrade signal contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeSignalConfig {
    /// L1 upgrade signal contract or proxy address.
    pub contract_address: Address,
    /// Local schedule mutation mode.
    pub mode: UpgradeSignalMode,
    /// L1 block tag used to read the contract.
    pub l1_block_tag: BlockNumberOrTag,
    /// Node protocol version supported by this binary, in the packed-semver contract encoding.
    pub node_protocol_version: U256,
}

impl UpgradeSignalConfig {
    /// Creates a new schedule read configuration.
    pub fn new(contract_address: Address) -> Self {
        Self {
            contract_address,
            mode: UpgradeSignalMode::MetricsOnly,
            l1_block_tag: BlockNumberOrTag::Finalized,
            node_protocol_version: UpgradeSignalDefaults::NODE_PROTOCOL_VERSION.encode(),
        }
    }

    /// Creates a contract reader using this configuration's contract address and block tag.
    pub const fn reader(&self, l1_provider: RootProvider) -> AlloyUpgradeSignalReader {
        AlloyUpgradeSignalReader::new(l1_provider, self.contract_address)
            .with_block_tag(self.l1_block_tag)
    }

    /// Returns true if this node supports the schedule's minimum protocol version.
    pub fn supports_schedule_protocol_version(&self, schedule: &UpgradeSignalSchedule) -> bool {
        schedule.min_protocol_version <= self.node_protocol_version
    }

    /// Returns an error if this binary cannot support the schedule's minimum protocol version.
    ///
    /// The contract announces one packed-semver minimum for the whole schedule. The gate is
    /// fail-closed only for schedules carrying a scheduled activation: a node too old for the
    /// announced minimum must not follow new activations, but a schedule without any (all
    /// timestamps `0`) only clears or leaves upgrades untouched, and rejecting it would let a
    /// stale minimum brick restarts without protecting anything.
    pub fn validate_schedule_protocol_version(
        &self,
        schedule: &UpgradeSignalSchedule,
    ) -> Result<(), UpgradeSignalError> {
        if self.supports_schedule_protocol_version(schedule)
            || !schedule.signals.iter().any(|signal| signal.activation_timestamp > 0)
        {
            return Ok(());
        }

        Err(UpgradeSignalError::unsupported_protocol_version(
            ProtocolVersion::decode(schedule.min_protocol_version),
            ProtocolVersion::decode(self.node_protocol_version),
        ))
    }

    /// Reads the L1 startup schedule, validates runtime invariants, and applies it to both sinks.
    ///
    /// Execution is applied before consensus so an execution-only validation failure leaves the
    /// rollup config unchanged.
    pub async fn apply_startup_to_sinks<EL, CL>(
        &self,
        l1_rpc: Url,
        log_context: &'static str,
        runtime_validation: UpgradeSignalRuntimeValidation,
        chain_id: u64,
        execution_sink: &mut EL,
        consensus_sink: &mut CL,
    ) -> eyre::Result<()>
    where
        EL: UpgradeActivationSink + Clone,
        EL::Error: std::error::Error + Send + Sync + 'static,
        CL: UpgradeActivationSink + Clone,
        CL::Error: std::error::Error + Send + Sync + 'static,
    {
        let reader = self.reader(RootProvider::new_http(l1_rpc));
        let schedule = self
            .read_validated_schedule(
                &reader,
                log_context,
                &[UpgradeSignalMetricLayer::Execution, UpgradeSignalMetricLayer::Consensus],
            )
            .await?;

        runtime_validation.validate_schedule(chain_id, &schedule)?;

        UpgradeSignalRuntimeApplier::apply_schedule_to_sink(chain_id, &schedule, execution_sink)
            .map_err(eyre::Report::new)?
            .log("execution chain spec");

        UpgradeSignalRuntimeApplier::apply_schedule_to_sink(chain_id, &schedule, consensus_sink)
            .map_err(eyre::Report::new)?
            .log("rollup config");

        Ok(())
    }

    /// Reads, records, logs, and validates the L1 schedule.
    pub async fn read_validated_schedule(
        &self,
        reader: &AlloyUpgradeSignalReader,
        log_context: &'static str,
        metrics_layers: &[UpgradeSignalMetricLayer],
    ) -> Result<UpgradeSignalSchedule, UpgradeSignalError> {
        let schedule = reader
            .read_schedule_with_retries(
                UpgradeSignalDefaults::READ_ATTEMPTS,
                UpgradeSignalDefaults::READ_BACKOFF,
                metrics_layers,
            )
            .await?;

        UpgradeSignalMetrics::record_schedule_for_layers(metrics_layers, &schedule);
        info!(
            target: "upgrade_signal",
            context = log_context,
            minimum_protocol_version = %ProtocolVersion::decode(schedule.min_protocol_version),
            node_protocol_version = %ProtocolVersion::decode(self.node_protocol_version),
            l1_block_number = ?schedule.l1_block_number,
            registered_upgrades = schedule.signals.len(),
            "read dynamic upgrade signal schedule"
        );
        for signal in &schedule.signals {
            info!(
                target: "upgrade_signal",
                context = log_context,
                upgrade_id = %signal.upgrade_id.contract_id(),
                activation_timestamp = signal.activation_timestamp,
                l1_block_number = signal.l1_block_number,
                "read dynamic upgrade signal"
            );
        }

        self.validate_schedule_protocol_version(&schedule)?;

        Ok(schedule)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{U256, address};
    use alloy_rpc_types_eth::BlockNumberOrTag;
    use base_common_genesis::BaseUpgrade;

    use super::*;
    use crate::state::UpgradeSignal;

    fn config() -> UpgradeSignalConfig {
        UpgradeSignalConfig::new(address!("0000000000000000000000000000000000000001"))
    }

    fn schedule(activation_timestamp: u64, min_protocol_version: U256) -> UpgradeSignalSchedule {
        UpgradeSignalSchedule::new(vec![UpgradeSignal {
            upgrade_id: BaseUpgrade::Azul,
            activation_timestamp,
            l1_block_number: 1,
        }])
        .with_min_protocol_version(min_protocol_version)
    }

    #[test]
    fn defaults_to_finalized_block_tag() {
        assert_eq!(config().l1_block_tag, BlockNumberOrTag::Finalized);
    }

    #[test]
    fn defaults_to_packed_node_protocol_version() {
        assert_eq!(
            config().node_protocol_version,
            UpgradeSignalDefaults::NODE_PROTOCOL_VERSION.encode()
        );
    }

    #[test]
    fn accepts_schedule_at_node_protocol_version() {
        let config = config();

        assert!(
            config
                .validate_schedule_protocol_version(&schedule(42, config.node_protocol_version))
                .is_ok()
        );
    }

    #[test]
    fn accepts_schedule_without_declared_minimum() {
        assert!(config().validate_schedule_protocol_version(&schedule(42, U256::ZERO)).is_ok());
    }

    #[test]
    fn rejects_schedule_above_node_protocol_version() {
        let config = config();
        let minimum = ProtocolVersion::new(2, 0, 0).encode();

        assert!(matches!(
            config.validate_schedule_protocol_version(&schedule(42, minimum)).unwrap_err(),
            crate::UpgradeSignalError::UnsupportedProtocolVersion { .. }
        ));
    }

    #[test]
    fn allows_unscheduled_schedule_with_unsupported_protocol_version() {
        // A schedule without any positive activation only clears or leaves upgrades untouched,
        // so an unsupported minimum must not brick it.
        let config = config();
        let minimum = ProtocolVersion::new(2, 0, 0).encode();

        assert!(config.validate_schedule_protocol_version(&schedule(0, minimum)).is_ok());
    }
}
