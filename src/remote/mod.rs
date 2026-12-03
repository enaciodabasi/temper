//! Remote SSH target execution and board probing for cross-compiled benchmarks.

pub mod probe;
pub mod ssh;

pub use probe::{RemoteInfo, ThermalSnapshot, probe_remote, probe_thermals};
pub use ssh::{SshSession, shell_join, shell_quote};
