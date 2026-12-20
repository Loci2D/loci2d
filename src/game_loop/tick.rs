use crate::network::InboundClientPacket;
use crate::network::packets::{
    ServerPacket, encode_world_state_server_packet, server_packet,
};
use crate::replay::{CsvTelemetryWriter, ReplayRecorder};
use crate::world::instance::Instance;
use prost::Message;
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
    chunks: Vec<(std::net::SocketAddr, crate::network::packets::ObstacleSyncChunk)>,
    out_buf: &mut Vec<u8>,
) {
    for (target_addr, chunk) in chunks {
        out_buf.clear();
        let packet = ServerPacket {
            sequence_id: tick_count,
            ack_movement_sequence_id: 0,
            payload: Some(server_packet::Payload::ObstacleSync(chunk)),
        };
        if packet.encode(out_buf).is_ok() {
            let _ = socket.send_to(out_buf, target_addr);
        }
    }
}

pub struct GameLoop {
    tick_rate: u32,
    running: Arc<AtomicBool>,
    recorder: Option<ReplayRecorder>,
    record_path: Option<String>,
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
        let mut out_buf = Vec::with_capacity(2048);

        while self.running.load(Ordering::Relaxed) {
            let now = Instant::now();
            let delta = now.duration_since(last_time);
            last_time = now;

            accumulator = (accumulator + delta).min(max_accumulator);

            while accumulator >= tick_duration {
                let mut tick_entries = Vec::new();

                // 1. Drain the intent queue (non-blocking) for this fixed tick
                while let Ok(pkt) = intent_rx.try_recv() {
                    match instance.apply_intent_with_seq(pkt.addr, pkt.sequence_id, pkt.intent) {
                        crate::world::instance::ApplyIntentResult::Ok(Some(entry)) => {
                            if self.recorder.is_some() {
                                tick_entries.push(entry);
                            }
                        }
                        crate::world::instance::ApplyIntentResult::Ok(None) => {}
                        crate::world::instance::ApplyIntentResult::Rejected {
                            reason,
                            replay_entry,
                        } => {
                            if self.recorder.is_some()
                                && let Some(entry) = replay_entry
                            {
                                tick_entries.push(entry);
                            }
                            let response_packet = server_packet::Payload::Response(
                                crate::network::packets::ServerResponse {
                                    sequence_id: pkt.sequence_id,
                                    status: format!("rejected: {}", reason),
                                    session_token: String::new(),
                                    room_id: 0,
                                },
                            );
                            let packet = ServerPacket {
                                sequence_id: pkt.sequence_id,
                                ack_movement_sequence_id: 0,
                                payload: Some(response_packet),
                            };
                            let buf = packet.encode_to_vec();
                            let _ = socket.send_to(&buf, pkt.addr);
                        }
                        crate::world::instance::ApplyIntentResult::FatalError(e) => {
                            crate::log_error!(
                                "Server",
                                "Script error during apply_intent: {}; aborting instance",
                                e
                            );
                            self.running.store(false, Ordering::Relaxed);
                            break;
                        }
                    }
                }

                for (target_addr, response) in instance.drain_pending_responses() {
                    let packet = ServerPacket {
                        sequence_id: response.sequence_id,
                        ack_movement_sequence_id: 0,
                        payload: Some(server_packet::Payload::Response(response)),
                    };
                    let buf = packet.encode_to_vec();
                    let _ = socket.send_to(&buf, target_addr);
                }

                let pending_chunks = instance.drain_pending_obstacle_chunks();
                if !pending_chunks.is_empty() {
                    send_obstacle_chunks(&socket, tick_count, pending_chunks, &mut out_buf);
                }

                if !self.running.load(Ordering::Relaxed) {
                    break;
                }

                // 1.5. Sweep timeouts before simulation & recording so live and replay
                // execute timeout disconnects and tick_running in identical order.
                match instance.sweep_timeouts_for_loop() {
                    Ok(timeout_entries) => {
                        if self.recorder.is_some() {
                            tick_entries.extend(timeout_entries);
                        }
                    }
                    Err(e) => {
                        crate::log_error!(
                            "Server",
                            "Script error during timeout sweep: {}; aborting instance",
                            e
                        );
                        self.running.store(false, Ordering::Relaxed);
                        break;
                    }
                }

                // 2. Record tick inputs if recording is enabled
                if let Some(ref mut recorder) = self.recorder {
                    recorder.record_tick(tick_count, tick_entries);
                }

                // 3. Advance deterministic simulation physics
                if let Err(e) = instance.tick_without_timeouts(tick_count) {
                    crate::log_error!(
                        "Server",
                        "Script error during tick: {}; aborting instance",
                        e
                    );
                    self.running.store(false, Ordering::Relaxed);
                    // Attempt to broadcast disconnect
                    out_buf.clear();
                    let packet = ServerPacket {
                        sequence_id: tick_count,
                        ack_movement_sequence_id: 0,
                        payload: Some(server_packet::Payload::Response(
                            crate::network::packets::ServerResponse {
                                sequence_id: tick_count,
                                status: "Disconnect: Server Error".to_string(),
                                session_token: String::new(),
                                room_id: 0,
                            },
                        )),
                    };
                    if let Ok(()) = packet.encode(&mut out_buf) {
                        for client_addr in instance.get_broadcast_addresses() {
                            let _ = socket.send_to(&out_buf, client_addr);
                        }
                    }
                    break;
                }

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

                // 4. Record state checkpoint if on checkpoint interval and auto-save incrementally
                if let Some(ref mut recorder) = self.recorder
                    && recorder.maybe_record_checkpoint(tick_count, &instance)
                    && let Some(ref path) = self.record_path
                {
                    let _ = recorder.save_to_file(path);
                }

                // 5. Push updated obstacle chunks to versioned clients when geometry changed
                instance.queue_obstacle_sync_for_outdated_sessions();
                let updated_chunks = instance.drain_pending_obstacle_chunks();
                if !updated_chunks.is_empty() {
                    send_obstacle_chunks(&socket, tick_count, updated_chunks, &mut out_buf);
                }

                // 6. Encode WorldState once per variant and frame per-session ack_movement_sequence_id
                let targets = instance.get_broadcast_targets();
                if targets.is_empty() {
                    instance.clear_tick_actions();
                } else {
                    let need_full = targets.iter().any(|t| !t.versioned_obstacles);
                    let need_compact = targets.iter().any(|t| t.versioned_obstacles);
                    let full_ws_bytes = if need_full {
                        let ws = instance.create_snapshot(tick_count);
                        Some(ws.encode_to_vec())
                    } else {
                        None
                    };
                    let compact_ws_bytes = if need_compact {
                        let ws = instance.create_snapshot_without_obstacles(tick_count);
                        Some(ws.encode_to_vec())
                    } else {
                        None
                    };
                    instance.clear_tick_actions();

                    for target in targets {
                        let ws_bytes = if target.versioned_obstacles {
                            compact_ws_bytes.as_deref().expect("compact snapshot encoded")
                        } else {
                            full_ws_bytes.as_deref().expect("full snapshot encoded")
                        };
                        encode_world_state_server_packet(
                            tick_count,
                            ws_bytes,
                            target.ack_movement_sequence_id,
                            &mut out_buf,
                        );
                        let _ = socket.send_to(&out_buf, target.addr);
                    }
                }

                tick_count += 1;
                accumulator -= tick_duration;
            }

            // Sleep briefly to yield CPU time without missing sub-ms tick boundaries
            thread::sleep(Duration::from_micros(500));
        }

        // Flush recorded replay file on shutdown
        if let (Some(recorder), Some(path)) = (&self.recorder, &self.record_path) {
            if let Err(e) = recorder.save_to_file(path) {
                crate::log_error!("Replay", "Failed to save replay file '{}': {}", path, e);
            } else {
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
