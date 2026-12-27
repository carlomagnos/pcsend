use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Internal,
    Usage,
    DeviceOffline,
    NotPaired,
    Source,
    DiskFull,
    Checksum,
    Interrupted,
    Rejected,
    Pairing,
    Setup,
    Busy,
}

impl Kind {
    pub fn exit_code(self) -> i32 {
        match self {
            Kind::Internal => 1,
            Kind::Usage => 2,
            Kind::DeviceOffline => 3,
            Kind::NotPaired => 4,
            Kind::Source => 5,
            Kind::DiskFull => 6,
            Kind::Checksum => 7,
            Kind::Interrupted => 8,
            Kind::Rejected => 9,
            Kind::Pairing => 10,
            Kind::Setup => 11,
            Kind::Busy => 12,
        }
    }

    /// True when running the same command again can work without fixing anything first.
    pub fn retryable(self) -> bool {
        matches!(self, Kind::DeviceOffline | Kind::Checksum | Kind::Interrupted | Kind::Busy)
    }
}

/// Exit code for a sync that worked but left something for a person to merge.
pub const EXIT_NEEDS_ATTENTION: i32 = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Error { kind, message: message.into() }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub fn err<T>(kind: Kind, message: impl Into<String>) -> Result<T> {
    Err(Error::new(kind, message))
}

/// Adds context to an I/O error and picks the matching kind.
pub trait Context<T> {
    fn context(self, what: impl fmt::Display) -> Result<T>;
}

impl<T> Context<T> for std::io::Result<T> {
    fn context(self, what: impl fmt::Display) -> Result<T> {
        self.map_err(|e| {
            let kind = match e.kind() {
                std::io::ErrorKind::StorageFull => Kind::DiskFull,
                _ => Kind::Internal,
            };
            Error::new(kind, format!("{what}: {e}"))
        })
    }
}
