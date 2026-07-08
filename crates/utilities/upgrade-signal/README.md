# `base-upgrade-signal`

Shared utilities for reading network upgrade activation signals from L1.

The crate reads the full upgrade schedule from the L1 `ProtocolVersions` contract with one
`getSchedule` call plus one `minimumProtocolVersion` call, both pinned to a single L1 block
(finalized by default). `getSchedule` returns one `uint64` activation timestamp per registered
upgrade, ordered by registration ID; upgrade names live off-chain, and each ID is resolved to a
`BaseUpgrade` through the node-side `BaseUpgrade::from_contract_registration_id` table.
Registrations unknown to this binary are skipped with a warning — the registry is append-only, so
they can only be upgrades newer than this binary. Metrics are recorded for both startup reads and
live signal changes.

Three graduated rollout modes are supported:

- **metrics-only** — observe signals and record metrics without applying them
- **startup-apply** — pin activation timestamps into the chain spec at node startup
- **runtime-admin** — write live overrides into `RuntimeUpgradeRegistry` so fork checks reflect
  contract-sourced signals without a node restart

## Protocol Versions

The contract announces one global `minimumProtocolVersion` for the whole schedule as a
packed-semver `uint256` (OP-stack `v0` byte layout), decoded once at the contract boundary into
the typed [`ProtocolVersion`](src/version.rs) used everywhere downstream. The node advertises its
own supported version with
[`UpgradeSignalDefaults::NODE_PROTOCOL_VERSION`](src/config/mod.rs), currently `1.1.0`.

A schedule is supported when its minimum protocol version is less than or equal to the node's
supported version. The gate is fail-closed only for schedules that carry a scheduled activation:
a schedule whose timestamps are all `0` cannot activate anything, so an unsupported minimum logs
and records metrics but does not block it — a stale minimum must not brick restarts. `0` means
the contract declares no minimum.

## Upgrade Timestamps

`getSchedule` exposes one `uint64` activation timestamp per registration ID:

- `0` means "registered, but no activation is currently scheduled"
- any positive value is an L2 activation timestamp for that upgrade
- upgrades not yet registered are absent from the array and keep their static configuration

## Schedule Validation

Before a schedule mutates a node's fork configuration it is validated against the target's
baseline activations: a signal may not move or clear an upgrade whose effective activation has
already passed, and execution-ladder activations must stay in fork-ladder order. Timestamps that
are already in the past are accepted when they do not conflict with activated history — the
contract is the source of truth, and restarting or freshly syncing nodes must be able to learn
activations that passed while they were offline. Runtime registry replaces are additionally
pinned to their L1 read block, so an overlapping refresh can never regress to older contract
state.
