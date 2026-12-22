use crate::replay::{ReplayRecordError, ReplayRecorder};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static RUN_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generates a collision-free run identifier strictly using `[a-zA-Z0-9_-]`.
pub fn generate_server_run_id() -> String {
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let pid = std::process::id();
    let seq = RUN_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{ts}_{pid}_{seq}")
}

/// Sanitizes a logical map name for filenames strictly to `[a-zA-Z0-9_-]`.
pub fn sanitize_map_name_for_filename(map_name: &str) -> String {
    let sanitized: String = map_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "map".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Builds collision-free automatic capture paths:
/// `<replays_dir>/run_<server_run_id>_match_<match_seq>_room_<id>_<sanitized_map>_seed<seed>.loci`
/// and sibling `.sessions.jsonl`.
pub fn build_automatic_capture_paths(
    replays_dir: &Path,
    server_run_id: &str,
    match_seq: u64,
    room_id: u64,
    map_name: &str,
    seed: u64,
) -> (PathBuf, PathBuf) {
    let safe_map = sanitize_map_name_for_filename(map_name);
    let stem = format!("run_{server_run_id}_match_{match_seq}_room_{room_id}_{safe_map}_seed{seed}");
    let replay_path = replays_dir.join(format!("{stem}.loci"));
    let telemetry_path = replays_dir.join(format!("{stem}.sessions.jsonl"));
    (replay_path, telemetry_path)
}

/// Derives the sibling `.sessions.jsonl` path for an explicit replay path.
pub fn derive_companion_telemetry_path(replay_path: &Path) -> PathBuf {
    let parent = replay_path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = replay_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("replay.loci");
    let stem = file_name.strip_suffix(".loci").unwrap_or(file_name);
    parent.join(format!("{stem}.sessions.jsonl"))
}

/// Exclusively reserves a file path via `create_new(true)`, creating parent directories if needed.
pub fn reserve_exclusive_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Tracks newly reserved capture paths and removes ONLY those paths on drop unless disarmed.
pub struct CaptureRollbackGuard {
    created_paths: Vec<PathBuf>,
    armed: bool,
}

impl Default for CaptureRollbackGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureRollbackGuard {
    pub fn new() -> Self {
        Self {
            created_paths: Vec::new(),
            armed: true,
        }
    }

    pub fn track(&mut self, path: PathBuf) {
        self.created_paths.push(path);
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CaptureRollbackGuard {
    fn drop(&mut self) {
        if self.armed {
            for path in self.created_paths.drain(..) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Optional fault-injection hook for replay atomic persistence tests.
#[doc(hidden)]
pub type ReplayWriteFaultHook =
    std::sync::Arc<dyn Fn(/* is_final */ bool, /* tick */ Option<u64>) -> Result<(), ReplayRecordError> + Send + Sync>;

/// Optional fault-injection hook for the atomic rename/replacement step after temp write & flush.
#[doc(hidden)]
pub type ReplayRenameFaultHook =
    std::sync::Arc<dyn Fn(&Path, &Path) -> io::Result<()> + Send + Sync>;

/// Atomically persists a validated replay via `ReplayRecorder::to_bytes()`, an exclusively
/// created sibling temporary file, checked write & flush, and rename into `target_path`.
///
/// On failure, removes only the temporary file and preserves any previously valid `target_path`.
/// Returns the last checkpoint tick persisted inside the published file.
pub fn write_replay_atomic(
    recorder: &ReplayRecorder,
    target_path: &Path,
) -> Result<Option<u64>, ReplayRecordError> {
    write_replay_atomic_with_hook(recorder, target_path, None)
}

#[doc(hidden)]
pub fn write_replay_atomic_with_hook(
    recorder: &ReplayRecorder,
    target_path: &Path,
    rename_hook: Option<&ReplayRenameFaultHook>,
) -> Result<Option<u64>, ReplayRecordError> {
    let bytes = recorder.to_bytes()?;
    if target_path.is_dir() {
        return Err(ReplayRecordError::Io(io::Error::other(format!(
            "target replay path '{}' is a directory",
            target_path.display()
        ))));
    }

    let parent = match target_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("replay.loci");
    let pid = std::process::id();
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let mut tmp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;

    if let Err(err) = tmp_file.write_all(&bytes).and_then(|()| tmp_file.flush()) {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ReplayRecordError::Io(err));
    }
    drop(tmp_file);

    if let Some(hook) = rename_hook
        && let Err(err) = hook(&tmp_path, target_path)
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ReplayRecordError::Io(err));
    }

    if let Err(err) = std::fs::rename(&tmp_path, target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ReplayRecordError::Io(err));
    }

    Ok(recorder.checkpoints().last().map(|cp| cp.tick))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::instance::Instance;

    #[test]
    fn test_sanitize_and_automatic_capture_paths() {
        assert_eq!(sanitize_map_name_for_filename("arena/v1:test!"), "arena_v1_test");
        assert_eq!(sanitize_map_name_for_filename("///"), "map");

        let (replay, tel) = build_automatic_capture_paths(
            Path::new("./replays"),
            "20261222T000000Z_1_1",
            3,
            2,
            "my map/1",
            42,
        );
        assert_eq!(
            replay,
            PathBuf::from("./replays/run_20261222T000000Z_1_1_match_3_room_2_my_map_1_seed42.loci")
        );
        assert_eq!(
            tel,
            PathBuf::from(
                "./replays/run_20261222T000000Z_1_1_match_3_room_2_my_map_1_seed42.sessions.jsonl"
            )
        );
    }

    #[test]
    fn test_exclusive_reservation_and_rollback_guard() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing.loci");
        std::fs::write(&existing, b"keep-me").unwrap();
        assert!(reserve_exclusive_file(&existing).is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");

        let new_file = dir.path().join("new.loci");
        {
            let mut guard = CaptureRollbackGuard::new();
            let _f = reserve_exclusive_file(&new_file).unwrap();
            guard.track(new_file.clone());
            assert!(new_file.exists());
            // Dropped while armed -> cleaned up
        }
        assert!(!new_file.exists());
        assert!(existing.exists());
    }

    #[test]
    fn test_atomic_replay_write_preserves_prior_valid_file_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("match.loci");
        let _reserved = reserve_exclusive_file(&target).unwrap();

        let mut inst = Instance::new(1, 30, 60, 42);
        let mut rec = ReplayRecorder::new(1, 30, 42, "m".into(), 60, String::new(), String::new());
        inst.tick(0).unwrap();
        rec.record_state_checkpoint(0, &inst);

        let cp = write_replay_atomic(&rec, &target).unwrap();
        assert_eq!(cp, Some(0));
        let valid_bytes = std::fs::read(&target).unwrap();

        // Inject an invalid entry so to_bytes() fails; previous valid file must remain untouched.
        rec.record_tick(
            1,
            vec![crate::network::packets::ReplayIntentEntry {
                entity_id: 1,
                player_name: String::new(),
                intent: None,
                engine_event: None,
            }],
        );
        assert!(write_replay_atomic(&rec, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), valid_bytes);
    }
}
