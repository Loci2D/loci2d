use crate::room::manager::{RoomCreateSpec, RoomManager};
use crate::room::outcome::RoomOutcome;
use std::io::Write;
use std::path::PathBuf;

/// Action requested after executing one operator `stdin` console line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleAction {
    Continue,
    Shutdown,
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

fn parse_create_room_args(tokens: &[&str]) -> Result<RoomCreateSpec, String> {
    let mut spec = RoomCreateSpec::default();
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            "--map" => {
                i += 1;
                let Some(&val) = tokens.get(i) else {
                    return Err("--map requires a value".to_string());
                };
                spec.map_name = val.to_string();
            }
            "--script-path" => {
                i += 1;
                let Some(&val) = tokens.get(i) else {
                    return Err("--script-path requires a value".to_string());
                };
                spec.script_path = Some(val.to_string());
            }
            "--tick-rate" => {
                i += 1;
                let Some(&val) = tokens.get(i) else {
                    return Err("--tick-rate requires an integer Hz value".to_string());
                };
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
                let Some(&val) = tokens.get(i) else {
                    return Err("--seed requires an integer value".to_string());
                };
                spec.seed = val
                    .parse::<u64>()
                    .map_err(|_| "--seed requires a valid unsigned integer".to_string())?;
            }
            "--max-players" => {
                i += 1;
                let Some(&val) = tokens.get(i) else {
                    return Err("--max-players requires an integer value".to_string());
                };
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
                let Some(&val) = tokens.get(i) else {
                    return Err("--access-token requires a non-empty value".to_string());
                };
                spec.access_token = Some(val.to_string());
            }
            "--generate-access-token" => {
                spec.generate_access_token = true;
            }
            "--record" => {
                i += 1;
                let Some(&val) = tokens.get(i) else {
                    return Err("--record requires a file path".to_string());
                };
                spec.record_path = Some(PathBuf::from(val));
            }
            "--no-record" => {
                spec.no_record = true;
            }
            "--default" => {
                spec.set_default = true;
            }
            other => {
                return Err(format!("Unknown create-room option: '{other}'"));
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
                "  create-room [--map <NAME>] [--script-path <FILE>] [--tick-rate <HZ>] [--seed <N>] [--max-players <N>] [--access-token <CODE> | --generate-access-token] [--record <FILE> | --no-record] [--default]"
            );
            let _ = writeln!(out, "  rooms [--history] (alias: list [--history])");
            let _ = writeln!(out, "  metrics [room_id] (alias: stats [room_id])");
            let _ = writeln!(out, "  destroy-room <id>");
            let _ = writeln!(out, "  default-room <id|none>");
            let _ = writeln!(out, "  help");
            let _ = writeln!(out, "  stop | quit | exit | q");
        }
        "create-room" => {
            if manager.config().playtest && !stdout_is_tty {
                let _ = writeln!(
                    out,
                    "[Error] Refusing create-room in --playtest mode: stdout is not a private interactive TTY (invite emission disabled)."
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
                    let capture_label = if !r.recording_enabled {
                        "disabled"
                    } else if r.metrics.capture_failed {
                        "FAILED"
                    } else {
                        "ok"
                    };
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
                        let _ = writeln!(out, "[Error] Invalid room ID: '{raw}'");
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
                    if m.capture_failed { "FAILED" } else { "ok" }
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
                let _ = writeln!(out, "[Error] Invalid room ID: '{raw}'");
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
                let _ = writeln!(out, "[Error] Invalid room ID: '{raw}'");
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
            let _ = writeln!(out, "[Error] Unknown command '{cmd}'. Type 'help' for usage.");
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
        assert!(text.contains("Refusing create-room"));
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
}
