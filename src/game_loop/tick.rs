use crate::network::InboundClientPacket;
use crate::network::packets::{
    MAX_UDP_DATAGRAM_BYTES, ServerPacket, encode_or_fragment_world_state_packets,
    encode_world_state_server_packet, server_packet,
};
use crate::replay::{CsvTelemetryWriter, ReplayRecordError, ReplayRecorder};
use crate::room::capture::{
    ReplayRenameFaultHook, ReplayWriteFaultHook, write_replay_atomic_with_hook,
};
use crate::room::metrics::RoomMetrics;
use crate::room::outcome::{
    CaptureStage, CaptureSummary, FatalStage, FinalWriteStatus, GameLoopOutcome,
    SinkCaptureSummary, TerminationReason,
};
use crate::room::telemetry::{PongOutcome, SessionEpochSummary, SessionTelemetryTracker, SessionTelemetryWriter};
use crate::world::instance::{
    ApplyIntentResult, Instance, MatchState, PendingPong, RejectionScope, SessionEpochEndReason,
    SessionTelemetryEvent,
};
use prost::Message;
use std::collections::BTreeMap;
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Approved initial per-tick FIFO ingress drain budget (ADR-0023 §1, R4-02).
pub const DEFAULT_MAX_PACKETS_PER_TICK: usize = 256;

/// External stop signal codes shared with `RoomManager`.
pub const STOP_NONE: u8 = 0;
pub const STOP_OPERATOR_DESTROY: u8 = 1;
pub const STOP_SERVER_SHUTDOWN: u8 = 2;
pub const STOP_EXTERNAL: u8 = 3;

/// Abstraction over local UDP Pong emission so tests can inject send outcomes deterministically.
pub trait PongSender: Send + Sync {
    fn send_pong(
        &self,
        socket: &UdpSocket,
        room_id: u64,
        pending: &mut PendingPong,
        out_buf: &mut Vec<u8>,
    ) -> PongOutcome;
}

/// Default production `PongSender` emitting over the shared UDP socket.
#[derive(Debug, Default, Clone, Copy)]
pub struct UdpPongSender;

impl PongSender for UdpPongSender {
    fn send_pong(
        &self,
        socket: &UdpSocket,
        room_id: u64,
        pending: &mut PendingPong,
        out_buf: &mut Vec<u8>,
    ) -> PongOutcome {
        pending.pong.server_hold_us =
            pending.received_at.elapsed().as_micros().min(u32::MAX as u128) as u32;
        out_buf.clear();
        let packet = ServerPacket {
            sequence_id: pending.pong.client_sequence_id,
            ack_movement_sequence_id: 0,
            room_id,
            session_epoch: pending.session_epoch,
            payload: Some(server_packet::Payload::Pong(pending.pong)),
        };
        if packet.encode(out_buf).is_err() {
            return PongOutcome::Abandoned;
        }
        match socket.send_to(out_buf, pending.addr) {
            Ok(written) if written == out_buf.len() => PongOutcome::Sent,
            Ok(_) | Err(_) => PongOutcome::Failed,
        }
    }
}

fn send_obstacle_chunks(
    socket: &UdpSocket,
    tick_count: u64,
    room_id: u64,
    chunks: Vec<(SocketAddr, u32, crate::network::packets::ObstacleSyncChunk)>,
    out_buf: &mut Vec<u8>,
) {
    for (target_addr, session_epoch, chunk) in chunks {
        out_buf.clear();
        let packet = ServerPacket {
            sequence_id: tick_count,
            ack_movement_sequence_id: 0,
            room_id,
            session_epoch,
            payload: Some(server_packet::Payload::ObstacleSync(chunk)),
        };
        if packet.encode(out_buf).is_ok() {
            let _ = socket.send_to(out_buf, target_addr);
        }
    }
}

fn now_utc_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn map_termination_to_epoch_end_reason(reason: &TerminationReason) -> SessionEpochEndReason {
    match reason {
        TerminationReason::MatchEnded { .. } => SessionEpochEndReason::MatchEnded,
        TerminationReason::OperatorDestroy => SessionEpochEndReason::RoomDestroyed,
        TerminationReason::ServerShutdown | TerminationReason::Stopped => {
            SessionEpochEndReason::ServerShutdown
        }
        TerminationReason::FatalError { .. } => SessionEpochEndReason::FatalError,
    }
}

#[doc(hidden)]
pub type TickObserver = Arc<dyn Fn(u64, &Instance) + Send + Sync>;
pub type AfterTickHashCallback = Arc<dyn Fn(u64, [u8; 32]) + Send + Sync>;
pub type BeforeTickCallback = Arc<dyn Fn(u64) + Send + Sync>;

pub struct GameLoop {
    tick_rate: u32,
    running: Arc<AtomicBool>,
    stop_reason: Arc<AtomicU8>,
    max_packets_per_tick: usize,
    recorder: Option<ReplayRecorder>,
    record_path: Option<String>,
    last_record_error: Option<ReplayRecordError>,
    autosave_failure_count: usize,
    csv_writer: Option<CsvTelemetryWriter>,
    csv_path: Option<String>,
    session_tracker: Option<SessionTelemetryTracker>,
    session_writer: Option<SessionTelemetryWriter>,
    session_path: Option<String>,
    metrics: Option<Arc<RoomMetrics>>,
    capture_error_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    on_stopping_cb: Option<Box<dyn FnOnce() + Send>>,
    before_final_flush_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    replay_fault_hook: Option<ReplayWriteFaultHook>,
    replay_rename_fault_hook: Option<ReplayRenameFaultHook>,
    after_tick_hash_cb: Option<AfterTickHashCallback>,
    tick_observer: Option<TickObserver>,
    before_tick_cb: Option<BeforeTickCallback>,
    pong_sender: Arc<dyn PongSender>,
    last_outcome: Option<GameLoopOutcome>,
    capture_summary: CaptureSummary,
    pending_pongs_in_flight: Vec<PendingPong>,
    last_tick_started_at: Option<Instant>,
    use_atomic_replay: bool,
}

impl GameLoop {
    pub fn new(tick_rate: u32) -> Self {
        Self {
            tick_rate,
            running: Arc::new(AtomicBool::new(true)),
            stop_reason: Arc::new(AtomicU8::new(STOP_NONE)),
            max_packets_per_tick: DEFAULT_MAX_PACKETS_PER_TICK,
            recorder: None,
            record_path: None,
            last_record_error: None,
            autosave_failure_count: 0,
            csv_writer: None,
            csv_path: None,
            session_tracker: None,
            session_writer: None,
            session_path: None,
            metrics: None,
            capture_error_cb: None,
            on_stopping_cb: None,
            before_final_flush_cb: None,
            replay_fault_hook: None,
            replay_rename_fault_hook: None,
            after_tick_hash_cb: None,
            tick_observer: None,
            before_tick_cb: None,
            pong_sender: Arc::new(UdpPongSender),
            last_outcome: None,
            capture_summary: CaptureSummary::default(),
            pending_pongs_in_flight: Vec::new(),
            last_tick_started_at: None,
            use_atomic_replay: true,
        }
    }

    pub fn try_with_max_packets_per_tick(mut self, max_packets: usize) -> Result<Self, String> {
        if max_packets == 0 {
            return Err("max_packets_per_tick must be at least 1".to_string());
        }
        self.max_packets_per_tick = max_packets;
        Ok(self)
    }

    pub fn with_max_packets_per_tick(mut self, max_packets: usize) -> Self {
        assert!(max_packets >= 1, "max_packets_per_tick must be at least 1");
        self.max_packets_per_tick = max_packets;
        self
    }

    pub fn with_metrics(mut self, metrics: Arc<RoomMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    pub fn with_stop_reason_handle(mut self, handle: Arc<AtomicU8>) -> Self {
        self.stop_reason = handle;
        self
    }

    pub fn with_running_handle(mut self, running: Arc<AtomicBool>) -> Self {
        self.running = running;
        self
    }

    pub fn with_capture_error_callback(mut self, cb: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.capture_error_cb = Some(cb);
        self
    }

    pub fn with_on_stopping_callback(mut self, cb: Box<dyn FnOnce() + Send>) -> Self {
        self.on_stopping_cb = Some(cb);
        self
    }

    #[doc(hidden)]
    pub fn with_before_final_flush_callback(mut self, cb: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.before_final_flush_cb = Some(cb);
        self
    }

    #[doc(hidden)]
    pub fn with_replay_fault_hook(mut self, hook: ReplayWriteFaultHook) -> Self {
        self.replay_fault_hook = Some(hook);
        self
    }

    #[doc(hidden)]
    pub fn with_replay_rename_fault_hook(mut self, hook: ReplayRenameFaultHook) -> Self {
        self.replay_rename_fault_hook = Some(hook);
        self
    }

    #[doc(hidden)]
    #[doc(hidden)]
    pub fn with_tick_observer(mut self, observer: TickObserver) -> Self {
        self.tick_observer = Some(observer);
        self
    }

    pub fn with_after_tick_hash_callback(mut self, cb: AfterTickHashCallback) -> Self {
        self.after_tick_hash_cb = Some(cb);
        self
    }

    #[doc(hidden)]
    pub fn with_before_tick_callback(mut self, cb: BeforeTickCallback) -> Self {
        self.before_tick_cb = Some(cb);
        self
    }

    #[doc(hidden)]
    pub fn with_pong_sender(mut self, sender: Arc<dyn PongSender>) -> Self {
        self.pong_sender = sender;
        self
    }

    /// Enables match recording to an event-sourced `.loci` replay file.
    #[allow(clippy::too_many_arguments)]
    pub fn enable_recording(
        &mut self,
        instance_id: u64,
        seed: u64,
        map_name: String,
        checkpoint_interval: u64,
        file_path: String,
        script_hash: String,
        script_payload: String,
    ) {
        self.recorder = Some(ReplayRecorder::new(
            instance_id,
            self.tick_rate,
            seed,
            map_name,
            checkpoint_interval,
            script_hash,
            script_payload,
        ));
        self.capture_summary.replay = SinkCaptureSummary::enabled(file_path.clone());
        self.record_path = Some(file_path);
        self.use_atomic_replay = true;
    }

    /// Attaches a pre-initialized recorder whose output path was already reserved exclusively.
    pub fn attach_managed_replay(&mut self, recorder: ReplayRecorder, file_path: String) {
        self.recorder = Some(recorder);
        self.capture_summary.replay = SinkCaptureSummary::enabled(file_path.clone());
        self.record_path = Some(file_path);
        self.use_atomic_replay = true;
    }

    /// Enables live buffered per-tick, per-entity CSV telemetry capture.
    pub fn enable_csv_recording<P: AsRef<Path>>(&mut self, path: P) -> std::io::Result<()> {
        let writer = CsvTelemetryWriter::create(&path)?;
        let path_str = path.as_ref().display().to_string();
        self.capture_summary.csv = SinkCaptureSummary::enabled(path_str.clone());
        self.csv_path = Some(path_str);
        self.csv_writer = Some(writer);
        Ok(())
    }

    /// Attaches a pre-reserved exclusive CSV writer managed by `RoomManager`.
    pub fn attach_reserved_csv(&mut self, writer: CsvTelemetryWriter, path: String) {
        self.capture_summary.csv = SinkCaptureSummary::enabled(path.clone());
        self.csv_path = Some(path);
        self.csv_writer = Some(writer);
    }

    /// Attaches a per-epoch session telemetry tracker and its pre-reserved `.sessions.jsonl` writer.
    pub fn attach_session_telemetry(
        &mut self,
        tracker: SessionTelemetryTracker,
        writer: SessionTelemetryWriter,
        path: String,
    ) {
        self.session_tracker = Some(tracker);
        self.session_writer = Some(writer);
        self.capture_summary.session_telemetry = SinkCaptureSummary::enabled(path.clone());
        self.session_path = Some(path);
    }

    /// Returns a reference to the active replay recorder, if recording is enabled.
    pub fn recorder(&self) -> Option<&ReplayRecorder> {
        self.recorder.as_ref()
    }

    /// Returns the most recent recording error encountered during autosave or final flush.
    /// Note (R4-01): a later successful save NEVER clears an earlier latched failure.
    pub fn last_record_error(&self) -> Option<&ReplayRecordError> {
        self.last_record_error.as_ref()
    }

    /// Takes and clears the cached `last_record_error` for legacy callers.
    /// Does NOT clear `capture_summary` or sticky `RoomMetrics.capture_failed`.
    pub fn take_record_error(&mut self) -> Option<ReplayRecordError> {
        self.last_record_error.take()
    }

    /// Returns the number of periodic autosave failures observed during the loop.
    pub fn autosave_failure_count(&self) -> usize {
        self.autosave_failure_count
    }

    /// Returns the structured outcome produced by the most recent `start()` run.
    pub fn last_outcome(&self) -> Option<&GameLoopOutcome> {
        self.last_outcome.as_ref()
    }

    /// Returns a cloned handle to the running atomic flag for external shutdown coordination.
    pub fn running_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.running)
    }

    /// Returns a cloned handle to the external stop-reason atomic code.
    pub fn stop_reason_handle(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.stop_reason)
    }

    fn notify_capture_failure(&self) {
        if let Some(ref m) = self.metrics {
            m.mark_capture_failed();
        }
        if let Some(ref cb) = self.capture_error_cb {
            cb();
        }
    }

    fn trigger_on_stopping(&mut self) {
        if let Some(cb) = self.on_stopping_cb.take() {
            cb();
        }
    }

    fn write_epoch_summaries(&mut self, summaries: Vec<SessionEpochSummary>, tick: Option<u64>) {
        if summaries.is_empty() || self.session_writer.is_none() {
            return;
        }
        // R-07 Option A: record every failing write individually, latching the first cause
        // and activating sticky capture failure immediately on the first error before continuing
        // to the remaining epochs in the batch.
        for summary in &summaries {
            let err_msg = {
                let writer = self.session_writer.as_mut().expect("checked Some");
                writer.write_summary(summary).err().map(|e| e.to_string())
            };
            if let Some(msg) = err_msg {
                crate::log_error!(
                    "Telemetry",
                    "Failed to write session epoch summary (room={}, session={}, epoch={}): {}",
                    summary.room_id,
                    summary.session_id,
                    summary.session_epoch,
                    msg
                );
                self.capture_summary.session_telemetry.record_failure(
                    CaptureStage::IncrementalWrite,
                    tick,
                    msg,
                );
                self.notify_capture_failure();
            }
        }
    }

    fn drain_session_events(&mut self, instance: &mut Instance, tick: Option<u64>) {
        let events = instance.drain_pending_session_events();
        if events.is_empty() {
            return;
        }
        let mut finalized = Vec::new();
        for ev in events {
            if let Some(ref m) = self.metrics {
                match ev {
                    SessionTelemetryEvent::PongQueued { .. } => m.record_pong_queued(),
                    SessionTelemetryEvent::RttReported { rtt_us, .. } => m.record_rtt_report(rtt_us),
                    _ => {}
                }
            }
            if let Some(ref mut tracker) = self.session_tracker {
                finalized.extend(tracker.apply_event(ev));
            }
        }
        self.write_epoch_summaries(finalized, tick);
    }

    fn resolve_pong_outcome(&mut self, session_id: u64, session_epoch: u32, outcome: PongOutcome, tick: Option<u64>) {
        if let Some(ref m) = self.metrics {
            match outcome {
                PongOutcome::Sent => m.record_pong_sent(),
                PongOutcome::Failed => m.record_pong_failed(),
                PongOutcome::Abandoned => m.record_pong_abandoned(),
            }
        }
        let finalized = self
            .session_tracker
            .as_mut()
            .and_then(|t| t.resolve_pong(session_id, session_epoch, outcome));
        if let Some(summary) = finalized {
            self.write_epoch_summaries(vec![summary], tick);
        }
    }

    fn abandon_pending_pongs(&mut self, instance: &mut Instance, tick: Option<u64>) {
        let mut to_abandon = std::mem::take(&mut self.pending_pongs_in_flight);
        to_abandon.extend(instance.drain_pending_pongs());
        for pending in to_abandon {
            self.resolve_pong_outcome(
                pending.session_id,
                pending.session_epoch,
                PongOutcome::Abandoned,
                tick,
            );
        }
    }

    fn persist_replay(&mut self, is_final: bool, tick: Option<u64>) -> Result<Option<u64>, ReplayRecordError> {
        let (Some(recorder), Some(path_str)) = (&self.recorder, &self.record_path) else {
            return Ok(None);
        };
        if let Some(ref hook) = self.replay_fault_hook {
            hook(is_final, tick)?;
        }
        if self.use_atomic_replay {
            write_replay_atomic_with_hook(
                recorder,
                Path::new(path_str),
                self.replay_rename_fault_hook.as_ref(),
            )
        } else {
            recorder.save_to_file(path_str)?;
            Ok(recorder.checkpoints().last().map(|cp| cp.tick))
        }
    }

    /// Executes a single deterministic tick using an injectable monotonic clock callback
    /// that is sampled once immediately after each successful FIFO dequeue and once
    /// immediately before the timeout sweep (ADR-0023 §4.3, R-01 / R4-02 A).
    ///
    /// Empty queue checks, pre-queue drops, and deferred tail packets do NOT sample the clock.
    /// Tick duration, interval, overrun, and `Pong.server_hold_us` continue using real time.
    #[allow(clippy::too_many_arguments)]
    pub fn step_single_tick_with_clock<F>(
        &mut self,
        instance: &mut Instance,
        intent_rx: &mpsc::Receiver<InboundClientPacket>,
        socket: &UdpSocket,
        tick_count: u64,
        mut clock: F,
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<TerminationReason>, TerminationReason>
    where
        F: FnMut() -> Instant,
    {
        self.step_single_tick_core(
            instance,
            intent_rx,
            socket,
            tick_count,
            |_is_sweep| clock(),
            out_buf,
        )
    }

    /// Executes a single deterministic tick using explicit controlled monotonic instants
    /// for dequeue and timeout sweep (R4-02 A controlled-clock testing helper).
    ///
    /// Returns `Ok(Some(TerminationReason::MatchEnded { .. }))` if the match ended cleanly,
    /// `Ok(None)` to continue, or `Err(TerminationReason::FatalError { .. })` on fatal failure.
    #[allow(clippy::too_many_arguments)]
    pub fn step_single_tick_at(
        &mut self,
        instance: &mut Instance,
        intent_rx: &mpsc::Receiver<InboundClientPacket>,
        socket: &UdpSocket,
        tick_count: u64,
        dequeue_now: Instant,
        sweep_now: Instant,
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<TerminationReason>, TerminationReason> {
        self.step_single_tick_core(
            instance,
            intent_rx,
            socket,
            tick_count,
            |is_sweep| if is_sweep { sweep_now } else { dequeue_now },
            out_buf,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn step_single_tick_core<F>(
        &mut self,
        instance: &mut Instance,
        intent_rx: &mpsc::Receiver<InboundClientPacket>,
        socket: &UdpSocket,
        tick_count: u64,
        mut sample_clock: F,
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<TerminationReason>, TerminationReason>
    where
        F: FnMut(bool) -> Instant,
    {
        let tick_start = Instant::now();
        if let Some(prev) = self.last_tick_started_at
            && let Some(ref m) = self.metrics
        {
            let interval_us = tick_start.duration_since(prev).as_micros().min(u64::MAX as u128) as u64;
            m.record_tick_interval(interval_us);
        }
        self.last_tick_started_at = Some(tick_start);

        let tick_budget_us = (1_000_000.0 / self.tick_rate as f64) as u64;
        instance.set_active_tick(tick_count);
        let mut tick_entries = Vec::new();

        // 1. Drain at most `max_packets_per_tick` packets in strict FIFO order (ADR-0023 §1, R4-02).
        let mut drained = 0usize;
        while drained < self.max_packets_per_tick {
            let Ok(pkt) = intent_rx.try_recv() else {
                break;
            };
            drained += 1;
            // R-01: Sample monotonic clock once per successful dequeue and reuse for wait + validation.
            let dequeue_now = sample_clock(false);
            if let Some(ref m) = self.metrics {
                let wait_us = dequeue_now
                    .saturating_duration_since(pkt.received_at)
                    .as_micros()
                    .min(u64::MAX as u128) as u64;
                m.record_ingress_wait(wait_us);
            }

            let pkt_addr = pkt.addr;
            let pkt_seq = pkt.sequence_id;
            match instance.apply_inbound_packet_at(pkt, dequeue_now) {
                ApplyIntentResult::Ok(Some(entry)) => {
                    if self.recorder.is_some() {
                        tick_entries.push(entry);
                    }
                }
                ApplyIntentResult::Ok(None) => {}
                ApplyIntentResult::Rejected {
                    reason,
                    replay_entry,
                    scope,
                } => {
                    if self.recorder.is_some()
                        && let Some(entry) = replay_entry
                    {
                        tick_entries.push(entry);
                    }
                    // R4-04: NEVER fall back to `instance.get_session(&pkt_addr)`.
                    let (resp_room_id, resp_epoch) = match scope {
                        RejectionScope::Unbound => (0, 0),
                        RejectionScope::SessionBound {
                            room_id,
                            session_epoch,
                        } => (room_id, session_epoch),
                    };
                    let response_packet = server_packet::Payload::Response(
                        crate::network::packets::ServerResponse {
                            sequence_id: pkt_seq,
                            status: format!("rejected: {}", reason),
                            session_token: String::new(),
                            room_id: resp_room_id,
                            session_epoch: resp_epoch,
                            entity_id: 0,
                        },
                    );
                    let packet = ServerPacket {
                        sequence_id: pkt_seq,
                        ack_movement_sequence_id: 0,
                        room_id: resp_room_id,
                        session_epoch: resp_epoch,
                        payload: Some(response_packet),
                    };
                    let buf = packet.encode_to_vec();
                    let _ = socket.send_to(&buf, pkt_addr);
                }
                ApplyIntentResult::FatalError(e) => {
                    crate::log_error!(
                        "Server",
                        "Script error during apply_intent: {}; aborting instance",
                        e
                    );
                    self.running.store(false, Ordering::Relaxed);
                    self.trigger_on_stopping();
                    self.drain_session_events(instance, Some(tick_count));
                    self.abandon_pending_pongs(instance, Some(tick_count));
                    return Err(TerminationReason::FatalError {
                        stage: FatalStage::ApplyIntent,
                        failed_tick: Some(tick_count),
                        cause: e,
                    });
                }
            }
        }

        // Capture pending Pongs BEFORE draining session events so two-stage closure waits for sends.
        self.pending_pongs_in_flight = instance.drain_pending_pongs();
        self.drain_session_events(instance, Some(tick_count));

        for (target_addr, session_epoch, response) in instance.drain_pending_responses() {
            let packet = ServerPacket {
                sequence_id: response.sequence_id,
                ack_movement_sequence_id: 0,
                room_id: instance.id,
                session_epoch,
                payload: Some(server_packet::Payload::Response(response)),
            };
            let buf = packet.encode_to_vec();
            let _ = socket.send_to(&buf, target_addr);
        }

        let pending_pongs = std::mem::take(&mut self.pending_pongs_in_flight);
        if !pending_pongs.is_empty() {
            let sender = Arc::clone(&self.pong_sender);
            for mut pending in pending_pongs {
                let outcome = sender.send_pong(socket, instance.id, &mut pending, out_buf);
                self.resolve_pong_outcome(
                    pending.session_id,
                    pending.session_epoch,
                    outcome,
                    Some(tick_count),
                );
            }
        }

        let pending_chunks = instance.drain_pending_obstacle_chunks();
        if !pending_chunks.is_empty() {
            send_obstacle_chunks(socket, tick_count, instance.id, pending_chunks, out_buf);
        }

        // 1.5. Exactly one timeout sweep after nonfatal input phase, even with empty queue or full budget.
        // R-01: Sample a fresh monotonic instant once immediately before the sweep.
        let sweep_now = sample_clock(true);
        let grace_state_changed = match instance.sweep_timeouts_for_loop_outcome_at(sweep_now) {
            Ok(outcome) => {
                self.drain_session_events(instance, Some(tick_count));
                if self.recorder.is_some() {
                    tick_entries.extend(outcome.entries);
                }
                outcome.grace_state_changed
            }
            Err(e) => {
                crate::log_error!(
                    "Server",
                    "Script error during timeout sweep: {}; aborting instance",
                    e
                );
                self.running.store(false, Ordering::Relaxed);
                self.trigger_on_stopping();
                self.drain_session_events(instance, Some(tick_count));
                return Err(TerminationReason::FatalError {
                    stage: FatalStage::TimeoutSweep,
                    failed_tick: Some(tick_count),
                    cause: e,
                });
            }
        };

        // 2. Advance deterministic simulation physics once.
        if let Err(e) = instance.tick_without_timeouts(tick_count) {
            crate::log_error!(
                "Server",
                "Script error during tick: {}; aborting instance",
                e
            );
            self.running.store(false, Ordering::Relaxed);
            self.trigger_on_stopping();
            for target in instance.get_broadcast_targets() {
                out_buf.clear();
                let packet = ServerPacket {
                    sequence_id: tick_count,
                    ack_movement_sequence_id: 0,
                    room_id: instance.id,
                    session_epoch: target.session_epoch,
                    payload: Some(server_packet::Payload::Response(
                        crate::network::packets::ServerResponse {
                            sequence_id: tick_count,
                            status: "Disconnect: Server Error".to_string(),
                            session_token: String::new(),
                            room_id: instance.id,
                            session_epoch: target.session_epoch,
                            entity_id: 0,
                        },
                    )),
                };
                if let Ok(()) = packet.encode(out_buf) {
                    let _ = socket.send_to(out_buf, target.addr);
                }
            }
            return Err(TerminationReason::FatalError {
                stage: FatalStage::SimulationTick,
                failed_tick: Some(tick_count),
                cause: e,
            });
        }

        // 3. Commit inputs and grace-entry checkpoint requests only after successful simulation.
        let autosave_due = if let Some(ref mut recorder) = self.recorder {
            recorder.commit_completed_tick(
                tick_count,
                tick_entries,
                grace_state_changed,
                instance,
            )
        } else {
            false
        };

        if let Some(ref cb) = self.after_tick_hash_cb {
            cb(
                tick_count,
                crate::replay::compute_canonical_state_hash(instance, tick_count),
            );
        }

        if let Some(observer) = &self.tick_observer {
            observer(tick_count, instance);
        }

        // R-06: Detect MatchState::Ended and withdraw route/alias synchronously BEFORE
        // terminal CSV write or periodic autosave begins.
        let ended_reason = if let MatchState::Ended { winner_data } = &instance.state {
            if self.recorder.is_some() {
                crate::log_info!(
                    "Server",
                    "MatchState::Ended reached; triggering graceful shutdown to finalize replay"
                );
            }
            self.running.store(false, Ordering::Relaxed);
            self.trigger_on_stopping();
            Some(TerminationReason::MatchEnded {
                winner_data: winner_data.clone(),
            })
        } else {
            None
        };

        if let Some(ref mut csv) = self.csv_writer
            && let Err(e) = csv.write_instance_tick(tick_count, instance)
        {
            crate::log_warn!("CSV", "Failed to write CSV row at tick {}: {}", tick_count, e);
            self.capture_summary.csv.record_failure(
                CaptureStage::IncrementalWrite,
                Some(tick_count),
                e.to_string(),
            );
            self.notify_capture_failure();
        }

        // 4. Periodic autosave only (grace-only checkpoints stay in memory).
        if autosave_due && self.recorder.is_some() && self.record_path.is_some() {
            match self.persist_replay(false, Some(tick_count)) {
                Ok(persisted_cp) => {
                    if persisted_cp.is_some() {
                        self.capture_summary.last_persisted_checkpoint_tick = persisted_cp;
                    }
                }
                Err(e) => {
                    self.autosave_failure_count += 1;
                    let path_disp = self.record_path.as_deref().unwrap_or("<unknown>");
                    crate::log_error!(
                        "Replay",
                        "Autosave failed for '{}' at tick {} (entries preserved): {}",
                        path_disp,
                        tick_count,
                        e
                    );
                    self.capture_summary.replay.record_failure(
                        CaptureStage::Autosave,
                        Some(tick_count),
                        e.to_string(),
                    );
                    self.last_record_error = Some(e);
                    self.notify_capture_failure();
                }
            }
        }

        // 5. Push updated obstacle chunks to versioned clients when geometry changed.
        instance.queue_obstacle_sync_for_outdated_sessions();
        let updated_chunks = instance.drain_pending_obstacle_chunks();
        if !updated_chunks.is_empty() {
            send_obstacle_chunks(socket, tick_count, instance.id, updated_chunks, out_buf);
        }

        // 6. Encode & broadcast WorldState / WorldStateFragment per session.
        let targets = instance.get_broadcast_targets();
        if targets.is_empty() {
            instance.clear_tick_actions();
        } else {
            let mut encoded_variants: BTreeMap<(bool, u64), Vec<u8>> = BTreeMap::new();
            for target in &targets {
                let include_obstacles = !target.versioned_obstacles;
                let baseline = if target.delta_state
                    && target.last_acked_snapshot_tick > 0
                    && target.last_acked_snapshot_tick < tick_count
                {
                    target.last_acked_snapshot_tick
                } else {
                    0
                };
                encoded_variants
                    .entry((include_obstacles, baseline))
                    .or_insert_with(|| {
                        let ws = instance.create_delta_snapshot(
                            tick_count,
                            baseline,
                            include_obstacles,
                        );
                        ws.encode_to_vec()
                    });
            }
            instance.clear_tick_actions();

            for target in targets {
                let include_obstacles = !target.versioned_obstacles;
                let baseline = if target.delta_state
                    && target.last_acked_snapshot_tick > 0
                    && target.last_acked_snapshot_tick < tick_count
                {
                    target.last_acked_snapshot_tick
                } else {
                    0
                };
                let ws_bytes = encoded_variants
                    .get(&(include_obstacles, baseline))
                    .expect("snapshot variant encoded");

                if target.delta_state {
                    match encode_or_fragment_world_state_packets(
                        tick_count,
                        ws_bytes,
                        target.ack_movement_sequence_id,
                        instance.id,
                        target.session_epoch,
                        MAX_UDP_DATAGRAM_BYTES,
                    ) {
                        Ok(datagrams) => {
                            for d in datagrams {
                                let _ = socket.send_to(&d, target.addr);
                            }
                        }
                        Err(e) => {
                            crate::log_error!(
                                "Network",
                                "Dropping oversized WorldState for {} at tick {}: {}",
                                target.addr,
                                tick_count,
                                e
                            );
                            let err_pkt = ServerPacket {
                                sequence_id: tick_count,
                                ack_movement_sequence_id: 0,
                                room_id: instance.id,
                                session_epoch: target.session_epoch,
                                payload: Some(server_packet::Payload::Response(
                                    crate::network::packets::ServerResponse {
                                        sequence_id: tick_count,
                                        status: format!("error: {}", e),
                                        session_token: String::new(),
                                        room_id: instance.id,
                                        session_epoch: target.session_epoch,
                                        entity_id: 0,
                                    },
                                )),
                            };
                            out_buf.clear();
                            if err_pkt.encode(out_buf).is_ok() {
                                let _ = socket.send_to(out_buf, target.addr);
                            }
                        }
                    }
                } else {
                    encode_world_state_server_packet(
                        tick_count,
                        ws_bytes,
                        target.ack_movement_sequence_id,
                        instance.id,
                        target.session_epoch,
                        out_buf,
                    );
                    let _ = socket.send_to(out_buf, target.addr);
                }
            }
        }

        if let Some(ref m) = self.metrics {
            let duration_us = tick_start.elapsed().as_micros().min(u64::MAX as u128) as u64;
            m.record_tick_duration(duration_us, duration_us > tick_budget_us);
            m.current_tick.store(tick_count, Ordering::Relaxed);
            m.ticks_executed.store(tick_count + 1, Ordering::Relaxed);
            m.set_population(
                instance.sessions.len(),
                instance.disconnected_sessions.len(),
                instance.entities.len(),
            );
        }

        Ok(ended_reason)
    }

    /// Runs the authoritative loop using `Instant::now` for dequeue/sweep sampling
    /// and returns a structured [`GameLoopOutcome`].
    pub fn start_with_outcome(
        &mut self,
        instance: Instance,
        intent_rx: mpsc::Receiver<InboundClientPacket>,
        socket: Arc<UdpSocket>,
    ) -> GameLoopOutcome {
        self.start_with_outcome_and_clock(instance, intent_rx, socket, Instant::now)
    }

    /// Runs the authoritative loop with an injectable monotonic clock for dequeue and sweep
    /// sampling (ADR-0023 §4.3, R-01), returning a structured [`GameLoopOutcome`].
    pub fn start_with_outcome_and_clock<F>(
        &mut self,
        mut instance: Instance,
        intent_rx: mpsc::Receiver<InboundClientPacket>,
        socket: Arc<UdpSocket>,
        mut clock: F,
    ) -> GameLoopOutcome
    where
        F: FnMut() -> Instant,
    {
        let tick_duration = Duration::from_secs_f64(1.0 / self.tick_rate as f64);
        let max_accumulator = tick_duration * 5;
        let mut accumulator = Duration::ZERO;
        let mut last_time = Instant::now();
        let mut tick_count = 0u64;
        let mut ticks_executed = 0u64;
        let mut out_buf = Vec::with_capacity(2048);
        let mut termination_reason: Option<TerminationReason> = None;

        'game: while self.running.load(Ordering::Acquire) {
            let now = Instant::now();
            let delta = now.duration_since(last_time);
            last_time = now;

            accumulator = (accumulator + delta).min(max_accumulator);

            while accumulator >= tick_duration && self.running.load(Ordering::Acquire) {
                if let Some(ref cb) = self.before_tick_cb {
                    cb(tick_count);
                }
                if !self.running.load(Ordering::Acquire) {
                    break 'game;
                }
                match self.step_single_tick_with_clock(
                    &mut instance,
                    &intent_rx,
                    &socket,
                    tick_count,
                    &mut clock,
                    &mut out_buf,
                ) {
                    Ok(Some(ended)) => {
                        ticks_executed += 1;
                        accumulator -= tick_duration;
                        termination_reason = Some(ended);
                        break 'game;
                    }
                    Ok(None) => {
                        ticks_executed += 1;
                        tick_count += 1;
                        accumulator -= tick_duration;
                    }
                    Err(fatal) => {
                        termination_reason = Some(fatal);
                        break 'game;
                    }
                }
            }

            thread::sleep(Duration::from_micros(500));
        }

        let final_reason = termination_reason.unwrap_or_else(|| {
            match self.stop_reason.load(Ordering::Acquire) {
                STOP_OPERATOR_DESTROY => TerminationReason::OperatorDestroy,
                STOP_SERVER_SHUTDOWN => TerminationReason::ServerShutdown,
                _ => TerminationReason::Stopped,
            }
        });

        // R4-03 / R-06: Idempotently transition to Stopping & withdraw route/alias BEFORE final I/O
        // (covers external stop() / destroy-room / shutdown paths not already triggered inside tick).
        self.trigger_on_stopping();

        // Discard unread queued packets so nothing is applied after the terminal tick.
        while intent_rx.try_recv().is_ok() {}

        let final_tick = ticks_executed.checked_sub(1);

        // Optional barrier hook for tests (e.g. hold Room A in final flush while reaping Room B).
        if let Some(ref cb) = self.before_final_flush_cb {
            cb();
        }

        // R4-05: Drain any residual events, abandon any undrained Pongs, close remaining epochs (including grace).
        self.drain_session_events(&mut instance, final_tick);
        self.abandon_pending_pongs(&mut instance, final_tick);
        let close_reason = map_termination_to_epoch_end_reason(&final_reason);
        if let Some(ref mut tracker) = self.session_tracker {
            let remaining = tracker.close_all_remaining(close_reason, now_utc_ms());
            self.write_epoch_summaries(remaining, final_tick);
        }
        if let Some(ref mut writer) = self.session_writer {
            if let Err(err) = writer.flush() {
                let path_disp = self.session_path.as_deref().unwrap_or("<unknown>");
                crate::log_error!(
                    "Telemetry",
                    "Failed to flush session telemetry '{}': {}",
                    path_disp,
                    err
                );
                self.capture_summary.session_telemetry.record_failure(
                    CaptureStage::FinalFlush,
                    final_tick,
                    err.to_string(),
                );
                self.capture_summary.session_telemetry.final_write = FinalWriteStatus::Failed;
                self.notify_capture_failure();
            } else {
                self.capture_summary.session_telemetry.final_write = FinalWriteStatus::Succeeded;
            }
        }

        // Flush recorded replay file on shutdown (R4-01: never fabricate checkpoint on fatal error).
        if self.recorder.is_some() && self.record_path.is_some() {
            if !final_reason.is_fatal()
                && let Some(tick) = final_tick
                && let Some(ref mut recorder) = self.recorder
            {
                recorder.record_state_checkpoint(tick, &instance);
            }
            match self.persist_replay(true, final_tick) {
                Ok(persisted_cp) => {
                    if persisted_cp.is_some() {
                        self.capture_summary.last_persisted_checkpoint_tick = persisted_cp;
                    }
                    self.capture_summary.replay.final_write = FinalWriteStatus::Succeeded;
                    if let (Some(recorder), Some(path)) = (&self.recorder, &self.record_path) {
                        crate::log_info!(
                            "Replay",
                            "Saved replay file '{}' ({} frames, {} checkpoints)",
                            path,
                            recorder.frame_count(),
                            recorder.checkpoint_count()
                        );
                    }
                }
                Err(e) => {
                    let path_disp = self.record_path.as_deref().unwrap_or("<unknown>");
                    crate::log_error!("Replay", "Failed to save replay file '{}': {}", path_disp, e);
                    self.capture_summary.replay.record_failure(
                        CaptureStage::FinalWrite,
                        final_tick,
                        e.to_string(),
                    );
                    self.capture_summary.replay.final_write = FinalWriteStatus::Failed;
                    self.last_record_error = Some(e);
                    self.notify_capture_failure();
                }
            }
        }

        // Flush recorded CSV telemetry file on shutdown (checked error).
        if let (Some(csv), Some(path)) = (self.csv_writer.as_mut(), &self.csv_path) {
            if let Err(e) = csv.flush() {
                crate::log_error!("CSV", "Failed to flush CSV file '{}': {}", path, e);
                self.capture_summary.csv.record_failure(
                    CaptureStage::FinalFlush,
                    final_tick,
                    e.to_string(),
                );
                self.capture_summary.csv.final_write = FinalWriteStatus::Failed;
                self.notify_capture_failure();
            } else {
                self.capture_summary.csv.final_write = FinalWriteStatus::Succeeded;
                crate::log_info!(
                    "CSV",
                    "Saved live CSV telemetry '{}' ({} rows)",
                    path,
                    csv.rows_written()
                );
            }
        }

        let outcome = GameLoopOutcome::new(final_reason, ticks_executed, self.capture_summary.clone());
        self.last_outcome = Some(outcome.clone());
        outcome
    }

    /// Backwards-compatible wrapper around [`GameLoop::start_with_outcome`].
    pub fn start(
        &mut self,
        instance: Instance,
        intent_rx: mpsc::Receiver<InboundClientPacket>,
        socket: Arc<UdpSocket>,
    ) {
        let _ = self.start_with_outcome(instance, intent_rx, socket);
    }

    /// Graceful shutdown method to be hooked into OS signals or test harnesses.
    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::packets::{ClientIntent, JoinIntent, PingIntent, client_intent};
    use crate::replay::ReplayPlayer;
    use crate::world::instance::SCHEMA_VERSION;

    #[test]
    fn test_zero_ticks_vs_tick_zero_and_fatal_outcome_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());

        // 1. Orderly stop before tick 0 -> ticks_executed = 0, final_tick = None, no_verifiable_ticks = true
        let zero_path = dir.path().join("zero.loci");
        let (_tx0, rx0) = mpsc::channel();
        let mut gl0 = GameLoop::new(30);
        gl0.enable_recording(
            1,
            42,
            "zero".into(),
            60,
            zero_path.to_str().unwrap().to_string(),
            String::new(),
            String::new(),
        );
        gl0.stop();
        let out0 = gl0.start_with_outcome(Instance::new(1, 30, 60, 42), rx0, Arc::clone(&sock));
        assert_eq!(out0.ticks_executed, 0);
        assert_eq!(out0.final_tick, None);
        assert!(out0.no_verifiable_ticks);
        assert!(!out0.has_error);
        assert_eq!(out0.capture.replay.final_write, FinalWriteStatus::Succeeded);
        assert_eq!(out0.capture.last_persisted_checkpoint_tick, None);

        // 2. Single completed tick (tick 0) -> final_tick = Some(0), checkpoint at tick 0
        let one_path = dir.path().join("one.loci");
        let (_tx1, rx1) = mpsc::channel();
        let mut gl1 = GameLoop::new(30);
        gl1.enable_recording(
            1,
            42,
            "one".into(),
            60,
            one_path.to_str().unwrap().to_string(),
            String::new(),
            String::new(),
        );
        let mut inst1 = Instance::new(1, 30, 60, 42);
        let mut buf = Vec::new();
        let now = Instant::now();
        assert!(
            gl1.step_single_tick_at(&mut inst1, &rx1, &sock, 0, now, now, &mut buf)
                .is_ok()
        );
        gl1.recorder
            .as_mut()
            .unwrap()
            .record_state_checkpoint(0, &inst1);
        let cp = gl1.persist_replay(true, Some(0)).unwrap();
        assert_eq!(cp, Some(0));
        let player = ReplayPlayer::load_from_file(&one_path).unwrap();
        assert_eq!(player.checkpoints().len(), 1);
        assert_eq!(player.checkpoints()[0].tick, 0);

        // 3. Fatal tick after completed tick 0 -> retains fatal reason & does not fabricate checkpoint for failed tick
        let fatal_script = r#"
            function on_tick(tick)
                if tick == 1 then
                    error("boom at tick 1")
                end
            end
        "#;
        let (_tx2, rx2) = mpsc::channel();
        let mut gl2 = GameLoop::new(30);
        let mut inst2 = Instance::new(1, 30, 60, 42);
        inst2.load_script(fatal_script).unwrap();
        assert!(
            gl2.step_single_tick_at(&mut inst2, &rx2, &sock, 0, now, now, &mut buf)
                .is_ok()
        );
        let fatal = gl2
            .step_single_tick_at(&mut inst2, &rx2, &sock, 1, now, now, &mut buf)
            .unwrap_err();
        assert!(matches!(
            fatal,
            TerminationReason::FatalError {
                stage: FatalStage::SimulationTick,
                failed_tick: Some(1),
                ..
            }
        ));
    }

    #[test]
    fn test_fifo_drain_budget_respects_256_257_timeout_boundary() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (tx, rx) = mpsc::channel();
        let mut gl = GameLoop::new(30).with_max_packets_per_tick(4);
        let mut inst = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
        inst.load_script(
            r#"
            function on_move_intent(id, dx, dy)
                Loci.Commands.set_velocity(id, { x = dx, y = dy })
            end
        "#,
        )
        .unwrap();

        let addr: SocketAddr = "127.0.0.1:46001".parse().unwrap();
        let t0 = Instant::now();
        let join_pkt = InboundClientPacket {
            addr,
            sequence_id: 1,
            timestamp: 0,
            room_id: 1,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: t0,
            intent: ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Runner".into(),
                    schema_version: SCHEMA_VERSION,
                    session_token: String::new(),
                    client_capabilities: 0,
                    access_token: String::new(),
                })),
            },
        };
        let _ = inst.apply_inbound_packet_at(join_pkt, t0);
        let epoch = inst.get_session(&addr).unwrap().session_epoch;
        inst.entities.get_mut(&1).unwrap().velocity =
            crate::world::fixed_point::DeterministicVector2::from_i32(1, 0);

        // Queue 4 dummy unknown-address packets + 1 valid Ping at position 5 (> budget 4).
        for i in 0..4u64 {
            tx.send(InboundClientPacket {
                addr: "127.0.0.1:49999".parse().unwrap(),
                sequence_id: i + 1,
                timestamp: 0,
                room_id: 1,
                session_epoch: 0,
                ack_snapshot_tick: 0,
                request_keyframe: false,
                received_at: t0,
                intent: ClientIntent {
                    intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
                },
            })
            .unwrap();
        }
        tx.send(InboundClientPacket {
            addr,
            sequence_id: 99,
            timestamp: 0,
            room_id: 1,
            session_epoch: epoch,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: t0,
            intent: ClientIntent {
                intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
            },
        })
        .unwrap();

        let mut buf = Vec::new();
        let deadline = t0 + Duration::from_secs(10);
        gl.step_single_tick_at(&mut inst, &rx, &sock, 0, deadline, deadline, &mut buf)
            .unwrap();

        // Valid ping at position 5 stayed queued -> Runner entered grace period!
        assert!(inst.sessions.is_empty());
        assert!(inst.disconnected_sessions.contains_key(&1));
        assert_eq!(
            inst.get_entity(1).unwrap().velocity,
            crate::world::fixed_point::DeterministicVector2::ZERO
        );
    }

    struct ControlledClock {
        instants: Vec<Instant>,
        index: usize,
        fallback: Instant,
    }

    impl ControlledClock {
        fn new(instants: Vec<Instant>, fallback: Instant) -> Self {
            Self {
                instants,
                index: 0,
                fallback,
            }
        }

        fn next(&mut self) -> Instant {
            let val = self.instants.get(self.index).copied().unwrap_or(self.fallback);
            self.index += 1;
            val
        }

        fn calls(&self) -> usize {
            self.index
        }
    }

    #[test]
    fn test_r01_deadline_crossed_during_drain_and_exact_wait_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (tx, rx) = mpsc::channel();
        let metrics = Arc::new(RoomMetrics::new());
        let replay_path = dir.path().join("r01_drain.loci");

        let script = r#"
            function on_move_intent(id, dx, dy)
                Loci.Commands.set_velocity(id, { x = dx, y = dy })
            end
        "#;
        let mut gl = GameLoop::new(30)
            .with_max_packets_per_tick(4)
            .with_metrics(Arc::clone(&metrics));
        gl.enable_recording(
            1,
            42,
            "r01".into(),
            60,
            replay_path.to_str().unwrap().to_string(),
            Instance::hash_script_payload(script),
            script.to_string(),
        );
        let mut inst = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
        inst.load_script(script).unwrap();
        let addr: SocketAddr = "127.0.0.1:46101".parse().unwrap();
        let dummy_addr: SocketAddr = "127.0.0.1:46199".parse().unwrap();
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(10);

        // Tick 0: record Join + Move through the production FIFO + controlled clock.
        tx.send(InboundClientPacket {
            addr,
            sequence_id: 1,
            timestamp: 0,
            room_id: 1,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: t0,
            intent: ClientIntent {
                intent: Some(client_intent::Intent::Join(JoinIntent {
                    player_name: "Mover".into(),
                    schema_version: SCHEMA_VERSION,
                    session_token: String::new(),
                    client_capabilities: 0,
                    access_token: String::new(),
                })),
            },
        })
        .unwrap();
        tx.send(InboundClientPacket {
            addr,
            sequence_id: 2,
            timestamp: 0,
            room_id: 1,
            session_epoch: 0,
            ack_snapshot_tick: 0,
            request_keyframe: false,
            received_at: t0,
            intent: ClientIntent {
                intent: Some(client_intent::Intent::Move(
                    crate::network::packets::MoveIntent {
                        direction: Some(crate::network::packets::Vector2 {
                            x_bits: 2 * 65536,
                            y_bits: 0,
                        }),
                    },
                )),
            },
        })
        .unwrap();
        let mut clock0 = ControlledClock::new(vec![t0, t0, t0], t0);
        let mut buf = Vec::new();
        gl.step_single_tick_with_clock(&mut inst, &rx, &sock, 0, || clock0.next(), &mut buf)
            .unwrap();
        let hash_tick_0 = crate::replay::compute_canonical_state_hash(&inst, 0);

        // Tick 1: Two ignored/unknown-address packets received AFTER tick start (t0 + 2s and t0 + 3s).
        let rx1 = t0 + Duration::from_millis(2000);
        let rx2 = t0 + Duration::from_millis(3000);
        for (seq, rx_at) in [(10u64, rx1), (11u64, rx2)] {
            tx.send(InboundClientPacket {
                addr: dummy_addr,
                sequence_id: seq,
                timestamp: 0,
                room_id: 1,
                session_epoch: 0,
                ack_snapshot_tick: 0,
                request_keyframe: false,
                received_at: rx_at,
                intent: ClientIntent {
                    intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
                },
            })
            .unwrap();
        }

        // Dequeue 1 at t0 + 2500ms (wait = 500ms), dequeue 2 at t0 + 4000ms (wait = 1000ms),
        // sweep EXACTLY at deadline (t0 + 10s).
        let mut clock = ControlledClock::new(
            vec![
                t0 + Duration::from_millis(2500),
                t0 + Duration::from_millis(4000),
                deadline,
            ],
            deadline,
        );
        gl.step_single_tick_with_clock(&mut inst, &rx, &sock, 1, || clock.next(), &mut buf)
            .unwrap();

        // Exactly 2 dequeue samples + 1 sweep sample.
        assert_eq!(clock.calls(), 3);
        let snap = metrics.snapshot();
        assert_eq!(snap.ingress_wait_count, 4);
        assert_eq!(snap.avg_ingress_wait_us(), Some(375_000));
        assert_eq!(snap.max_ingress_wait_us(), Some(1_000_000));

        // Exact deadline equality triggers grace entry, 1 StopMovement, and a checkpoint at tick 1.
        assert!(inst.sessions.is_empty());
        assert!(inst.disconnected_sessions.contains_key(&1));
        assert_eq!(
            inst.get_entity(1).unwrap().velocity,
            crate::world::fixed_point::DeterministicVector2::ZERO
        );
        let rec = gl.recorder().unwrap();
        assert_eq!(rec.checkpoints().len(), 1);
        assert_eq!(rec.checkpoints()[0].tick, 1);
        let entries = &rec.frames()[1].entries;
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0]
                .engine_event
                .as_ref()
                .and_then(|e| e.event.as_ref()),
            Some(crate::network::packets::engine_event::Event::StopMovement(_))
        ));

        // Verify live vs offline replay parity on ticks 0 and 1.
        let live_hashes = [
            (0u64, hash_tick_0),
            (1u64, crate::replay::compute_canonical_state_hash(&inst, 1)),
        ];
        let bytes = rec.to_bytes().unwrap();
        let player = ReplayPlayer::from_bytes(&bytes).unwrap();
        let mut replay_inst = Instance::new(1, 30, 60, 42);
        replay_inst.load_script(script).unwrap();
        for (tick, expected_hash) in live_hashes {
            for frame in player.frames().iter().filter(|f| f.tick == tick) {
                for e in &frame.entries {
                    replay_inst.apply_replay_entry(e).unwrap();
                }
            }
            replay_inst.tick_without_timeouts(tick).unwrap();
            assert_eq!(
                crate::replay::compute_canonical_state_hash(&replay_inst, tick),
                expected_hash
            );
        }
    }

    #[test]
    fn test_r01_256_257_stale_epoch_resume_and_clock_call_counts() {
        for budget in [4usize, 256usize] {
            // Case A: valid ping at position `budget` refreshes using dequeue instant and survives sweep.
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let (tx, rx) = mpsc::channel();
            let mut gl = GameLoop::new(30).with_max_packets_per_tick(budget);
            let mut inst = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
            let addr: SocketAddr = "127.0.0.1:46201".parse().unwrap();
            let dummy: SocketAddr = "127.0.0.1:46299".parse().unwrap();
            let t0 = Instant::now();
            let deadline = t0 + Duration::from_secs(10);
            let after_deadline = t0 + Duration::from_secs(11);

            let join_res = inst
                .handle_join_with_token_at(addr, "Runner".into(), None, t0)
                .unwrap();
            let tok = join_res.session_token().to_string();
            let ep = inst.get_session(&addr).unwrap().session_epoch;
            inst.entities.get_mut(&1).unwrap().velocity =
                crate::world::fixed_point::DeterministicVector2::from_i32(1, 0);

            for i in 1..=budget {
                let target = if i == budget { addr } else { dummy };
                let pkt_ep = if i == budget { ep } else { 0 };
                tx.send(InboundClientPacket {
                    addr: target,
                    sequence_id: i as u64,
                    timestamp: 0,
                    room_id: 1,
                    session_epoch: pkt_ep,
                    ack_snapshot_tick: 0,
                    request_keyframe: false,
                    received_at: t0,
                    intent: ClientIntent {
                        intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
                    },
                })
                .unwrap();
            }

            // Even after crossing the old deadline during drain, ping at `budget` refreshes last_seen.
            let mut instants = vec![t0; budget - 1];
            instants.push(after_deadline); // dequeue of valid ping at position `budget`
            instants.push(after_deadline + Duration::from_secs(1)); // sweep instant
            let mut clock = ControlledClock::new(instants, after_deadline + Duration::from_secs(1));
            let mut buf = Vec::new();
            gl.step_single_tick_with_clock(&mut inst, &rx, &sock, 0, || clock.next(), &mut buf)
                .unwrap();
            assert_eq!(clock.calls(), budget + 1);
            assert!(inst.sessions.contains_key(&addr));
            assert_eq!(inst.sessions[&addr].last_seen, after_deadline);

            // Case B: stale epoch at `budget`, valid ping at `budget + 1` -> enters grace on tick 0,
            // deferred ping alone on tick 1 does NOT resume, valid JoinIntent resumes with new epoch.
            let (tx2, rx2) = mpsc::channel();
            let mut gl2 = GameLoop::new(30).with_max_packets_per_tick(budget);
            let mut inst2 = Instance::new(1, 30, 10, 42).with_grace_period_secs(30);
            let join_res2 = inst2
                .handle_join_with_token_at(addr, "Runner".into(), None, t0)
                .unwrap();
            let tok2 = join_res2.session_token().to_string();
            let ep2 = inst2.get_session(&addr).unwrap().session_epoch;
            inst2.entities.get_mut(&1).unwrap().velocity =
                crate::world::fixed_point::DeterministicVector2::from_i32(1, 0);

            for i in 1..=(budget + 1) {
                let (target, pkt_ep) = if i == budget {
                    (addr, ep2 + 1) // invalid epoch consumes slot `budget`
                } else if i == budget + 1 {
                    (addr, ep2) // valid ping deferred to next tick
                } else {
                    (dummy, 0)
                };
                tx2.send(InboundClientPacket {
                    addr: target,
                    sequence_id: i as u64,
                    timestamp: 0,
                    room_id: 1,
                    session_epoch: pkt_ep,
                    ack_snapshot_tick: 0,
                    request_keyframe: false,
                    received_at: t0,
                    intent: ClientIntent {
                        intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
                    },
                })
                .unwrap();
            }

            let mut clock2 = ControlledClock::new(vec![], deadline);
            gl2.step_single_tick_with_clock(&mut inst2, &rx2, &sock, 0, || clock2.next(), &mut buf)
                .unwrap();
            assert_eq!(clock2.calls(), budget + 1);
            assert!(inst2.disconnected_sessions.contains_key(&1));

            // Tick 1 processes the deferred ping: must NOT resume the session from grace.
            let mut clock2_t1 = ControlledClock::new(vec![], deadline + Duration::from_secs(1));
            gl2.step_single_tick_with_clock(
                &mut inst2,
                &rx2,
                &sock,
                1,
                || clock2_t1.next(),
                &mut buf,
            )
            .unwrap();
            assert_eq!(clock2_t1.calls(), 2); // 1 deferred dequeue + 1 sweep
            assert!(inst2.sessions.is_empty());
            assert!(inst2.disconnected_sessions.contains_key(&1));

            // Empty queue tick samples clock exactly once (sweep only).
            let mut clock2_empty = ControlledClock::new(vec![], deadline + Duration::from_secs(2));
            gl2.step_single_tick_with_clock(
                &mut inst2,
                &rx2,
                &sock,
                2,
                || clock2_empty.next(),
                &mut buf,
            )
            .unwrap();
            assert_eq!(clock2_empty.calls(), 1);

            // Resume via JoinIntent with session_token assigns a new epoch.
            let resume_res = inst2
                .handle_join_with_token_at(addr, "Runner".into(), Some(&tok2), deadline)
                .unwrap();
            assert!(resume_res.is_resume());
            assert_ne!(inst2.get_session(&addr).unwrap().session_epoch, ep2);
            let _ = tok;
        }
    }

    #[test]
    fn test_r01_received_at_invariance_and_no_immediate_grace_expiry() {
        let run = |offset_ms: u64| -> ([u8; 32], Option<u64>) {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let (tx, rx) = mpsc::channel();
            let metrics = Arc::new(RoomMetrics::new());
            let mut gl = GameLoop::new(30).with_metrics(Arc::clone(&metrics));
            let mut inst = Instance::new(1, 30, 10, 42).with_grace_period_secs(10);
            let a1: SocketAddr = "127.0.0.1:46301".parse().unwrap();
            let a2: SocketAddr = "127.0.0.1:46302".parse().unwrap();
            let t0 = Instant::now();
            let sweep = t0 + Duration::from_secs(10);

            let _ = inst.handle_join_with_token_at(a1, "P1".into(), None, t0);
            let _ = inst.handle_join_with_token_at(a2, "P2".into(), None, t0);
            let ep1 = inst.get_session(&a1).unwrap().session_epoch;
            tx.send(InboundClientPacket {
                addr: a1,
                sequence_id: 2,
                timestamp: 0,
                room_id: 1,
                session_epoch: ep1,
                ack_snapshot_tick: 0,
                request_keyframe: false,
                received_at: t0 + Duration::from_millis(offset_ms),
                intent: ClientIntent {
                    intent: Some(client_intent::Intent::Ping(PingIntent { client_rtt_us: 0 })),
                },
            })
            .unwrap();
            let mut clock = ControlledClock::new(
                vec![t0 + Duration::from_secs(2), sweep],
                sweep,
            );
            let mut buf = Vec::new();
            gl.step_single_tick_with_clock(&mut inst, &rx, &sock, 0, || clock.next(), &mut buf)
                .unwrap();
            // P2 entered grace at `sweep` with positive grace -> must NOT expire immediately.
            assert!(inst.sessions.contains_key(&a1));
            assert!(inst.disconnected_sessions.contains_key(&2));
            (
                crate::replay::compute_canonical_state_hash(&inst, 0),
                metrics.snapshot().avg_ingress_wait_us(),
            )
        };

        let (h1, w1) = run(100);
        let (h2, w2) = run(1500);
        assert_eq!(h1, h2);
        assert_eq!(w1, Some(1_900_000));
        assert_eq!(w2, Some(500_000));
    }

    #[test]
    fn test_r07_jsonl_failure_counting_first_cause_and_attempt_hook() {
        use crate::room::telemetry::TelemetryFaultHook;
        use crate::world::instance::SessionEpochEndReason;
        use std::io;

        fn mk_summary(session_id: u64, epoch: u32) -> SessionEpochSummary {
            SessionEpochSummary {
                server_run_id: "run_r07".into(),
                match_seq: 1,
                room_id: 1,
                session_id,
                session_epoch: epoch,
                entity_id: session_id,
                joined_at_utc_ms: 1,
                ended_at_utc_ms: 2,
                end_reason: SessionEpochEndReason::Disconnect,
                movement_intents_received: 0,
                stale_movement_dropped: 0,
                duplicate_movement_dropped: 0,
                pongs_queued: 0,
                pongs_sent: 0,
                pongs_failed: 0,
                pongs_abandoned: 0,
                client_reported_rtt_count: 0,
                client_reported_rtt_min_us: None,
                client_reported_rtt_avg_us: None,
                client_reported_rtt_max_us: None,
                client_reported_rtt_mean_abs_delta_us: None,
            }
        }

        let dir = tempfile::tempdir().unwrap();

        // 1. Two distinct failures in same batch -> count 2, first_error = synthetic-1, tick = 5.
        let p1 = dir.path().join("r07_1.sessions.jsonl");
        let mut w1 = SessionTelemetryWriter::create_exclusive(&p1).unwrap();
        let m1 = Arc::new(RoomMetrics::new());
        let observed_mid_batch = Arc::new(AtomicBool::new(false));
        let m1_hook = Arc::clone(&m1);
        let obs_hook = Arc::clone(&observed_mid_batch);
        w1.set_fault_hook(TelemetryFaultHook {
            fail_on_write: Some(Arc::new(move |attempt| match attempt {
                0 => Err(io::Error::other("synthetic-1")),
                1 => {
                    obs_hook.store(m1_hook.snapshot().capture_failed, Ordering::Release);
                    Err(io::Error::other("synthetic-2"))
                }
                _ => Ok(()),
            })),
            fail_on_flush: None,
        });
        let mut gl1 = GameLoop::new(30).with_metrics(Arc::clone(&m1));
        gl1.attach_session_telemetry(
            SessionTelemetryTracker::new("run_r07".into(), 1, 1),
            w1,
            p1.display().to_string(),
        );
        gl1.write_epoch_summaries(vec![mk_summary(1, 1), mk_summary(2, 2), mk_summary(3, 3)], Some(5));
        assert!(observed_mid_batch.load(Ordering::Acquire), "capture_failed must activate on first error before batch completes");
        let s1 = &gl1.capture_summary.session_telemetry;
        assert_eq!(s1.failure_count, 2);
        let err1 = s1.first_error.as_ref().unwrap();
        assert_eq!(err1.stage, CaptureStage::IncrementalWrite);
        assert_eq!(err1.tick, Some(5));
        assert_eq!(err1.cause, "synthetic-1");
        assert_eq!(gl1.session_writer.as_ref().unwrap().write_attempts(), 3);
        assert_eq!(gl1.session_writer.as_ref().unwrap().rows_written(), 1);
        gl1.session_writer.as_mut().unwrap().flush().unwrap();
        let content1 = std::fs::read_to_string(&p1).unwrap();
        assert_eq!(content1.lines().count(), 1);
        let parsed: SessionEpochSummary = serde_json::from_str(content1.trim()).unwrap();
        assert_eq!(parsed.session_id, 3);

        // 2. Failures across distinct ticks keep original tick and accumulate count.
        gl1.session_writer.as_mut().unwrap().set_fault_hook(TelemetryFaultHook {
            fail_on_write: Some(Arc::new(|_| Err(io::Error::other("synthetic-tick-9")))),
            fail_on_flush: None,
        });
        gl1.write_epoch_summaries(vec![mk_summary(4, 4)], Some(9));
        assert_eq!(gl1.capture_summary.session_telemetry.failure_count, 3);
        assert_eq!(gl1.capture_summary.session_telemetry.first_error.as_ref().unwrap().tick, Some(5));
        assert_eq!(gl1.capture_summary.session_telemetry.first_error.as_ref().unwrap().cause, "synthetic-1");

        // 3. Six simultaneous epochs all fail + flush succeeds => count 6; flush fails => count 7.
        for fail_flush in [false, true] {
            let p = dir.path().join(format!("r07_six_{fail_flush}.sessions.jsonl"));
            let mut w = SessionTelemetryWriter::create_exclusive(&p).unwrap();
            let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let att_c = Arc::clone(&attempts);
            w.set_fault_hook(TelemetryFaultHook {
                fail_on_write: Some(Arc::new(move |idx| {
                    att_c.fetch_add(1, Ordering::Relaxed);
                    Err(io::Error::other(format!("six-{idx}")))
                })),
                fail_on_flush: fail_flush.then(|| {
                    Arc::new(|| Err(io::Error::other("flush-boom")))
                        as Arc<dyn Fn() -> io::Result<()> + Send + Sync>
                }),
            });
            let mut gl = GameLoop::new(30);
            gl.attach_session_telemetry(
                SessionTelemetryTracker::new("run_six".into(), 1, 1),
                w,
                p.display().to_string(),
            );
            let batch: Vec<_> = (1..=6).map(|i| mk_summary(i, i as u32)).collect();
            gl.write_epoch_summaries(batch, Some(12));
            let flush_err = gl.session_writer.as_mut().unwrap().flush();
            if let Err(err) = flush_err {
                gl.capture_summary.session_telemetry.record_failure(
                    CaptureStage::FinalFlush,
                    Some(12),
                    err.to_string(),
                );
                gl.capture_summary.session_telemetry.final_write = FinalWriteStatus::Failed;
            } else {
                gl.capture_summary.session_telemetry.final_write = FinalWriteStatus::Succeeded;
            }
            assert_eq!(attempts.load(Ordering::Relaxed), 6);
            assert_eq!(
                gl.capture_summary.session_telemetry.failure_count,
                if fail_flush { 7 } else { 6 }
            );
            assert_eq!(
                gl.capture_summary.session_telemetry.first_error.as_ref().unwrap().cause,
                "six-0"
            );
            assert_eq!(
                gl.capture_summary.session_telemetry.first_error.as_ref().unwrap().stage,
                CaptureStage::IncrementalWrite
            );
            assert_eq!(
                gl.capture_summary.session_telemetry.final_write,
                if fail_flush {
                    FinalWriteStatus::Failed
                } else {
                    FinalWriteStatus::Succeeded
                }
            );
        }

        // 4. Flush-only failure => count 1, stage FinalFlush, final_write = Failed.
        let p_flush = dir.path().join("r07_flush_only.sessions.jsonl");
        let mut w_flush = SessionTelemetryWriter::create_exclusive(&p_flush).unwrap();
        w_flush.set_fault_hook(TelemetryFaultHook {
            fail_on_write: None,
            fail_on_flush: Some(Arc::new(|| Err(io::Error::other("flush-only")))),
        });
        let mut gl_flush = GameLoop::new(30);
        gl_flush.attach_session_telemetry(
            SessionTelemetryTracker::new("run_flush".into(), 1, 1),
            w_flush,
            p_flush.display().to_string(),
        );
        gl_flush.stop();
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let (_tx, rx) = mpsc::channel();
        let outcome = gl_flush.start_with_outcome(Instance::new(1, 30, 60, 42), rx, sock);
        assert!(outcome.has_error);
        assert_eq!(outcome.capture.session_telemetry.failure_count, 1);
        assert_eq!(
            outcome.capture.session_telemetry.first_error.as_ref().unwrap().stage,
            CaptureStage::FinalFlush
        );
        assert_eq!(
            outcome.capture.session_telemetry.final_write,
            FinalWriteStatus::Failed
        );
    }
}
