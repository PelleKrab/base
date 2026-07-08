//! Upgrade signal error types.

use base_common_genesis::{BaseUpgrade, StaleRuntimeUpgradeWrite};

/// Error returned by upgrade signal readers.
#[derive(Debug, thiserror::Error)]
pub enum UpgradeSignalError {
    /// An L1 provider request failed.
    #[error("{context}: {error}")]
    Provider {
        /// Request context.
        context: &'static str,
        /// Provider error string.
        error: String,
    },
    /// A contract return value failed to decode.
    #[error("{context}: {error}")]
    Decode {
        /// Decode context.
        context: &'static str,
        /// Decode error string.
        error: String,
    },
    /// The contract schedule registered the same upgrade ID more than once.
    #[error("contract schedule contains duplicate entries for upgrade {upgrade_id}")]
    DuplicateContractEntry {
        /// Upgrade registered more than once.
        upgrade_id: BaseUpgrade,
    },
    /// A positive activation timestamp was not paired with a minimum node protocol version.
    #[error(
        "upgrade signal for {0} has an activation timestamp but no minimum node protocol version"
    )]
    MissingProtocolVersion(BaseUpgrade),
    /// The contract requires a newer node protocol version than this binary supports.
    #[error(
        "upgrade signal for {upgrade_id} requires node protocol version {minimum_protocol_version}, but this binary supports {node_protocol_version}"
    )]
    UnsupportedProtocolVersion {
        /// Upgrade whose signal required a newer protocol version.
        upgrade_id: BaseUpgrade,
        /// Minimum node protocol version read from L1.
        minimum_protocol_version: String,
        /// Node protocol version supported by this binary.
        node_protocol_version: String,
    },
    /// A runtime Beryl schedule was requested without a known activation admin address.
    #[error("missing activation admin address for Beryl-enabled chain ID: {chain_id}")]
    MissingActivationAdminAddress {
        /// L2 chain ID whose runtime schedule was validated.
        chain_id: u64,
    },
    /// A signal would change the activation of an upgrade that has already activated.
    #[error(
        "upgrade signal for {upgrade_id} would retroactively change an upgrade activated at {activated_timestamp} (new activation: {new_activation:?})"
    )]
    RetroactiveUpgradeChange {
        /// Upgrade whose activation would be rewritten.
        upgrade_id: BaseUpgrade,
        /// Effective activation timestamp that already passed.
        activated_timestamp: u64,
        /// Activation timestamp signaled by the contract, `None` for a clear.
        new_activation: Option<u64>,
    },
    /// A schedule replace was rejected because a newer schedule was already applied.
    #[error(transparent)]
    StaleSchedule(#[from] StaleRuntimeUpgradeWrite),
    /// A schedule would activate an upgrade out of fork-ladder order.
    #[error(
        "upgrade signal schedule is not monotonic: {upgrade_id} would activate at {activation_timestamp} but the earlier upgrade {previous_upgrade_id} activates at {previous_activation_timestamp:?}"
    )]
    NonMonotonicSchedule {
        /// Upgrade whose effective activation is out of order.
        upgrade_id: BaseUpgrade,
        /// Effective activation timestamp of the out-of-order upgrade.
        activation_timestamp: u64,
        /// Earlier fork-ladder upgrade the activation conflicts with.
        previous_upgrade_id: BaseUpgrade,
        /// Effective activation of the earlier upgrade, `None` when unscheduled.
        previous_activation_timestamp: Option<u64>,
    },
}

impl UpgradeSignalError {
    /// Creates a provider error.
    pub fn provider(context: &'static str, error: impl ToString) -> Self {
        Self::Provider { context, error: error.to_string() }
    }

    /// Creates a decode error.
    pub fn decode(context: &'static str, error: impl ToString) -> Self {
        Self::Decode { context, error: error.to_string() }
    }

    /// Creates a duplicate contract entry error.
    pub const fn duplicate_contract_entry(upgrade_id: BaseUpgrade) -> Self {
        Self::DuplicateContractEntry { upgrade_id }
    }

    /// Creates a missing protocol version error.
    pub const fn missing_protocol_version(upgrade_id: BaseUpgrade) -> Self {
        Self::MissingProtocolVersion(upgrade_id)
    }

    /// Creates an unsupported protocol version error.
    pub fn unsupported_protocol_version(
        upgrade_id: BaseUpgrade,
        minimum_protocol_version: impl ToString,
        node_protocol_version: impl ToString,
    ) -> Self {
        Self::UnsupportedProtocolVersion {
            upgrade_id,
            minimum_protocol_version: minimum_protocol_version.to_string(),
            node_protocol_version: node_protocol_version.to_string(),
        }
    }

    /// Creates a missing activation admin address error.
    pub const fn missing_activation_admin_address(chain_id: u64) -> Self {
        Self::MissingActivationAdminAddress { chain_id }
    }

    /// Creates a retroactive upgrade change error.
    pub const fn retroactive_upgrade_change(
        upgrade_id: BaseUpgrade,
        activated_timestamp: u64,
        new_activation: Option<u64>,
    ) -> Self {
        Self::RetroactiveUpgradeChange { upgrade_id, activated_timestamp, new_activation }
    }

    /// Creates a non-monotonic schedule error.
    pub const fn non_monotonic_schedule(
        upgrade_id: BaseUpgrade,
        activation_timestamp: u64,
        previous_upgrade_id: BaseUpgrade,
        previous_activation_timestamp: Option<u64>,
    ) -> Self {
        Self::NonMonotonicSchedule {
            upgrade_id,
            activation_timestamp,
            previous_upgrade_id,
            previous_activation_timestamp,
        }
    }
}
