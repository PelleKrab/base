//! Packed-semver protocol version values exchanged with the L1 upgrade signal contract.

use core::fmt::Display;

use alloy_primitives::U256;

/// A semantic protocol version packed into the `uint256` exposed by the L1 upgrade signal
/// contract's `minimumProtocolVersion`.
///
/// The on-chain value uses the OP-stack protocol-version `v0` big-endian byte layout:
/// `[version-type (1)][reserved (7)][build (8)][major (4)][minor (4)][patch (4)][pre-release (4)]`.
/// Base upgrade signals only use the `major.minor.patch` core; the version-type, build, and
/// pre-release fields are zero.
#[derive(Debug, Clone, Copy, Default, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub struct ProtocolVersion {
    /// Major version, incremented for upgrades an older binary cannot follow.
    pub major: u32,
    /// Minor version, incremented for backwards-compatible protocol additions.
    pub minor: u32,
    /// Patch version, incremented for backwards-compatible fixes.
    pub patch: u32,
}

impl ProtocolVersion {
    /// Bit offset of the major field in the packed `uint256`.
    const MAJOR_SHIFT: usize = 96;
    /// Bit offset of the minor field in the packed `uint256`.
    const MINOR_SHIFT: usize = 64;
    /// Bit offset of the patch field in the packed `uint256`.
    const PATCH_SHIFT: usize = 32;

    /// Creates a protocol version from its semver components.
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self { major, minor, patch }
    }

    /// Packs this version into the contract's `uint256` encoding.
    ///
    /// Ordering is preserved: `a <= b` if and only if `a.encode() <= b.encode()`, so packed
    /// values can be compared directly against on-chain minimums.
    pub fn encode(self) -> U256 {
        (U256::from(self.major) << Self::MAJOR_SHIFT)
            | (U256::from(self.minor) << Self::MINOR_SHIFT)
            | (U256::from(self.patch) << Self::PATCH_SHIFT)
    }

    /// Unpacks the `major.minor.patch` core from a contract-encoded `uint256`.
    ///
    /// The version-type, build, and pre-release bits are ignored — Base upgrade signals keep
    /// them zero — so contract values decode once at the read boundary and everything downstream
    /// (support comparisons, logs, metrics) works on the typed semver core.
    pub fn decode(encoded: U256) -> Self {
        let field = |shift: usize| ((encoded >> shift) & U256::from(u32::MAX)).to::<u32>();
        Self {
            major: field(Self::MAJOR_SHIFT),
            minor: field(Self::MINOR_SHIFT),
            patch: field(Self::PATCH_SHIFT),
        }
    }
}

impl Display for ProtocolVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_semver_into_op_stack_v0_layout() {
        let encoded = ProtocolVersion::new(1, 1, 0).encode();

        assert_eq!(encoded, (U256::from(1u64) << 96) | (U256::from(1u64) << 64));
    }

    #[test]
    fn decode_inverts_encode() {
        let version = ProtocolVersion::new(3, 14, 159);

        assert_eq!(ProtocolVersion::decode(version.encode()), version);
    }

    #[test]
    fn encoding_preserves_semver_ordering() {
        let ordered = [
            ProtocolVersion::new(0, 0, 1),
            ProtocolVersion::new(0, 1, 0),
            ProtocolVersion::new(1, 0, 0),
            ProtocolVersion::new(1, 0, 1),
            ProtocolVersion::new(1, 1, 0),
            ProtocolVersion::new(2, 0, 0),
        ];

        for window in ordered.windows(2) {
            assert!(window[0] < window[1]);
            assert!(window[0].encode() < window[1].encode());
        }
    }

    #[test]
    fn displays_dotted_semver() {
        assert_eq!(ProtocolVersion::new(1, 1, 0).to_string(), "1.1.0");
    }
}
