use super::room_audit_records::{Generation, Record, audit_records, reconcile};
use super::room_shutdown_process::ServerProcess;
use super::*;
use loci2d::replay::{ReplayPlayer, ReplayRecordError};
use loci2d::room::manager::{ReaperStage, RoomTestHooks};
use loci2d::room::outcome::{RoomOutcome, TerminationReason, log_room_outcome};
use loci2d::room::telemetry::TelemetryFaultHook;
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

const CHILD: &str = "room_audit_process::audit_child";
const SECRET: &str = "SYN_R5_AUDIT_ACCESS_SENTINEL";
const MODES: [&str; 7] = ["trace", "debug", "info", "warn", "--quiet", "error", "off"];
const CASES: [&str; 7] = [
    "normal", "ended", "fatal", "zero", "autosave", "rename", "jsonl",
];

fn await_child_state(stage: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "[{stage}] state observation timed out"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn process(case: &str, mode: &str, cwd: &Path) -> ServerProcess {
    ServerProcess::spawn(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--nocapture"])
            .current_dir(cwd)
            .env("LOCI_TEST_AUDIT_CASE", case)
            .env("LOCI_TEST_AUDIT_MODE", mode)
            .env_remove("LOCI_LOG")
            .env_remove("RUST_LOG"),
    )
}

fn audit_manager(
    audit_sink: loci2d::room::manager::AuditSink,
    checkpoint_interval: u64,
) -> Arc<RoomManager> {
    Arc::new(
        RoomManager::start_with_audit_sink(
            Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            RoomManagerConfig {
                multi_room: true,
                checkpoint_interval,
                replays_dir: Some("captures".into()),
                ..Default::default()
            },
            audit_sink,
        )
        .unwrap(),
    )
}

fn finish(manager: &Arc<RoomManager>) -> i32 {
    // Same coordinator and console shutdown path as the CLI, with stdin open.
    let flag = Arc::new(AtomicBool::new(false));
    let (console, handler) = start_operator_console(manager, &flag);
    handler.unwrap();
    let exit = finish_operator_server(manager, &console, false);
    assert!(manager.list_rooms().is_empty());
    assert!(manager.default_room_id().is_none());
    exit
}

#[test]
fn audit_child() {
    let Ok(case) = std::env::var("LOCI_TEST_AUDIT_CASE") else {
        return;
    };
    let log_mode = std::env::var("LOCI_TEST_AUDIT_MODE").unwrap();
    logging::set_level(
        LogLevel::parse(if log_mode == "--quiet" {
            "warn"
        } else {
            &log_mode
        })
        .unwrap(),
    );
    logging::set_log_file("audit.log").unwrap();
    match case.as_str() {
        "same_run_reuse" => audit_reuse(),
        "write_error" | "flush_error" | "before_attempt" | "after_confirmed" | "uncertain" => {
            audit_destination_boundary(&case)
        }
        _ => audit_scenario(&case),
    }
}

struct Expected<'a> {
    case: &'a str,
    reason: &'a str,
    ticks: &'a str,
    terminal: &'a str,
    checkpoint: &'a str,
    replay: &'a str,
    telemetry: &'a str,
    csv: &'a str,
    capture: &'a str,
    fatal_tick: Option<&'a str>,
    replay_error: Option<&'a str>,
    telemetry_error: Option<&'a str>,
}

fn expected(case: &str) -> Expected<'_> {
    let mut e = Expected {
        case,
        reason: "operator_destroy",
        ticks: "3",
        terminal: "2",
        checkpoint: "2",
        replay: "succeeded",
        telemetry: "succeeded",
        csv: "succeeded",
        capture: "ok",
        fatal_tick: None,
        replay_error: None,
        telemetry_error: None,
    };
    match case {
        "normal" => {}
        "ended" => e.reason = "match_ended",
        "fatal" => {
            e.reason = "fatal_error";
            e.ticks = "2";
            e.terminal = "1";
            e.checkpoint = "1";
            e.fatal_tick = Some("2");
        }
        "zero" => {
            e.reason = "server_shutdown";
            e.ticks = "0";
            e.terminal = "none";
            e.checkpoint = "none";
        }
        "autosave" => {
            e.capture = "FAILED";
            e.replay_error = Some("autosave:2:");
        }
        "rename" => {
            e.ticks = "4";
            e.terminal = "3";
            e.replay = "failed";
            e.capture = "FAILED";
            e.replay_error = Some("final_write:3:");
        }
        "jsonl" => {
            e.telemetry = "failed";
            e.capture = "FAILED";
            e.telemetry_error = Some("final_flush:2:");
        }
        "panic" => {
            e.reason = "fatal_error";
            e.ticks = "unknown";
            e.terminal = "none";
            e.checkpoint = "none";
            e.fatal_tick = Some("unknown");
            e.capture = "unavailable";
            e.replay = "unavailable";
            e.telemetry = "unavailable";
            e.csv = "unavailable";
        }
        _ => panic!("unknown controlled audit scenario"),
    }
    e
}

fn check_fields(record: &Record<'_>, e: &Expected<'_>, room: &loci2d::room::manager::CreatedRoom) {
    for (field, value) in [
        ("reason", e.reason),
        ("map", e.case),
        ("ticks_executed", e.ticks),
        ("final_tick", e.terminal),
        ("last_persisted_checkpoint_tick", e.checkpoint),
        ("capture", e.capture),
        ("replay_final_write", e.replay),
        ("telemetry_final_write", e.telemetry),
        ("csv_final_write", e.csv),
        (
            "replay_failures",
            if e.replay_error.is_some() { "1" } else { "0" },
        ),
        (
            "telemetry_failures",
            if e.telemetry_error.is_some() {
                "1"
            } else {
                "0"
            },
        ),
        ("csv_failures", "0"),
        (
            "no_verifiable_ticks",
            match e.ticks {
                "0" => "true",
                "unknown" => "unknown",
                _ => "false",
            },
        ),
    ] {
        assert_eq!(record.field(field), value, "[{}] {field}", e.case);
    }
    for (field, path) in [
        ("replay_path", room.replay_path.as_deref()),
        ("telemetry_path", room.telemetry_path.as_deref()),
        ("csv_path", room.csv_path.as_deref()),
    ] {
        assert!(record.optional(field) == path, "[{}] {field}", e.case);
    }
    let started = record.field("started_at_utc_ms").parse::<u64>().unwrap();
    let finished = record.field("finished_at_utc_ms").parse::<u64>().unwrap();
    assert!(started > 0 && finished >= started);
    assert_eq!(record.optional("fatal_tick"), e.fatal_tick);
    if e.fatal_tick.is_some() {
        let (stage, cause) = if e.case == "panic" {
            ("worker_panic", "room worker thread panicked unexpectedly")
        } else {
            ("simulation_tick", "r5 fatal marker")
        };
        assert_eq!(record.field("fatal_stage"), stage);
        assert!(record.field("fatal_cause").contains(cause));
    } else {
        assert!(
            record.optional("fatal_stage").is_none() && record.optional("fatal_cause").is_none()
        );
    }
    for (field, prefix, cause) in [
        (
            "replay_first_error",
            e.replay_error,
            if e.case == "rename" {
                "r5 rename 'marker'"
            } else {
                "r5 autosave 'marker'"
            },
        ),
        (
            "telemetry_first_error",
            e.telemetry_error,
            "r5 jsonl 'marker'",
        ),
    ] {
        if let Some(prefix) = prefix {
            let value = record.field(field);
            assert!(
                value.starts_with(prefix) && value.contains(cause),
                "[{}] {field}",
                e.case
            );
            assert!(!value.contains(['\n', '\t', '\r', '"']));
        } else {
            assert!(
                record.optional(field).is_none(),
                "[{}] unexpected {field}",
                e.case
            );
        }
    }
    assert!(record.optional("csv_first_error").is_none());
}

fn audit_scenario(case: &str) {
    let e = expected(case);
    let manager = audit_manager(
        Arc::new(log_room_outcome),
        if case == "fatal" { 1 } else { 2 },
    );
    std::fs::create_dir_all("captures").unwrap();
    let script = match case {
        "ended" => "function on_tick(t) if t == 2 then Loci.Commands.end_match('done') end end",
        "fatal" => "function on_tick(t) if t == 2 then error('r5 fatal marker') end end",
        _ => "function on_tick(t) end",
    };
    std::fs::write("scenario.lua", script).unwrap();
    let gate: Option<u64> = match case {
        "normal" | "autosave" | "jsonl" => Some(3),
        "rename" => Some(4),
        "zero" => Some(0),
        _ => None,
    };
    let (hit, waiting) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let final_write = Arc::new(AtomicBool::new(false));
    let room = manager
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(7),
            map_name: case.into(),
            tick_rate: Some(120),
            script_path: Some("scenario.lua".into()),
            record_path: Some("captures/match.loci".into()),
            csv_path: Some("captures/match.csv".into()),
            access_token: Some(SECRET.into()),
            test_hooks: Some(RoomTestHooks {
                before_tick: gate.map(|target| {
                    Arc::new(move |id: u64, tick: u64| {
                        if tick == target {
                            hit.send((id, tick)).unwrap();
                            resume
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(5))
                                .unwrap();
                        }
                    }) as _
                }),
                replay_fault_hook: matches!(case, "rename" | "autosave").then(|| {
                    let final_write = Arc::clone(&final_write);
                    Arc::new(move |is_final: bool, tick: Option<u64>| {
                        final_write.store(is_final, Ordering::Release);
                        if gate == Some(3) && !is_final && tick == Some(2) {
                            return Err(ReplayRecordError::Io(io::Error::other(
                                "r5 autosave \"marker\"\n",
                            )));
                        }
                        Ok(())
                    }) as _
                }),
                replay_rename_fault_hook: (case == "rename").then(|| {
                    Arc::new(move |_: &Path, _: &Path| {
                        if final_write.load(Ordering::Acquire) {
                            return Err(io::Error::other("r5 rename \"marker\"\n"));
                        }
                        Ok(())
                    }) as _
                }),
                telemetry_fault_hook_factory: (case == "jsonl").then(|| {
                    Arc::new(|| TelemetryFaultHook {
                        fail_on_flush: Some(Arc::new(|| {
                            Err(io::Error::other("r5 jsonl \"marker\"\n"))
                        })),
                        fail_on_write: None,
                    }) as _
                }),
                panic_after_publish: case == "panic",
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let key = (
        manager.server_run_id().to_owned(),
        room.match_seq,
        room.room_id,
    );
    let mut previous_file = None;
    if let Some(target) = gate {
        assert_eq!(
            waiting.recv_timeout(Duration::from_secs(5)).unwrap(),
            (7, target),
            "[{case}] tick gate"
        );
        if case == "rename" {
            previous_file = Some(std::fs::read("captures/match.loci").unwrap());
        }
        if case == "zero" {
            manager.request_shutdown();
            release.send(()).unwrap();
        } else {
            thread::scope(|scope| {
                let manager = &manager;
                let release = release;
                let (done, outcome) = mpsc::channel();
                let waiter = scope.spawn(move || {
                    done.send(manager.destroy_room(7)).unwrap();
                });
                await_child_state("operator destruction withdrew route", || {
                    !manager.is_routed(7)
                });
                release.send(()).unwrap();
                let outcome = outcome
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(outcome.reason, TerminationReason::OperatorDestroy);
                assert_eq!(outcome.match_seq, key.1);
                waiter.join().unwrap();
            });
        }
    }
    await_child_state("automatic collection or zero-tick stop", || {
        manager.room_summary(7).is_none()
    });
    let exit = finish(&manager);
    let log = std::fs::read_to_string("audit.log").unwrap();
    let records = audit_records(&log).unwrap();
    reconcile(
        &[key].into_iter().collect(),
        records.iter().map(|record| record.generation().unwrap()),
    )
    .unwrap();
    check_fields(&records[0], &e, &room);
    assert!(!log.contains(SECRET));
    assert_eq!(manager.has_capture_or_fatal_error(), exit == 1);
    assert!(!manager.has_audit_error() && !manager.is_reaper_failed());

    if case != "panic" {
        let replay_path = Path::new(room.replay_path.as_ref().unwrap());
        if let Some(previous) = previous_file {
            assert!(
                std::fs::read(replay_path).unwrap() == previous,
                "failed rename changed prior replay bytes"
            );
        }
        let mut replay = ReplayPlayer::load_from_file(replay_path).unwrap();
        if let Ok(tick) = e.checkpoint.parse::<u64>() {
            assert_eq!(replay.checkpoints().last().unwrap().tick, tick);
            replay
                .verify_determinism()
                .expect("persisted replay verifies");
            let terminal = e.terminal.parse::<u64>().unwrap();
            assert_eq!(
                replay.validate_terminal_coverage(terminal).is_ok(),
                terminal == tick
            );
        } else {
            assert!(replay.checkpoints().is_empty() && replay.frames().is_empty());
            assert!(replay.verify_determinism().is_err());
        }
    }
    std::fs::write(
        "checked",
        format!("{} {} {} {}", e.reason, e.ticks, e.terminal, e.checkpoint),
    )
    .unwrap();
    process::exit(exit);
}

#[test]
fn test_r5_04_scenario_and_log_level_matrix() {
    for case in CASES.into_iter().chain(["panic"]) {
        let modes = if case == "panic" {
            &MODES[6..]
        } else {
            &MODES[..]
        };
        for mode in modes {
            let dir = tempfile::tempdir().unwrap();
            let (exit, stdout, stderr) = process(case, mode, dir.path()).finish();
            let e = expected(case);
            let error = e.fatal_tick.is_some() || e.capture == "FAILED";
            assert_eq!(
                exit.code(),
                Some(i32::from(error)),
                "[{case}/{mode}] coordinator exit"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("checked")).unwrap(),
                format!("{} {} {} {}", e.reason, e.ticks, e.terminal, e.checkpoint),
            );
            let expected_console =
                *mode != "off" && (error || matches!(*mode, "trace" | "debug" | "info"));
            let console = if error { &stderr } else { &stdout };
            assert_eq!(
                console.matches("[RoomOutcome]").count(),
                usize::from(expected_console),
                "[{case}/{mode}] automatic console audit"
            );
            assert_eq!(
                stdout.matches("[RoomOutcome]").count() + stderr.matches("[RoomOutcome]").count(),
                usize::from(expected_console)
            );
            assert!(!stdout.contains(SECRET) && !stderr.contains(SECRET));
            let log = std::fs::read_to_string(dir.path().join("audit.log")).unwrap();
            assert_eq!(audit_records(&log).unwrap().len(), 1);
            assert!(!log.contains(SECRET));
            eprintln!(
                "R5-04 matrix {case}/{mode}: writes=1 console={} exit={} ticks={} terminal={} persisted={}",
                usize::from(expected_console),
                i32::from(error),
                e.ticks,
                e.terminal,
                e.checkpoint
            );
        }
    }
}

fn audit_reuse() {
    let manager = audit_manager(Arc::new(log_room_outcome), 2);
    let mut published = Vec::new();
    for attempt in 0..3 {
        let result = manager.create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            no_record: true,
            access_token: Some(SECRET.into()),
            test_hooks: Some(RoomTestHooks {
                fail_spawn: attempt == 1,
                ..Default::default()
            }),
            ..Default::default()
        });
        if attempt == 1 {
            assert!(matches!(result, Err(RoomError::SpawnFailed(_))));
            assert!(manager.list_rooms().is_empty());
            continue;
        }
        let room = result.unwrap();
        published.push((
            manager.server_run_id().to_owned(),
            room.match_seq,
            room.room_id,
        ));
        assert_eq!(
            manager.destroy_room(room.room_id).unwrap().match_seq,
            room.match_seq
        );
    }
    assert_eq!(
        published
            .iter()
            .map(|key| (key.1, key.2))
            .collect::<Vec<_>>(),
        [(1, 1), (3, 1)]
    );
    let finished = manager.finished_history();
    assert_eq!(finished.len(), 2);
    assert_eq!(finish(&manager), 0);
    std::fs::write("checked", serde_json::to_string(&published).unwrap()).unwrap();
    process::exit(0);
}

#[test]
fn test_r5_04_recycled_room_and_append_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("audit.log");
    let mut expected = BTreeSet::new();
    let mut before = String::new();
    for _ in 0..2 {
        let (exit, stdout, stderr) = process("same_run_reuse", "off", dir.path()).finish();
        assert_eq!(exit.code(), Some(0));
        let published: Vec<Generation> =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("checked")).unwrap())
                .unwrap();
        assert_eq!(published.len(), 2);
        assert_eq!(published[0].0, published[1].0);
        assert_eq!((published[0].1, published[0].2), (1, 1));
        assert_eq!((published[1].1, published[1].2), (3, 1));
        for key in published {
            assert!(
                expected.insert(key),
                "run identity repeated across restarted server"
            );
        }
        let after = std::fs::read_to_string(&log).unwrap();
        assert!(
            after.starts_with(&before),
            "existing audit records must survive restart"
        );
        reconcile(
            &expected,
            audit_records(&after)
                .unwrap()
                .iter()
                .map(|r| r.generation().unwrap()),
        )
        .unwrap();
        assert!(!stdout.contains(SECRET) && !stderr.contains(SECRET) && !after.contains(SECRET));
        before = after;
    }
    assert_eq!(expected.len(), 4);
    eprintln!(
        "R5-04 append: 2 independent runs, room 1 sequences 1 and 3 in each, 4 distinct audit records"
    );
}

struct FailingDestination {
    fail_write: bool,
    wrote: bool,
    flushed: bool,
}

impl Write for FailingDestination {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.wrote = true;
        if self.fail_write {
            return Err(io::Error::other("destination \"marker\"\nwrite"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushed = true;
        Err(io::Error::other("destination \"marker\"\nflush"))
    }
}

fn audit_destination_boundary(case: &str) {
    let case_owned = case.to_owned();
    let destination_error = matches!(case, "write_error" | "flush_error");
    let uncertain = case == "uncertain";
    let confirmed = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::new(AtomicUsize::new(0));
    let manager = audit_manager(
        Arc::new({
            let confirmed = Arc::clone(&confirmed);
            let attempts = Arc::clone(&attempts);
            move |outcome: &RoomOutcome| {
                if outcome.room_id != 1 {
                    return log_room_outcome(outcome);
                }
                assert_eq!(attempts.fetch_add(1, Ordering::AcqRel), 0);
                if destination_error {
                    let mut writer = FailingDestination {
                        fail_write: case_owned == "write_error",
                        wrote: false,
                        flushed: false,
                    };
                    let res = logging::emit_audit_to(
                        Some(&mut writer),
                        LogLevel::Info,
                        "RoomOutcome",
                        &outcome.format_log_line(),
                    );
                    assert!(writer.wrote);
                    assert_eq!(writer.flushed, case_owned == "flush_error");
                    return res;
                }
                log_room_outcome(outcome)?;
                // Model a destination whose write can already be visible despite a panic
                // before its caller receives a confirmed result.
                assert!(
                    !uncertain,
                    "audit destination unwound before reporting confirmation"
                );
                confirmed.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }),
        2,
    );

    let (pause_hit, paused) = mpsc::channel();
    let (sibling_resume, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let (tick_done, advanced) = mpsc::channel();
    let sibling = destination_error.then(|| {
        manager
            .create_room(RoomCreateSpec {
                explicit_room_id: Some(2),
                tick_rate: Some(120),
                test_hooks: Some(RoomTestHooks {
                    before_tick: Some(Arc::new(move |_, tick| {
                        if tick == 0 {
                            pause_hit.send(()).unwrap();
                            resume
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(5))
                                .unwrap();
                        }
                    })),
                    after_tick_hash: Some(Arc::new(move |_, tick, _| {
                        if tick == 0 {
                            tick_done.send(()).unwrap();
                        }
                    })),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap()
    });
    if sibling.is_some() {
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let panic_stage = match case {
        "before_attempt" => Some(ReaperStage::BeforeAudit),
        "after_confirmed" => Some(ReaperStage::AuditResolved),
        _ => None,
    };
    let a = manager
        .create_room(RoomCreateSpec {
            explicit_room_id: Some(1),
            access_token: Some(SECRET.into()),
            test_hooks: Some(RoomTestHooks {
                reaper_stage: panic_stage.map(|stage| {
                    Arc::new(move |_, _, current| {
                        assert_ne!(current, stage, "injected audit boundary panic");
                    }) as _
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let outcome = manager.destroy_room(a.room_id).unwrap();
    assert_eq!(outcome.match_seq, a.match_seq);
    assert!(manager.finished_history().contains(&outcome));
    assert!(!outcome.has_error && !manager.has_capture_or_fatal_error());
    assert_eq!(manager.has_audit_error(), destination_error || uncertain);
    assert_eq!(manager.is_reaper_failed(), !destination_error);
    assert_eq!(attempts.load(Ordering::Acquire), 1);
    assert_eq!(
        confirmed.load(Ordering::Acquire),
        usize::from(!destination_error && !uncertain)
    );
    let mut expected = BTreeSet::new();
    if let Some(b) = sibling {
        assert!(
            manager.is_routed(b.room_id),
            "audit failure must leave healthy sibling running"
        );
        sibling_resume.send(()).unwrap();
        advanced
            .recv_timeout(Duration::from_secs(5))
            .expect("B advanced after A audit failure");
        assert!(!manager.destroy_room(b.room_id).unwrap().has_error);
        expected.insert((manager.server_run_id().to_owned(), b.match_seq, b.room_id));
    } else if !uncertain {
        expected.insert((manager.server_run_id().to_owned(), a.match_seq, a.room_id));
    }
    let exit = finish(&manager);
    assert_eq!(exit, 1);
    let text = std::fs::read_to_string("audit.log").unwrap();
    if !uncertain {
        reconcile(
            &expected,
            audit_records(&text)
                .unwrap()
                .iter()
                .map(|r| r.generation().unwrap()),
        )
        .unwrap();
    }
    assert!(!text.contains(SECRET));
    std::fs::write(
        "checked",
        format!(
            "attempts=1 confirmed={} audit={} reaper={} sibling={}",
            confirmed.load(Ordering::Acquire),
            manager.has_audit_error(),
            manager.is_reaper_failed(),
            destination_error
        ),
    )
    .unwrap();
    process::exit(exit);
}

#[test]
fn test_r5_04_audit_destination_boundaries() {
    for (case, expected, diagnostic) in [
        (
            "write_error",
            "attempts=1 confirmed=0 audit=true reaper=false sibling=true",
            Some("audit log write failed: destination 'marker' write"),
        ),
        (
            "flush_error",
            "attempts=1 confirmed=0 audit=true reaper=false sibling=true",
            Some("audit log flush failed: destination 'marker' flush"),
        ),
        (
            "before_attempt",
            "attempts=1 confirmed=1 audit=false reaper=true sibling=false",
            None,
        ),
        (
            "after_confirmed",
            "attempts=1 confirmed=1 audit=false reaper=true sibling=false",
            None,
        ),
        (
            "uncertain",
            "attempts=1 confirmed=0 audit=true reaper=true sibling=false",
            Some("audit interrupted before persistence was confirmed"),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (exit, stdout, stderr) = process(case, "off", dir.path()).finish();
        assert_eq!(exit.code(), Some(1), "[{case}] exit after recovery");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("checked")).unwrap(),
            expected
        );
        let direct: Vec<_> = stderr
            .lines()
            .filter(|line| line.contains("[AuditError]"))
            .collect();
        assert_eq!(
            direct.len(),
            usize::from(diagnostic.is_some()),
            "[{case}] direct diagnostics"
        );
        if let Some(diagnostic) = diagnostic {
            assert!(
                direct[0].contains(diagnostic),
                "[{case}] sanitized diagnostic"
            );
        }
        assert!(!stdout.contains("[RoomOutcome]") && !stderr.contains("[RoomOutcome]"));
        assert!(!stdout.contains(SECRET) && !stderr.contains(SECRET));
        eprintln!("R5-04 destination {case}: {expected}; exit=1");
    }
}
