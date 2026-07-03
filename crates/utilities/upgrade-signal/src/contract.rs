//! L1 upgrade signal contract reader.

use core::time::Duration;

use alloy_primitives::{Address, Bytes};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::{BlockId, BlockNumberOrTag, TransactionInput, TransactionRequest};
use alloy_sol_types::{SolCall, sol};
use base_common_genesis::BaseUpgrade;
use futures::future::try_join;
use tokio::time::sleep;
use tracing::{debug, warn};

use crate::{
    UpgradeSignal, UpgradeSignalError, UpgradeSignalMetricLayer, UpgradeSignalMetrics,
    UpgradeSignalSchedule,
};

sol! {
    /// L1 upgrade signal interface (`base/contracts` `ProtocolVersions`).
    ///
    /// The address can be a proxy. Nodes only depend on this read interface.
    interface IUpgradeSignal {
        /// One registered upgrade in the contract schedule.
        struct Upgrade {
            /// Upgrade ID string the upgrade was registered under.
            string name;
            /// L2 activation timestamp, `0` when no activation is scheduled.
            uint64 timestamp;
            /// Minimum node protocol version required to follow the upgrade.
            uint256 protocolVersion;
            /// Cumulative schedule hash through this upgrade's last update.
            bytes32 scheduleId;
        }

        /// Emitted when an upgrade is registered.
        event UpgradeRegistered(bytes32 indexed key, uint256 indexed index, string upgradeId, uint256 protocolVersion);

        /// Emitted when an activation timestamp is set for an upgrade key.
        event TimestampSet(bytes32 indexed key, uint256 timestamp);

        /// Emitted when the cumulative schedule ID changes.
        event ScheduleIdUpdated(bytes32 indexed oldScheduleId, bytes32 indexed newScheduleId, uint256 indexed blockNumber);

        /// Returns the cumulative schedule hash over every registered upgrade update.
        function scheduleId() external view returns (bytes32);

        /// Returns the full ordered schedule of registered upgrades.
        function getSchedule() external view returns (Upgrade[] memory);
    }
}

/// Reads upgrade signals from an L1 contract with Alloy.
#[derive(Debug, Clone)]
pub struct AlloyUpgradeSignalReader {
    /// L1 provider.
    pub provider: RootProvider,
    /// L1 contract or proxy address.
    pub contract_address: Address,
    /// L1 block tag used to pin reads. Defaults to [`BlockNumberOrTag::Finalized`].
    pub block_tag: BlockNumberOrTag,
}

impl AlloyUpgradeSignalReader {
    /// Creates a new Alloy-backed upgrade signal reader that reads at the finalized L1 head.
    pub const fn new(provider: RootProvider, contract_address: Address) -> Self {
        Self { provider, contract_address, block_tag: BlockNumberOrTag::Finalized }
    }

    /// Sets the L1 block tag used to pin reads.
    pub const fn with_block_tag(mut self, block_tag: BlockNumberOrTag) -> Self {
        self.block_tag = block_tag;
        self
    }

    /// Executes an `eth_call` against the upgrade signal contract at a specific L1 block.
    pub async fn call_at_block<C>(
        &self,
        call: C,
        block: BlockId,
        context: &'static str,
    ) -> Result<Bytes, UpgradeSignalError>
    where
        C: SolCall,
    {
        let request = TransactionRequest::default()
            .to(self.contract_address)
            .input(TransactionInput::new(Bytes::from(call.abi_encode())));

        self.provider
            .call(request)
            .block(block)
            .await
            .map_err(|error| UpgradeSignalError::provider(context, error))
    }

    /// Returns the L1 block number and concrete block ID for the configured block tag.
    ///
    /// Pinning reads to a concrete block hash ensures the schedule and schedule ID calls observe
    /// the same L1 state. The block tag (finalized by default) keeps the schedule reorg-stable.
    pub async fn pinned_l1_block_id(&self) -> Result<(u64, BlockId), UpgradeSignalError> {
        let block = self
            .provider
            .get_block_by_number(self.block_tag)
            .await
            .map_err(|error| UpgradeSignalError::provider("get L1 block failed", error))?
            .ok_or_else(|| {
                UpgradeSignalError::provider("get L1 block failed", "missing block for tag")
            })?;

        Ok((block.header.number, BlockId::hash(block.header.hash)))
    }

    /// Maps decoded contract schedule entries onto signals.
    ///
    /// The contract schedule is authoritative and applied wholesale: every entry with a name
    /// known to this binary becomes a signal, regardless of the configured upgrade IDs, which
    /// only scope metrics and the unregistered-upgrade diagnostics. Entries with unknown names
    /// are skipped with a warning: the node cannot apply them, and its protocol-version gate
    /// rejects any known signal it cannot follow. Upgrades absent from the contract schedule
    /// produce no signal: startup sinks leave their local activation untouched, and the runtime
    /// registry replace drops any prior override so they revert to static configuration.
    pub fn signals_from_entries(
        entries: Vec<IUpgradeSignal::Upgrade>,
        upgrade_ids: &[BaseUpgrade],
        l1_block_number: u64,
    ) -> Vec<UpgradeSignal> {
        let mut signals: Vec<UpgradeSignal> = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(upgrade_id) = BaseUpgrade::from_contract_fork_name(&entry.name) else {
                warn!(
                    target: "upgrade_signal",
                    name = %entry.name,
                    activation_timestamp = entry.timestamp,
                    minimum_protocol_version = %entry.protocolVersion,
                    "contract schedule contains an upgrade unknown to this binary"
                );
                continue;
            };
            if signals.iter().any(|signal| signal.upgrade_id == upgrade_id) {
                warn!(
                    target: "upgrade_signal",
                    name = %entry.name,
                    upgrade_id = %upgrade_id.contract_id(),
                    "contract schedule contains a duplicate entry for an upgrade; keeping the first"
                );
                continue;
            }

            signals.push(UpgradeSignal {
                upgrade_id,
                activation_timestamp: entry.timestamp,
                protocol_version: entry.protocolVersion,
                l1_block_number,
            });
        }

        for upgrade_id in upgrade_ids {
            if !signals.iter().any(|signal| signal.upgrade_id == *upgrade_id) {
                debug!(
                    target: "upgrade_signal",
                    upgrade_id = %upgrade_id.contract_id(),
                    "configured upgrade is not registered in the contract schedule; static configuration applies"
                );
            }
        }

        signals
    }

    /// Reads the full contract schedule and cumulative schedule ID at one pinned L1 block.
    async fn try_read_schedule(
        &self,
        upgrade_ids: &[BaseUpgrade],
    ) -> Result<UpgradeSignalSchedule, UpgradeSignalError> {
        let (l1_block_number, l1_block) = self.pinned_l1_block_id().await?;
        let (schedule_output, schedule_id_output) = try_join(
            self.call_at_block(IUpgradeSignal::getScheduleCall {}, l1_block, "getSchedule failed"),
            self.call_at_block(IUpgradeSignal::scheduleIdCall {}, l1_block, "scheduleId failed"),
        )
        .await?;

        let entries = IUpgradeSignal::getScheduleCall::abi_decode_returns(schedule_output.as_ref())
            .map_err(|error| UpgradeSignalError::decode("getSchedule decode failed", error))?;
        let schedule_id =
            IUpgradeSignal::scheduleIdCall::abi_decode_returns(schedule_id_output.as_ref())
                .map_err(|error| UpgradeSignalError::decode("scheduleId decode failed", error))?;

        let signals = Self::signals_from_entries(entries, upgrade_ids, l1_block_number);
        Ok(UpgradeSignalSchedule::new(signals)
            .with_schedule_id(schedule_id)
            .with_l1_block_number(l1_block_number))
    }

    /// Reads the whole upgrade signal schedule registered in the contract.
    ///
    /// The schedule is read with one `getSchedule` call (plus the pinned block and schedule ID)
    /// and covers every registered upgrade known to this binary; `upgrade_ids` only scopes error
    /// metrics and diagnostics. A failure records `l1_read_errors_total` for every configured
    /// upgrade ID.
    pub async fn read_schedule(
        &self,
        upgrade_ids: &[BaseUpgrade],
        metrics_layers: &[UpgradeSignalMetricLayer],
    ) -> Result<UpgradeSignalSchedule, UpgradeSignalError> {
        match self.try_read_schedule(upgrade_ids).await {
            Ok(schedule) => Ok(schedule),
            Err(error) => {
                UpgradeSignalMetrics::record_l1_read_errors_for_layers(metrics_layers, upgrade_ids);
                Err(error)
            }
        }
    }

    /// Reads the schedule, retrying transient failures with a fixed backoff before giving up.
    ///
    /// Used on the startup path, where a single transient L1 error should not abort node launch
    /// outright; after `max_attempts` failures the last error is returned (fail-fast).
    pub async fn read_schedule_with_retries(
        &self,
        upgrade_ids: &[BaseUpgrade],
        max_attempts: u32,
        backoff: Duration,
        metrics_layers: &[UpgradeSignalMetricLayer],
    ) -> Result<UpgradeSignalSchedule, UpgradeSignalError> {
        let max_attempts = max_attempts.max(1);
        let mut attempt = 1;
        loop {
            match self.read_schedule(upgrade_ids, metrics_layers).await {
                Ok(schedule) => return Ok(schedule),
                Err(error) if attempt >= max_attempts => return Err(error),
                Err(error) => {
                    warn!(
                        target: "upgrade_signal",
                        attempt,
                        max_attempts,
                        error = %error,
                        "retrying L1 upgrade signal read"
                    );
                    sleep(backoff).await;
                    attempt += 1;
                }
            }
        }
    }

    /// Reads the schedule, tolerating read failures.
    ///
    /// Records `l1_read_errors_total` for every configured upgrade and returns an empty schedule
    /// on failure. Intended for the live metrics poller, which must not abort the node because a
    /// schedule read failed.
    pub async fn read_schedule_tolerant(
        &self,
        upgrade_ids: &[BaseUpgrade],
        metrics_layers: &[UpgradeSignalMetricLayer],
    ) -> UpgradeSignalSchedule {
        match self.try_read_schedule(upgrade_ids).await {
            Ok(schedule) => schedule,
            Err(error) => {
                UpgradeSignalMetrics::record_l1_read_errors_for_layers(metrics_layers, upgrade_ids);
                warn!(
                    target: "upgrade_signal",
                    error = %error,
                    "failed to read live L1 upgrade signal schedule"
                );
                UpgradeSignalSchedule::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, U256};

    use super::*;

    fn entry(name: &str, timestamp: u64, protocol_version: u64) -> IUpgradeSignal::Upgrade {
        IUpgradeSignal::Upgrade {
            name: name.to_string(),
            timestamp,
            protocolVersion: U256::from(protocol_version),
            scheduleId: B256::ZERO,
        }
    }

    #[test]
    fn maps_known_entries_to_signals() {
        let signals = AlloyUpgradeSignalReader::signals_from_entries(
            vec![entry("azul", 42, 7), entry("beryl", 0, 8)],
            &[BaseUpgrade::Azul, BaseUpgrade::Beryl],
            11,
        );

        assert_eq!(
            signals,
            vec![
                UpgradeSignal {
                    upgrade_id: BaseUpgrade::Azul,
                    activation_timestamp: 42,
                    protocol_version: U256::from(7),
                    l1_block_number: 11,
                },
                UpgradeSignal {
                    upgrade_id: BaseUpgrade::Beryl,
                    activation_timestamp: 0,
                    protocol_version: U256::from(8),
                    l1_block_number: 11,
                },
            ]
        );
    }

    #[test]
    fn skips_unknown_entries() {
        let signals = AlloyUpgradeSignalReader::signals_from_entries(
            vec![entry("diamond", 42, 9), entry("azul", 42, 7)],
            &[BaseUpgrade::Azul, BaseUpgrade::Beryl],
            11,
        );

        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].upgrade_id, BaseUpgrade::Azul);
    }

    #[test]
    fn applies_entries_beyond_configured_upgrades() {
        // The contract schedule is authoritative: the configured upgrade IDs scope metrics and
        // diagnostics, not which registered entries are applied.
        let signals = AlloyUpgradeSignalReader::signals_from_entries(
            vec![entry("azul", 42, 7), entry("beryl", 84, 8)],
            &[BaseUpgrade::Beryl],
            11,
        );

        assert_eq!(signals.len(), 2);
        assert_eq!(signals[0].upgrade_id, BaseUpgrade::Azul);
        assert_eq!(signals[1].upgrade_id, BaseUpgrade::Beryl);
    }

    #[test]
    fn omits_configured_upgrades_absent_from_contract() {
        let signals = AlloyUpgradeSignalReader::signals_from_entries(
            vec![entry("azul", 42, 7)],
            &[BaseUpgrade::Azul, BaseUpgrade::Cobalt],
            11,
        );

        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].upgrade_id, BaseUpgrade::Azul);
    }

    #[test]
    fn keeps_first_entry_for_duplicate_upgrade_names() {
        // "osaka" and "azul" alias the same Base upgrade.
        let signals = AlloyUpgradeSignalReader::signals_from_entries(
            vec![entry("azul", 42, 7), entry("osaka", 84, 8)],
            &[BaseUpgrade::Azul],
            11,
        );

        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].activation_timestamp, 42);
    }
}
