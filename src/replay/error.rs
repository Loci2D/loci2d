// Public error types for replay playback and recording (ADR-0024, F-02).

use super::player::DesyncReport;
use std::fmt;

/// Error returned while loading, validating, preparing scripts for, or executing a `.loci` replay.
#[derive(Debug)]
pub enum ReplayError {
    Io(std::io::Error),
    Decode(prost::DecodeError),
    Format {
        tick: Option<u64>,
        entry_index: Option<usize>,
        entity_id: Option<u64>,
        message: String,
    },
    Unverifiable(String),
    ScriptMismatch {
        source: String,
        expected_hash: String,
        actual_hash: Option<String>,
        reason: String,
    },
    ScriptInitialization {
        source: String,
        message: String,
    },
    Execution {
        tick: u64,
        entry_index: Option<usize>,
        entity_id: Option<u64>,
        message: String,
    },
    Desync(DesyncReport),
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReplayError::Io(err) => write!(f, "Replay I/O error: {err}"),
            ReplayError::Decode(err) => write!(f, "Replay decode error: {err}"),
            ReplayError::Format {
                tick,
                entry_index,
                entity_id,
                message,
            } => match (tick, entry_index, entity_id) {
                (Some(t), Some(idx), Some(eid)) => {
                    write!(f, "Invalid replay format at tick {t} entry {idx} (entity {eid}): {message}")
                }
                (Some(t), Some(idx), None) => {
                    write!(f, "Invalid replay format at tick {t} entry {idx}: {message}")
                }
                (Some(t), None, _) => {
                    write!(f, "Invalid replay format at tick {t}: {message}")
                }
                _ => write!(f, "{message}"),
            },
            ReplayError::Unverifiable(msg) => write!(f, "{msg}"),
            ReplayError::ScriptMismatch {
                source,
                expected_hash,
                actual_hash,
                reason,
            } => {
                let expected = if expected_hash.is_empty() {
                    "<empty>"
                } else {
                    expected_hash.as_str()
                };
                let actual = actual_hash.as_deref().unwrap_or("<none>");
                write!(
                    f,
                    "Replay script mismatch ({source}): {reason} (expected hash: {expected}, actual hash: {actual})"
                )
            }
            ReplayError::ScriptInitialization { source, message } => {
                write!(f, "Failed to initialize replay script ({source}): {message}")
            }
            ReplayError::Execution {
                tick,
                entry_index,
                entity_id,
                message,
            } => match (entry_index, entity_id) {
                (Some(idx), Some(eid)) => {
                    write!(
                        f,
                        "Replay execution error at tick {tick} entry {idx} (entity {eid}): {message}"
                    )
                }
                (Some(idx), None) => {
                    write!(f, "Replay execution error at tick {tick} entry {idx}: {message}")
                }
                _ => write!(f, "Replay execution error at tick {tick}: {message}"),
            },
            ReplayError::Desync(report) => write!(f, "{report}"),
        }
    }
}

impl std::error::Error for ReplayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ReplayError::Io(err) => Some(err),
            ReplayError::Decode(err) => Some(err),
            ReplayError::Desync(report) => Some(report),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ReplayError {
    fn from(err: std::io::Error) -> Self {
        ReplayError::Io(err)
    }
}

impl From<prost::DecodeError> for ReplayError {
    fn from(err: prost::DecodeError) -> Self {
        ReplayError::Decode(err)
    }
}

impl From<DesyncReport> for ReplayError {
    fn from(report: DesyncReport) -> Self {
        ReplayError::Desync(report)
    }
}
