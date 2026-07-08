# `base-upgrade-signal`

Shared utilities for reading network upgrade activation signals from L1.

The crate reads the full upgrade schedule from an L1 contract with one `getSchedule` call pinned
to a single L1 block (finalized by default). Every registered upgrade whose canonical contract ID
is known to this binary is decoded into a signal carrying its activation timestamp and minimum
node protocol version; entries with unknown names are skipped, and duplicate registrations of the
same upgrade are rejected as malformed contract data. Metrics are recorded for both startup reads
and live signal changes.

Three graduated rollout modes are supported:

- **metrics-only** — observe signals and record metrics without applying them
- **startup-apply** — pin activation timestamps into the chain spec at node startup
- **runtime-admin** — write live overrides into `RuntimeUpgradeRegistry` so fork checks reflect
  contract-sourced signals without a node restart

## Protocol Versions

The contract exposes protocol versions as `uint256`, so this crate reads them as `U256`. The value
is not semver onchain.

The node advertises its supported level with
[`UpgradeSignalDefaults::NODE_PROTOCOL_VERSION`](src/config/mod.rs). A signal is supported when:

- the activation timestamp is positive
- the signal also provides a non-zero protocol version
- the signaled minimum protocol version is less than or equal to the node's supported protocol
  version

## Upgrade Timestamps

Each registered upgrade carries an activation timestamp in the contract schedule, exposed as
`uint64`.

The timestamp semantics are:

- `0` means "no activation is currently scheduled"
- any positive value is an L2 activation timestamp for that upgrade

The crate validates timestamps and protocol versions together. A positive timestamp without a
minimum protocol version is rejected.

## Schedule Validation

Before a schedule mutates a node's fork configuration it is validated against the target's
baseline activations: a signal may not move or clear an upgrade whose effective activation has
already passed, and execution-ladder activations must stay in fork-ladder order. Timestamps that
are already in the past are accepted when they do not conflict with activated history — the
contract is the source of truth, and restarting or freshly syncing nodes must be able to learn
activations that passed while they were offline. Runtime registry replaces are additionally
pinned to their L1 read block, so an overlapping refresh can never regress to older contract
state.
