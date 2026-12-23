// Replay player for deterministic match playback and offline verification (ADR-0010, ADR-0011).

use super::csv::{CsvExportReport, CsvTelemetryWriter};
use super::error::validate_replay_entries;
pub use super::error::ReplayError;
use super::hash::compute_canonical_state_hash;
use crate::network::InboundClientPacket;
use crate::network::packets::{
    ReplayCheckpoint, ReplayFile, ReplayHeader, ReplayIntentEntry, ReplayTickFrame, ServerPacket,
    client_intent, server_packet,
};
use crate::world::instance::{Instance, ReplayEntryError};
use prost::Message;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Specifies which Lua script source to prepare for replay playback.
#[derive(Debug, Clone, Copy)]
pub enum ReplayScriptSelection<'a> {
    /// Use the embedded payload from the replay header if present, otherwise require an empty hash.
    Embedded,
    /// Use an explicit local script path (file or directory) with no fallback on failure or mismatch.
    ExplicitPath(&'a Path),
    /// Check `{dir}/{map_name}/main.lua` strictly contained under `dir`; if absent or ineligible
    /// (empty, `.`, absolute, `..`, or symlink escaping `dir`), fall back to the embedded payload.
    /// If an eligible local script exists or fails access checks, never fall back on failure or mismatch.
    LocalDirOrEmbedded(&'a Path),
}

/// Diagnostic report generated when a state checksum mismatch occurs during replay verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesyncReport {
    pub tick: u64,
    pub expected_hash: String,
    pub actual_hash: String,
    pub expected_entities: u32,
    pub actual_entities: usize,
    pub entity_summary: Vec<String>,
}

impl std::fmt::Display for DesyncReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "================================================================================"
        )?;
        writeln!(
            f,
            "                       REPLAY STATE DESYNC DETECTED                             "
        )?;
        writeln!(
            f,
            "================================================================================"
        )?;
        writeln!(f, "Desync Tick:         {}", self.tick)?;
        writeln!(f, "Expected SHA-256:    {}", self.expected_hash)?;
        writeln!(f, "Actual SHA-256:      {}", self.actual_hash)?;
        writeln!(f, "Expected Entities:   {}", self.expected_entities)?;
        writeln!(f, "Actual Entities:     {}", self.actual_entities)?;
        writeln!(f, "--- Entity State Breakdown ---")?;
        for entry in &self.entity_summary {
            writeln!(f, "  {}", entry)?;
        }
        writeln!(
            f,
            "================================================================================"
        )
    }
}

impl std::error::Error for DesyncReport {}

/// Report summarizing a successful deterministic replay verification run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub total_ticks: u64,
    pub total_frames: usize,
    pub verified_checkpoints: usize,
    pub final_hash: String,
}

impl std::fmt::Display for VerificationReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Replay Verification Passed: {} ticks, {} frames, {} checkpoints verified. Final SHA-256: {}",
            self.total_ticks, self.total_frames, self.verified_checkpoints, self.final_hash
        )
    }
}

pub struct ReplayPlayer {
    replay: ReplayFile,
}

impl ReplayPlayer {
    /// Loads and parses a .loci replay file from disk.
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, ReplayError> {
        let bytes = std::fs::read(path)?;
        Self::from_bytes(&bytes)
    }

    /// Parses a .loci replay file from raw bytes, verifying header magic and version.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ReplayError> {
        let replay = ReplayFile::decode(bytes)?;

        let header = replay.header.as_ref().ok_or_else(|| ReplayError::Format {
            tick: None,
            entry_index: None,
            entity_id: None,
            message: "Missing replay header".to_string(),
        })?;
        if header.magic != "LOCI_REPLAY" {
            return Err(ReplayError::Format {
                tick: None,
                entry_index: None,
                entity_id: None,
                message: format!(
                    "Invalid magic bytes: '{}', expected 'LOCI_REPLAY'",
                    header.magic
                ),
            });
        }
        if header.version != 1 && header.version != 2 {
            return Err(ReplayError::Format {
                tick: None,
                entry_index: None,
                entity_id: None,
                message: format!(
                    "Unsupported replay version: {}, expected 1 or 2",
                    header.version
                ),
            });
        }
        if let Err(err) = validate_replay_entries(header.version, &replay.frames) {
            return Err(ReplayError::Format {
                tick: Some(err.tick),
                entry_index: Some(err.entry_index),
                entity_id: Some(err.entity_id),
                message: err.reason,
            });
        }

        Ok(Self { replay })
    }

    /// Ensures the replay has at least one recorded checkpoint for verification (PR #75).
    /// Call before preparing or validating scripts (F-04).
    pub fn ensure_verifiable(&self) -> Result<(), ReplayError> {
        if self.replay.checkpoints.is_empty() {
            return Err(ReplayError::Unverifiable(
                "Replay verification unavailable: no checkpoints recorded".to_string(),
            ));
        }
        Ok(())
    }

    /// Optional R4-06 terminal coverage audit (invoked strictly with `--expect-final-tick N`).
    ///
    /// Inspects raw `self.replay.checkpoints` before `BTreeMap` grouping, rejecting any repeated
    /// checkpoint tick (`DuplicateCheckpoint`), requiring exactly one checkpoint at
    /// `expected_final_tick` as the highest checkpoint tick, and rejecting any later frame or
    /// checkpoint (`CoverageMismatch`). A frame at `expected_final_tick` is optional.
    pub fn validate_terminal_coverage(&self, expected_final_tick: u64) -> Result<(), ReplayError> {
        self.ensure_verifiable()?;

        let mut counts: BTreeMap<u64, usize> = BTreeMap::new();
        for cp in &self.replay.checkpoints {
            *counts.entry(cp.tick).or_insert(0) += 1;
        }
        for (&tick, &occurrences) in &counts {
            if occurrences > 1 {
                return Err(ReplayError::DuplicateCheckpoint { tick, occurrences });
            }
        }

        let max_checkpoint_tick = counts
            .keys()
            .next_back()
            .copied()
            .expect("ensure_verifiable guaranteed non-empty checkpoints");
        let has_expected_checkpoint = counts.get(&expected_final_tick).copied() == Some(1);
        let max_frame_tick = self.replay.frames.iter().map(|f| f.tick).max();
        let has_later_frame = max_frame_tick.is_some_and(|ft| ft > expected_final_tick);

        if !has_expected_checkpoint || max_checkpoint_tick != expected_final_tick || has_later_frame
        {
            return Err(ReplayError::CoverageMismatch {
                expected_final_tick,
                max_checkpoint_tick,
                has_expected_checkpoint,
                max_frame_tick,
            });
        }
        Ok(())
    }

    /// Validates the embedded script payload bytes against `header.script_hash` whenever present.
    fn validate_embedded_script_payload(&self) -> Result<(), ReplayError> {
        let header = self.header();
        if !header.script_payload.is_empty() {
            let actual_hash = Instance::hash_script_payload(&header.script_payload);
            if header.script_hash.is_empty() {
                return Err(ReplayError::ScriptMismatch {
                    source: "embedded replay payload".to_string(),
                    expected_hash: header.script_hash.clone(),
                    actual_hash: Some(actual_hash),
                    reason: "Embedded script payload present but header script_hash is empty"
                        .to_string(),
                });
            }
            if actual_hash != header.script_hash {
                return Err(ReplayError::ScriptMismatch {
                    source: "embedded replay payload".to_string(),
                    expected_hash: header.script_hash.clone(),
                    actual_hash: Some(actual_hash),
                    reason: "Embedded script payload SHA-256 does not match header script_hash"
                        .to_string(),
                });
            }
        }
        Ok(())
    }

    /// Validates both the recording's embedded payload and a caller-prepared instance unconditionally.
    /// Never reloads the script or re-runs `on_init`.
    fn validate_prepared_instance(&self, instance: &Instance) -> Result<(), ReplayError> {
        self.validate_embedded_script_payload()?;
        let header = self.header();
        if instance.script_hash != header.script_hash {
            let actual_hash = (!instance.script_hash.is_empty()).then(|| instance.script_hash.clone());
            let reason = if header.script_hash.is_empty() {
                "Header expects no script, but prepared instance has a script loaded"
            } else if instance.script_hash.is_empty() {
                "Replay requires a script, but prepared instance has no script loaded"
            } else {
                "Prepared instance script hash does not match replay header script_hash"
            };
            return Err(ReplayError::ScriptMismatch {
                source: "prepared instance".to_string(),
                expected_hash: header.script_hash.clone(),
                actual_hash,
                reason: reason.to_string(),
            });
        }
        Ok(())
    }

    /// Parses `header.map_name` as a relative logical path strictly under a scripts root.
    /// Returns `None` for empty strings, `.`, drive/root prefixes, or `..` traversal components.
    /// Callers must NOT reject the replay file itself based on this helper; ineligible names
    /// remain valid metadata and simply skip local auto-discovery.
    fn parse_relative_map_path(map_name: &str) -> Option<PathBuf> {
        let mut rel = PathBuf::new();
        for comp in Path::new(map_name).components() {
            match comp {
                Component::Prefix(_) | Component::RootDir | Component::ParentDir => return None,
                Component::CurDir => {}
                Component::Normal(seg) => rel.push(seg),
            }
        }
        if rel.as_os_str().is_empty() {
            None
        } else {
            Some(rel)
        }
    }

    /// Resolves `{dir}/{map_name}/main.lua` strictly contained within `dir` by canonical
    /// path components. Returns `Ok(None)` when `map_name` is ineligible, `dir` does not
    /// exist, no eligible `main.lua` is present, or a symlink escapes `dir`. Returns `Err`
    /// for real access errors (such as `PermissionDenied`) on the root or an eligible entry.
    fn resolve_local_map_script(dir: &Path, map_name: &str) -> Result<Option<PathBuf>, ReplayError> {
        let Some(rel_map) = Self::parse_relative_map_path(map_name) else {
            return Ok(None);
        };

        let canonical_root = match std::fs::canonicalize(dir) {
            Ok(root) => root,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(e) => {
                return Err(ReplayError::ScriptInitialization {
                    source: format!("scripts directory '{}'", dir.display()),
                    message: format!("Failed to access scripts directory '{}': {e}", dir.display()),
                });
            }
        };

        let mut cur = canonical_root.clone();
        for seg in rel_map.components() {
            let next = cur.join(seg);
            let meta = match std::fs::symlink_metadata(&next) {
                Ok(m) => m,
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    return Ok(None);
                }
                Err(e) => {
                    return Err(ReplayError::ScriptInitialization {
                        source: format!("local script directory '{}'", next.display()),
                        message: format!(
                            "Failed to access local script directory '{}': {e}",
                            next.display()
                        ),
                    });
                }
            };
            if meta.file_type().is_symlink() {
                match std::fs::canonicalize(&next) {
                    Ok(resolved) => {
                        if !resolved.starts_with(&canonical_root) {
                            return Ok(None);
                        }
                        cur = resolved;
                    }
                    Err(e)
                        if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                    {
                        return Ok(None);
                    }
                    Err(e) => {
                        return Err(ReplayError::ScriptInitialization {
                            source: format!("local script directory '{}'", next.display()),
                            message: format!(
                                "Failed to access local script directory '{}': {e}",
                                next.display()
                            ),
                        });
                    }
                }
            } else {
                cur = next;
            }
        }

        if !cur.starts_with(&canonical_root) || cur == canonical_root {
            return Ok(None);
        }

        let candidate = cur.join("main.lua");
        let _ = match std::fs::symlink_metadata(&candidate) {
            Ok(m) => m,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(e) => {
                return Err(ReplayError::ScriptInitialization {
                    source: format!("local script '{}'", candidate.display()),
                    message: format!("Failed to access local script '{}': {e}", candidate.display()),
                });
            }
        };

        let canonical_candidate = match std::fs::canonicalize(&candidate) {
            Ok(c) => c,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(e) => {
                return Err(ReplayError::ScriptInitialization {
                    source: format!("local script '{}'", candidate.display()),
                    message: format!("Failed to access local script '{}': {e}", candidate.display()),
                });
            }
        };

        if !canonical_candidate.starts_with(&canonical_root) {
            return Ok(None);
        }

        match std::fs::metadata(&canonical_candidate) {
            Ok(m) if m.is_file() => Ok(Some(canonical_candidate)),
            Ok(_) => Ok(None),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                Ok(None)
            }
            Err(e) => Err(ReplayError::ScriptInitialization {
                source: format!("local script '{}'", canonical_candidate.display()),
                message: format!(
                    "Failed to access local script '{}': {e}",
                    canonical_candidate.display()
                ),
            }),
        }
    }

    /// Validates the recording and the selected script source before initializing Lua,
    /// then constructs a fresh `Instance` and runs `on_init` at most once (ADR-0024, F-01).
    pub fn prepare_instance(
        &self,
        selection: ReplayScriptSelection<'_>,
        logging_enabled: bool,
    ) -> Result<Instance, ReplayError> {
        // Always validate the recorded embedded payload first, even if a local override is selected.
        self.validate_embedded_script_payload()?;

        let header = self.header();
        enum ChosenSource<'a> {
            Local(&'a Path),
            LocalOwned(PathBuf),
            Embedded,
            None,
        }

        let chosen = match selection {
            ReplayScriptSelection::ExplicitPath(path) => ChosenSource::Local(path),
            ReplayScriptSelection::LocalDirOrEmbedded(dir) => {
                if let Some(candidate) = Self::resolve_local_map_script(dir, &header.map_name)? {
                    ChosenSource::LocalOwned(candidate)
                } else if !header.script_payload.is_empty() {
                    ChosenSource::Embedded
                } else {
                    ChosenSource::None
                }
            }
            ReplayScriptSelection::Embedded => {
                if !header.script_payload.is_empty() {
                    ChosenSource::Embedded
                } else {
                    ChosenSource::None
                }
            }
        };

        let mut instance =
            Instance::new(header.instance_id, header.tick_rate, 60, header.random_seed);
        instance.logging_enabled = logging_enabled;

        let local_path_opt = match chosen {
            ChosenSource::Local(p) => Some(p.to_path_buf()),
            ChosenSource::LocalOwned(p) => Some(p),
            ChosenSource::Embedded => {
                crate::log_info!(
                    "Replay",
                    "Loading embedded script payload from replay header (hash: {})",
                    header.script_hash
                );
                instance
                    .load_script(&header.script_payload)
                    .map_err(|message| ReplayError::ScriptInitialization {
                        source: "embedded replay payload".to_string(),
                        message,
                    })?;
                return Ok(instance);
            }
            ChosenSource::None => {
                if !header.script_hash.is_empty() {
                    let reason = if matches!(selection, ReplayScriptSelection::Embedded) {
                        "Replay requires a script, but no embedded script payload is present"
                    } else {
                        "Replay requires a script, but no embedded or local script is available"
                    };
                    return Err(ReplayError::ScriptMismatch {
                        source: "no script available".to_string(),
                        expected_hash: header.script_hash.clone(),
                        actual_hash: None,
                        reason: reason.to_string(),
                    });
                }
                return Ok(instance);
            }
        };

        let local_path = local_path_opt.unwrap();
        let source_label = format!("local script '{}'", local_path.display());
        match std::fs::metadata(&local_path) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(ReplayError::ScriptMismatch {
                    source: source_label,
                    expected_hash: header.script_hash.clone(),
                    actual_hash: None,
                    reason: "Selected local script path does not exist".to_string(),
                });
            }
            Err(e) => {
                return Err(ReplayError::ScriptInitialization {
                    source: source_label,
                    message: format!(
                        "Failed to access local script '{}': {e}",
                        local_path.display()
                    ),
                });
            }
        }

        let payload = Instance::prepare_script_payload_from_file(&local_path).map_err(|message| {
            ReplayError::ScriptInitialization {
                source: source_label.clone(),
                message,
            }
        })?;
        let actual_hash = Instance::hash_script_payload(&payload);
        if header.script_hash.is_empty() || actual_hash != header.script_hash {
            let reason = if header.script_hash.is_empty() {
                "Header expects no script, but a local script was selected"
            } else {
                "Selected local script SHA-256 does not match replay header script_hash"
            };
            return Err(ReplayError::ScriptMismatch {
                source: source_label,
                expected_hash: header.script_hash.clone(),
                actual_hash: Some(actual_hash),
                reason: reason.to_string(),
            });
        }

        crate::log_info!(
            "Replay",
            "Loading local script bundle from '{}'",
            local_path.display()
        );
        instance
            .load_script(&payload)
            .map_err(|message| ReplayError::ScriptInitialization {
                source: source_label,
                message,
            })?;

        Ok(instance)
    }

    fn collect_entries_by_tick(&self) -> (BTreeMap<u64, Vec<&ReplayIntentEntry>>, u64) {
        let mut entries_by_tick: BTreeMap<u64, Vec<&ReplayIntentEntry>> = BTreeMap::new();
        for frame in &self.replay.frames {
            entries_by_tick
                .entry(frame.tick)
                .or_default()
                .extend(frame.entries.iter());
        }
        let end_tick = entries_by_tick
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .max(
                self.replay
                    .checkpoints
                    .iter()
                    .map(|c| c.tick)
                    .max()
                    .unwrap_or(0),
            );
        (entries_by_tick, end_tick)
    }

    fn apply_tick_entries(
        instance: &mut Instance,
        tick: u64,
        entries: Option<&[&ReplayIntentEntry]>,
    ) -> Result<(), ReplayError> {
        instance.set_active_tick(tick);
        if let Some(entries) = entries {
            for (entry_index, entry) in entries.iter().enumerate() {
                instance.apply_replay_entry(entry).map_err(|err| match err {
                    ReplayEntryError::Format(message) => ReplayError::Format {
                        tick: Some(tick),
                        entry_index: Some(entry_index),
                        entity_id: Some(entry.entity_id),
                        message,
                    },
                    ReplayEntryError::Execution(message) => ReplayError::Execution {
                        tick,
                        entry_index: Some(entry_index),
                        entity_id: Some(entry.entity_id),
                        message,
                    },
                })?;
            }
        }
        instance
            .tick_without_timeouts(tick)
            .map_err(|message| ReplayError::Execution {
                tick,
                entry_index: None,
                entity_id: None,
                message,
            })
    }

    /// Runs headless verification against recorded state checksums as fast as possible.
    /// Reads and verifies all frames, applying them to a newly created instance prepared
    /// from the replay's embedded script payload (or script-free if hash and payload are empty).
    pub fn verify_determinism(&mut self) -> Result<VerificationReport, ReplayError> {
        self.ensure_verifiable()?;
        let mut instance = self.prepare_instance(ReplayScriptSelection::Embedded, false)?;
        self.verify_determinism_with_instance(&mut instance)
    }

    /// Runs headless verification enforcing R4-06 terminal coverage at `expected_final_tick`.
    pub fn verify_determinism_with_expected_final_tick(
        &mut self,
        expected_final_tick: u64,
    ) -> Result<VerificationReport, ReplayError> {
        self.validate_terminal_coverage(expected_final_tick)?;
        let mut instance = self.prepare_instance(ReplayScriptSelection::Embedded, false)?;
        self.verify_determinism_with_instance(&mut instance)
    }

    /// Runs deterministic verification against `instance` while enforcing R4-06 terminal coverage.
    pub fn verify_determinism_with_instance_and_expected_final_tick(
        &mut self,
        instance: &mut Instance,
        expected_final_tick: u64,
    ) -> Result<VerificationReport, ReplayError> {
        self.validate_terminal_coverage(expected_final_tick)?;
        self.verify_determinism_with_instance(instance)
    }

    /// Reads and verifies all frames, applying them to the provided instance.
    /// This is useful when the instance needs to be pre-configured with map geometry.
    pub fn verify_determinism_with_instance(
        &mut self,
        instance: &mut Instance,
    ) -> Result<VerificationReport, ReplayError> {
        // Playback and CSV export can still consume a replay without hashes.
        // Verification, however, must compare at least one recorded state.
        self.ensure_verifiable()?;
        self.validate_prepared_instance(instance)?;

        let (entries_by_tick, end_tick) = self.collect_entries_by_tick();
        let checkpoints_by_tick: BTreeMap<u64, &ReplayCheckpoint> = self
            .replay
            .checkpoints
            .iter()
            .map(|c| (c.tick, c))
            .collect();

        for tick in 0..=end_tick {
            Self::apply_tick_entries(
                instance,
                tick,
                entries_by_tick.get(&tick).map(Vec::as_slice),
            )?;

            if let Some(checkpoint) = checkpoints_by_tick.get(&tick) {
                let actual_hash = compute_canonical_state_hash(instance, tick);
                if actual_hash.as_slice() != checkpoint.state_sha256.as_slice() {
                    let entity_summary = instance
                        .entities
                        .values()
                        .map(|e| {
                            let (px, py) = e.position.to_f32();
                            let (vx, vy) = e.velocity.to_f32();
                            format!(
                                "Entity {} ('{}') @ ({:.2}, {:.2}) vel=({:.2}, {:.2})",
                                e.id, e.name, px, py, vx, vy
                            )
                        })
                        .collect();

                    return Err(ReplayError::Desync(DesyncReport {
                        tick,
                        expected_hash: hex_encode(&checkpoint.state_sha256),
                        actual_hash: hex_encode(&actual_hash),
                        expected_entities: checkpoint.active_entities,
                        actual_entities: instance.entities.len(),
                        entity_summary,
                    }));
                }
            }
        }

        let final_hash = hex_encode(&compute_canonical_state_hash(instance, end_tick));

        Ok(VerificationReport {
            total_ticks: end_tick,
            total_frames: self.replay.frames.len(),
            verified_checkpoints: checkpoints_by_tick.len(),
            final_hash,
        })
    }

    /// Deterministically runs the replay and exports per-tick, per-entity telemetry to CSV.
    pub fn export_csv<P: AsRef<Path>>(
        &self,
        output_path: P,
    ) -> Result<CsvExportReport, ReplayError> {
        let mut instance = self.prepare_instance(ReplayScriptSelection::Embedded, false)?;
        self.export_csv_with_instance(&mut instance, output_path)
    }

    /// Deterministically runs the replay against a caller-configured `Instance` and writes CSV telemetry.
    pub fn export_csv_with_instance<P: AsRef<Path>>(
        &self,
        instance: &mut Instance,
        output_path: P,
    ) -> Result<CsvExportReport, ReplayError> {
        self.validate_prepared_instance(instance)?;

        let (entries_by_tick, end_tick) = self.collect_entries_by_tick();

        let mut csv = CsvTelemetryWriter::create(&output_path)?;
        for tick in 0..=end_tick {
            Self::apply_tick_entries(
                instance,
                tick,
                entries_by_tick.get(&tick).map(Vec::as_slice),
            )?;
            csv.write_instance_tick(tick, instance)?;
        }
        csv.flush()?;

        Ok(CsvExportReport {
            total_ticks: end_tick,
            rows_written: csv.rows_written(),
            output_path: output_path.as_ref().display().to_string(),
        })
    }

    /// Streams the replay match in real-time (or at scaled speed) and broadcasts
    /// authoritative WorldState snapshots over UDP to all connected spectator clients.
    pub fn broadcast_live(
        &mut self,
        socket: Arc<UdpSocket>,
        intent_rx: mpsc::Receiver<InboundClientPacket>,
        speed: f32,
        max_spectators: usize,
        running: Arc<AtomicBool>,
    ) -> Result<(), ReplayError> {
        let mut instance = self.prepare_instance(ReplayScriptSelection::Embedded, false)?;
        self.broadcast_live_with_instance(
            &mut instance,
            socket,
            intent_rx,
            speed,
            max_spectators,
            running,
        )
    }

    /// Streams the replay match against a caller-prepared `Instance` and broadcasts
    /// authoritative WorldState snapshots over UDP to all connected spectator clients.
    pub fn broadcast_live_with_instance(
        &mut self,
        instance: &mut Instance,
        socket: Arc<UdpSocket>,
        intent_rx: mpsc::Receiver<InboundClientPacket>,
        speed: f32,
        max_spectators: usize,
        running: Arc<AtomicBool>,
    ) -> Result<(), ReplayError> {
        self.validate_prepared_instance(instance)?;

        let max_spectators = if max_spectators == 0 {
            128
        } else {
            max_spectators
        };
        const TERMINAL_FRAME_RETRIES: usize = 3;
        const TERMINAL_FRAME_DELAY_MS: u64 = 15;

        let header = self.header();
        let original_speed = speed;
        let speed = if speed <= 0.0 {
            1.0
        } else {
            speed.clamp(0.1, 10.0)
        };
        if (speed - original_speed).abs() > 0.001 {
            crate::log_warn!(
                "Spectator",
                "Playback speed clamped from {:.1}x to {:.1}x",
                original_speed,
                speed
            );
        }

        let base_tick_hz = header.tick_rate as f64 * speed as f64;
        let tick_duration = Duration::from_secs_f64(1.0 / base_tick_hz);
        let max_accumulator = tick_duration * 5;

        let (entries_by_tick, end_tick) = self.collect_entries_by_tick();

        // Track connected spectator clients (SocketAddr -> last activity timestamp)
        let mut spectators: BTreeMap<SocketAddr, Instant> = BTreeMap::new();
        let spectator_timeout = Duration::from_secs(10);

        let mut accumulator = Duration::ZERO;
        let mut last_time = Instant::now();
        let mut tick_count = 0u64;
        let mut out_buf = Vec::with_capacity(2048);

        running.store(true, Ordering::Relaxed);
        crate::log_info!(
            "Spectator",
            "Replay broadcast started ({} Hz at {:.1}x speed, total ticks: {})",
            header.tick_rate,
            speed,
            end_tick
        );

        while running.load(Ordering::Relaxed) && tick_count <= end_tick {
            let now = Instant::now();
            let delta = now.duration_since(last_time);
            last_time = now;

            accumulator = (accumulator + delta).min(max_accumulator);

            while accumulator >= tick_duration && tick_count <= end_tick {
                // 1. Drain incoming spectator intents & register/refresh spectator sessions
                while let Ok(pkt) = intent_rx.try_recv() {
                    let addr = pkt.addr;
                    let intent = pkt.intent;
                    let now = Instant::now();
                    if spectators.contains_key(&addr) {
                        spectators.insert(addr, now);
                    } else if spectators.len() < max_spectators {
                        spectators.insert(addr, now);
                        crate::log_info!(
                            "Spectator",
                            "New spectator client registered: {} ({}/{} active)",
                            addr,
                            spectators.len(),
                            max_spectators
                        );
                    } else {
                        crate::log_warn!(
                            "Spectator",
                            "Rejected spectator client {}: maximum capacity ({} spectators) reached",
                            addr,
                            max_spectators
                        );
                    }

                    if let Some(client_intent::Intent::Disconnect(_)) = intent.intent {
                        spectators.remove(&addr);
                        crate::log_info!("Spectator", "Spectator client disconnected: {}", addr);
                    }
                }

                // 2. Sweep timed-out spectators (> 10s inactivity)
                let now = Instant::now();
                spectators.retain(|addr, last_seen| {
                    if now.duration_since(*last_seen) > spectator_timeout {
                        crate::log_info!("Spectator", "Spectator client {} timed out", addr);
                        false
                    } else {
                        true
                    }
                });

                // 3. Apply recorded match intents & advance deterministic simulation physics
                Self::apply_tick_entries(
                    instance,
                    tick_count,
                    entries_by_tick.get(&tick_count).map(Vec::as_slice),
                )?;

                // 4. Generate WorldState snapshot
                let world_state = instance.create_snapshot(tick_count);
                instance.clear_tick_actions();
                let packet = ServerPacket {
                    sequence_id: tick_count,
                    ack_movement_sequence_id: 0,
                    room_id: 0,
                    session_epoch: 0,
                    payload: Some(server_packet::Payload::WorldState(world_state)),
                };

                // 5. Encode and broadcast to all active spectators
                out_buf.clear();
                if let Ok(()) = packet.encode(&mut out_buf) {
                    for spectator_addr in spectators.keys() {
                        let _ = socket.send_to(&out_buf, spectator_addr);
                    }
                }

                tick_count += 1;
                accumulator -= tick_duration;
            }

            thread::sleep(Duration::from_micros(500));
        }

        // Send trailing terminal frames so connected spectator clients reliably receive the final state
        let terminal_state = instance.create_snapshot(tick_count);
        let terminal_packet = ServerPacket {
            sequence_id: tick_count,
            ack_movement_sequence_id: 0,
            room_id: 0,
            session_epoch: 0,
            payload: Some(server_packet::Payload::WorldState(terminal_state)),
        };
        out_buf.clear();
        if let Ok(()) = terminal_packet.encode(&mut out_buf) {
            for spectator_addr in spectators.keys() {
                for _ in 0..TERMINAL_FRAME_RETRIES {
                    let _ = socket.send_to(&out_buf, spectator_addr);
                    thread::sleep(Duration::from_millis(TERMINAL_FRAME_DELAY_MS));
                }
            }
        }

        crate::log_info!(
            "Spectator",
            "Replay broadcast finished at tick {}",
            tick_count.saturating_sub(1)
        );
        Ok(())
    }

    pub fn header(&self) -> &ReplayHeader {
        self.replay.header.as_ref().unwrap()
    }

    pub fn frames(&self) -> &[ReplayTickFrame] {
        &self.replay.frames
    }

    pub fn checkpoints(&self) -> &[ReplayCheckpoint] {
        &self.replay.checkpoints
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::packets::{
        ClientIntent, JoinIntent, ReplayIntentEntry, client_intent,
    };
    use crate::replay::ReplayRecorder;

    #[test]
    fn test_replay_player_verify_success() {
        // Note: Empty script hash is acceptable in this unit test since script hash verification logic is tested separately.
        let mut recorder =
            ReplayRecorder::new(1, 30, 42, "test_arena".to_string(), 10, "".to_string(), "".to_string());

        // Tick 1: Join Alice
        recorder.record_tick(
            1,
            vec![ReplayIntentEntry {
                entity_id: 1,
                player_name: "Alice".to_string(),
                intent: Some(ClientIntent {
                    intent: Some(client_intent::Intent::Join(JoinIntent {
                        player_name: "Alice".to_string(),
                    schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
                }),
                engine_event: None,
            }],
        );

        // Tick 2: Ping
        recorder.record_tick(
            2,
            vec![ReplayIntentEntry {
                entity_id: 1,
                player_name: String::new(),
                intent: Some(ClientIntent {
                    intent: Some(client_intent::Intent::Ping(crate::network::packets::PingIntent { client_rtt_us: 0 })),
                }),
                engine_event: None,
            }],
        );

        // Simulate instance ticks to record authentic checkpoints
        let mut sim_instance = Instance::new(1, 30, 10, 42);
        sim_instance.handle_join("127.0.0.1:1000".parse().unwrap(), "Alice".to_string());
        sim_instance.tick(1).unwrap();

        for t in 2..=10 {
            sim_instance.tick(t).unwrap();
        }

        recorder.maybe_record_checkpoint(10, &sim_instance);

        let bytes = recorder.to_bytes().unwrap();
        let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
        let report = player
            .verify_determinism()
            .expect("Verification should pass");

        assert_eq!(report.total_ticks, 10);
        assert_eq!(report.verified_checkpoints, 1);
        assert!(!report.final_hash.is_empty());
    }

    #[test]
    fn test_replay_player_detects_desync() {
        let mut recorder =
            ReplayRecorder::new(1, 30, 42, "test_arena".to_string(), 5, "".to_string(), "".to_string());

        recorder.record_tick(
            1,
            vec![ReplayIntentEntry {
                entity_id: 1,
                player_name: "Bob".to_string(),
                intent: Some(ClientIntent {
                    intent: Some(client_intent::Intent::Join(JoinIntent {
                        player_name: "Bob".to_string(),
                    schema_version: 1, session_token: String::new(), client_capabilities: 0, access_token: String::new() })),
                }),
                engine_event: None,
            }],
        );

        // Record a forged/corrupted checkpoint hash
        recorder.record_checkpoint(5, [0xFF; 32], 1);

        let bytes = recorder.to_bytes().unwrap();
        let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
        let ReplayError::Desync(err) = player.verify_determinism().expect_err("Must detect desync")
        else {
            panic!("Expected ReplayError::Desync");
        };

        assert_eq!(err.tick, 5);
        assert_eq!(err.expected_hash, hex_encode(&[0xFF; 32]));
        assert_ne!(err.actual_hash, err.expected_hash);
        assert_eq!(err.expected_entities, 1);
        assert_eq!(err.actual_entities, 1);
    }

    #[test]
    fn test_replay_player_accessors() {
        let recorder = ReplayRecorder::new(1, 30, 42, "test_arena".to_string(), 10, "".to_string(), "".to_string());
        let bytes = recorder.to_bytes().unwrap();
        let player = ReplayPlayer::from_bytes(&bytes).unwrap();

        assert_eq!(player.header().magic, "LOCI_REPLAY");
        assert_eq!(player.header().map_name, "test_arena");
        assert_eq!(player.frames().len(), 0);
        assert_eq!(player.checkpoints().len(), 0);
    }
}
