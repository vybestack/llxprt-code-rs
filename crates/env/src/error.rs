use thiserror::Error;

#[derive(Debug, Error)]
pub enum EnvError {
    #[error("invalid environment name: {0}")]
    InvalidName(String),
    #[error("environment {0} already exists")]
    AlreadyExists(String),
    #[error("environment {0} not found")]
    NotFound(String),
    #[error("invalid argument: {0}")]
    Usage(String),
    #[error("runtime {0} not found or not usable")]
    RuntimeUnavailable(String),
    #[error("runtime command failed: {0}")]
    Runtime(String),
    #[error("isolation check failed: {0}")]
    Isolation(String),
    #[error("environment {0} is busy")]
    Busy(String),
    #[error("environment {0} is quarantined")]
    Quarantined(String),
    #[error("unsafe path: {0}")]
    UnsafePath(String),
    #[error("io: {0}")]
    Io(String),
}

impl From<std::io::Error> for EnvError {
    fn from(e: std::io::Error) -> Self {
        EnvError::Io(e.to_string())
    }
}

impl EnvError {
    /// Exit code for the CLI: 2 for usage, 1 for everything else.
    pub fn exit_code(&self) -> i32 {
        match self {
            EnvError::Usage(_) | EnvError::InvalidName(_) => 2,
            _ => 1,
        }
    }
}
