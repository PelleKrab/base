//! L1 upgrade signal contract reader.

use core::time::Duration;

use alloy_primitives::{Address, Bytes};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::{BlockId, BlockNumberOrTag, TransactionInput, TransactionRequest};
use alloy_sol_types::{SolCall, sol};
use base_common_genesis::BaseUpgrade;
use tokio::{time::sleep, try_join};
use tracing::warn;

use crate::{
    ProtocolVersion, UpgradeSignal, UpgradeSignalError, UpgradeSignalMetricLayer,
    UpgradeSignalMetrics, UpgradeSignalSchedule,
};

sol! {
    /// L1 upgrade signal interface (`base/contracts` `ProtocolVersions`).
    ///
    /// The address can be a proxy. Nodes only depend on this read interface.
    interface IUpgradeSignal {
        /// Returns the L2 activation timestamp of every registered upgrade, ordered by
        /// registration ID (`0` = registered but not scheduled).
        ///
        /// The registry is append-only and keeps upgrade names off-chain: each upgrade's ID is
        /// its registration index, resolved node-side via
        /// `BaseUpgrade::from_contract_registration_id`.
        function getSchedule() external view returns (uint64[] memory);

        /// Returns the minimum node protocol version required to follow the schedule, as a
        /// packed semver `uint256` (`0` = no minimum declared).
        function minimumProtocolVersion() external view returns (uint256);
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
    /// Pinning reads to a concrete block hash ensures the schedule and minimum-version calls
    /// observe one L1 state. The block tag (finalized by default) keeps the schedule
    /// reorg-stable.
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

    /// Maps the contract timestamp schedule onto signals.
    ///
    /// The contract schedule is authoritative and applied wholesale. Each array index is a
    /// registration ID resolved through [`BaseUpgrade::from_contract_registration_id`];
    /// registrations unknown to this binary are skipped with a warning (the registry is
    /// append-only, so these are upgrades newer than this binary, and the schedule-level minimum
    /// protocol version gate rejects any schedule this node must not follow). Upgrades absent
    /// from the contract schedule produce no signal: startup sinks leave their local activation
    /// untouched, and the runtime registry replace drops any prior override so they revert to
    /// static configuration.
    pub fn signals_from_schedule(timestamps: &[u64], l1_block_number: u64) -> Vec<UpgradeSignal> {
        let mut signals = Vec::with_capacity(timestamps.len());
        for (registration_id, &activation_timestamp) in timestamps.iter().enumerate() {
            let Some(upgrade_id) =
                BaseUpgrade::from_contract_registration_id(registration_id as u64)
            else {
                warn!(
                    target: "upgrade_signal",
                    registration_id,
                    activation_timestamp,
                    "contract schedule contains a registration unknown to this binary"
                );
                continue;
            };

            signals.push(UpgradeSignal { upgrade_id, activation_timestamp, l1_block_number });
        }

        signals
    }

    /// Reads the full contract schedule and minimum protocol version at one pinned L1 block.
    async fn try_read_schedule(&self) -> Result<UpgradeSignalSchedule, UpgradeSignalError> {
        let (l1_block_number, l1_block) = self.pinned_l1_block_id().await?;
        let (schedule_output, min_version_output) = try_join!(
            self.call_at_block(IUpgradeSignal::getScheduleCall {}, l1_block, "getSchedule failed"),
            self.call_at_block(
                IUpgradeSignal::minimumProtocolVersionCall {},
                l1_block,
                "minimumProtocolVersion failed",
            ),
        )?;

        let timestamps =
            IUpgradeSignal::getScheduleCall::abi_decode_returns(schedule_output.as_ref())
                .map_err(|error| UpgradeSignalError::decode("getSchedule decode failed", error))?;
        let min_protocol_version = IUpgradeSignal::minimumProtocolVersionCall::abi_decode_returns(
            min_version_output.as_ref(),
        )
        .map_err(|error| {
            UpgradeSignalError::decode("minimumProtocolVersion decode failed", error)
        })?;

        let signals = Self::signals_from_schedule(&timestamps, l1_block_number);
        Ok(UpgradeSignalSchedule::new(signals)
            .with_min_protocol_version(ProtocolVersion::decode(min_protocol_version))
            .with_l1_block_number(l1_block_number))
    }

    /// Reads the whole upgrade signal schedule registered in the contract.
    ///
    /// The schedule and its minimum protocol version are read at one pinned L1 block and cover
    /// every registered upgrade known to this binary. A failure records `l1_read_errors_total`
    /// for every registry-addressable upgrade.
    pub async fn read_schedule(
        &self,
        metrics_layers: &[UpgradeSignalMetricLayer],
    ) -> Result<UpgradeSignalSchedule, UpgradeSignalError> {
        match self.try_read_schedule().await {
            Ok(schedule) => Ok(schedule),
            Err(error) => {
                UpgradeSignalMetrics::record_l1_read_errors_for_layers(
                    metrics_layers,
                    &BaseUpgrade::REGISTRY_VARIANTS,
                );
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
        max_attempts: u32,
        backoff: Duration,
        metrics_layers: &[UpgradeSignalMetricLayer],
    ) -> Result<UpgradeSignalSchedule, UpgradeSignalError> {
        let max_attempts = max_attempts.max(1);
        let mut attempt = 1;
        loop {
            match self.read_schedule(metrics_layers).await {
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
    /// Records `l1_read_errors_total` for every registry-addressable upgrade and returns an
    /// empty schedule on failure. Intended for the live metrics poller, which must not abort the
    /// node because a schedule read failed.
    pub async fn read_schedule_tolerant(
        &self,
        metrics_layers: &[UpgradeSignalMetricLayer],
    ) -> UpgradeSignalSchedule {
        match self.try_read_schedule().await {
            Ok(schedule) => schedule,
            Err(error) => {
                UpgradeSignalMetrics::record_l1_read_errors_for_layers(
                    metrics_layers,
                    &BaseUpgrade::REGISTRY_VARIANTS,
                );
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
    use super::*;

    #[test]
    fn maps_registration_ids_to_signals() {
        let signals = AlloyUpgradeSignalReader::signals_from_schedule(&[42, 0, 84], 11);

        assert_eq!(
            signals,
            vec![
                UpgradeSignal {
                    upgrade_id: BaseUpgrade::Azul,
                    activation_timestamp: 42,
                    l1_block_number: 11,
                },
                UpgradeSignal {
                    upgrade_id: BaseUpgrade::Beryl,
                    activation_timestamp: 0,
                    l1_block_number: 11,
                },
                UpgradeSignal {
                    upgrade_id: BaseUpgrade::Cobalt,
                    activation_timestamp: 84,
                    l1_block_number: 11,
                },
            ]
        );
    }

    #[test]
    fn skips_unknown_registrations() {
        // The registry is append-only, so an index past the known table is an upgrade newer than
        // this binary; known registrations before it still map.
        let known = BaseUpgrade::REGISTRY_VARIANTS.len();
        let mut timestamps = vec![0; known];
        timestamps[0] = 42;
        timestamps.push(99);

        let signals = AlloyUpgradeSignalReader::signals_from_schedule(&timestamps, 11);

        assert_eq!(signals.len(), known);
        assert_eq!(signals[0].upgrade_id, BaseUpgrade::Azul);
        assert_eq!(signals[0].activation_timestamp, 42);
        assert!(signals.iter().all(|signal| signal.activation_timestamp != 99));
    }

    #[test]
    fn maps_partial_schedules() {
        // A registry with fewer registrations than this binary knows yields signals only for the
        // registered prefix.
        let signals = AlloyUpgradeSignalReader::signals_from_schedule(&[42], 11);

        assert_eq!(
            signals,
            vec![UpgradeSignal {
                upgrade_id: BaseUpgrade::Azul,
                activation_timestamp: 42,
                l1_block_number: 11,
            }]
        );
    }
}
