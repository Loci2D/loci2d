use loci2d::config::{DEFAULT_REPLAYS_DIR, ServerConfig};
use loci2d::logging::{self, LogLevel};
use loci2d::network::server::run_server;
use loci2d::replay::player::{ReplayError, ReplayPlayer, ReplayScriptSelection};
use loci2d::room::console::{
    ConsolePipeline, DEFAULT_ADMIN_QUEUE_CAPACITY, validate_access_token_value,
    validate_invite_delivery_policy,
};
use loci2d::room::manager::{RoomCreateSpec, RoomError, RoomManager, RoomManagerConfig};
use loci2d::world::instance::Instance;
use loci2d::{log_error, log_info};
use std::io::{BufReader, IsTerminal};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

fn print_help() {
    println!(
        "loci2d - High-Performance Authoritative 2D Game Server & Deterministic Replay Engine\n"
    );
    println!("USAGE:");
    println!("  loci2d [OPTIONS]\n");
    println!("OPTIONS:");
    println!("  --multi-room                 Enable concurrent multi-room server mode (defaults --replays-dir ./replays; --multi-room --max-rooms 1 allows sequential matches)");
    println!("  --no-default-room            Start with zero rooms (requires --multi-room, MULTI_ROOM=1, or --playtest)");
    println!("  --playtest                   Hardened online playtest profile (implies --multi-room --no-default-room, mandatory capture & token, private TTY invites)");
    println!("  --max-rooms <N>              Administrative maximum concurrent rooms (default: 16)");
    println!("  --max-players <N>            Maximum players per room (default: 16)");
    println!("  --room-queue-capacity <N>    Per-room UDP ingress queue, 1..=65536 (ROOM_QUEUE_CAPACITY, default: 1024)");
    println!("  --max-packets-per-tick <N>   Per-tick FIFO ingress drain budget (default: 256)");
    println!("  --replays-dir <DIR>          Directory for automatic per-room captures (multi-room default: ./replays)");
    println!("  --no-record                  Disable automatic capture in --multi-room mode (forbidden in --playtest)");
    println!("  --rate-limit-pps <N>         Provisional per-IP UDP packet rate limit (default: 300)");
    println!("  --rate-limit-burst <N>       Provisional per-IP UDP burst allowance (default: 120)");
    println!("  --tick-rate <HZ>             Authoritative server tick rate in Hz (default: 30, must be >= 1)");
    println!("  --record <FILE>              Enable live match recording to a .loci file");
    println!("  --record-csv <FILE>          Capture per-tick/per-entity CSV telemetry during live match");
    println!("  --replay <FILE>              Load and execute a .loci replay file");
    println!("  --verify                     Run headless deterministic replay verification");
    println!("  --expect-final-tick <N>      Require terminal checkpoint coverage at zero-based tick N (requires --replay and --verify)");
    println!("  --export-csv <FILE>          Export per-tick/per-entity CSV telemetry from a --replay file");
    println!("  --checkpoint-interval <N>    Checkpoint frequency in ticks (default: 60)");
    println!("  --seed <N>                   Random PRNG seed for match instance (default: 42)");
    println!("  --map <NAME>                 Map arena identifier (default: default_arena)");
    println!("  --speed <FLOAT>              Replay playback speed multiplier (default: 1.0)");
    println!(
        "  --broadcast <ADDR>           Spectator UDP broadcast destination (e.g. 127.0.0.1:4000)"
    );
    println!(
        "  --scripts-dir <DIR>          Base directory containing map scripts (default: scripts)"
    );
    println!(
        "  --script-path <FILE>         Explicit path to authoritative Lua script (overrides --scripts-dir and --map)"
    );
    println!(
        "  --embedded-only              Use only the script embedded in the --replay file (ignores SCRIPT_PATH/SCRIPTS_DIR)"
    );
    println!(
        "  --access-token <CODE>        Require a pre-provisioned room access token (prefer env/prompt over shell history)"
    );
    println!(
        "  --generate-access-token      Generate an invite after admission and display it once after publication on a private interactive TTY"
    );
    println!(
        "  --log-level <LEVEL>          Set log verbosity: off, error, warn, info, debug, trace (or LOCI_LOG env)"
    );
    println!("  --verbose, -v                Shortcut for --log-level debug");
    println!("  --quiet, -q                  Shortcut for --log-level warn");
    println!("  --log-file <PATH>            Write structured logs and RoomOutcome audits (always persisted regardless of log level; write/flush error exits 1)");
    println!("  --help, -h                   Show this help message");
    println!();
    println!("Note: surrounding whitespace is ignored when checking whether a value matches a reserved option.");
    println!("Accepted paths retain original spaces (use e.g. --record ./--no-record for option-like filenames).");
}

#[derive(PartialEq, Eq)]
enum AccessPolicy {
    Open,
    Explicit(String),
    Generate,
}

fn resolve_access_token(explicit: Option<String>, generate: bool) -> Result<AccessPolicy, String> {
    if explicit.is_some() && generate {
        return Err("Cannot specify both --access-token and --generate-access-token".to_string());
    }
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--access-token cannot be empty or whitespace-only".to_string());
        }
        return Ok(AccessPolicy::Explicit(trimmed.to_string()));
    }
    if generate {
        return Ok(AccessPolicy::Generate);
    }
    Ok(AccessPolicy::Open)
}

fn next_arg<'a>(args: &'a [String], index: usize, flag: &str) -> &'a str {
    match loci2d::room::console::extract_option_value(
        args.get(index + 1).map(String::as_str),
        flag,
        loci2d::room::console::CLI_RESERVED_OPTIONS,
    ) {
        Ok(val) => val,
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(1);
        }
    }
}

fn parse_positive_usize(raw: &str, flag: &str) -> usize {
    match raw.parse::<usize>() {
        Ok(v) if v >= 1 => v,
        _ => {
            eprintln!("Error: {flag} requires a positive integer (>= 1)");
            process::exit(1);
        }
    }
}

fn parse_positive_u32(raw: &str, flag: &str) -> u32 {
    match raw.parse::<u32>() {
        Ok(v) if v >= 1 => v,
        _ => {
            eprintln!("Error: {flag} requires a positive integer (>= 1)");
            process::exit(1);
        }
    }
}

fn parse_expected_final_tick(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            "--expect-final-tick requires a non-negative decimal integer".to_string(),
        );
    }
    raw.parse::<u64>()
        .map_err(|_| "--expect-final-tick value overflows u64".to_string())
}

fn validate_expect_final_tick_args(
    expect_final_tick: Option<u64>,
    has_replay: bool,
    verify_mode: bool,
) -> Result<(), String> {
    if expect_final_tick.is_some() && (!has_replay || !verify_mode) {
        return Err("--expect-final-tick requires both --replay <FILE> and --verify".to_string());
    }
    Ok(())
}

fn validate_replay_script_args(
    has_replay: bool,
    embedded_only: bool,
    has_scripts_dir_flag: bool,
    has_script_path_flag: bool,
) -> Result<(), String> {
    if !embedded_only {
        return Ok(());
    }
    if !has_replay {
        return Err(
            "--embedded-only requires a replay file specified via --replay <FILE>".to_string(),
        );
    }
    if has_script_path_flag && has_scripts_dir_flag {
        return Err(
            "--embedded-only cannot be combined with --script-path or --scripts-dir".to_string(),
        );
    }
    if has_script_path_flag {
        return Err("--embedded-only cannot be combined with --script-path".to_string());
    }
    if has_scripts_dir_flag {
        return Err("--embedded-only cannot be combined with --scripts-dir".to_string());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_startup_cli(
    cfg: &ServerConfig,
    no_default_room: bool,
    playtest: bool,
    no_record: bool,
    record_file: Option<&str>,
    record_csv_file: Option<&str>,
    access_token_opt: Option<&str>,
    generate_access_token: bool,
) -> Result<(), String> {
    cfg.validate_live()?;

    if record_file.is_some() && no_record {
        return Err("Cannot specify both --record and --no-record".to_string());
    }
    if playtest && no_record {
        return Err("--no-record is forbidden in --playtest mode".to_string());
    }
    // R-04 Option A: --no-default-room requires effective multi-room mode (before bind/dir/spawn).
    if no_default_room && !cfg.multi_room {
        return Err(
            "--no-default-room requires --multi-room (or MULTI_ROOM=1 / --playtest)".to_string(),
        );
    }

    if no_default_room || playtest {
        let mode_label = if playtest {
            "--playtest"
        } else {
            "--no-default-room"
        };
        if record_file.is_some() {
            return Err(format!(
                "{mode_label} cannot be combined with initial-room flag --record"
            ));
        }
        if record_csv_file.is_some() {
            return Err(format!(
                "{mode_label} cannot be combined with initial-room flag --record-csv"
            ));
        }
        if access_token_opt.is_some() {
            return Err(format!(
                "{mode_label} cannot be combined with initial-room flag --access-token"
            ));
        }
        if generate_access_token {
            return Err(format!(
                "{mode_label} cannot be combined with initial-room flag --generate-access-token"
            ));
        }
    }

    if let Some(path) = record_file
        && Path::new(path).exists()
    {
        return Err(format!(
            "Replay path '{path}' already exists; refusing to overwrite prior match"
        ));
    }

    Ok(())
}

fn build_replay_instance(
    player: &ReplayPlayer,
    custom_scripts_dir: &Option<String>,
    custom_script_path: &Option<String>,
    embedded_only: bool,
) -> Result<Instance, ReplayError> {
    if embedded_only {
        return player.prepare_instance(ReplayScriptSelection::Embedded, true);
    }

    let mut cfg = ServerConfig::from_env();
    if let Some(dir) = custom_scripts_dir {
        cfg.scripts_dir = dir.clone();
    }
    if let Some(path) = custom_script_path {
        cfg.script_path = Some(path.clone());
    }

    let selection = if let Some(ref explicit) = cfg.script_path {
        ReplayScriptSelection::ExplicitPath(Path::new(explicit))
    } else {
        ReplayScriptSelection::LocalDirOrEmbedded(Path::new(&cfg.scripts_dir))
    };

    player.prepare_instance(selection, true)
}

fn spawn_spectator_console_listener(running: Arc<AtomicBool>) {
    thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        while running.load(Ordering::Relaxed) {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("quit")
                        || trimmed.eq_ignore_ascii_case("stop")
                        || trimmed.eq_ignore_ascii_case("exit")
                        || trimmed.eq_ignore_ascii_case("q")
                    {
                        log_info!(
                            "Server",
                            "Shutdown command received ('{}'); stopping gracefully...",
                            trimmed
                        );
                        running.store(false, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    });
}

fn install_sigint_handler_with<F, H>(installer: F, on_sigint: H) -> Result<(), String>
where
    F: FnOnce(Box<dyn Fn() + Send + Sync + 'static>) -> Result<(), String>,
    H: Fn() + Send + Sync + 'static,
{
    installer(Box::new(on_sigint))
}

fn start_operator_console(
    manager: &Arc<RoomManager>,
    shutdown_flag: &Arc<AtomicBool>,
) -> (ConsolePipeline, Result<(), String>) {
    let console = ConsolePipeline::spawn(
        Arc::clone(manager),
        Arc::clone(shutdown_flag),
        BufReader::new(std::io::stdin()),
        std::io::stdout(),
        || std::io::stdout().is_terminal(),
        DEFAULT_ADMIN_QUEUE_CAPACITY,
    );

    let flag = Arc::clone(shutdown_flag);
    let manager = Arc::clone(manager);
    let queue = console.queue();
    let handler = install_sigint_handler_with(
        |handler| ctrlc::set_handler(handler).map_err(|err| err.to_string()),
        move || loci2d::room::console::trigger_immediate_shutdown(&flag, &queue, &manager),
    );
    (console, handler)
}

fn main() {
    logging::init_from_env();

    let args: Vec<String> = std::env::args().collect();

    let mut multi_room_flag = false;
    let mut no_default_room_flag = false;
    let mut playtest_flag = false;
    let mut no_record_flag = false;
    let mut max_rooms_override: Option<usize> = None;
    let mut max_players_override: Option<usize> = None;
    let mut room_queue_capacity_override: Option<usize> = None;
    let mut max_packets_per_tick_override: Option<usize> = None;
    let mut replays_dir_override: Option<String> = None;
    let mut rate_limit_pps_override: Option<u32> = None;
    let mut rate_limit_burst_override: Option<u32> = None;
    let mut tick_rate_override: Option<u32> = None;

    let mut record_file: Option<String> = None;
    let mut record_csv_file: Option<String> = None;
    let mut replay_file: Option<String> = None;
    let mut verify_mode = false;
    let mut expect_final_tick: Option<u64> = None;
    let mut export_csv_file: Option<String> = None;
    let mut checkpoint_interval: u64 = 60;
    let mut seed: u64 = 42;
    let mut map_name = "default_arena".to_string();
    let mut replay_speed = 1.0f32;
    let mut broadcast_addr: Option<String> = None;
    let mut custom_scripts_dir: Option<String> = None;
    let mut custom_script_path: Option<String> = None;
    let mut embedded_only = false;
    let mut access_token_opt: Option<String> = None;
    let mut generate_access_token = false;
    let mut log_file_path: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--multi-room" => {
                multi_room_flag = true;
                i += 1;
            }
            "--no-default-room" => {
                no_default_room_flag = true;
                i += 1;
            }
            "--playtest" => {
                playtest_flag = true;
                i += 1;
            }
            "--no-record" => {
                no_record_flag = true;
                i += 1;
            }
            "--max-rooms" => {
                max_rooms_override = Some(parse_positive_usize(
                    next_arg(&args, i, "--max-rooms"),
                    "--max-rooms",
                ));
                i += 2;
            }
            "--max-players" => {
                max_players_override = Some(parse_positive_usize(
                    next_arg(&args, i, "--max-players"),
                    "--max-players",
                ));
                i += 2;
            }
            "--room-queue-capacity" => {
                room_queue_capacity_override = Some(parse_positive_usize(
                    next_arg(&args, i, "--room-queue-capacity"),
                    "--room-queue-capacity",
                ));
                i += 2;
            }
            "--max-packets-per-tick" => {
                max_packets_per_tick_override = Some(parse_positive_usize(
                    next_arg(&args, i, "--max-packets-per-tick"),
                    "--max-packets-per-tick",
                ));
                i += 2;
            }
            "--replays-dir" => {
                replays_dir_override = Some(next_arg(&args, i, "--replays-dir").to_string());
                i += 2;
            }
            "--rate-limit-pps" => {
                rate_limit_pps_override = Some(parse_positive_u32(
                    next_arg(&args, i, "--rate-limit-pps"),
                    "--rate-limit-pps",
                ));
                i += 2;
            }
            "--rate-limit-burst" => {
                rate_limit_burst_override = Some(parse_positive_u32(
                    next_arg(&args, i, "--rate-limit-burst"),
                    "--rate-limit-burst",
                ));
                i += 2;
            }
            "--tick-rate" => {
                tick_rate_override = Some(parse_positive_u32(
                    next_arg(&args, i, "--tick-rate"),
                    "--tick-rate",
                ));
                i += 2;
            }
            "--record" => {
                record_file = Some(next_arg(&args, i, "--record").to_string());
                i += 2;
            }
            "--record-csv" => {
                record_csv_file = Some(next_arg(&args, i, "--record-csv").to_string());
                i += 2;
            }
            "--replay" => {
                replay_file = Some(next_arg(&args, i, "--replay").to_string());
                i += 2;
            }
            "--verify" => {
                verify_mode = true;
                i += 1;
            }
            "--expect-final-tick" => {
                if expect_final_tick.is_some() {
                    eprintln!("Error: --expect-final-tick may only be specified once");
                    process::exit(1);
                }
                let raw = next_arg(&args, i, "--expect-final-tick");
                match parse_expected_final_tick(raw) {
                    Ok(v) => expect_final_tick = Some(v),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        process::exit(1);
                    }
                }
                i += 2;
            }
            "--export-csv" => {
                export_csv_file = Some(next_arg(&args, i, "--export-csv").to_string());
                i += 2;
            }
            "--checkpoint-interval" => {
                let raw = next_arg(&args, i, "--checkpoint-interval");
                checkpoint_interval = raw.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!(
                        "Error: --checkpoint-interval requires a valid integer value (e.g. 60)"
                    );
                    process::exit(1);
                });
                i += 2;
            }
            "--seed" => {
                let raw = next_arg(&args, i, "--seed");
                seed = raw.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("Error: --seed requires a valid integer value (e.g. 42)");
                    process::exit(1);
                });
                i += 2;
            }
            "--map" => {
                map_name = next_arg(&args, i, "--map").to_string();
                i += 2;
            }
            "--speed" => {
                let raw = next_arg(&args, i, "--speed");
                replay_speed = raw.parse::<f32>().unwrap_or_else(|_| {
                    eprintln!("Error: --speed requires a valid float value (e.g. 1.0, 2.0)");
                    process::exit(1);
                });
                i += 2;
            }
            "--broadcast" => {
                broadcast_addr = Some(next_arg(&args, i, "--broadcast").to_string());
                i += 2;
            }
            "--scripts-dir" => {
                custom_scripts_dir = Some(next_arg(&args, i, "--scripts-dir").to_string());
                i += 2;
            }
            "--script-path" => {
                custom_script_path = Some(next_arg(&args, i, "--script-path").to_string());
                i += 2;
            }
            "--embedded-only" => {
                embedded_only = true;
                i += 1;
            }
            "--access-token" => {
                let raw = args.get(i + 1).map(String::as_str);
                match validate_access_token_value(raw) {
                    Ok(val) => access_token_opt = Some(val),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        process::exit(1);
                    }
                }
                i += 2;
            }
            "--generate-access-token" => {
                generate_access_token = true;
                i += 1;
            }
            "--log-level" => {
                let raw = next_arg(&args, i, "--log-level");
                match LogLevel::parse(raw) {
                    Ok(lvl) => logging::set_level(lvl),
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                }
                i += 2;
            }
            "--verbose" | "-v" => {
                logging::set_level(LogLevel::Debug);
                i += 1;
            }
            "--quiet" | "-q" => {
                logging::set_level(LogLevel::Warn);
                i += 1;
            }
            "--log-file" => {
                log_file_path = Some(next_arg(&args, i, "--log-file").to_string());
                i += 2;
            }
            "--help" | "-h" => {
                print_help();
                return;
            }
            arg if arg.trim().starts_with("--access-token=") => {
                eprintln!(
                    "Error: Unsupported syntax for --access-token: use '--access-token <CODE>'"
                );
                process::exit(1);
            }
            _ => {
                eprintln!(
                    "Unknown argument at position {i}. Use --help for usage."
                );
                process::exit(1);
            }
        }
    }

    if let Err(e) = validate_replay_script_args(
        replay_file.is_some(),
        embedded_only,
        custom_scripts_dir.is_some(),
        custom_script_path.is_some(),
    ) {
        eprintln!("Error: {}", e);
        logging::flush();
        process::exit(1);
    }

    let resolved_access_token =
        match resolve_access_token(access_token_opt.clone(), generate_access_token) {
            Ok(val) => val,
            Err(e) => {
                eprintln!("Error: {}", e);
                process::exit(1);
            }
        };

    // 1. Validation for --verify / --expect-final-tick / --export-csv (before opening --log-file).
    if let Err(e) = validate_expect_final_tick_args(
        expect_final_tick,
        replay_file.is_some(),
        verify_mode,
    ) {
        eprintln!("Error: {e}");
        process::exit(1);
    }
    if verify_mode && replay_file.is_none() {
        eprintln!("Error: --verify requires a replay file specified via --replay <FILE>");
        process::exit(1);
    }
    if export_csv_file.is_some() && replay_file.is_none() {
        eprintln!("Error: --export-csv requires a replay file specified via --replay <FILE>");
        process::exit(1);
    }

    // For offline replay modes, open log file now that offline args are validated.
    let is_offline_mode = replay_file.is_some() || verify_mode || export_csv_file.is_some();
    if is_offline_mode
        && let Some(ref path) = log_file_path
        && let Err(e) = logging::set_log_file(path)
    {
        eprintln!("Error: Failed to open log file '{}': {}", path, e);
        process::exit(1);
    }

    // 2. Replay Modes (Headless Verification / CSV Export vs Live Spectator Broadcast)
    if let Some(ref path) = replay_file {
        if verify_mode || export_csv_file.is_some() {
            log_info!("Replay", "Loading replay file '{}'...", path);
            let mut player = match ReplayPlayer::load_from_file(path) {
                Ok(p) => p,
                Err(e) => {
                    log_error!("Replay", "Failed to load replay file: {}", e);
                    logging::flush();
                    process::exit(1);
                }
            };

            let header = player.header();
            log_info!(
                "Replay",
                "Header: magic={} version={} tick_rate={}Hz seed={} map='{}'",
                header.magic,
                header.version,
                header.tick_rate,
                header.random_seed,
                header.map_name
            );
            log_info!(
                "Replay",
                "Loaded {} frames and {} checkpoints",
                player.frames().len(),
                player.checkpoints().len()
            );

            if verify_mode {
                if let Err(e) = player.ensure_verifiable() {
                    log_error!("Verify", "❌ {}", e);
                    logging::flush();
                    process::exit(1);
                }
                if let Some(expected_tick) = expect_final_tick
                    && let Err(e) = player.validate_terminal_coverage(expected_tick)
                {
                    log_error!("Verify", "❌ {}", e);
                    logging::flush();
                    process::exit(1);
                }
                let mut instance = match build_replay_instance(
                    &player,
                    &custom_scripts_dir,
                    &custom_script_path,
                    embedded_only,
                ) {
                    Ok(inst) => inst,
                    Err(e) => {
                        log_error!("Verify", "{}", e);
                        logging::flush();
                        process::exit(1);
                    }
                };
                match player.verify_determinism_with_instance(&mut instance) {
                    Ok(report) => {
                        if let Some(expected_tick) = expect_final_tick {
                            log_info!(
                                "Verify",
                                "✅ {} (terminal coverage verified at tick {})",
                                report,
                                expected_tick
                            );
                        } else {
                            log_info!("Verify", "✅ {}", report);
                        }
                    }
                    Err(err) => {
                        log_error!("Verify", "❌ {}", err);
                        logging::flush();
                        process::exit(1);
                    }
                }
            }

            if let Some(ref csv_path) = export_csv_file {
                let mut instance = match build_replay_instance(
                    &player,
                    &custom_scripts_dir,
                    &custom_script_path,
                    embedded_only,
                ) {
                    Ok(inst) => inst,
                    Err(e) => {
                        log_error!("CSV", "{}", e);
                        logging::flush();
                        process::exit(1);
                    }
                };
                match player.export_csv_with_instance(&mut instance, csv_path) {
                    Ok(report) => {
                        log_info!("CSV", "✅ {}", report);
                    }
                    Err(e) => {
                        log_error!("CSV", "Failed to export CSV '{}': {}", csv_path, e);
                        logging::flush();
                        process::exit(1);
                    }
                }
            }

            logging::flush();
            process::exit(0);
        } else {
            // 2.2 Live Spectator Replay Broadcast Mode
            let cfg = ServerConfig::from_env();
            let bind_target = if let Some(ref addr) = broadcast_addr {
                addr.clone()
            } else {
                log_info!(
                    "Spectator",
                    "No --broadcast specified, using server default: {}",
                    cfg.bind_addr
                );
                cfg.bind_addr
            };

            log_info!(
                "Spectator",
                "Starting Replay Broadcast Server for '{}' at {} ({:.1}x speed)",
                path,
                bind_target,
                replay_speed
            );

            let mut player = match ReplayPlayer::load_from_file(path) {
                Ok(p) => p,
                Err(e) => {
                    log_error!("Spectator", "Failed to load replay file: {}", e);
                    logging::flush();
                    process::exit(1);
                }
            };

            let mut instance = match build_replay_instance(
                &player,
                &custom_scripts_dir,
                &custom_script_path,
                embedded_only,
            ) {
                Ok(inst) => inst,
                Err(e) => {
                    log_error!("Spectator", "{}", e);
                    logging::flush();
                    process::exit(1);
                }
            };

            let socket = match UdpSocket::bind(&bind_target) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    log_error!(
                        "Spectator",
                        "Failed to bind UDP socket to '{}': {}",
                        bind_target,
                        e
                    );
                    logging::flush();
                    process::exit(1);
                }
            };

            let (intent_tx, intent_rx) = mpsc::channel();
            let net_socket = Arc::clone(&socket);
            thread::spawn(move || {
                run_server(net_socket, intent_tx);
            });

            let running = Arc::new(AtomicBool::new(true));

            let r_ctrlc = Arc::clone(&running);
            let _ = ctrlc::set_handler(move || {
                log_info!(
                    "Spectator",
                    "Shutdown signal received (Ctrl+C); stopping broadcast..."
                );
                r_ctrlc.store(false, Ordering::Relaxed);
            });
            spawn_spectator_console_listener(Arc::clone(&running));

            log_info!(
                "Spectator",
                "Type 'stop' or 'quit' (or press Ctrl+C) to shut down the spectator server"
            );
            if let Err(e) = player.broadcast_live_with_instance(
                &mut instance,
                socket,
                intent_rx,
                replay_speed,
                cfg.max_spectators,
                running,
            ) {
                log_error!("Spectator", "Replay broadcast failed: {}", e);
                logging::flush();
                process::exit(1);
            }
            log_info!("Spectator", "Replay broadcast completed");
            logging::flush();
            process::exit(0);
        }
    }

    // 3. Authoritative Server Mode via RoomManager (single-room default, --multi-room, --playtest)
    let mut cfg = ServerConfig::from_env();
    if let Some(dir) = custom_scripts_dir {
        cfg.scripts_dir = dir;
    }
    if let Some(path) = custom_script_path {
        cfg.script_path = Some(path);
    }
    if let Some(v) = max_rooms_override {
        cfg.max_rooms = v;
    }
    if let Some(v) = max_players_override {
        cfg.max_players_per_room = v;
    }
    if let Some(v) = room_queue_capacity_override {
        cfg.room_queue_capacity = v;
    }
    if let Some(v) = max_packets_per_tick_override {
        cfg.max_packets_per_tick = v;
    }
    if let Some(dir) = replays_dir_override {
        cfg.replays_dir = Some(dir);
    }
    if let Some(v) = rate_limit_pps_override {
        cfg.rate_limit_pps = v;
    }
    if let Some(v) = rate_limit_burst_override {
        cfg.rate_limit_burst = v;
    }
    if let Some(v) = tick_rate_override {
        cfg.tick_rate = v;
    }
    if multi_room_flag {
        cfg.multi_room = true;
    }
    if playtest_flag {
        cfg.playtest_mode = true;
    }
    cfg.normalize_modes();
    let no_default_room = no_default_room_flag || cfg.playtest_mode;

    if let Err(e) = validate_startup_cli(
        &cfg,
        no_default_room,
        cfg.playtest_mode,
        no_record_flag,
        record_file.as_deref(),
        record_csv_file.as_deref(),
        access_token_opt.as_deref(),
        generate_access_token,
    ) {
        eprintln!("Error: {e}");
        logging::flush();
        process::exit(1);
    }

    // R-03 Option B: Validate private TTY invite delivery policy BEFORE socket bind,
    // capture directory creation, or worker spawn.
    // Note: `--playtest` starts with 0 rooms and emits no invite on startup; its TTY refusal
    // applies at interactive `create-room` time (per R-03 "Escopo preservado").
    if let Err(e) = validate_invite_delivery_policy(
        false,
        generate_access_token,
        std::io::stdout().is_terminal(),
    ) {
        eprintln!("Error: {e}");
        process::exit(1);
    }

    // R3-02: Open --log-file ONLY AFTER all live startup validations pass.
    if let Some(ref path) = log_file_path
        && let Err(e) = logging::set_log_file(path)
    {
        eprintln!("Error: Failed to open log file '{}': {}", path, e);
        process::exit(1);
    }

    let replays_dir = if no_record_flag {
        None
    } else if cfg.multi_room || cfg.playtest_mode {
        let dir = cfg
            .replays_dir
            .clone()
            .unwrap_or_else(|| DEFAULT_REPLAYS_DIR.to_string());
        let p = PathBuf::from(&dir);
        if let Err(e) = std::fs::create_dir_all(&p) {
            log_error!(
                "Capture",
                "Failed to prepare replays directory '{}': {}",
                dir,
                e
            );
            logging::flush();
            process::exit(1);
        }
        Some(p)
    } else {
        cfg.replays_dir.as_ref().map(PathBuf::from)
    };

    log_info!(
        "Config",
        "bind_addr={} tick_rate={} Hz client_timeout={}s grace_period={}s multi_room={} playtest={} max_rooms={} max_players={} queue_cap={} drain_budget={} scripts_dir='{}' log_level={}",
        cfg.bind_addr,
        cfg.tick_rate,
        cfg.client_timeout_secs,
        cfg.grace_period_secs,
        cfg.multi_room,
        cfg.playtest_mode,
        cfg.max_rooms,
        cfg.max_players_per_room,
        cfg.room_queue_capacity,
        cfg.max_packets_per_tick,
        cfg.scripts_dir,
        logging::level().as_str().trim()
    );

    let socket = match UdpSocket::bind(&cfg.bind_addr) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            log_error!(
                "Server",
                "Failed to bind UDP socket to '{}': {}",
                cfg.bind_addr,
                e
            );
            logging::flush();
            process::exit(1);
        }
    };
    log_info!("Server", "Bound to {}", socket.local_addr().unwrap());

    let rm_cfg = RoomManagerConfig {
        max_rooms: cfg.max_rooms,
        default_max_players: cfg.max_players_per_room,
        room_queue_capacity: cfg.room_queue_capacity,
        max_packets_per_tick: cfg.max_packets_per_tick,
        default_tick_rate: cfg.tick_rate,
        client_timeout_secs: cfg.client_timeout_secs,
        grace_period_secs: cfg.grace_period_secs,
        checkpoint_interval,
        replays_dir,
        multi_room: cfg.multi_room,
        playtest: cfg.playtest_mode,
        scripts_dir: cfg.scripts_dir.clone(),
        script_path: cfg.script_path.clone(),
        rate_limit_pps: cfg.rate_limit_pps,
        rate_limit_burst: cfg.rate_limit_burst,
        max_tracked_ips: cfg.max_tracked_ips,
    };

    let manager = match RoomManager::start(socket, rm_cfg) {
        Ok(m) => Arc::new(m),
        Err(e) => {
            log_error!("Server", "Failed to start RoomManager: {}", e);
            logging::flush();
            process::exit(1);
        }
    };

    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let (console, handler) = start_operator_console(&manager, &shutdown_flag);
    if let Err(e) = handler {
        eprintln!("Error: Failed to install SIGINT handler: {e}");
        log_error!("Server", "Failed to install SIGINT handler: {}", e);
        console.finish_executor();
        manager.finish_shutdown();
        logging::flush();
        process::exit(1);
    }

    let mut startup_failed = false;
    let initial_room = if no_default_room {
        log_info!(
            "Server",
            "Started with 0 rooms (default_room_id=none). Use 'create-room' on stdin."
        );
        None
    } else {
        let generate_access_token = resolved_access_token == AccessPolicy::Generate;
        let initial_token_str = match resolved_access_token {
            AccessPolicy::Explicit(token) => Some(token),
            AccessPolicy::Open | AccessPolicy::Generate => None,
        };
        let spec = RoomCreateSpec {
            explicit_room_id: Some(1),
            map_name: map_name.clone(),
            script_path: None,
            tick_rate: Some(cfg.tick_rate),
            seed,
            max_players: Some(cfg.max_players_per_room),
            access_token: initial_token_str,
            generate_access_token,
            record_path: record_file.map(PathBuf::from),
            no_record: no_record_flag || (cfg.multi_room && no_record_flag),
            csv_path: record_csv_file.map(PathBuf::from),
            set_default: true,
            test_hooks: None,
        };
        match manager.create_room(spec) {
            Ok(created) => {
                if let Some(ref p) = created.replay_path {
                    log_info!(
                        "Replay",
                        "Live match recording enabled -> '{}' (checkpoint interval: {} ticks)",
                        p,
                        checkpoint_interval
                    );
                }
                if let Some(ref p) = created.csv_path {
                    log_info!("CSV", "Live CSV telemetry enabled -> '{}'", p);
                }
                if let Some(ref token) = created.generated_invite_token {
                    println!(
                        "[Auth] Generated room {} access token (private TTY only, never logged): {}",
                        created.room_id, token
                    );
                    log_info!(
                        "Auth",
                        "Room {} protected by generated server-side access token",
                        created.room_id
                    );
                } else if created.has_access_token {
                    log_info!(
                        "Auth",
                        "Room {} protected by server-side access token",
                        created.room_id
                    );
                }
                Some((created.room_id, created.match_seq))
            }
            Err(RoomError::Cancelled | RoomError::ShuttingDown)
                if shutdown_flag.load(Ordering::Acquire) =>
            {
                log_info!(
                    "Server",
                    "Initial room creation cancelled by shutdown request; finishing cleanly..."
                );
                None
            }
            Err(e) => {
                log_error!("Server", "Failed to create initial room: {}", e);
                startup_failed = true;
                None
            }
        }
    };

    if !startup_failed && !shutdown_flag.load(Ordering::Acquire) {
        console.mark_ready();
        log_info!(
            "Server",
            "Server running; type 'help' or 'stop'/'quit' (or press Ctrl+C) to shut down cleanly"
        );

        if cfg.multi_room {
            manager.wait_until_shutdown(&shutdown_flag);
        } else if let Some((room_id, match_seq)) = initial_room {
            manager.wait_until_shutdown_or_room_finished(room_id, match_seq, &shutdown_flag);
        } else {
            manager.wait_until_shutdown(&shutdown_flag);
        }
    }

    process::exit(finish_operator_server(&manager, &console, startup_failed));
}

fn finish_operator_server(
    manager: &RoomManager,
    console: &ConsolePipeline,
    startup_failed: bool,
) -> i32 {
    console.close();
    manager.finish_shutdown();
    console.finish_executor();

    let has_capture_or_fatal = manager.has_capture_or_fatal_error();
    let has_audit_error = manager.has_audit_error();
    let reaper_failed = manager.is_reaper_failed();
    let has_error = startup_failed || manager.should_exit_nonzero();
    let exit_code = if has_error { 1 } else { 0 };
    if has_error {
        log_error!(
            "Server",
            "Shutdown complete with error(s) (startup_failed={}, capture_or_fatal={}, audit_error={}, reaper_failed={}). Exit code: 1",
            startup_failed,
            has_capture_or_fatal,
            has_audit_error,
            reaper_failed
        );
    } else {
        log_info!("Server", "Shutdown complete (0 errors). Exit code: 0");
    }
    logging::flush();
    exit_code
}

#[cfg(test)]
mod tests {
    use super::{
        AccessPolicy, parse_expected_final_tick, resolve_access_token,
        validate_expect_final_tick_args, validate_replay_script_args, validate_startup_cli,
    };
    use loci2d::config::ServerConfig;

    #[test]
    fn test_p23_resolve_access_token_validation_and_conflicts() {
        assert!(matches!(
            resolve_access_token(None, false),
            Ok(AccessPolicy::Open)
        ));
        assert!(resolve_access_token(Some(String::new()), false).is_err());
        assert!(resolve_access_token(Some("   \t ".to_string()), false).is_err());
        assert!(matches!(
            resolve_access_token(Some("  invite_42 ".to_string()), false),
            Ok(AccessPolicy::Explicit(token)) if token == "invite_42"
        ));
        assert!(matches!(
            resolve_access_token(None, true),
            Ok(AccessPolicy::Generate)
        ));
        assert!(resolve_access_token(Some("invite_42".to_string()), true).is_err());
    }

    #[test]
    fn test_r01_validate_replay_script_args() {
        assert!(validate_replay_script_args(false, false, false, false).is_ok());
        assert!(validate_replay_script_args(true, true, false, false).is_ok());
        assert!(validate_replay_script_args(false, true, false, false).is_err());
        assert!(validate_replay_script_args(true, true, true, false).is_err());
        assert!(validate_replay_script_args(true, true, false, true).is_err());
        assert!(validate_replay_script_args(true, true, true, true).is_err());
    }

    #[test]
    fn test_startup_cli_rejects_ambiguous_combinations_and_existing_record() {
        let cfg = ServerConfig::default();
        assert!(validate_startup_cli(&cfg, false, false, false, None, None, None, false).is_ok());
        // R-04: isolated --no-default-room rejected when multi_room is false.
        assert!(validate_startup_cli(&cfg, true, false, false, None, None, None, false).is_err());
        assert!(
            validate_startup_cli(&cfg, true, false, false, Some("a.loci"), None, None, false)
                .is_err()
        );
        let multi_cfg = ServerConfig {
            multi_room: true,
            ..Default::default()
        };
        assert!(
            validate_startup_cli(&multi_cfg, true, false, false, None, None, None, false).is_ok()
        );
        assert!(
            validate_startup_cli(&multi_cfg, true, false, false, Some("a.loci"), None, None, false)
                .is_err()
        );
        assert!(
            validate_startup_cli(&cfg, false, true, false, None, Some("a.csv"), None, false)
                .is_err()
        );
        assert!(
            validate_startup_cli(&cfg, false, true, false, None, None, Some("tok"), false).is_err()
        );
        assert!(validate_startup_cli(&cfg, false, true, false, None, None, None, true).is_err());
        assert!(validate_startup_cli(&cfg, false, true, true, None, None, None, false).is_err());
        assert!(
            validate_startup_cli(&cfg, false, false, true, Some("a.loci"), None, None, false)
                .is_err()
        );

        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("exists.loci");
        std::fs::write(&existing, b"keep").unwrap();
        assert!(
            validate_startup_cli(
                &cfg,
                false,
                false,
                false,
                Some(existing.to_str().unwrap()),
                None,
                None,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn test_r406_expect_final_tick_cli_parsing_and_guards() {
        assert_eq!(parse_expected_final_tick("0").unwrap(), 0);
        assert_eq!(parse_expected_final_tick("5400").unwrap(), 5400);
        assert!(parse_expected_final_tick("").is_err());
        assert!(parse_expected_final_tick("-1").is_err());
        assert!(parse_expected_final_tick("+1").is_err());
        assert!(parse_expected_final_tick("12a").is_err());
        assert!(parse_expected_final_tick("99999999999999999999999999999").is_err());

        assert!(validate_expect_final_tick_args(None, false, false).is_ok());
        assert!(validate_expect_final_tick_args(Some(2), true, true).is_ok());
        assert!(validate_expect_final_tick_args(Some(2), false, true).is_err());
        assert!(validate_expect_final_tick_args(Some(2), true, false).is_err());
        assert!(validate_expect_final_tick_args(Some(2), false, false).is_err());
    }

    #[test]
    fn test_r02_install_sigint_handler_failure_propagates() {
        let res = super::install_sigint_handler_with(
            |_handler| Err("simulated handler registration failure".to_string()),
            || {},
        );
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("simulated"));

        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_c = std::sync::Arc::clone(&called);
        let ok = super::install_sigint_handler_with(
            |handler| {
                handler();
                Ok(())
            },
            move || called_c.store(true, std::sync::atomic::Ordering::Release),
        );
        assert!(ok.is_ok());
        assert!(called.load(std::sync::atomic::Ordering::Acquire));
    }
}

#[cfg(all(test, unix))]
#[path = "../tests/support/room_shutdown_process.rs"]
mod room_shutdown_process;

#[cfg(all(test, unix))]
mod room_shutdown_tests {
    use super::*;
    use loci2d::room::manager::RoomTestHooks;
    use loci2d::room::metrics::RoomLifecycleState;
    use room_shutdown_process::ServerProcess;
    use std::io::Write;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::{Duration, Instant};

    const CHILD_TEST: &str = "room_shutdown_tests::observed_shutdown_subprocess";

    fn mark(stage: &str, contents: &str) {
        let temp = format!(".{stage}.tmp");
        std::fs::write(&temp, contents).unwrap();
        std::fs::rename(temp, stage).unwrap();
    }

    fn await_state<T>(stage: &str, mut read: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(observation) = read() {
                return observation;
            }
            assert!(
                Instant::now() < deadline,
                "[{stage}] manager observation timed out"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn observed_shutdown_subprocess() {
        let Ok(mode) = std::env::var("LOCI_TEST_OBSERVED_SHUTDOWN") else {
            return;
        };
        if mode == "SIGINT_SATURATED" {
            saturated_sigint_child();
            return;
        }
        let joins = Arc::new(AtomicUsize::new(0));
        let ticks = Arc::new(AtomicUsize::new(0));
        let manager = Arc::new(
            RoomManager::start_with_hooks(
                Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap()),
                RoomManagerConfig {
                    multi_room: true,
                    replays_dir: Some(PathBuf::from("captures")),
                    ..Default::default()
                },
                Arc::new(|_| panic!("injected audit panic")),
                Some(RoomTestHooks {
                    join_counter: Some(Arc::clone(&joins)),
                    before_tick: Some({
                        let ticks = Arc::clone(&ticks);
                        Arc::new(move |_, _| {
                            ticks.fetch_add(1, Ordering::Relaxed);
                        })
                    }),
                    ..Default::default()
                }),
            )
            .unwrap(),
        );
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let (console, handler) = start_operator_console(&manager, &shutdown_flag);
        handler.expect("install real SIGINT handler");
        let queue = console.queue();

        if mode == "audit panic" {
            let created = manager
                .create_room(RoomCreateSpec::default())
                .expect("publish audit control");
            let outcome = manager
                .destroy_room(created.room_id)
                .expect("deliver consolidated outcome");
            assert!(!outcome.has_error);
            assert_eq!(joins.load(Ordering::Acquire), 1);
            assert!(manager.is_reaper_failed() && manager.has_audit_error());
            assert_eq!(manager.finished_history(), vec![outcome]);
            let exit = finish_operator_server(&manager, &console, false);
            assert!(manager.list_rooms().is_empty());
            mark("collected", &created.match_seq.to_string());
            process::exit(exit);
        }

        let creator = if mode == "SIGINT" {
            let manager = Arc::clone(&manager);
            Some(thread::spawn(move || {
                manager.create_room(RoomCreateSpec {
                    explicit_room_id: Some(1),
                    script_path: Some("blocked.lua".into()),
                    set_default: true,
                    ..Default::default()
                })
            }))
        } else {
            assert_eq!(mode, "stop");
            console.mark_ready();
            mark("ready", "ready");
            None
        };

        let generation = await_state("Starting", || {
            manager
                .room_summary(1)
                .filter(|room| room.metrics.lifecycle_state == RoomLifecycleState::Starting)
                .map(|room| room.match_seq)
        });
        assert!(!manager.is_routed(1));
        assert_eq!(manager.default_room_id(), None);
        mark("starting", &generation.to_string());
        await_state("Stopping and start gate cancelled", || {
            manager
                .is_start_cancelled_for_test(1, generation)
                .then_some(())
        });
        assert_eq!(
            joins.load(Ordering::Acquire),
            0,
            "FIFO still holds the worker"
        );
        assert_eq!(ticks.load(Ordering::Acquire), 0);
        if mode == "stop" {
            let (pending, rejected) = queue.pending_commands_and_rejections_for_test();
            assert_eq!((pending, rejected), (DEFAULT_ADMIN_QUEUE_CAPACITY, 1));
            mark(
                "saturated_stop",
                &format!("pending={pending} rejected={rejected}"),
            );
        }
        mark("cancelled", &generation.to_string());

        if let Some(creator) = creator {
            let result = creator.join().unwrap();
            assert!(matches!(result, Err(RoomError::Cancelled)));
        }
        assert_eq!(finish_operator_server(&manager, &console, false), 0);
        assert_eq!(joins.load(Ordering::Acquire), 1);
        assert_eq!(ticks.load(Ordering::Acquire), 0);
        assert!(manager.list_rooms().is_empty());
        assert!(manager.finished_history().is_empty());
        assert_eq!(manager.default_room_id(), None);
        assert!(!manager.should_exit_nonzero());
        assert_eq!(std::fs::read_dir("captures").unwrap().count(), 1);
        assert!(Path::new("captures/unrelated").is_file());
        mark("collected", &generation.to_string());
    }

    fn saturated_sigint_child() {
        use loci2d::replay::ReplayPlayer;
        use loci2d::room::outcome::{TerminationReason, log_room_outcome};
        use std::sync::Mutex;
        use std::sync::mpsc;

        logging::set_log_file("audit.log").unwrap();
        let a_joins = Arc::new(AtomicUsize::new(0));
        let b_joins = Arc::new(AtomicUsize::new(0));
        let ticks = Arc::new(AtomicUsize::new(0));
        let audit = Arc::new(Mutex::new(Vec::new()));
        let count_ticks = Arc::new({
            let ticks = Arc::clone(&ticks);
            move |_, _, _| {
                ticks.fetch_add(1, Ordering::Relaxed);
            }
        });
        let manager = Arc::new(
            RoomManager::start_with_hooks(
                Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                RoomManagerConfig {
                    multi_room: true,
                    room_queue_capacity: 4,
                    max_packets_per_tick: 4,
                    rate_limit_pps: 100_000,
                    rate_limit_burst: 100_000,
                    replays_dir: Some(PathBuf::from("captures")),
                    ..Default::default()
                },
                Arc::new({
                    let audit = Arc::clone(&audit);
                    move |outcome| {
                        log_room_outcome(outcome)?;
                        audit
                            .lock()
                            .unwrap()
                            .push((outcome.room_id, outcome.match_seq));
                        Ok(())
                    }
                }),
                Some(RoomTestHooks {
                    join_counter: Some(Arc::clone(&b_joins)),
                    after_tick_hash: Some(count_ticks.clone()),
                    ..Default::default()
                }),
            )
            .unwrap(),
        );
        let flag = Arc::new(AtomicBool::new(false));
        let (console, handler) = start_operator_console(&manager, &flag);
        handler.unwrap();
        let (paused, worker_at_zero) = mpsc::channel();
        let a = manager
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(1),
                set_default: true,
                map_name: "saturated_a".into(),
                test_hooks: Some(RoomTestHooks {
                    before_tick: Some(Arc::new(move |id, tick| {
                        assert_eq!((id, tick), (1, 0));
                        paused.send(()).unwrap();
                        await_state("A release after SIGINT observation", || {
                            Path::new("release_a").is_file().then_some(())
                        });
                    })),
                    after_tick_hash: Some(count_ticks),
                    join_counter: Some(Arc::clone(&a_joins)),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        worker_at_zero
            .recv_timeout(Duration::from_secs(10))
            .expect("A before tick 0");
        assert_eq!(manager.default_room_id(), Some(1));
        assert!(manager.is_routed(1));
        console.mark_ready();
        mark("ready", &manager.local_addr().unwrap().to_string());

        let b = await_state("B starting with FIFO writer held", || {
            if !Path::new("fifo_held").is_file() {
                return None;
            }
            manager
                .room_summary(2)
                .filter(|r| r.metrics.lifecycle_state == RoomLifecycleState::Starting)
        });
        let queue = console.queue();
        await_state("32 admin commands and one rejection", || {
            (queue.pending_commands_and_rejections_for_test() == (DEFAULT_ADMIN_QUEUE_CAPACITY, 1))
                .then_some(())
        });
        let initial = manager.edge_metrics_snapshot();
        let initial_drop_a = manager
            .room_summary(1)
            .unwrap()
            .metrics
            .ingress_queue_dropped;
        let first = await_state("first UDP saturation window", || {
            let edge = manager.edge_metrics_snapshot();
            let room = manager.room_summary(1).unwrap();
            (edge.queue_full_dropped > initial.queue_full_dropped
                && room.metrics.ingress_queue_dropped > initial_drop_a)
                .then_some((edge, room.metrics.ingress_queue_dropped))
        });
        let second = await_state("second UDP saturation window", || {
            let edge = manager.edge_metrics_snapshot();
            let room = manager.room_summary(1).unwrap();
            (edge.queue_full_dropped >= first.0.queue_full_dropped + 8
                && room.metrics.ingress_queue_dropped >= first.1 + 8)
                .then_some((edge, room.metrics.ingress_queue_dropped))
        });
        assert_eq!(second.0.rate_limited_dropped, initial.rate_limited_dropped);
        assert_eq!(second.0.malformed_dropped, initial.malformed_dropped);
        assert_eq!(second.0.packets_routed, 4);
        // The edge and room counters are separate atomics sampled during live ingress.
        // The two windows require both deltas to advance, independently.
        assert_eq!(
            queue.pending_commands_and_rejections_for_test(),
            (DEFAULT_ADMIN_QUEUE_CAPACITY, 1)
        );
        assert_eq!(manager.room_summary(2).unwrap().match_seq, b.match_seq);
        assert!(manager.is_routed(1) && !manager.is_routed(2));
        assert_eq!(manager.default_room_id(), Some(1));
        assert_eq!(ticks.load(Ordering::Acquire), 0);
        mark(
            "saturated",
            &format!(
                "A=1/{} B=2/{} admin=32 rejected=1 routed=4 first={} second={} room_drops={} rate_drops=0",
                a.match_seq,
                b.match_seq,
                first.0.queue_full_dropped,
                second.0.queue_full_dropped,
                second.1
            ),
        );

        await_state("SIGINT cancelled B with both workers retained", || {
            manager
                .is_start_cancelled_for_test(2, b.match_seq)
                .then_some(())
        });
        assert!(!manager.is_routed(1) && !manager.is_routed(2));
        assert_eq!(manager.default_room_id(), None);
        assert_eq!(
            manager.room_summary(1).unwrap().metrics.lifecycle_state,
            RoomLifecycleState::Stopping
        );
        assert_eq!(
            queue.pending_commands_and_rejections_for_test(),
            (DEFAULT_ADMIN_QUEUE_CAPACITY, 1)
        );
        assert_eq!(a_joins.load(Ordering::Acquire), 0);
        assert_eq!(b_joins.load(Ordering::Acquire), 0);
        mark(
            "cancelled",
            &format!("A=1/{} B=2/{}", a.match_seq, b.match_seq),
        );

        let exit = finish_operator_server(&manager, &console, false);
        assert_eq!(exit, 0);
        assert_eq!(a_joins.load(Ordering::Acquire), 1);
        assert_eq!(b_joins.load(Ordering::Acquire), 1);
        assert_eq!(ticks.load(Ordering::Acquire), 0);
        assert!(manager.list_rooms().is_empty());
        assert!(!manager.is_routed(1) && !manager.is_routed(2));
        assert_eq!(manager.default_room_id(), None);
        let outcomes = manager.finished_history();
        assert_eq!(*audit.lock().unwrap(), vec![(a.room_id, a.match_seq)]);
        assert_eq!(outcomes.len(), 1);
        let outcome = &outcomes[0];
        assert_eq!(
            (outcome.room_id, outcome.match_seq),
            (a.room_id, a.match_seq)
        );
        assert_eq!(outcome.reason, TerminationReason::ServerShutdown);
        assert_eq!(outcome.ticks_executed, Some(0));
        assert!(outcome.final_tick.is_none() && outcome.no_verifiable_ticks == Some(true));
        let replay = PathBuf::from(a.replay_path.unwrap());
        let telemetry = PathBuf::from(a.telemetry_path.unwrap());
        assert!(
            ReplayPlayer::load_from_file(&replay)
                .unwrap()
                .checkpoints()
                .is_empty()
        );
        assert!(telemetry.is_file());
        let files: std::collections::BTreeSet<_> = std::fs::read_dir("captures")
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            files,
            [replay, telemetry, PathBuf::from("captures/unrelated")]
                .into_iter()
                .collect()
        );
        mark("collected", "ticks=0/0 joins=1/1 outcomes=1/0 audit=1/0");
        process::exit(exit);
    }

    const HELP_HEADER: &str = "Operator commands:";
    const HELP_TAIL: &str = "  stop | quit | exit | q";
    const HELP_RESPONSE: &str = concat!(
        "Operator commands:\n",
        "  create-room [--map <NAME>] [--script-path <FILE>] [--tick-rate <HZ>] ",
        "[--seed <N>] [--max-players <N>] [--access-token <CODE> | --generate-access-token] ",
        "[--record <FILE> | --no-record] [--default]  (--multi-room/--playtest only)\n",
        "  rooms [--history] (alias: list [--history])\n",
        "  metrics [room_id] (alias: stats [room_id])\n",
        "  destroy-room <id>\n",
        "  default-room <id|none>\n",
        "  help\n",
        "  stop | quit | exit | q\n",
    );

    fn confirm_help_before_saturation(child: &mut ServerProcess, variant: &str) {
        writeln!(child.stdin(), "help").expect("send initial help");
        child.stdin().flush().expect("flush initial help");
        let headers = child.await_stdout(
            &format!("{variant}/complete initial help response"),
            |out| {
                out.contains(HELP_RESPONSE)
                    .then(|| out.matches(HELP_HEADER).count())
            },
        );
        assert_eq!(headers, 1, "[{variant}] initial help header count");
        eprintln!("R6-02 {variant}: complete initial help confirmed before blocked create-room");
    }

    fn fill_queue_with_help(child: &mut ServerProcess) {
        for _ in 0..DEFAULT_ADMIN_QUEUE_CAPACITY {
            writeln!(child.stdin(), "help").expect("enqueue pending help");
        }
    }

    fn check_shutdown_console(variant: &str, stdout: &str, stderr: &str, expected: usize) {
        let headers = stdout.matches(HELP_HEADER).count();
        let stderr_headers = stderr.matches(HELP_HEADER).count();
        let notices = stdout.matches("1 command rejected").count();
        assert_eq!(
            headers, expected,
            "[{variant}] final stdout help response count"
        );
        assert_eq!(
            stderr_headers, 0,
            "[{variant}] final stderr help response count"
        );
        assert_eq!(
            stdout.matches(HELP_RESPONSE).count(),
            expected,
            "[{variant}] complete help response count"
        );
        assert_eq!(
            stdout.lines().filter(|line| *line == HELP_TAIL).count(),
            expected,
            "[{variant}] help tail count"
        );
        assert_eq!(notices, expected, "[{variant}] final overflow notice count");
        assert!(
            !stderr.contains("1 command rejected"),
            "[{variant}] unexpected overflow on stderr"
        );
        eprintln!(
            "R6-02 {variant}: final stdout_help={headers} stderr_help={stderr_headers} overflow={notices}"
        );
    }

    #[test]
    fn test_r5_03_sigint_with_admin_and_udp_saturated() {
        use loci2d::network::packets::{ClientIntent, GamePacket, PingIntent, client_intent};
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("blocked.lua");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        std::fs::create_dir(dir.path().join("captures")).unwrap();
        std::fs::write(dir.path().join("captures/unrelated"), b"preserve").unwrap();
        let mut child = ServerProcess::spawn(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env("LOCI_TEST_OBSERVED_SHUTDOWN", "SIGINT_SATURATED")
                .current_dir(dir.path()),
        );
        let address: std::net::SocketAddr = child
            .await_condition("A published at tick-zero gate", || {
                std::fs::read_to_string(dir.path().join("ready")).ok()
            })
            .parse()
            .unwrap();
        confirm_help_before_saturation(&mut child, "SIGINT_SATURATED");
        writeln!(
            child.stdin(),
            "create-room --map pending_b --script-path blocked.lua"
        )
        .unwrap();
        child.stdin().flush().unwrap();
        let mut fifo_writer = child.fifo_writer(&fifo, "B FIFO retained");
        std::fs::write(dir.path().join("fifo_held"), b"").unwrap();
        fill_queue_with_help(&mut child);
        writeln!(
            child.stdin(),
            "create-room --access-token SYN_R5_ADMIN_SECRET"
        )
        .unwrap();
        child.stdin().flush().unwrap();

        let packet = GamePacket {
            room_id: 0,
            sequence_id: 1,
            intent: Some(ClientIntent {
                intent: Some(client_intent::Intent::Ping(PingIntent::default())),
            }),
            ..Default::default()
        }
        .encode_to_vec();
        let stop_udp = AtomicBool::new(false);
        let sent = AtomicUsize::new(0);
        thread::scope(|scope| {
            let (stop_on_drop, stop_rx) = std::sync::mpsc::channel::<()>();
            let sent = &sent;
            let stop_udp = &stop_udp;
            let producer = scope.spawn(move || {
                let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
                let deadline = Instant::now() + Duration::from_secs(20);
                while !stop_udp.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline, "UDP producer exceeded deadline");
                    for _ in 0..8 {
                        assert_eq!(udp.send_to(&packet, address).unwrap(), packet.len());
                        sent.fetch_add(1, Ordering::Relaxed);
                    }
                    // Rate of test traffic only. Both observations are ordered by counter changes.
                    match stop_rx.recv_timeout(Duration::from_millis(1)) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
            });
            let saturation = child.await_condition("combined saturation before SIGINT", || {
                std::fs::read_to_string(dir.path().join("saturated")).ok()
            });
            assert!(saturation.starts_with("A=1/1 B=2/2 admin=32 rejected=1 routed=4 "));
            let sent_before = sent.load(Ordering::Acquire);
            child.await_condition("UDP producer progressed after saturation", || {
                (sent.load(Ordering::Acquire) > sent_before).then_some(())
            });
            child.sigint();
            let cancelled = child.await_condition("SIGINT with both workers blocked", || {
                std::fs::read_to_string(dir.path().join("cancelled")).ok()
            });
            assert_eq!(cancelled, "A=1/1 B=2/2");
            eprintln!("R5-03 before SIGINT: {saturation}; cancellation: {cancelled}");
            stop_udp.store(true, Ordering::Release);
            drop(stop_on_drop);
            producer.join().unwrap();
        });

        std::fs::write(dir.path().join("release_a"), b"").unwrap();
        fifo_writer.write_all(b"function on_init() end\n").unwrap();
        drop(fifo_writer);
        let (exit, stdout, stderr) = child.finish();
        assert_eq!(exit.code(), Some(0));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("collected")).unwrap(),
            "ticks=0/0 joins=1/1 outcomes=1/0 audit=1/0"
        );
        check_shutdown_console("SIGINT_SATURATED", &stdout, &stderr, 1);
        assert!(!stdout.contains("(no active rooms)") && !stdout.contains("Finished History"));
        assert!(stdout.contains("Room creation cancelled during shutdown"));
        assert!(!stdout.contains("[Room] Created room_id=") && !stdout.contains("[Auth]"));
        assert!(!stdout.contains("SYN_R5_ADMIN_SECRET") && !stderr.contains("SYN_R5_ADMIN_SECRET"));
        let log = std::fs::read_to_string(dir.path().join("audit.log")).unwrap();
        assert_eq!(log.matches("[RoomOutcome]").count(), 1);
        assert!(log.contains("match_seq=1 room_id=1"));
        assert!(!log.contains("SYN_R5_ADMIN_SECRET"));
    }

    #[test]
    fn test_r4_05_shutdown_observed_before_fifo_release() {
        shutdown_observed_before_fifo_release("SIGINT");
    }

    #[test]
    fn test_r6_02_stop_with_admin_queue_saturated() {
        shutdown_observed_before_fifo_release("stop");
    }

    fn shutdown_observed_before_fifo_release(mode: &str) {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("blocked.lua");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        std::fs::create_dir(dir.path().join("captures")).unwrap();
        std::fs::write(dir.path().join("captures/unrelated"), b"keep").unwrap();
        let mut child = ServerProcess::spawn(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env("LOCI_TEST_OBSERVED_SHUTDOWN", mode)
                .current_dir(dir.path()),
        );
        if mode == "stop" {
            child.await_condition("stop/console ready", || {
                dir.path().join("ready").exists().then_some(())
            });
            confirm_help_before_saturation(&mut child, mode);
            writeln!(
                child.stdin(),
                "create-room --script-path blocked.lua --default"
            )
            .unwrap();
            child.stdin().flush().unwrap();
        }
        let mut fifo_writer = child.fifo_writer(&fifo, mode);
        let generation = child.await_condition("generation starting", || {
            std::fs::read_to_string(dir.path().join("starting")).ok()
        });
        if mode == "stop" {
            fill_queue_with_help(&mut child);
            writeln!(
                child.stdin(),
                "create-room --access-token SYN_QUEUE_SENTINEL"
            )
            .unwrap();
            writeln!(child.stdin(), "stop").unwrap();
            child.stdin().flush().unwrap();
        } else {
            child.sigint();
        }
        let cancelled = child.await_condition("generation cancelled with FIFO held", || {
            std::fs::read_to_string(dir.path().join("cancelled")).ok()
        });
        assert_eq!(generation, cancelled, "[{mode}] cancellation generation");
        if mode == "stop" {
            let saturation = std::fs::read_to_string(dir.path().join("saturated_stop")).unwrap();
            assert_eq!(
                saturation,
                format!("pending={} rejected=1", DEFAULT_ADMIN_QUEUE_CAPACITY)
            );
            eprintln!(
                "R6-02 {mode}: {saturation}; generation={cancelled} cancelled with FIFO held"
            );
        }
        fifo_writer.write_all(b"function on_init() end\n").unwrap();
        drop(fifo_writer);
        let (status, stdout, stderr) = child.finish();
        assert_eq!(status.code(), Some(0), "[{mode}] instrumented child status");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("collected")).unwrap(),
            generation
        );
        check_shutdown_console(mode, &stdout, &stderr, usize::from(mode == "stop"));
        assert!(!stdout.contains("SYN_QUEUE_SENTINEL") && !stderr.contains("SYN_QUEUE_SENTINEL"));
        assert!(!stdout.contains("[RoomOutcome]") && !stdout.contains("[Auth]"));
        assert!(!stdout.contains("Created room") && !stdout.contains("(no active rooms)"));
    }

    #[test]
    fn test_r4_01_coordinator_exits_one_after_reaper_audit_panic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("captures")).unwrap();
        let child = ServerProcess::spawn(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env("LOCI_TEST_OBSERVED_SHUTDOWN", "audit panic")
                .current_dir(dir.path()),
        );
        let (status, _, _) = child.finish();
        assert_eq!(status.code(), Some(1));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("collected")).unwrap(),
            "1"
        );
    }
}

#[cfg(all(test, unix))]
#[path = "../tests/support/room_audit_records.rs"]
mod room_audit_records;

#[cfg(all(test, unix))]
#[path = "../tests/support/room_audit_process.rs"]
mod room_audit_process;
