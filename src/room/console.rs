use crate::room::manager::{RoomCreateSpec, RoomManager};
use crate::room::outcome::RoomOutcome;
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

/// Bounded capacity of the serial operator console command queue (R-02 Option B).
pub const DEFAULT_ADMIN_QUEUE_CAPACITY: usize = 32;

/// Action requested after executing one operator `stdin` console line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleAction {
    Continue,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdminEnqueueError {
    Full,
    Closed,
}

struct AdminQueueInner {
    items: VecDeque<String>,
    capacity: usize,
    ready: bool,
    eof: bool,
    closed: bool,
    pending_rejections: u64,
}

enum AdminPop {
    Command { line: String, rejected_before: u64 },
    DrainAndExit { rejected_remaining: u64 },
}

/// Bounded FIFO queue decoupling the `stdin` reader from serial command execution (R-02 / R2-01).
/// Shutdown commands (`stop`/`quit`/`exit`/`q`) bypass this queue completely and never touch I/O.
pub struct AdminCommandQueue {
    inner: Mutex<AdminQueueInner>,
    cv: Condvar,
}

impl AdminCommandQueue {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity >= 1, "admin queue capacity must be at least 1");
        Self {
            inner: Mutex::new(AdminQueueInner {
                items: VecDeque::with_capacity(capacity.min(64)),
                capacity,
                ready: false,
                eof: false,
                closed: false,
                pending_rejections: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn try_push(&self, line: String) -> Result<(), AdminEnqueueError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err(AdminEnqueueError::Closed);
        }
        if guard.items.len() >= guard.capacity {
            guard.pending_rejections = guard.pending_rejections.saturating_add(1);
            return Err(AdminEnqueueError::Full);
        }
        guard.items.push_back(line);
        self.cv.notify_one();
        Ok(())
    }

    pub fn mark_ready(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.ready = true;
        self.cv.notify_all();
    }

    pub fn mark_eof(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.eof = true;
        self.cv.notify_all();
    }

    pub fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        self.cv.notify_all();
    }

    #[doc(hidden)]
    pub fn pending_commands_and_rejections_for_test(&self) -> (usize, u64) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (guard.items.len(), guard.pending_rejections)
    }

    #[cfg(test)]
    pub(crate) fn pending_rejections(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_rejections
    }

    fn is_closed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed
    }

    fn pop_next(&self) -> AdminPop {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.closed {
                let rejected_remaining = std::mem::take(&mut guard.pending_rejections);
                return AdminPop::DrainAndExit { rejected_remaining };
            }
            if guard.ready {
                if let Some(line) = guard.items.pop_front() {
                    let rejected_before = std::mem::take(&mut guard.pending_rejections);
                    return AdminPop::Command {
                        line,
                        rejected_before,
                    };
                }
                if guard.pending_rejections > 0 {
                    let rejected_remaining = std::mem::take(&mut guard.pending_rejections);
                    return AdminPop::Command {
                        line: String::new(),
                        rejected_before: rejected_remaining,
                    };
                }
                if guard.eof {
                    let rejected_remaining = std::mem::take(&mut guard.pending_rejections);
                    return AdminPop::DrainAndExit { rejected_remaining };
                }
            }
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn emit_queue_overflow_notice(out: &mut dyn Write, count: u64) {
    if count == 0 {
        return;
    }
    let noun = if count == 1 { "command" } else { "commands" };
    let _ = writeln!(
        out,
        "[Error] Operator command queue is full; {count} {noun} rejected."
    );
    let _ = out.flush();
}

/// Requests shutdown immediately without performing any output, logging, queue wait, or join
/// (R2-01 Option B). Safe to call concurrently from the console reader, executor, and `SIGINT`.
pub fn trigger_immediate_shutdown(
    shutdown_flag: &AtomicBool,
    queue: &AdminCommandQueue,
    manager: &RoomManager,
) {
    shutdown_flag.store(true, Ordering::Release);
    queue.close();
    manager.request_shutdown();
}

/// Decoupled operator console pipeline: one reader thread + one serial executor thread (R-02 / R2-01).
///
/// - The serial executor thread is the SOLE owner of `writer`.
/// - The reader thread NEVER writes, flushes, logs, or waits for the executor.
/// - Shutdown commands (`stop`, `quit`, `exit`, `q`) call `trigger_immediate_shutdown()` directly
///   from the reader thread, bypassing both the admin command queue and UDP data queues.
/// - On queue overflow, a saturating counter records rejected commands without retaining raw lines
///   or credentials; the executor emits an aggregated notice when next able and once on close.
/// - `finish_executor()` closes the queue and joins ONLY the executor thread so a blocked `stdin`
///   reader can never delay shutdown completion.
pub struct ConsolePipeline {
    queue: Arc<AdminCommandQueue>,
    executor_handle: Mutex<Option<JoinHandle<()>>>,
}

impl ConsolePipeline {
    pub fn spawn<R, W, T>(
        manager: Arc<RoomManager>,
        shutdown_flag: Arc<AtomicBool>,
        reader: R,
        writer: W,
        stdout_is_tty: T,
        queue_capacity: usize,
    ) -> Self
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
        T: Fn() -> bool + Send + Sync + 'static,
    {
        let queue = Arc::new(AdminCommandQueue::new(queue_capacity));

        // Reader thread: handles stop aliases immediately; enqueues regular commands non-blockingly.
        // Strictly isolated from output writer and logger (R2-01).
        {
            let mgr_r = Arc::clone(&manager);
            let flag_r = Arc::clone(&shutdown_flag);
            let q_r = Arc::clone(&queue);
            thread::Builder::new()
                .name("loci-console-reader".to_string())
                .spawn(move || {
                    let mut reader = reader;
                    let mut line = String::new();
                    loop {
                        if flag_r.load(Ordering::Acquire) {
                            q_r.close();
                            break;
                        }
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => {
                                // EOF or closed stdin (background mode): stop reading without shutting down.
                                q_r.mark_eof();
                                break;
                            }
                            Ok(_) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                let cmd = trimmed
                                    .split_whitespace()
                                    .next()
                                    .map(str::to_ascii_lowercase)
                                    .unwrap_or_default();
                                if matches!(cmd.as_str(), "stop" | "quit" | "exit" | "q") {
                                    trigger_immediate_shutdown(&flag_r, &q_r, &mgr_r);
                                    break;
                                }
                                match q_r.try_push(line.clone()) {
                                    Ok(()) | Err(AdminEnqueueError::Full) => {}
                                    Err(AdminEnqueueError::Closed) => break,
                                }
                            }
                        }
                    }
                })
                .expect("spawn console reader thread");
        }

        // Single serial executor thread: SOLE owner of `writer`.
        let executor_handle = {
            let mgr_e = Arc::clone(&manager);
            let flag_e = Arc::clone(&shutdown_flag);
            let q_e = Arc::clone(&queue);
            thread::Builder::new()
                .name("loci-console-exec".to_string())
                .spawn(move || {
                    let mut writer = writer;
                    loop {
                        match q_e.pop_next() {
                            AdminPop::Command {
                                line,
                                rejected_before,
                            } => {
                                if rejected_before > 0 {
                                    emit_queue_overflow_notice(&mut writer, rejected_before);
                                }
                                if line.is_empty() {
                                    continue;
                                }
                                // R3-03 Option B: Never break early; close queue and loop back
                                // so `AdminPop::DrainAndExit` emits any final rejection balance once.
                                if flag_e.load(Ordering::Acquire) || q_e.is_closed() {
                                    q_e.close();
                                    continue;
                                }
                                let action = execute_console_line(
                                    &mgr_e,
                                    &line,
                                    stdout_is_tty(),
                                    &mut writer,
                                );
                                if action == ConsoleAction::Shutdown {
                                    trigger_immediate_shutdown(&flag_e, &q_e, &mgr_e);
                                    continue;
                                }
                            }
                            AdminPop::DrainAndExit { rejected_remaining } => {
                                if rejected_remaining > 0 {
                                    emit_queue_overflow_notice(&mut writer, rejected_remaining);
                                }
                                break;
                            }
                        }
                    }
                })
                .expect("spawn console executor thread")
        };

        Self {
            queue,
            executor_handle: Mutex::new(Some(executor_handle)),
        }
    }

    pub fn mark_ready(&self) {
        self.queue.mark_ready();
    }

    pub fn close(&self) {
        self.queue.close();
    }

    /// Returns a handle to the bounded queue for lock-free/non-logging shutdown signalling.
    pub fn queue(&self) -> Arc<AdminCommandQueue> {
        Arc::clone(&self.queue)
    }

    /// Closes the admin queue and joins only the serial executor thread (never the stdin reader).
    pub fn finish_executor(&self) {
        self.queue.close();
        if let Some(handle) = self
            .executor_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn format_opt_u64(val: Option<u64>) -> String {
    val.map_or_else(|| "n/a".to_string(), |v| v.to_string())
}

fn write_room_outcome_summary(out: &mut dyn Write, outcome: &RoomOutcome) {
    let _ = writeln!(out, "[RoomOutcome] {}", outcome.format_log_line());
    if let Some(ref p) = outcome.capture.replay.path {
        let _ = writeln!(out, "  replay:    {p}");
    }
    if let Some(ref p) = outcome.capture.session_telemetry.path {
        let _ = writeln!(out, "  telemetry: {p}");
    }
    if let Some(ref p) = outcome.capture.csv.path {
        let _ = writeln!(out, "  csv:       {p}");
    }
}

/// Centralized private TTY invite delivery policy shared by initial startup and console (R-03 Option B).
///
/// - In `--playtest` mode (including `PLAYTEST_MODE=1`), ANY room creation requires a private
///   interactive TTY on `stdout`, even when an explicit `--access-token` is provided.
/// - Outside `--playtest`, emitting a server-generated invite requires a private interactive TTY
///   on `stdout` (preventing leaks into pipes or redirected log files).
pub fn validate_invite_delivery_policy(
    playtest: bool,
    will_emit_generated_invite: bool,
    stdout_is_tty: bool,
) -> Result<(), String> {
    if playtest && !stdout_is_tty {
        return Err(
            "Refusing room creation in --playtest mode: stdout is not a private interactive TTY (invite emission disabled)."
                .to_string(),
        );
    }
    if will_emit_generated_invite && !stdout_is_tty {
        return Err(
            "Refusing to emit a generated invite token: stdout is not a private interactive TTY. Use a private terminal or pre-provision --access-token outside --playtest."
                .to_string(),
        );
    }
    Ok(())
}

/// Reserved option names for `create-room` in the operator console (R2-02).
pub const CREATE_ROOM_RESERVED_OPTIONS: &[&str] = &[
    "--map",
    "--script-path",
    "--tick-rate",
    "--seed",
    "--max-players",
    "--access-token",
    "--generate-access-token",
    "--record",
    "--no-record",
    "--default",
];

/// Reserved option names (including short aliases) for the server startup CLI (R2-02).
pub const CLI_RESERVED_OPTIONS: &[&str] = &[
    "--multi-room",
    "--no-default-room",
    "--playtest",
    "--no-record",
    "--max-rooms",
    "--max-players",
    "--room-queue-capacity",
    "--max-packets-per-tick",
    "--replays-dir",
    "--rate-limit-pps",
    "--rate-limit-burst",
    "--tick-rate",
    "--record",
    "--record-csv",
    "--replay",
    "--verify",
    "--expect-final-tick",
    "--export-csv",
    "--checkpoint-interval",
    "--seed",
    "--map",
    "--speed",
    "--broadcast",
    "--scripts-dir",
    "--script-path",
    "--embedded-only",
    "--access-token",
    "--generate-access-token",
    "--log-level",
    "--verbose",
    "-v",
    "--quiet",
    "-q",
    "--log-file",
    "--help",
    "-h",
];

/// Shared structural extractor ensuring a flag never consumes another reserved option or the
/// forbidden `--access-token=<CODE>` form as its value (R2-02 Option B).
///
/// Legitimate hyphenated values such as `./-partida.loci`, `./--teste.lua`, or negative numbers
/// remain accepted when they are not reserved option names or `--access-token=...`.
pub fn extract_option_value<'a>(
    next: Option<&'a str>,
    flag: &str,
    reserved_options: &[&str],
) -> Result<&'a str, String> {
    let Some(val) = next else {
        return Err(format!("{flag} requires a value"));
    };
    let candidate = val.trim();
    if candidate.starts_with("--access-token=") {
        return Err(
            "Unsupported syntax for --access-token: use '--access-token <CODE>'".to_string(),
        );
    }
    if reserved_options.contains(&candidate) {
        return Err(format!("{flag} requires a value, not a reserved option"));
    }
    // Preserve the original raw value (including leading/trailing/internal spaces for paths).
    Ok(val)
}

/// Validates a `--access-token` value without ever echoing the secret or raw value.
/// Trims surrounding whitespace BEFORE checking empty and leading-hyphen/option syntax (R3-02).
pub fn validate_access_token_value(raw: Option<&str>) -> Result<String, String> {
    let Some(val) = raw else {
        return Err("--access-token requires a non-empty value".to_string());
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Err("--access-token cannot be empty or whitespace-only".to_string());
    }
    if trimmed.starts_with("--access-token=") {
        return Err(
            "Unsupported syntax for --access-token: use '--access-token <CODE>'".to_string(),
        );
    }
    if trimmed.starts_with('-') {
        return Err(
            "--access-token requires a value, not another flag (use '--access-token <CODE>')"
                .to_string(),
        );
    }
    Ok(trimmed.to_string())
}

fn parse_create_room_args(tokens: &[&str]) -> Result<RoomCreateSpec, String> {
    let mut spec = RoomCreateSpec::default();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.starts_with("--access-token=") {
            return Err(
                "Unsupported syntax for --access-token: use '--access-token <CODE>'".to_string(),
            );
        }
        match tok {
            "--map" => {
                i += 1;
                let val = extract_option_value(
                    tokens.get(i).copied(),
                    "--map",
                    CREATE_ROOM_RESERVED_OPTIONS,
                )?;
                spec.map_name = val.to_string();
            }
            "--script-path" => {
                i += 1;
                let val = extract_option_value(
                    tokens.get(i).copied(),
                    "--script-path",
                    CREATE_ROOM_RESERVED_OPTIONS,
                )?;
                spec.script_path = Some(val.to_string());
            }
            "--tick-rate" => {
                i += 1;
                let val = extract_option_value(
                    tokens.get(i).copied(),
                    "--tick-rate",
                    CREATE_ROOM_RESERVED_OPTIONS,
                )?;
                let parsed = val
                    .parse::<u32>()
                    .map_err(|_| "--tick-rate requires a positive integer Hz value".to_string())?;
                if parsed == 0 {
                    return Err("--tick-rate must be at least 1 Hz".to_string());
                }
                spec.tick_rate = Some(parsed);
            }
            "--seed" => {
                i += 1;
                let val = extract_option_value(
                    tokens.get(i).copied(),
                    "--seed",
                    CREATE_ROOM_RESERVED_OPTIONS,
                )?;
                spec.seed = val
                    .parse::<u64>()
                    .map_err(|_| "--seed requires a valid unsigned integer".to_string())?;
            }
            "--max-players" => {
                i += 1;
                let val = extract_option_value(
                    tokens.get(i).copied(),
                    "--max-players",
                    CREATE_ROOM_RESERVED_OPTIONS,
                )?;
                let parsed = val
                    .parse::<usize>()
                    .map_err(|_| "--max-players requires a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("--max-players must be at least 1".to_string());
                }
                spec.max_players = Some(parsed);
            }
            "--access-token" => {
                i += 1;
                let parsed = validate_access_token_value(tokens.get(i).copied())?;
                spec.access_token = Some(parsed);
            }
            "--generate-access-token" => {
                spec.generate_access_token = true;
            }
            "--record" => {
                i += 1;
                let val = extract_option_value(
                    tokens.get(i).copied(),
                    "--record",
                    CREATE_ROOM_RESERVED_OPTIONS,
                )?;
                spec.record_path = Some(PathBuf::from(val));
            }
            "--no-record" => {
                spec.no_record = true;
            }
            "--default" => {
                spec.set_default = true;
            }
            _ => {
                return Err("Unknown create-room option (type 'help' for usage)".to_string());
            }
        }
        i += 1;
    }
    if spec.access_token.is_some() && spec.generate_access_token {
        return Err("Cannot specify both --access-token and --generate-access-token".to_string());
    }
    if spec.no_record && spec.record_path.is_some() {
        return Err("Cannot combine --no-record with --record".to_string());
    }
    Ok(spec)
}

/// Executes one operator `stdin` console command against `manager` with strict secret hygiene.
///
/// - Never logs raw command lines or access tokens.
/// - In `--playtest` mode, refuses `create-room` when `stdout_is_tty == false` so invites
///   are never emitted into pipes or redirected log files (ADR-0023 §3).
pub fn execute_console_line(
    manager: &RoomManager,
    line: &str,
    stdout_is_tty: bool,
    out: &mut dyn Write,
) -> ConsoleAction {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return ConsoleAction::Continue;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let cmd = tokens[0].to_ascii_lowercase();
    let args = &tokens[1..];

    match cmd.as_str() {
        "stop" | "quit" | "exit" | "q" => {
            crate::log_info!("Server", "Shutdown command received; stopping gracefully...");
            return ConsoleAction::Shutdown;
        }
        "help" | "?" => {
            let _ = writeln!(out, "Operator commands:");
            let _ = writeln!(
                out,
                "  create-room [--map <NAME>] [--script-path <FILE>] [--tick-rate <HZ>] [--seed <N>] [--max-players <N>] [--access-token <CODE> | --generate-access-token] [--record <FILE> | --no-record] [--default]  (--multi-room/--playtest only)"
            );
            let _ = writeln!(out, "  rooms [--history] (alias: list [--history])");
            let _ = writeln!(out, "  metrics [room_id] (alias: stats [room_id])");
            let _ = writeln!(out, "  destroy-room <id>");
            let _ = writeln!(out, "  default-room <id|none>");
            let _ = writeln!(out, "  help");
            let _ = writeln!(out, "  stop | quit | exit | q");
        }
        "create-room" => {
            if !manager.config().multi_room {
                let _ = writeln!(
                    out,
                    "[Error] Dynamic room creation is disabled in single-room mode; restart with --multi-room to host multiple rooms."
                );
                return ConsoleAction::Continue;
            }
            let spec = match parse_create_room_args(args) {
                Ok(s) => s,
                Err(e) => {
                    let _ = writeln!(out, "[Error] Room creation failed: {e}");
                    return ConsoleAction::Continue;
                }
            };
            let will_emit_generated =
                spec.generate_access_token || (manager.config().playtest && spec.access_token.is_none());
            if let Err(e) = validate_invite_delivery_policy(
                manager.config().playtest,
                will_emit_generated,
                stdout_is_tty,
            ) {
                let _ = writeln!(out, "[Error] {e}");
                return ConsoleAction::Continue;
            }
            match manager.create_room(spec) {
                Ok(created) => {
                    let auth_label = if created.has_access_token { "token" } else { "open" };
                    let _ = writeln!(
                        out,
                        "[Room] Created room_id={} match_seq={} map={} tick_rate={} max_players={} auth={} default={}",
                        created.room_id,
                        created.match_seq,
                        created.map_name,
                        created.tick_rate,
                        created.max_players,
                        auth_label,
                        if created.is_default { "yes" } else { "no" }
                    );
                    if let Some(ref p) = created.replay_path {
                        let _ = writeln!(out, "[Room] Replay reserved: {p}");
                    }
                    if let Some(ref p) = created.telemetry_path {
                        let _ = writeln!(out, "[Room] Telemetry reserved: {p}");
                    }
                    if let Some(ref p) = created.csv_path {
                        let _ = writeln!(out, "[Room] CSV reserved: {p}");
                    }
                    // Private TTY invite delivery ONLY — never logged!
                    if let Some(ref tok) = created.generated_invite_token {
                        let _ = writeln!(
                            out,
                            "[Auth] Room {} invite (private TTY only, never logged): {tok}",
                            created.room_id
                        );
                    }
                }
                Err(e) => {
                    let _ = writeln!(out, "[Error] Room creation failed: {e}");
                }
            }
        }
        "rooms" | "list" => {
            let show_history = args.contains(&"--history");
            let rooms = manager.list_rooms();
            if rooms.is_empty() {
                let _ = writeln!(out, "(no active rooms)");
            } else {
                for r in rooms {
                    let capture_label = r.capture_status().as_str();
                    let _ = writeln!(
                        out,
                        "id={} seq={} default={} map={} rate={} players={}/{} (grace={}) state={} tick={} auth={} capture={} replay={}",
                        r.room_id,
                        r.match_seq,
                        if r.is_default { "yes" } else { "no" },
                        r.map_name,
                        r.tick_rate,
                        r.metrics.active_players,
                        r.max_players,
                        r.metrics.grace_players,
                        r.metrics.lifecycle_state,
                        r.metrics.current_tick,
                        if r.has_access_token { "token" } else { "open" },
                        capture_label,
                        r.replay_path.as_deref().unwrap_or("-")
                    );
                }
            }
            if show_history {
                let history = manager.finished_history();
                if history.is_empty() {
                    let _ = writeln!(out, "(no finished room history)");
                } else {
                    let _ = writeln!(out, "--- Finished History ({}) ---", history.len());
                    for item in history {
                        let _ = writeln!(out, "{}", item.format_log_line());
                    }
                }
            }
        }
        "metrics" | "stats" => {
            let edge = manager.edge_metrics_snapshot();
            let _ = writeln!(
                out,
                "Edge: rx={} routed={} rate_drop={} malformed={} unknown_room={} queue_full={}",
                edge.packets_received,
                edge.packets_routed,
                edge.rate_limited_dropped,
                edge.malformed_dropped,
                edge.unknown_room_dropped,
                edge.queue_full_dropped
            );
            let filter_id = match args.first() {
                Some(raw) => match raw.parse::<u64>() {
                    Ok(id) => Some(id),
                    Err(_) => {
                        let _ = writeln!(out, "[Error] Invalid room ID (expected unsigned integer)");
                        return ConsoleAction::Continue;
                    }
                },
                None => None,
            };
            let rooms = manager.list_rooms();
            let mut matched = 0usize;
            for r in rooms {
                if filter_id.is_some_and(|id| id != r.room_id) {
                    continue;
                }
                matched += 1;
                let m = r.metrics;
                let nd = r.network_diagnostics;
                let capture_label = r.capture_status().as_str();
                let _ = writeln!(
                    out,
                    "Room {}: seq={} state={} tick={} dur_us(last/avg/max)={}/{}/{} interval_max_us={} overruns={} q_drop={} ingress_wait_us(count/avg/max)={}/{}/{} pongs(queued/sent/failed/abandoned)={}/{}/{}/{} rtt_rep_us(count/min/avg/max)={}/{}/{}/{} move(rx/stale/dup)={}/{}/{} capture={}",
                    r.room_id,
                    r.match_seq,
                    m.lifecycle_state,
                    m.current_tick,
                    m.last_tick_duration_us,
                    format_opt_u64(m.avg_tick_duration_us()),
                    m.max_tick_duration_us,
                    m.max_tick_interval_us,
                    m.overrun_count,
                    m.ingress_queue_dropped,
                    m.ingress_wait_count,
                    format_opt_u64(m.avg_ingress_wait_us()),
                    format_opt_u64(m.max_ingress_wait_us()),
                    m.pongs_queued,
                    m.pongs_sent,
                    m.pongs_failed,
                    m.pongs_abandoned,
                    m.client_reported_rtt_count,
                    format_opt_u64(m.min_client_reported_rtt_us()),
                    format_opt_u64(m.avg_client_reported_rtt_us()),
                    format_opt_u64(m.max_client_reported_rtt_us()),
                    nd.movement_intents_received,
                    nd.stale_movement_dropped,
                    nd.duplicate_movement_dropped,
                    capture_label
                );
            }
            if let Some(id) = filter_id
                && matched == 0
            {
                let _ = writeln!(out, "[Error] Room {id} not found");
            }
        }
        "destroy-room" => {
            let Some(raw) = args.first() else {
                let _ = writeln!(out, "[Error] Usage: destroy-room <id>");
                return ConsoleAction::Continue;
            };
            let Ok(room_id) = raw.parse::<u64>() else {
                let _ = writeln!(out, "[Error] Invalid room ID (expected unsigned integer)");
                return ConsoleAction::Continue;
            };
            match manager.destroy_room(room_id) {
                Ok(outcome) => write_room_outcome_summary(out, &outcome),
                Err(e) => {
                    let _ = writeln!(out, "[Error] Failed to destroy room {room_id}: {e}");
                }
            }
        }
        "default-room" => {
            let Some(raw) = args.first() else {
                let _ = writeln!(out, "[Error] Usage: default-room <id|none>");
                return ConsoleAction::Continue;
            };
            if raw.eq_ignore_ascii_case("none") {
                manager.clear_default_room();
                let _ = writeln!(out, "[Room] Default alias (room_id=0) cleared.");
                return ConsoleAction::Continue;
            }
            let Ok(room_id) = raw.parse::<u64>() else {
                let _ = writeln!(out, "[Error] Invalid room ID (expected unsigned integer)");
                return ConsoleAction::Continue;
            };
            match manager.set_default_room(room_id) {
                Ok(()) => {
                    let _ = writeln!(out, "[Room] Default alias (room_id=0) set to room {room_id}.");
                }
                Err(e) => {
                    let _ = writeln!(out, "[Error] Failed to set default room {room_id}: {e}");
                }
            }
        }
        _ => {
            let _ = writeln!(out, "[Error] Unknown command. Type 'help' for usage.");
        }
    }

    let _ = out.flush();
    ConsoleAction::Continue
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::manager::RoomManagerConfig;
    use std::net::UdpSocket;
    use std::sync::Arc;

    #[test]
    fn test_console_playtest_refuses_non_tty_and_hides_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let cfg = RoomManagerConfig {
            multi_room: true,
            playtest: true,
            replays_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let mgr = RoomManager::start(sock, cfg).unwrap();

        // Non-TTY refused cleanly without creating any room.
        let mut out = Vec::new();
        execute_console_line(&mgr, "create-room --map test", false, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Refusing room creation"));
        assert!(mgr.list_rooms().is_empty());

        // TTY allowed, prints invite once, never shown in rooms or metrics.
        let mut out = Vec::new();
        execute_console_line(
            &mgr,
            "create-room --map test --access-token super_secret_99",
            true,
            &mut out,
        );
        let created_text = String::from_utf8(out).unwrap();
        assert!(created_text.contains("Created room_id=1"));
        assert!(created_text.contains("auth=token"));

        let mut list_out = Vec::new();
        execute_console_line(&mgr, "rooms", true, &mut list_out);
        let list_text = String::from_utf8(list_out).unwrap();
        assert!(!list_text.contains("super_secret_99"));

        let mut metrics_out = Vec::new();
        execute_console_line(&mgr, "metrics 1", true, &mut metrics_out);
        let metrics_text = String::from_utf8(metrics_out).unwrap();
        assert!(!metrics_text.contains("super_secret_99"));
        assert!(metrics_text.contains("ingress_wait_us(count/avg/max)=0/n/a/n/a"));

        let mut stop_out = Vec::new();
        let action = execute_console_line(&mgr, "stop", true, &mut stop_out);
        assert_eq!(action, ConsoleAction::Shutdown);

        mgr.shutdown_all();
    }

    #[test]
    fn test_r03_invite_delivery_matrix_and_parser_sanitization() {
        let dir = tempfile::tempdir().unwrap();

        // Policy helper truth table.
        assert!(validate_invite_delivery_policy(false, false, false).is_ok());
        assert!(validate_invite_delivery_policy(false, true, true).is_ok());
        assert!(validate_invite_delivery_policy(false, true, false).is_err());
        assert!(validate_invite_delivery_policy(true, false, true).is_ok());
        assert!(validate_invite_delivery_policy(true, false, false).is_err());
        assert!(validate_invite_delivery_policy(true, true, false).is_err());
        assert!(validate_invite_delivery_policy(true, true, true).is_ok());

        // Non-playtest multi-room manager: open/explicit allowed non-TTY; generated refused non-TTY.
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr = RoomManager::start(
            sock,
            RoomManagerConfig {
                multi_room: true,
                playtest: false,
                replays_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();

        let mut out = Vec::new();
        execute_console_line(&mgr, "create-room --map open_ntty", false, &mut out);
        assert!(String::from_utf8(out).unwrap().contains("Created room_id=1"));

        let mut out = Vec::new();
        execute_console_line(
            &mgr,
            "create-room --map exp_ntty --access-token SYN_EXPLICIT_42",
            false,
            &mut out,
        );
        let exp_txt = String::from_utf8(out).unwrap();
        assert!(exp_txt.contains("Created room_id=2"));
        assert!(!exp_txt.contains("SYN_EXPLICIT_42"));

        let mut out = Vec::new();
        execute_console_line(
            &mgr,
            "create-room --map gen_ntty --generate-access-token",
            false,
            &mut out,
        );
        let gen_refused = String::from_utf8(out).unwrap();
        assert!(gen_refused.contains("Refusing to emit a generated invite token"));
        assert_eq!(mgr.list_rooms().len(), 2);

        let mut out = Vec::new();
        execute_console_line(
            &mgr,
            "create-room --map gen_tty --generate-access-token",
            true,
            &mut out,
        );
        let gen_ok = String::from_utf8(out).unwrap();
        assert!(gen_ok.contains("Created room_id=3"));
        assert_eq!(gen_ok.matches("invite (private TTY only, never logged):").count(), 1);

        // Sanitized parser errors must NEVER echo synthetic secrets.
        for bad_cmd in [
            "create-room --access-token=SYN_LEAK_EQ",
            "create-room --access-token",
            "create-room --access-token --map foo",
            "create-room --unknown-SYN_LEAK_FLAG",
            "unknown-SYN_LEAK_CMD",
            "metrics SYN_LEAK_ID",
            "destroy-room SYN_LEAK_ID",
            "default-room SYN_LEAK_ID",
        ] {
            let mut buf = Vec::new();
            execute_console_line(&mgr, bad_cmd, true, &mut buf);
            let txt = String::from_utf8(buf).unwrap();
            assert!(!txt.contains("SYN_LEAK_"), "secret leaked for '{bad_cmd}': {txt}");
            assert!(txt.contains("[Error]"));
        }

        mgr.shutdown_all();

        // Playtest manager: refuses explicit token too when stdout is non-TTY.
        let sock_p = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr_p = RoomManager::start(
            sock_p,
            RoomManagerConfig {
                multi_room: true,
                playtest: true,
                replays_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut buf = Vec::new();
        execute_console_line(
            &mgr_p,
            "create-room --map pt --access-token SYN_PT_EXP",
            false,
            &mut buf,
        );
        let pt_txt = String::from_utf8(buf).unwrap();
        assert!(pt_txt.contains("Refusing room creation in --playtest mode"));
        assert!(!pt_txt.contains("SYN_PT_EXP"));
        assert!(mgr_p.list_rooms().is_empty());
        mgr_p.shutdown_all();
    }

    #[test]
    fn test_r02_console_pipeline_bounded_queue_and_stop_bypass() {
        use std::io::Cursor;

        // Fill an admin queue of capacity 1 while NOT ready; verify safe overflow message
        // and that `stop` bypasses the full queue immediately without echoing secrets.
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr = Arc::new(
            RoomManager::start(
                sock,
                RoomManagerConfig {
                    multi_room: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let flag = Arc::new(AtomicBool::new(false));

        let shared_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        for alias in ["stop", "quit", "exit", "q"] {
            let local_flag = Arc::new(AtomicBool::new(false));
            let local_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let local_mgr = Arc::new(
                RoomManager::start(
                    local_sock,
                    RoomManagerConfig {
                        multi_room: true,
                        ..Default::default()
                    },
                )
                .unwrap(),
            );
            let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
            let script_input = format!(
                "create-room --access-token SECRET_CMD_1\ncreate-room --access-token SECRET_CMD_2\n{alias}\n"
            );
            let pipeline = ConsolePipeline::spawn(
                Arc::clone(&local_mgr),
                Arc::clone(&local_flag),
                Cursor::new(script_input.into_bytes()),
                SharedWriter(Arc::clone(&out_buf)),
                || false,
                1,
            );
            // The reader publishes the console flag before closing the queue and
            // requesting manager shutdown. Wait for the last of those three steps.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !local_mgr.is_shutdown_requested() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(local_flag.load(Ordering::Acquire), "alias '{alias}' must trigger shutdown");
            assert!(
                local_mgr.is_shutdown_requested(),
                "alias '{alias}' must request manager shutdown before executor readiness"
            );
            assert!(pipeline.queue().is_closed(), "alias '{alias}' must close the queue");
            pipeline.finish_executor();
            local_mgr.finish_shutdown();
            let text = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
            assert!(text.contains("command queue is full"));
            assert!(!text.contains("SECRET_CMD_1"));
            assert!(!text.contains("SECRET_CMD_2"));
            assert!(local_mgr.list_rooms().is_empty());
        }

        let _ = (mgr, flag, shared_buf);
    }

    #[test]
    fn test_r2_01_blocked_writer_and_rejection_bursts_do_not_block_shutdown() {
        use std::sync::mpsc;

        struct BlockingWriter {
            buf: Arc<Mutex<Vec<u8>>>,
            first_write_hit: Arc<Mutex<Option<mpsc::Sender<()>>>>,
            release_rx: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
        }
        impl Write for BlockingWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if let Some(tx) = self.first_write_hit.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
                self.buf.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        // Dynamic line reader driven by channel so we can sequence exact events.
        struct ChanReader {
            rx: mpsc::Receiver<String>,
            pending: Vec<u8>,
            pos: usize,
        }
        impl std::io::Read for ChanReader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                while self.pos >= self.pending.len() {
                    match self.rx.recv() {
                        Ok(s) => {
                            self.pending = s.into_bytes();
                            self.pos = 0;
                        }
                        Err(_) => return Ok(0),
                    }
                }
                let n = out.len().min(self.pending.len() - self.pos);
                out[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        for alias in ["stop", "quit", "exit", "q"] {
            let flag = Arc::new(AtomicBool::new(false));
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let mgr = Arc::new(
                RoomManager::start(
                    sock,
                    RoomManagerConfig {
                        multi_room: true,
                        ..Default::default()
                    },
                )
                .unwrap(),
            );
            let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
            let (hit_tx, hit_rx) = mpsc::channel();
            let (rel_tx, rel_rx) = mpsc::channel();
            let (in_tx, in_rx) = mpsc::channel();

            let pipeline = ConsolePipeline::spawn(
                Arc::clone(&mgr),
                Arc::clone(&flag),
                std::io::BufReader::new(ChanReader {
                    rx: in_rx,
                    pending: Vec::new(),
                    pos: 0,
                }),
                BlockingWriter {
                    buf: Arc::clone(&out_buf),
                    first_write_hit: Arc::new(Mutex::new(Some(hit_tx))),
                    release_rx: Arc::new(Mutex::new(Some(rel_rx))),
                },
                || false,
                DEFAULT_ADMIN_QUEUE_CAPACITY,
            );
            pipeline.mark_ready();

            // First command blocks the executor INSIDE writer.write().
            in_tx.send("rooms\n".to_string()).unwrap();
            hit_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();

            // Fill all 32 slots + overflow 5 commands containing synthetic credentials.
            for idx in 0..DEFAULT_ADMIN_QUEUE_CAPACITY {
                in_tx.send(format!("rooms #admitted_{idx}\n")).unwrap();
            }
            for idx in 0..5 {
                in_tx
                    .send(format!(
                        "create-room --access-token SYN_R2_01_SECRET_{idx}\n"
                    ))
                    .unwrap();
            }
            // Send stop alias while writer is STILL blocked and queue is saturated.
            in_tx.send(format!("{alias}\n")).unwrap();

            // Assert shutdown was requested BEFORE releasing the blocked writer!
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !mgr.is_shutdown_requested() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(
                mgr.is_shutdown_requested(),
                "alias '{alias}': shutdown must be requested while writer is still blocked"
            );
            assert!(flag.load(Ordering::Acquire));

            // Release writer now and finish cleanly.
            rel_tx.send(()).unwrap();
            pipeline.finish_executor();
            mgr.finish_shutdown();

            let text = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
            assert!(
                text.contains("5 commands rejected"),
                "alias '{alias}': expected '5 commands rejected' in: {text}"
            );
            assert!(!text.contains("SYN_R2_01_SECRET_"));
            assert!(mgr.list_rooms().is_empty());
        }

        // Verify exact FIFO ordering with interleaved rejections and clean drain on EOF.
        let flag = Arc::new(AtomicBool::new(false));
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr = Arc::new(
            RoomManager::start(
                sock,
                RoomManagerConfig {
                    multi_room: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (in_tx, in_rx) = mpsc::channel();
        let (hit_tx, hit_rx) = mpsc::channel();
        let (rel_tx, rel_rx) = mpsc::channel();
        let pipeline = ConsolePipeline::spawn(
            Arc::clone(&mgr),
            Arc::clone(&flag),
            std::io::BufReader::new(ChanReader {
                rx: in_rx,
                pending: Vec::new(),
                pos: 0,
            }),
            BlockingWriter {
                buf: Arc::clone(&out_buf),
                first_write_hit: Arc::new(Mutex::new(Some(hit_tx))),
                release_rx: Arc::new(Mutex::new(Some(rel_rx))),
            },
            || false,
            2,
        );
        pipeline.mark_ready();
        in_tx.send("help\n".to_string()).unwrap();
        hit_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        in_tx.send("rooms\n".to_string()).unwrap();
        in_tx.send("metrics\n".to_string()).unwrap();
        in_tx
            .send("destroy-room SYN_OVERFLOW_1\n".to_string())
            .unwrap();
        in_tx
            .send("destroy-room SYN_OVERFLOW_2\n".to_string())
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while pipeline.queue().pending_rejections() < 2 && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(pipeline.queue().pending_rejections(), 2);
        drop(in_tx); // EOF without shutdown
        rel_tx.send(()).unwrap();
        pipeline.finish_executor();
        mgr.finish_shutdown();
        let text = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
        assert!(text.contains("2 commands rejected"), "got: {text}");
        assert!(!text.contains("SYN_OVERFLOW_"));
    }

    #[test]
    fn test_r3_03_overflow_notice_blocks_then_drains_remaining_rejections() {
        use std::sync::mpsc;

        struct NoticeBlockWriter {
            buf: Arc<Mutex<Vec<u8>>>,
            hit_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
            rel_rx: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
            fail_writes: bool,
        }
        impl Write for NoticeBlockWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if let Some(tx) = self.hit_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.rel_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
                if self.fail_writes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "injected writer error",
                    ));
                }
                self.buf.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_writes {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "injected flush error",
                    ))
                } else {
                    Ok(())
                }
            }
        }
        struct ChanReader {
            rx: mpsc::Receiver<String>,
            pending: Vec<u8>,
            pos: usize,
        }
        impl std::io::Read for ChanReader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                while self.pos >= self.pending.len() {
                    match self.rx.recv() {
                        Ok(s) => {
                            self.pending = s.into_bytes();
                            self.pos = 0;
                        }
                        Err(_) => return Ok(0),
                    }
                }
                let n = out.len().min(self.pending.len() - self.pos);
                out[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        // 1. Healthy writer blocked INSIDE the first overflow notice (capacity=1).
        let flag = Arc::new(AtomicBool::new(false));
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr = Arc::new(
            RoomManager::start(
                sock,
                RoomManagerConfig {
                    multi_room: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (in_tx, in_rx) = mpsc::channel();
        let (hit_tx, hit_rx) = mpsc::channel();
        let (rel_tx, rel_rx) = mpsc::channel();
        let pipeline = ConsolePipeline::spawn(
            Arc::clone(&mgr),
            Arc::clone(&flag),
            std::io::BufReader::new(ChanReader {
                rx: in_rx,
                pending: Vec::new(),
                pos: 0,
            }),
            NoticeBlockWriter {
                buf: Arc::clone(&out_buf),
                hit_tx: Arc::new(Mutex::new(Some(hit_tx))),
                rel_rx: Arc::new(Mutex::new(Some(rel_rx))),
                fail_writes: false,
            },
            || false,
            1,
        );

        // First burst before mark_ready(): 1 admitted, 1 rejected.
        in_tx.send("create-room --map never_1 --no-record\n".into()).unwrap();
        in_tx.send("create-room --access-token SYN_R303_A\n".into()).unwrap();
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while pipeline.queue().pending_rejections() < 1 && std::time::Instant::now() < dl {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(pipeline.queue().pending_rejections(), 1);

        // Release executor -> blocks inside the first overflow notice write!
        pipeline.mark_ready();
        hit_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();

        // Second burst while blocked in the first notice: 1 admitted, 2 rejected, then `stop`.
        in_tx.send("create-room --map never_2 --no-record\n".into()).unwrap();
        in_tx.send("create-room --access-token SYN_R303_B\n".into()).unwrap();
        in_tx.send("create-room --access-token SYN_R303_C\n".into()).unwrap();
        in_tx.send("stop\n".into()).unwrap();

        // Observe shutdown requested & queue closed BEFORE releasing writer!
        let dl2 = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while (!mgr.is_shutdown_requested() || !pipeline.queue().is_closed())
            && std::time::Instant::now() < dl2
        {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(mgr.is_shutdown_requested());
        assert!(pipeline.queue().is_closed());
        assert_eq!(pipeline.queue().pending_rejections(), 2);

        rel_tx.send(()).unwrap();
        pipeline.finish_executor();
        mgr.finish_shutdown();

        assert_eq!(pipeline.queue().pending_rejections(), 0);
        assert!(mgr.list_rooms().is_empty());
        assert!(mgr.finished_history().is_empty(), "neither admitted command may execute");
        let text = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
        assert!(text.contains("1 command rejected"), "got: {text}");
        assert!(text.contains("2 commands rejected"), "got: {text}");
        assert!(!text.contains("SYN_R303_"));

        // 2. Failing writer still stops cleanly without retry loop.
        let flag2 = Arc::new(AtomicBool::new(false));
        let sock2 = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mgr2 = Arc::new(
            RoomManager::start(
                sock2,
                RoomManagerConfig {
                    multi_room: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let (in_tx2, in_rx2) = mpsc::channel();
        let pipeline2 = ConsolePipeline::spawn(
            Arc::clone(&mgr2),
            Arc::clone(&flag2),
            std::io::BufReader::new(ChanReader {
                rx: in_rx2,
                pending: Vec::new(),
                pos: 0,
            }),
            NoticeBlockWriter {
                buf: Arc::new(Mutex::new(Vec::new())),
                hit_tx: Arc::new(Mutex::new(None)),
                rel_rx: Arc::new(Mutex::new(None)),
                fail_writes: true,
            },
            || false,
            1,
        );
        in_tx2.send("rooms\n".into()).unwrap();
        in_tx2.send("rooms\n".into()).unwrap();
        in_tx2.send("stop\n".into()).unwrap();
        let dl3 = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !mgr2.is_shutdown_requested() && std::time::Instant::now() < dl3 {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(mgr2.is_shutdown_requested());
        pipeline2.finish_executor();
        mgr2.finish_shutdown();
        assert!(!mgr2.should_exit_nonzero(), "console write failure alone must keep exit 0");
    }
}
