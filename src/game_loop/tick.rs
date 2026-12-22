use crate::network::InboundClientPacket;
use crate::network::packets::{
    MAX_UDP_DATAGRAM_BYTES, ServerPacket, encode_or_fragment_world_state_packets,
    encode_world_state_server_packet, server_packet,
};
use crate::replay::{CsvTelemetryWriter, ReplayRecordError, ReplayRecorder};
use crate::world::instance::{Instance, PendingPong, RejectionScope};
use prost::Message;
use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn send_obstacle_chunks(
    socket: &UdpSocket,
    tick_count: u64,
    room_id: u64,
    chunks: Vec<(std::net::SocketAddr, u32, crate::network::packets::ObstacleSyncChunk)>,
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

fn send_pongs(
    socket: &UdpSocket,
    room_id: u64,
    pongs: Vec<PendingPong>,
    out_buf: &mut Vec<u8>,
) {
    for mut pending in pongs {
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
        if packet.encode(out_buf).is_ok() {
            let _ = socket.send_to(out_buf, pending.addr);
        }
    }
}

pub struct GameLoop {
    tick_rate: u32,
    running: Arc<AtomicBool>,
    recorder: Option<ReplayRecorder>,
    record_path: Option<String>,
    last_record_error: Option<ReplayRecordError>,
    autosave_failure_count: usize,
    csv_writer: Option<CsvTelemetryWriter>,
    csv_path: Option<String>,
}

impl GameLoop {
    pub fn new(tick_rate: u32) -> Self {
        Self {
            tick_rate,
            running: Arc::new(AtomicBool::new(true)),
            recorder: None,
            record_path: None,
            last_record_error: None,
            autosave_failure_count: 0,
            csv_writer: None,
            csv_path: None,
        }
    }

    /// Enables match recording to an event-sourced `.loci` replay file.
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
        self.record_path = Some(file_path);
    }

    /// Enables live buffered per-tick, per-entity CSV telemetry capture.
    pub fn enable_csv_recording<P: AsRef<Path>>(&mut self, path: P) -> std::io::Result<()> {
        let writer = CsvTelemetryWriter::create(&path)?;
        self.csv_path = Some(path.as_ref().display().to_string());
        self.csv_writer = Some(writer);
        Ok(())
    }

    /// Returns a reference to the active replay recorder, if recording is enabled.
    pub fn recorder(&self) -> Option<&ReplayRecorder> {
        self.recorder.as_ref()
    }

    /// Returns the most recent recording error encountered during autosave or final flush.
    pub fn last_record_error(&self) -> Option<&ReplayRecordError> {
        self.last_record_error.as_ref()
    }

    /// Takes and clears the most recent recording error, if any.
    pub fn take_record_error(&mut self) -> Option<ReplayRecordError> {
        self.last_record_error.take()
    }

    /// Returns the number of periodic autosave failures observed during the loop.
    pub fn autosave_failure_count(&self) -> usize {
        self.autosave_failure_count
    }

    /// Returns a cloned handle to the running atomic flag for external shutdown coordination.
    pub fn running_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.running)
    }

    pub fn start(
        &mut self,
        mut instance: Instance,
        intent_rx: mpsc::Receiver<InboundClientPacket>,
        socket: Arc<UdpSocket>,
    ) {
        let tick_duration = Duration::from_secs_f64(1.0 / self.tick_rate as f64);
        let max_accumulator = tick_duration * 5; // Spiral-of-death protection clamp
        let mut accumulator = Duration::ZERO;
        let mut last_time = Instant::now();
        let mut tick_count = 0u64;
        let mut completed_tick = None;
        let mut out_buf = Vec::with_capacity(2048);

        'game: while self.running.load(Ordering::Relaxed) {
            let now = Instant::now();
            let delta = now.duration_since(last_time);
            last_time = now;

            accumulator = (accumulator + delta).min(max_accumulator);

            // Observe graceful shutdown between ticks. Once inputs mutate the instance,
            // finish that tick before saving, or skip the terminal hash on a script error.
            while accumulator >= tick_duration && self.running.load(Ordering::Relaxed) {
                completed_tick = None;
                instance.set_active_tick(tick_count);
                let mut tick_entries = Vec::new();

                // 1. Drain the intent queue (non-blocking) for this fixed tick
                while let Ok(pkt) = intent_rx.try_recv() {
                    let pkt_addr = pkt.addr;
                    let pkt_seq = pkt.sequence_id;
                    match instance.apply_inbound_packet(pkt) {
                        crate::world::instance::ApplyIntentResult::Ok(Some(entry)) => {
                            if self.recorder.is_some() {
                                tick_entries.push(entry);
                            }
                        }
                        crate::world::instance::ApplyIntentResult::Ok(None) => {}
                        crate::world::instance::ApplyIntentResult::Rejected {
                            reason,
                            replay_entry,
                            scope,
                        } => {
                            if self.recorder.is_some()
                                && let Some(entry) = replay_entry
                            {
                                tick_entries.push(entry);
                            }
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
                        crate::world::instance::ApplyIntentResult::FatalError(e) => {
                            crate::log_error!(
                                "Server",
                                "Script error during apply_intent: {}; aborting instance",
                                e
                            );
                            self.running.store(false, Ordering::Relaxed);
                            break 'game;
                        }
                    }
                }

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

                let pending_pongs = instance.drain_pending_pongs();
                if !pending_pongs.is_empty() {
                    send_pongs(&socket, instance.id, pending_pongs, &mut out_buf);
                }

                let pending_chunks = instance.drain_pending_obstacle_chunks();
                if !pending_chunks.is_empty() {
                    send_obstacle_chunks(
                        &socket,
                        tick_count,
                        instance.id,
                        pending_chunks,
                        &mut out_buf,
                    );
                }

                // 1.5. Sweep timeouts before simulation & recording so live and replay
                // execute grace StopMovement, timeout disconnects, and tick_running in identical order.
                let grace_state_changed = match instance.sweep_timeouts_for_loop_outcome() {
                    Ok(outcome) => {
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
                        break 'game;
                    }
                };

                // 2. Advance deterministic simulation physics
                if let Err(e) = instance.tick_without_timeouts(tick_count) {
                    crate::log_error!(
                        "Server",
                        "Script error during tick: {}; aborting instance",
                        e
                    );
                    self.running.store(false, Ordering::Relaxed);
                    // Attempt to broadcast disconnect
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
                                },
                            )),
                        };
                        if let Ok(()) = packet.encode(&mut out_buf) {
                            let _ = socket.send_to(&out_buf, target.addr);
                        }
                    }
                    break 'game;
                }

                // 3. Only commit inputs and grace-entry checkpoint requests for successfully simulated ticks.
                completed_tick = Some(tick_count);
                let autosave_due = if let Some(ref mut recorder) = self.recorder {
                    recorder.commit_completed_tick(
                        tick_count,
                        tick_entries,
                        grace_state_changed,
                        &instance,
                    )
                } else {
                    false
                };

                if let Some(ref mut csv) = self.csv_writer
                    && let Err(e) = csv.write_instance_tick(tick_count, &instance)
                {
                    crate::log_warn!("CSV", "Failed to write CSV row at tick {}: {}", tick_count, e);
                }

                if matches!(
                    instance.state,
                    crate::world::instance::MatchState::Ended { .. }
                ) {
                    if self.recorder.is_some() {
                        crate::log_info!(
                            "Server",
                            "MatchState::Ended reached; triggering graceful shutdown to finalize replay"
                        );
                    }
                    self.running.store(false, Ordering::Relaxed);
                }

                // 4. Auto-save incrementally only on the periodic schedule (independent of grace checkpoints)
                if autosave_due
                    && let Some(ref recorder) = self.recorder
                    && let Some(ref path) = self.record_path
                    && let Err(e) = recorder.save_to_file(path)
                {
                    self.autosave_failure_count += 1;
                    crate::log_error!(
                        "Replay",
                        "Autosave failed for '{}' at tick {} (entries preserved): {}",
                        path,
                        tick_count,
                        e
                    );
                    self.last_record_error = Some(e);
                }

                // 5. Push updated obstacle chunks to versioned clients when geometry changed
                instance.queue_obstacle_sync_for_outdated_sessions();
                let updated_chunks = instance.drain_pending_obstacle_chunks();
                if !updated_chunks.is_empty() {
                    send_obstacle_chunks(
                        &socket,
                        tick_count,
                        instance.id,
                        updated_chunks,
                        &mut out_buf,
                    );
                }

                // 6. Encode WorldState once per (include_obstacles, baseline_tick) variant and
                // frame/fragment per session with room_id, session_epoch, and ack_movement_sequence_id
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
                                            },
                                        )),
                                    };
                                    out_buf.clear();
                                    if err_pkt.encode(&mut out_buf).is_ok() {
                                        let _ = socket.send_to(&out_buf, target.addr);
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
                                &mut out_buf,
                            );
                            let _ = socket.send_to(&out_buf, target.addr);
                        }
                    }
                }

                tick_count += 1;
                accumulator -= tick_duration;
            }

            // Sleep briefly to yield CPU time without missing sub-ms tick boundaries
            thread::sleep(Duration::from_micros(500));
        }

        // Flush recorded replay file on shutdown
        if let (Some(recorder), Some(path)) = (&mut self.recorder, &self.record_path) {
            if let Some(tick) = completed_tick {
                recorder.record_state_checkpoint(tick, &instance);
            }
            if let Err(e) = recorder.save_to_file(path) {
                crate::log_error!("Replay", "Failed to save replay file '{}': {}", path, e);
                self.last_record_error = Some(e);
            } else {
                self.last_record_error = None;
                crate::log_info!(
                    "Replay",
                    "Saved replay file '{}' ({} frames, {} checkpoints)",
                    path,
                    recorder.frame_count(),
                    recorder.checkpoint_count()
                );
            }
        }

        // Flush recorded CSV telemetry file on shutdown
        if let (Some(csv), Some(path)) = (self.csv_writer.as_mut(), &self.csv_path) {
            if let Err(e) = csv.flush() {
                crate::log_error!("CSV", "Failed to flush CSV file '{}': {}", path, e);
            } else {
                crate::log_info!(
                    "CSV",
                    "Saved live CSV telemetry '{}' ({} rows)",
                    path,
                    csv.rows_written()
                );
            }
        }
    }

    /// Graceful shutdown method to be hooked into OS signals or test harnesses.
    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}
