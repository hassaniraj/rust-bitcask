use std::{fmt, io, path::PathBuf};

/// Errors returned by the Bitcask engine.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    InvalidArgument(&'static str),
    Corruption {
        path: PathBuf,
        offset: u64,
        reason: String,
    },
    Locked(PathBuf),
    ReadOnly,
    LockPoisoned,
    SequenceExhausted,
    MaintenanceRequired,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidArgument(message) => write!(f, "invalid argument: {message}"),
            Self::Corruption {
                path,
                offset,
                reason,
            } => {
                write!(
                    f,
                    "corrupt data in {} at byte {offset}: {reason}",
                    path.display()
                )
            }
            Self::Locked(path) => {
                write!(
                    f,
                    "database is already open for writing: {}",
                    path.display()
                )
            }
            Self::ReadOnly => write!(f, "database was opened in read-only mode"),
            Self::LockPoisoned => write!(f, "database lock was poisoned by a panicking thread"),
            Self::SequenceExhausted => write!(f, "record sequence number space exhausted"),
            Self::MaintenanceRequired => write!(
                f,
                "database requires close/reopen to finish merge recovery before writes can continue"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
