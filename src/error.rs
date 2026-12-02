//! Error type and the exit-code model (R4).

use std::path::PathBuf;

/// Exit code when every gate passes.
pub const EXIT_PASS: u8 = 0;
/// Exit code when a gate fails.
pub const EXIT_GATE_FAILED: u8 = 1;
/// Exit code for a usage or configuration error.
pub const EXIT_USAGE: u8 = 2;
/// Exit code for an environment, tool or build error.
pub const EXIT_ENVIRONMENT: u8 = 3;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Bad command-line input, such as a project root that does not exist.
    #[error("{0}")]
    Usage(String),
    /// A `temper.toml` that does not parse or holds an invalid key or value.
    #[error("{0}")]
    Config(String),
    /// A missing tool, a failed build, or another problem with the environment.
    #[error("{0}")]
    Environment(String),
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Error {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    /// The process exit code for this error (R4).
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::Usage(_) | Error::Config(_) => EXIT_USAGE,
            Error::Environment(_) | Error::Io { .. } => EXIT_ENVIRONMENT,
        }
    }
}

/// The result of a subcommand that ran to completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    GateFailed,
}

impl Verdict {
    /// The process exit code for this verdict (R4).
    pub fn exit_code(self) -> u8 {
        match self {
            Verdict::Pass => EXIT_PASS,
            Verdict::GateFailed => EXIT_GATE_FAILED,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // R4: 0 pass, 1 gate failed, 2 usage or config error, 3 environment, tool or build error.
    #[test]
    fn r4_exit_code_mapping() {
        assert_eq!(Verdict::Pass.exit_code(), 0);
        assert_eq!(Verdict::GateFailed.exit_code(), 1);
        assert_eq!(Error::Usage("x".into()).exit_code(), 2);
        assert_eq!(Error::Config("x".into()).exit_code(), 2);
        assert_eq!(Error::Environment("x".into()).exit_code(), 3);
        assert_eq!(
            Error::io("p", std::io::ErrorKind::NotFound.into()).exit_code(),
            3
        );
    }
}
