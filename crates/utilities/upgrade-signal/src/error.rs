//! Upgrade signal error types.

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
    /// A positive activation timestamp was not paired with a minimum node protocol version.
    #[error(
        "upgrade signal for {0} has an activation timestamp but no minimum node protocol version"
    )]
    MissingProtocolVersion(String),
    /// The contract requires a newer node protocol version than this binary supports.
    #[error(
        "upgrade signal for {upgrade_id} requires node protocol version {minimum_protocol_version}, but this binary supports {node_protocol_version}"
    )]
    UnsupportedProtocolVersion {
        /// Upgrade ID whose signal required a newer protocol version.
        upgrade_id: String,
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
        /// Upgrade ID whose activation would be rewritten.
        upgrade_id: String,
        /// Effective activation timestamp that already passed.
        activated_timestamp: u64,
        /// Activation timestamp signaled by the contract, `None` for a clear.
        new_activation: Option<u64>,
    },
    /// A signal introduces an activation timestamp that is not in the future.
    #[error(
        "upgrade signal for {upgrade_id} sets a non-future activation timestamp {new_timestamp} (current time: {now})"
    )]
    RetroactiveActivationTimestamp {
        /// Upgrade ID whose signaled activation is not in the future.
        upgrade_id: String,
        /// Activation timestamp signaled by the contract.
        new_timestamp: u64,
        /// Wall-clock unix timestamp used for validation.
        now: u64,
    },
    /// A schedule replace was rejected because a newer schedule was already applied.
    #[error(
        "stale upgrade signal schedule for chain {chain_id}: read at L1 block {attempted_l1_block} but block {applied_l1_block} already applied"
    )]
    StaleSchedule {
        /// L2 chain ID whose registry replace was rejected.
        chain_id: u64,
        /// L1 block number the rejected schedule was read at.
        attempted_l1_block: u64,
        /// L1 block number of the schedule already applied.
        applied_l1_block: u64,
    },
    /// A schedule would activate an upgrade out of fork-ladder order.
    #[error(
        "upgrade signal schedule is not monotonic: {upgrade_id} would activate at {activation_timestamp} but the earlier upgrade {previous_upgrade_id} activates at {previous_activation_timestamp:?}"
    )]
    NonMonotonicSchedule {
        /// Upgrade ID whose effective activation is out of order.
        upgrade_id: String,
        /// Effective activation timestamp of the out-of-order upgrade.
        activation_timestamp: u64,
        /// Earlier fork-ladder upgrade the activation conflicts with.
        previous_upgrade_id: String,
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

    /// Creates a missing protocol version error.
    pub const fn missing_protocol_version(upgrade_id: String) -> Self {
        Self::MissingProtocolVersion(upgrade_id)
    }

    /// Creates an unsupported protocol version error.
    pub fn unsupported_protocol_version(
        upgrade_id: String,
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
        upgrade_id: String,
        activated_timestamp: u64,
        new_activation: Option<u64>,
    ) -> Self {
        Self::RetroactiveUpgradeChange { upgrade_id, activated_timestamp, new_activation }
    }

    /// Creates a retroactive activation timestamp error.
    pub const fn retroactive_activation_timestamp(
        upgrade_id: String,
        new_timestamp: u64,
        now: u64,
    ) -> Self {
        Self::RetroactiveActivationTimestamp { upgrade_id, new_timestamp, now }
    }

    /// Creates a stale schedule error from a rejected registry write.
    pub const fn stale_schedule(stale: base_common_genesis::StaleRuntimeUpgradeWrite) -> Self {
        Self::StaleSchedule {
            chain_id: stale.chain_id,
            attempted_l1_block: stale.attempted_l1_block,
            applied_l1_block: stale.applied_l1_block,
        }
    }

    /// Creates a non-monotonic schedule error.
    pub const fn non_monotonic_schedule(
        upgrade_id: String,
        activation_timestamp: u64,
        previous_upgrade_id: String,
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
