// Public error types for replay playback and recording (ADR-0024, F-02).

use super::player::DesyncReport;
use crate::network::packets::ReplayTickFrame;
use std::collections::BTreeMap;
use std::fmt;

/// Error returned while encoding, validating, or persisting a `.loci` replay recording.
#[derive(Debug)]
pub enum ReplayRecordError {
    Io(std::io::Error),
    Encode(prost::EncodeError),
    InvalidEntry {
        tick: u64,
        entry_index: usize,
        entity_id: u64,
        reason: String,
    },
}

impl fmt::Display for ReplayRecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReplayRecordError::Io(err) => write!(f, "Replay recording I/O error: {err}"),
            ReplayRecordError::Encode(err) => write!(f, "Replay recording encode error: {err}"),
            ReplayRecordError::InvalidEntry {
                tick,
                entry_index,
                entity_id,
                reason,
            } => write!(
                f,
                "Invalid replay entry at tick {tick} entry {entry_index} (entity {entity_id}): {reason}"
            ),
        }
    }
}

impl std::error::Error for ReplayRecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ReplayRecordError::Io(err) => Some(err),
            ReplayRecordError::Encode(err) => Some(err),
            ReplayRecordError::InvalidEntry { .. } => None,
        }
    }
}

impl From<std::io::Error> for ReplayRecordError {
    fn from(err: std::io::Error) -> Self {
        ReplayRecordError::Io(err)
    }
}

impl From<prost::EncodeError> for ReplayRecordError {
    fn from(err: prost::EncodeError) -> Self {
        ReplayRecordError::Encode(err)
    }
}

/// Structural validation failure returned by [`validate_replay_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EntryValidationFailure {
    pub tick: u64,
    pub entry_index: usize,
    pub entity_id: u64,
    pub reason: String,
}

/// Validates every entry across all frames in file order using zero-based `entry_index` per
/// logical tick (even when frames for the same tick are non-consecutive) (ADR-0024, F-04).
pub(crate) fn validate_replay_entries(
    version: u32,
    frames: &[ReplayTickFrame],
) -> Result<(), EntryValidationFailure> {
    let mut next_index_by_tick: BTreeMap<u64, usize> = BTreeMap::new();
    for frame in frames {
        let next_idx = next_index_by_tick.entry(frame.tick).or_insert(0);
        for entry in &frame.entries {
            let entry_index = *next_idx;
            *next_idx += 1;

            if version == 1 && entry.engine_event.is_some() {
                return Err(EntryValidationFailure {
                    tick: frame.tick,
                    entry_index,
                    entity_id: entry.entity_id,
                    reason: "EngineEvent is not supported in replay format version 1".to_string(),
                });
            }

            match (&entry.intent, &entry.engine_event) {
                (Some(_), Some(_)) => {
                    return Err(EntryValidationFailure {
                        tick: frame.tick,
                        entry_index,
                        entity_id: entry.entity_id,
                        reason: "Replay entry cannot contain both intent and engine_event"
                            .to_string(),
                    });
                }
                (None, None) => {
                    return Err(EntryValidationFailure {
                        tick: frame.tick,
                        entry_index,
                        entity_id: entry.entity_id,
                        reason: "Replay entry must contain either intent or engine_event"
                            .to_string(),
                    });
                }
                (Some(ci), None) if ci.intent.is_none() => {
                    return Err(EntryValidationFailure {
                        tick: frame.tick,
                        entry_index,
                        entity_id: entry.entity_id,
                        reason: "ClientIntent payload is empty".to_string(),
                    });
                }
                (None, Some(ee)) if ee.event.is_none() => {
                    return Err(EntryValidationFailure {
                        tick: frame.tick,
                        entry_index,
                        entity_id: entry.entity_id,
                        reason: "EngineEvent payload is empty".to_string(),
                    });
                }
                _ => {}
            }
        }
    }
    Ok(())
}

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
    DuplicateCheckpoint {
        tick: u64,
        occurrences: usize,
    },
    CoverageMismatch {
        expected_final_tick: u64,
        max_checkpoint_tick: u64,
        has_expected_checkpoint: bool,
        max_frame_tick: Option<u64>,
    },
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
            ReplayError::DuplicateCheckpoint { tick, occurrences } => write!(
                f,
                "Duplicate checkpoint at tick {tick} ({occurrences} occurrences)"
            ),
            ReplayError::CoverageMismatch {
                expected_final_tick,
                max_checkpoint_tick,
                has_expected_checkpoint,
                max_frame_tick,
            } => {
                let frame_info = match max_frame_tick {
                    Some(ft) => format!(", max_frame_tick={ft}"),
                    None => String::new(),
                };
                write!(
                    f,
                    "Coverage mismatch: expected_final_tick={expected_final_tick}, max_checkpoint_tick={max_checkpoint_tick}, has_expected_checkpoint={has_expected_checkpoint}{frame_info}"
                )
            }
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
