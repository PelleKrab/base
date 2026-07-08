/// Error returned when CLI arguments cannot form an upgrade signal configuration.
#[derive(Debug, thiserror::Error)]
pub enum UpgradeSignalConfigError {
    /// Runtime-admin mode was selected without the Admin RPC namespace enabled.
    #[error(
        "--upgrade-signal.mode=runtime-admin requires the Admin RPC namespace; enable it with {flag_hint}"
    )]
    RuntimeAdminRequiresAdminRpc {
        /// CLI flag the operator should add to enable the Admin RPC namespace.
        flag_hint: &'static str,
    },
}
