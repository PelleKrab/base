use alloy_primitives::{B256, U256, keccak256};
use base_common_genesis::UpgradeConfig;

/// Computes the locally derived schedule ID for the effective hardfork activation schedule.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub struct ScheduleId;

impl ScheduleId {
    /// Derive the schedule ID from upgrade timestamps in canonical field order.
    ///
    /// This mirrors the onchain `ProtocolVersions.scheduleId()` hash chain:
    /// `link[i + 1] = keccak256(abi.encode(link[i], i, timestamp_i))` over *scheduled*
    /// upgrades only. Unscheduled entries contribute no link, so the commitment depends
    /// solely on the `(index, timestamp)` pairs of scheduled upgrades. This lets new
    /// hardforks be registered onchain (unscheduled) before this list knows they exist
    /// without shifting the schedule ID.
    ///
    /// Both `None` and `Some(0)` are unscheduled: timestamp 0 is the onchain sentinel for
    /// "not scheduled", and genesis-active forks (e.g. regolith on mainnet) carry
    /// `Some(0)` in chain configs while the contract necessarily stores 0 for them.
    pub fn from_upgrades(upgrades: &UpgradeConfig) -> B256 {
        let mut schedule_id = B256::ZERO;
        for (index, (_, timestamp)) in upgrades.iter().enumerate() {
            if let Some(timestamp) = timestamp.filter(|&timestamp| timestamp != 0) {
                schedule_id = Self::next_link(schedule_id, index as u64, timestamp);
            }
        }

        schedule_id
    }

    fn next_link(previous: B256, index: u64, timestamp: u64) -> B256 {
        let mut buf = [0u8; 96];
        buf[..32].copy_from_slice(previous.as_slice());
        buf[32..64].copy_from_slice(&U256::from(index).to_be_bytes::<32>());
        buf[64..].copy_from_slice(&U256::from(timestamp).to_be_bytes::<32>());
        keccak256(buf)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::b256;
    use base_common_genesis::{BaseUpgradeConfig, UpgradeConfig};

    use super::*;

    #[test]
    fn schedule_id_matches_golden_values() {
        // Pin the hash against encoding/order drift; MUST equal the onchain
        // `ProtocolVersions.scheduleId()` for the same schedule.

        // All unscheduled: no entry contributes a link, so the ID stays the bytes32(0) seed.
        assert_eq!(ScheduleId::from_upgrades(&UpgradeConfig::default()), B256::ZERO);

        // A representative partial schedule: only the scheduled entries (regolith at index 0,
        // canyon at index 1, azul at index 10) contribute links.
        let upgrades = UpgradeConfig {
            regolith_time: Some(10),
            canyon_time: Some(20),
            base: BaseUpgradeConfig { azul: Some(30), beryl: None, cobalt: None },
            ..Default::default()
        };
        assert_eq!(
            ScheduleId::from_upgrades(&upgrades),
            b256!("a24ace1024856cce0f999daface9269cbe7c1a8d1069a0e75196635146ee2058")
        );
    }

    #[test]
    fn schedule_id_skips_unscheduled_entries() {
        // The commitment is exactly the chain over scheduled (index, timestamp) pairs; the
        // unscheduled entries in between (indices 2..=9, 11, 12) contribute nothing.
        let upgrades = UpgradeConfig {
            regolith_time: Some(10),
            canyon_time: Some(20),
            base: BaseUpgradeConfig { azul: Some(30), beryl: None, cobalt: None },
            ..Default::default()
        };

        let mut expected = B256::ZERO;
        expected = ScheduleId::next_link(expected, 0, 10);
        expected = ScheduleId::next_link(expected, 1, 20);
        expected = ScheduleId::next_link(expected, 10, 30);

        assert_eq!(ScheduleId::from_upgrades(&upgrades), expected);
    }

    #[test]
    fn schedule_id_treats_zero_timestamp_as_unscheduled() {
        // Genesis-active forks carry `Some(0)` in chain configs (e.g. regolith on mainnet),
        // but 0 is the onchain "unscheduled" sentinel, so `Some(0)` and `None` must produce
        // the same commitment or the prover would diverge from the contract.
        let with_zero =
            UpgradeConfig { regolith_time: Some(0), canyon_time: Some(20), ..Default::default() };
        let with_none = UpgradeConfig { canyon_time: Some(20), ..Default::default() };

        assert_eq!(ScheduleId::from_upgrades(&with_zero), ScheduleId::from_upgrades(&with_none));
    }

    #[test]
    fn schedule_id_changes_when_schedule_changes() {
        let a = UpgradeConfig {
            regolith_time: Some(1),
            canyon_time: Some(2),
            base: BaseUpgradeConfig { azul: Some(3), beryl: None, cobalt: None },
            ..Default::default()
        };
        let b = UpgradeConfig {
            regolith_time: Some(1),
            canyon_time: Some(4),
            base: BaseUpgradeConfig { azul: Some(3), beryl: None, cobalt: None },
            ..Default::default()
        };
        // Moving a timestamp between entries changes the ID even when the timestamp values
        // are identical, because each link commits to the entry's index.
        let c = UpgradeConfig { canyon_time: Some(1), ..Default::default() };
        let d = UpgradeConfig { regolith_time: Some(1), ..Default::default() };

        assert_ne!(ScheduleId::from_upgrades(&a), ScheduleId::from_upgrades(&b));
        assert_ne!(ScheduleId::from_upgrades(&c), ScheduleId::from_upgrades(&d));
    }
}
