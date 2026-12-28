#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use minah::providers::acp::{AcpProvider, AcpProviderConfig};
use minah::providers::claude::{ClaudeConfig, ClaudeProvider};
use minah::providers::codex::{CodexConfig, CodexProvider};
use minah::providers::pi::PiProvider;
use minah::*;
use serde_json::{Value, json};
use tempfile::tempdir;

/// A checked-in file, as one written here could still be open for writing in a child that another
/// test forks at that moment, and then fails to start with `ETXTBSY`.
const FAKE_AGENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-agent.sh");

fn providers(binary: &Path) -> Vec<Box<dyn HarnessProvider>> {
    vec![
        Box::new(PiProvider::new().with_binary(binary)),
        Box::new(AcpProvider::new(AcpProviderConfig {
            provider_id: ProviderId::new("acp"),
            binary: binary.to_path_buf(),
            base_args: Vec::new(),
        })),
        Box::new(ClaudeProvider::with_config(ClaudeConfig {
            binary: binary.to_path_buf(),
            ..Default::default()
        })),
        Box::new(CodexProvider::with_config(CodexConfig {
            binary: binary.to_path_buf(),
        })),
    ]
}

fn open_with(
    provider: &dyn HarnessProvider,
    cwd: &Path,
    resume: Option<SessionId>,
    mcp_servers: &[McpServerConfig],
    env: &[(&str, &str)],
    env_remove: &[&str],
) -> (Box<dyn HarnessSession>, EventReceiver) {
    provider
        .open_session(SessionSpec {
            cwd: cwd.to_path_buf(),
            resume,
            fork_from: None,
            append_instructions: None,
            additional_dirs: Vec::new(),
            model: None,
            mode: None,
            mcp_servers: mcp_servers.to_vec(),
            provider_opts: serde_json::Value::Null,
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            env_remove: env_remove.iter().map(|k| (*k).to_owned()).collect(),
        })
        .unwrap_or_else(|err| panic!("{}: {err}", provider.id()))
}

fn for_each_provider(
    env: &[(&str, &str)],
    env_remove: &[&str],
    check: impl Fn(&str, &Path, Box<dyn HarnessSession>, EventReceiver),
) {
    for_each_provider_with_mcp(&[], env, env_remove, check);
}

fn for_each_provider_with_mcp(
    mcp_servers: &[McpServerConfig],
    env: &[(&str, &str)],
    env_remove: &[&str],
    check: impl Fn(&str, &Path, Box<dyn HarnessSession>, EventReceiver),
) {
    for provider in providers(Path::new(FAKE_AGENT)) {
        let cwd = tempdir().unwrap();
        let (session, events) = open_with(
            provider.as_ref(),
            cwd.path(),
            None,
            mcp_servers,
            env,
            env_remove,
        );
        check(provider.id().as_str(), cwd.path(), session, events);
    }
}

fn normal_input(text: &str) -> TurnInput {
    TurnInput {
        blocks: vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
        mode: TurnMode::Normal,
    }
}

fn drain_until_idle(who: &str, events: &EventReceiver) -> Vec<HarnessEvent> {
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("{who}: timed out waiting for Idle: {seen:?}"));
        match events.recv_timeout(remaining) {
            Ok(event) => {
                let idle = matches!(
                    event,
                    HarnessEvent::SessionStateChanged {
                        state: SessionState::Idle
                    }
                );
                seen.push(event);
                if idle {
                    return seen;
                }
            }
            Err(err) => panic!("{who}: waiting for Idle failed ({err:?}): {seen:?}"),
        }
    }
}

fn tool_pid(cwd: &Path) -> i32 {
    fs::read_to_string(cwd.join("tool.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn is_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Init reaps an orphan shortly after its death, not in the same instant.
fn assert_gone(who: &str, pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_alive(pid) {
        assert!(Instant::now() < deadline, "{who}: tool {pid} survived");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn config_env_applied_after_removal() {
    assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
    assert!(std::env::var_os("CARGO_PKG_VERSION").is_some());
    for_each_provider(
        &[
            ("MINAH_TEST", "injected"),
            ("CARGO_PKG_VERSION", "replaced"),
        ],
        &["CARGO_PKG_NAME", "CARGO_PKG_VERSION"],
        |who, cwd, _session, _events| {
            let env = fs::read_to_string(cwd.join("env.txt")).unwrap();
            let vars: BTreeMap<&str, &str> = env
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            assert_eq!(vars.get("MINAH_TEST"), Some(&"injected"), "{who}");
            assert_eq!(vars.get("CARGO_PKG_VERSION"), Some(&"replaced"), "{who}");
            assert!(!vars.contains_key("CARGO_PKG_NAME"), "{who}");
            assert!(vars.contains_key("PATH"), "{who}");
        },
    );
}

#[test]
fn session_resume_preserves_id() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        if !provider.capabilities().supports_resume {
            continue;
        }
        let who = provider.id().as_str();
        let cwd = tempdir().unwrap();

        let (session, events) = open_with(provider.as_ref(), cwd.path(), None, &[], &[], &[]);
        let initial_events = drain_until_idle(who, &events);
        let initial_id = initial_events
            .iter()
            .find_map(|event| match event {
                HarnessEvent::SessionReady { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{who}: missing SessionReady: {initial_events:?}"));
        assert_eq!(session.session_id(), &initial_id, "{who}");
        session.close().unwrap();

        let (resumed, events) = open_with(
            provider.as_ref(),
            cwd.path(),
            Some(initial_id.clone()),
            &[],
            &[],
            &[],
        );
        let resumed_events = drain_until_idle(who, &events);
        let resumed_id = resumed_events
            .iter()
            .find_map(|event| match event {
                HarnessEvent::SessionReady { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{who}: missing SessionReady on resume: {resumed_events:?}"));
        assert_eq!(resumed_id, initial_id, "{who}");
        assert_eq!(resumed.session_id(), &initial_id, "{who}");
        if who == "acp" {
            assert!(
                !resumed_events.iter().any(|event| matches!(
                    event,
                    HarnessEvent::ItemStarted { .. } | HarnessEvent::ItemDelta { .. }
                )),
                "acp leaked replayed history updates during resume: {resumed_events:?}"
            );
        }
        resumed.close().unwrap();
    }
}

fn fork_spec(cwd: &Path, id: SessionId, at_turn_id: Option<TurnId>) -> SessionSpec {
    SessionSpec {
        cwd: cwd.to_path_buf(),
        resume: None,
        append_instructions: None,
        additional_dirs: Vec::new(),
        fork_from: Some(ForkSource {
            session_id: id,
            at_turn_id,
        }),
        model: None,
        mode: None,
        mcp_servers: Vec::new(),
        provider_opts: Value::Null,
        env: BTreeMap::from([
            ("RECORD_WIRE".into(), "1".into()),
            ("SETTLE".into(), "1".into()),
        ]),
        env_remove: Vec::new(),
    }
}

fn wire_frames(cwd: &Path) -> Vec<Value> {
    fs::read_to_string(cwd.join("wire.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn wire_params(cwd: &Path, method: &str) -> Value {
    wire_frames(cwd)
        .into_iter()
        .find(|frame| frame["method"] == method)
        .unwrap_or_else(|| panic!("no {method} request"))["params"]
        .clone()
}

fn context_spec(cwd: &Path) -> SessionSpec {
    serde_json::from_value(json!({"cwd": cwd, "env": {"RECORD_WIRE": "1"}})).unwrap()
}

#[test]
fn context_instructions_append() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        let who = provider.id().as_str();
        assert_eq!(
            provider.capabilities().supports_append_instructions,
            who != "acp"
        );
        for text in ["--keep\n spacing ", " \t "] {
            let cwd = tempdir().unwrap();
            let mut spec = context_spec(cwd.path());
            spec.append_instructions = Some(text.into());
            let result = provider.open_session(spec);
            let expected = (!text.trim().is_empty()).then_some(text);
            if who == "acp" && expected.is_some() {
                assert!(
                    matches!(result, Err(HarnessError::Unsupported(id)) if id == "context.instructions.append")
                );
                continue;
            }
            let (session, events) = result.unwrap();
            drain_until_idle(who, &events);
            if who == "codex" {
                let params = wire_params(cwd.path(), "thread/start");
                assert_eq!(params["developerInstructions"].as_str(), expected);
                assert!(params.get("baseInstructions").is_none());
            } else {
                let args = fs::read_to_string(cwd.path().join("args.bin")).unwrap();
                let mut args = args.split_terminator('\0');
                assert_eq!(
                    args.find(|a| *a == "--append-system-prompt")
                        .and_then(|_| args.next()),
                    expected
                );
            }
            session.close().unwrap();
        }
    }
}

#[test]
fn sandbox_additional_dirs() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        let who = provider.id().as_str();
        let supported = matches!(who, "claude" | "codex");
        assert_eq!(provider.capabilities().supports_additional_dirs, supported);
        let cwd = tempdir().unwrap();
        for path in ["relative", ""] {
            let mut spec = context_spec(cwd.path());
            spec.append_instructions = Some("extra".into());
            spec.additional_dirs = vec!["/ok".into(), path.into()];
            assert!(matches!(
                provider.open_session(spec),
                Err(HarnessError::InvalidArgument(_))
            ));
        }
        let mut spec = context_spec(cwd.path());
        spec.additional_dirs = vec!["/z z".into(), "/a".into(), "/z z".into()];
        let result = provider.open_session(spec);
        if !supported {
            assert!(
                matches!(result, Err(HarnessError::Unsupported(id)) if id == "sandbox.additional_dirs")
            );
            continue;
        }
        let (session, events) = result.unwrap();
        drain_until_idle(who, &events);
        if who == "codex" {
            let params = wire_params(cwd.path(), "thread/start");
            assert_eq!(
                params["runtimeWorkspaceRoots"],
                json!([cwd.path(), "/z z", "/a"])
            );
        } else {
            let args = fs::read_to_string(cwd.path().join("args.bin")).unwrap();
            let args: Vec<_> = args.split_terminator('\0').collect();
            let dirs: Vec<_> = args
                .windows(2)
                .filter(|a| a[0] == "--add-dir")
                .map(|a| a[1])
                .collect();
            assert_eq!(dirs, ["/z z", "/a"]);
        }
        session.close().unwrap();
    }
}

#[test]
fn session_fork_exclusive_with_resume() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        let cwd = tempdir().unwrap();
        let mut spec = fork_spec(cwd.path(), "source".into(), Some("turn".into()));
        spec.resume = Some("resume".into());
        spec.provider_opts = json!("invalid provider options");
        assert!(
            matches!(provider.open_session(spec), Err(HarnessError::InvalidArgument(message))
                if message.contains("mutually exclusive")),
            "{}",
            provider.id()
        );
        assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
    }
}

#[test]
fn session_fork_distinct_id() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        let who = provider.id().as_str();
        let cwd = tempdir().unwrap();
        let (source, events) = open_with(provider.as_ref(), cwd.path(), None, &[], &[], &[]);
        drain_until_idle(who, &events);
        let source_id = source.session_id().clone();
        source.close().unwrap();

        let (forked, events) = provider
            .open_session(fork_spec(cwd.path(), source_id.clone(), None))
            .unwrap_or_else(|err| panic!("{who}: {err}"));
        let startup = drain_until_idle(who, &events);
        let [
            HarnessEvent::SessionReady {
                session_id, config, ..
            },
            HarnessEvent::SessionStateChanged {
                state: SessionState::Idle,
            },
        ] = startup.as_slice()
        else {
            panic!("{who}: unexpected events before Idle: {startup:?}");
        };
        assert_ne!(session_id, &source_id, "{who}");
        assert_eq!(forked.session_id(), session_id, "{who}");
        let args = fs::read_to_string(cwd.path().join("args.bin")).unwrap();
        let args: Vec<_> = args.split_terminator('\0').collect();
        match who {
            "pi" => {
                assert!(args.windows(2).any(|a| a == ["--fork", source_id.as_str()]));
                assert!(!args.contains(&"--session"));
                assert_eq!(session_id.as_str(), "s-forked");
            }
            "claude" => {
                assert!(
                    args.windows(2)
                        .any(|a| a == ["--resume", source_id.as_str()])
                );
                assert!(args.contains(&"--fork-session"));
                assert!(
                    args.windows(2)
                        .any(|a| a == ["--session-id", session_id.as_str()])
                );
            }
            "codex" | "acp" => {
                if who == "codex" {
                    let params = wire_params(cwd.path(), "thread/fork");
                    assert_eq!(params["threadId"], source_id.as_str());
                    assert_eq!(params["excludeTurns"], true);
                    assert!(params.get("lastTurnId").is_none());
                } else {
                    assert_eq!(
                        wire_params(cwd.path(), "session/fork"),
                        json!({"sessionId": source_id, "cwd": cwd.path(), "mcpServers": []})
                    );
                }
                assert_eq!(session_id.as_str(), "s-forked");
                assert_eq!(config.model.as_deref(), Some("fork-model"));
                assert_eq!(
                    Some(events.recv_timeout(Duration::from_secs(2)).unwrap()),
                    HarnessEvent::context_usage(Some(42), Some(200))
                );
            }
            _ => unreachable!(),
        }

        forked.send_turn(normal_input("continue the fork")).unwrap();
        drain_until_idle(who, &events);
        if who == "acp" {
            assert_eq!(
                wire_params(cwd.path(), "session/prompt")["sessionId"],
                session_id.as_str()
            );
        } else if who == "codex" {
            assert_eq!(
                wire_params(cwd.path(), "turn/start")["threadId"],
                session_id.as_str()
            );
        }
        forked.close().unwrap();
    }
}

#[test]
fn session_fork_rejects_reused_id() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        if provider.id().as_str() == "claude" {
            continue;
        }
        let cwd = tempdir().unwrap();
        let mut spec = fork_spec(cwd.path(), "s".into(), None);
        spec.env.insert("FORK_REUSES_ID".into(), "1".into());
        assert!(
            matches!(provider.open_session(spec), Err(HarnessError::Protocol(message))
                if message.contains("source session ID")),
            "{}",
            provider.id()
        );
    }
}

#[test]
fn session_fork_at_turn() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        let who = provider.id().as_str();
        let cwd = tempdir().unwrap();
        let caps = provider.capabilities();
        if !caps.supports_fork_at_turn {
            assert_ne!(who, "codex");
            let spec = fork_spec(cwd.path(), "s".into(), Some("turn".into()));
            assert!(
                matches!(
                    provider.open_session(spec),
                    Err(HarnessError::Unsupported(_))
                ),
                "{who}"
            );
            assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
            continue;
        }

        assert!(caps.supports_fork);
        let (source, events) = open_with(
            provider.as_ref(),
            cwd.path(),
            None,
            &[],
            &[("SETTLE", "1")],
            &[],
        );
        drain_until_idle(who, &events);
        let turn = source.send_turn(normal_input("stop here")).unwrap();
        drain_until_idle(who, &events);
        let source_id = source.session_id().clone();
        source.close().unwrap();

        let turn_id = turn.turn_id().unwrap();
        let spec = fork_spec(cwd.path(), source_id.clone(), Some(turn_id.clone()));
        let (forked, events) = provider.open_session(spec).unwrap();
        drain_until_idle(who, &events);
        assert_ne!(forked.session_id(), &source_id);
        let params = wire_params(cwd.path(), "thread/fork");
        assert_eq!(params["threadId"], source_id.as_str());
        assert_eq!(params["lastTurnId"], turn_id.as_str());
        assert_eq!(params["excludeTurns"], true);
        forked.close().unwrap();
    }
}

#[test]
fn session_fork_acp_capability_negotiation() {
    for (arg, advertised) in [("--acp-probe", true), ("--acp-no-fork", false)] {
        let provider = AcpProvider::new(AcpProviderConfig {
            provider_id: "acp".into(),
            binary: FAKE_AGENT.into(),
            base_args: vec![arg.into()],
        });
        let status = provider.probe().unwrap();
        assert!(status.available);
        assert_eq!(status.capabilities.supports_fork, advertised);
        assert_eq!(provider.capabilities().supports_fork, advertised);
        assert!(!status.capabilities.supports_fork_at_turn);

        let cwd = tempdir().unwrap();
        let result = provider.open_session(fork_spec(cwd.path(), "s".into(), None));
        if advertised {
            let (session, events) = result.unwrap();
            drain_until_idle("acp", &events);
            session.close().unwrap();
            assert_eq!(wire_params(cwd.path(), "session/fork")["sessionId"], "s");
        } else {
            assert!(matches!(result, Err(HarnessError::Unsupported(_))));
            let frames = wire_frames(cwd.path());
            assert_eq!(frames.len(), 1, "{frames:?}");
            assert_eq!(frames[0]["method"], "initialize");
        }
    }
}

#[test]
fn session_fork_stdio_flags() {
    let cwd = tempdir().unwrap();
    symlink(FAKE_AGENT, cwd.path().join("codex")).unwrap();
    let inherited_path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        [cwd.path().to_path_buf()]
            .into_iter()
            .chain(std::env::split_paths(&inherited_path)),
    )
    .unwrap();
    let mut cli = Command::new(env!("CARGO_BIN_EXE_minah"));
    cli.args(["stdio", "--provider", "codex"])
        .current_dir(cwd.path())
        .env("PATH", path)
        .env("RECORD_WIRE", "1");
    let output = cli
        .args([
            "--fork-from",
            "s",
            "--fork-at-turn",
            "t",
            "--append-instructions",
            "--test",
            "--add-dir",
            "/z",
            "--add-dir",
            "/a",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.lines().any(|line| matches!(
            serde_json::from_str::<StdioEnvelope>(line),
            Ok(StdioEnvelope::Event { event: HarnessEvent::SessionReady { session_id, .. } })
                if session_id.as_str() == "s-forked"
        )),
        "{stdout}"
    );
    let params = wire_params(cwd.path(), "thread/fork");
    assert_eq!(params["lastTurnId"], "t");
    assert_eq!(params["developerInstructions"], "--test");
    assert_eq!(
        params["runtimeWorkspaceRoots"],
        json!([cwd.path(), "/z", "/a"])
    );

    let output = cli.args(["--resume", "s"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}

#[test]
fn turn_submit_pi_receipts() {
    for_each_provider(&[], &[], |who, _cwd, session, events| {
        if who != "pi" {
            return;
        }
        let send = |text: &str, mode| {
            session
                .send_turn(TurnInput {
                    blocks: vec![ContentBlock::Text { text: text.into() }],
                    mode,
                })
                .unwrap()
        };
        assert_eq!(send("a", TurnMode::Steer), TurnReceipt::Queued);
        assert_eq!(send("b", TurnMode::FollowUp), TurnReceipt::Queued);
        assert_eq!(send("/command", TurnMode::Normal), TurnReceipt::Handled);
        let receipt = send("c", TurnMode::Normal);
        let started = loop {
            let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
            if let HarnessEvent::TurnStarted { turn_id } = event {
                break turn_id;
            }
        };
        assert_eq!(receipt, TurnReceipt::Started { turn_id: started });
    });
}

#[test]
fn turn_submit_codex_quick_completion() {
    for_each_provider(&[("QUICK", "1")], &[], |who, _cwd, session, events| {
        if who != "codex" {
            return;
        }
        for _ in 0..200 {
            let receipt = session.send_turn(normal_input("hi")).unwrap();
            let turn_id = receipt.turn_id().unwrap().clone();
            let mut seen = Vec::new();
            loop {
                match events.recv_timeout(Duration::from_secs(10)).unwrap() {
                    HarnessEvent::TurnStarted { turn_id } => seen.push(("started", turn_id)),
                    HarnessEvent::TurnFinished { turn_id, .. } => {
                        seen.push(("finished", turn_id));
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(seen, [("started", turn_id.clone()), ("finished", turn_id)]);
        }
    });
}

#[test]
fn compact_is_advertised_without_replacing_an_existing_command() {
    for (existing, env) in [(false, &[][..]), (true, &[("COMPACT_COMMAND", "1")][..])] {
        for provider in providers(Path::new(FAKE_AGENT)) {
            let who = provider.id();
            let existing_source = match who.as_str() {
                "pi" => "extension",
                "codex" => "skill",
                _ => continue,
            };
            let cwd = tempdir().unwrap();
            let (_session, events) = open_with(provider.as_ref(), cwd.path(), None, &[], env, &[]);
            let seen = drain_until_idle(who.as_str(), &events);
            let [HarnessEvent::SessionReady { commands, .. }, ..] = seen.as_slice() else {
                panic!("{who}: missing SessionReady: {seen:?}");
            };
            let compact: Vec<_> = commands
                .iter()
                .filter(|cmd| cmd.name == "compact")
                .collect();
            assert_eq!(compact.len(), 1, "{who}: {commands:?}");
            let (source, description) = if existing {
                (existing_source, "Existing compact")
            } else {
                ("builtin", "Compact conversation context")
            };
            assert_eq!(compact[0].source.as_deref(), Some(source));
            assert_eq!(compact[0].description.as_deref(), Some(description));
        }
    }
}

#[test]
fn pi_compact_returns_before_the_rpc_reply_and_reports_each_outcome_once() {
    let provider = PiProvider::new().with_binary(Path::new(FAKE_AGENT));
    let cwd = tempdir().unwrap();
    let (session, events) = open_with(
        &provider,
        cwd.path(),
        None,
        &[],
        &[("RECORD_WIRE", "1")],
        &[],
    );
    drain_until_idle("pi", &events);
    for (command, outcome, level, message) in [
        (
            "/compact  Focus on tests\nand failures  ",
            "success",
            NoticeLevel::Info,
            "Compacted conversation context (150000 -> 32000 tokens)",
        ),
        (
            "/compact",
            "event_error",
            NoticeLevel::Error,
            "Compaction failed: summary failed",
        ),
        (
            "/compact",
            "response_error",
            NoticeLevel::Error,
            "Compaction failed: nothing to compact",
        ),
    ] {
        assert_eq!(
            session.send_turn(normal_input(command)).unwrap(),
            TurnReceipt::Handled
        );
        assert!(matches!(
            session.send_turn(normal_input("/compact")),
            Err(HarnessError::InvalidArgument(_))
        ));
        session
            .send_extension(
                "pi.rpc",
                json!({ "type": "test_finish_compact", "outcome": outcome }),
            )
            .unwrap();
        let seen = drain_until_idle("pi", &events);
        assert_eq!(
            seen.iter()
                .filter(|event| matches!(event, HarnessEvent::Notice { .. }))
                .collect::<Vec<_>>(),
            [&HarnessEvent::Notice {
                level,
                message: message.into()
            }]
        );
        assert!(!seen.iter().any(|event| matches!(
            event,
            HarnessEvent::TurnStarted { .. } | HarnessEvent::TurnFinished { .. }
        )));
        assert!(events.try_recv().is_err(), "duplicate events after Idle");
    }
    let calls: Vec<_> = wire_frames(cwd.path())
        .into_iter()
        .filter(|frame| frame["type"] == "compact")
        .collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[0]["customInstructions"],
        "Focus on tests\nand failures"
    );
    assert!(
        calls[1..]
            .iter()
            .all(|frame| frame.get("customInstructions").is_none())
    );

    assert!(matches!(
        session.send_turn(normal_input("continue")),
        Ok(TurnReceipt::Started { .. })
    ));
    while !matches!(
        events.recv_timeout(Duration::from_secs(10)).unwrap(),
        HarnessEvent::TurnStarted { .. }
    ) {}
    assert!(matches!(
        session.send_turn(normal_input("/compact")),
        Err(HarnessError::InvalidArgument(_))
    ));
}

#[test]
fn codex_compact_uses_its_own_rpc_without_creating_a_minah_turn() {
    let provider = CodexProvider::with_config(CodexConfig {
        binary: FAKE_AGENT.into(),
    });
    let cwd = tempdir().unwrap();
    let (session, events) = open_with(
        &provider,
        cwd.path(),
        None,
        &[],
        &[("RECORD_WIRE", "1"), ("INTERRUPT", "1")],
        &[],
    );
    drain_until_idle("codex", &events);
    assert!(
        matches!(session.send_turn(normal_input("/compact focus on tests")), Err(HarnessError::InvalidArgument(message)) if message == "codex /compact does not accept custom instructions")
    );
    assert!(matches!(
        session.send_turn(normal_input("work")),
        Ok(TurnReceipt::Started { .. })
    ));
    assert!(
        matches!(session.send_turn(normal_input("/compact")), Err(HarnessError::InvalidArgument(message)) if message == "a codex turn is already in flight; wait for it to finish before compacting")
    );
    session.interrupt().unwrap();
    drain_until_idle("codex", &events);

    assert_eq!(
        session.send_turn(normal_input("/compact  ")).unwrap(),
        TurnReceipt::Handled
    );
    assert_eq!(
        drain_until_idle("codex", &events),
        [
            HarnessEvent::SessionStateChanged {
                state: SessionState::Running
            },
            HarnessEvent::Notice {
                level: NoticeLevel::Info,
                message: "Codex compacted the conversation context".into()
            },
            HarnessEvent::SessionStateChanged {
                state: SessionState::Idle
            },
        ]
    );
    let compact: Vec<_> = wire_frames(cwd.path())
        .into_iter()
        .filter(|frame| frame["method"] == "thread/compact/start")
        .collect();
    assert_eq!(compact.len(), 1);
    assert_eq!(compact[0]["params"], json!({ "threadId": "s" }));
    assert!(matches!(
        session.send_turn(normal_input("continue")),
        Ok(TurnReceipt::Started { .. })
    ));
}

#[test]
fn turn_interrupt_active() {
    for_each_provider(&[("INTERRUPT", "1")], &[], |who, _cwd, session, events| {
        drain_until_idle(who, &events);
        let receipt = session.send_turn(normal_input("work")).unwrap();
        let turn_id = receipt
            .turn_id()
            .unwrap_or_else(|| panic!("{who}: expected Started receipt, got {receipt:?}"))
            .clone();

        loop {
            if let HarnessEvent::TurnStarted { turn_id: started } =
                events.recv_timeout(Duration::from_secs(10)).unwrap()
            {
                assert_eq!(started, turn_id, "{who}");
                break;
            }
        }

        session.interrupt().unwrap();
        let seen = drain_until_idle(who, &events);
        let finished: Vec<_> = seen
            .iter()
            .filter_map(|event| match event {
                HarnessEvent::TurnFinished {
                    turn_id, status, ..
                } => Some((turn_id.clone(), *status)),
                _ => None,
            })
            .collect();
        assert_eq!(
            finished,
            vec![(turn_id, TurnStatus::Cancelled)],
            "{who}: {seen:?}"
        );
        assert!(
            !seen.iter().any(|event| matches!(
                event,
                HarnessEvent::SessionStateChanged {
                    state: SessionState::Error
                }
            )),
            "{who}: unexpected Error state after interrupt: {seen:?}"
        );
    });
}

#[test]
fn turn_interrupt_idle_idempotent() {
    for_each_provider(&[("INTERRUPT", "1")], &[], |who, _cwd, session, events| {
        drain_until_idle(who, &events);
        session.interrupt().unwrap();

        let deadline = Instant::now() + Duration::from_millis(150);
        let mut stray = Vec::new();
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match events.recv_timeout(remaining) {
                Ok(event) => stray.push(event),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("{who}: event stream closed on idle interrupt");
                }
            }
        }
        assert!(
            !stray.iter().any(|event| matches!(
                event,
                HarnessEvent::TurnStarted { .. } | HarnessEvent::TurnFinished { .. }
            )),
            "{who}: idle interrupt produced spurious turn events: {stray:?}"
        );
    });
}

#[test]
fn turn_submit_after_interrupt() {
    for_each_provider(&[("INTERRUPT", "1")], &[], |who, _cwd, session, events| {
        drain_until_idle(who, &events);
        session.send_turn(normal_input("first")).unwrap();
        loop {
            if matches!(
                events.recv_timeout(Duration::from_secs(10)).unwrap(),
                HarnessEvent::TurnStarted { .. }
            ) {
                break;
            }
        }

        session.interrupt().unwrap();
        let after_cancel = drain_until_idle(who, &events);
        assert!(
            after_cancel.iter().any(|event| matches!(
                event,
                HarnessEvent::TurnFinished {
                    status: TurnStatus::Cancelled,
                    ..
                }
            )),
            "{who}: {after_cancel:?}"
        );

        let receipt = session.send_turn(normal_input("second")).unwrap();
        let next_id = match receipt {
            TurnReceipt::Started { turn_id } => turn_id,
            other => panic!("{who}: expected Started receipt after interrupt, got {other:?}"),
        };
        let started = loop {
            if let HarnessEvent::TurnStarted { turn_id } =
                events.recv_timeout(Duration::from_secs(10)).unwrap()
            {
                break turn_id;
            }
        };
        assert_eq!(started, next_id, "{who}");
    });
}

#[test]
fn turn_steer_receipts() {
    for provider in providers(Path::new(FAKE_AGENT)) {
        let who = provider.id().as_str();
        let caps = provider.capabilities();
        let cwd = tempdir().unwrap();
        let (session, events) = open_with(provider.as_ref(), cwd.path(), None, &[], &[], &[]);
        drain_until_idle(who, &events);

        let started = session.send_turn(normal_input("initial")).unwrap();
        let active_turn_id = started.turn_id().unwrap().clone();
        loop {
            if matches!(
                events.recv_timeout(Duration::from_secs(10)).unwrap(),
                HarnessEvent::TurnStarted { .. }
            ) {
                break;
            }
        }

        let steer_res = session.send_turn(TurnInput {
            blocks: vec![ContentBlock::Text {
                text: "nudge".into(),
            }],
            mode: TurnMode::Steer,
        });
        if caps.supports_steer {
            let receipt = steer_res.unwrap_or_else(|err| panic!("{who}: steer failed: {err}"));
            match who {
                "pi" => assert_eq!(receipt, TurnReceipt::Queued, "{who}"),
                "codex" => {
                    assert_eq!(
                        receipt,
                        TurnReceipt::Steered {
                            turn_id: active_turn_id.clone(),
                        },
                        "{who}"
                    );
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let steers = loop {
                        let text =
                            fs::read_to_string(cwd.path().join("steers.txt")).unwrap_or_default();
                        if text.ends_with('\n') {
                            break text;
                        }
                        assert!(Instant::now() < deadline, "codex: steer frame not recorded");
                        std::thread::sleep(Duration::from_millis(10));
                    };
                    let expected = format!(r#""expectedTurnId":"{}""#, active_turn_id.as_str());
                    assert!(
                        steers.contains(&expected),
                        "codex: missing {expected} in {steers}"
                    );
                }
                other => panic!("unexpected steer-capable provider {other}"),
            }
        } else {
            assert!(
                matches!(steer_res, Err(HarnessError::Unsupported(_))),
                "{who}: expected Unsupported for steer, got {steer_res:?}"
            );
        }

        let follow_up_res = session.send_turn(TurnInput {
            blocks: vec![ContentBlock::Text {
                text: "later".into(),
            }],
            mode: TurnMode::FollowUp,
        });
        if caps.supports_follow_up {
            assert_eq!(follow_up_res.unwrap(), TurnReceipt::Queued, "{who}");
        } else {
            assert!(
                matches!(follow_up_res, Err(HarnessError::Unsupported(_))),
                "{who}: expected Unsupported for follow_up, got {follow_up_res:?}"
            );
        }

        session.close().unwrap();
    }
}

#[test]
fn interaction_retry_on_invalid() {
    for_each_provider(&[("ASK", "1")], &[], |who, cwd, session, events| {
        if who == "pi" {
            return;
        }
        session.send_turn(normal_input("hi")).unwrap();
        let id = loop {
            match events.recv_timeout(Duration::from_secs(10)) {
                Ok(HarnessEvent::InteractionRequested(request)) => break request.id,
                Ok(_) => {}
                Err(err) => panic!("{who}: no interaction: {err}"),
            }
        };
        let respond = |answer| {
            session.respond_interaction(InteractionResponse {
                id: id.clone(),
                answer,
            })
        };

        let rejected = respond(InteractionAnswer::Text {
            value: "yes".into(),
        });
        assert!(
            matches!(rejected, Err(HarnessError::InvalidArgument(_))),
            "{who}: {rejected:?}"
        );

        let confirm = || respond(InteractionAnswer::Confirmed { confirmed: true });
        let results = std::thread::scope(|scope| {
            let threads = [scope.spawn(confirm), scope.spawn(confirm)];
            threads.map(|t| t.join().unwrap())
        });
        assert_eq!(
            results.iter().filter(|r| r.is_ok()).count(),
            1,
            "{who}: {results:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let replies = loop {
            let text = fs::read_to_string(cwd.join("replies.txt")).unwrap_or_default();
            if text.ends_with('\n') {
                break text;
            }
            assert!(Instant::now() < deadline, "{who}: no reply was written");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(replies.lines().count(), 1, "{who}: {replies}");
        let approval = match who {
            "acp" => r#""optionId":"once""#,
            "codex" => r#""decision":"accept""#,
            _ => r#""behavior":"allow""#,
        };
        assert!(replies.contains(approval), "{who}: {replies}");

        let mut resolved = 0;
        while let Ok(event) = events.try_recv() {
            resolved += usize::from(matches!(event, HarnessEvent::InteractionResolved { .. }));
        }
        assert_eq!(resolved, 1, "{who}");
    });
}

#[test]
fn interaction_server_cancel() {
    for_each_provider(
        &[("ASK", "1"), ("WITHDRAW", "1")],
        &[],
        |who, _cwd, session, events| {
            if !matches!(who, "codex" | "claude") {
                return;
            }
            drain_until_idle(who, &events);
            session.send_turn(normal_input("hi")).unwrap();

            let requested_id = loop {
                match events.recv_timeout(Duration::from_secs(10)) {
                    Ok(HarnessEvent::InteractionRequested(request)) => break request.id,
                    Ok(_) => {}
                    Err(err) => panic!("{who}: no interaction requested: {err}"),
                }
            };
            let resolved_id = loop {
                match events.recv_timeout(Duration::from_secs(10)) {
                    Ok(HarnessEvent::InteractionResolved { id }) => break id,
                    Ok(_) => {}
                    Err(err) => panic!("{who}: no InteractionResolved after cancel: {err}"),
                }
            };
            assert_eq!(resolved_id, requested_id, "{who}");

            let late = session.respond_interaction(InteractionResponse {
                id: requested_id,
                answer: InteractionAnswer::Confirmed { confirmed: true },
            });
            assert!(
                matches!(late, Err(HarnessError::InvalidArgument(_))),
                "{who}: expected InvalidArgument for withdrawn interaction, got {late:?}"
            );
        },
    );
}

#[test]
fn lifecycle_process_cleanup() {
    for_each_provider(&[], &[], |who, cwd, session, _events| {
        let tool = tool_pid(cwd);
        assert!(is_alive(tool), "{who}");
        session.close().unwrap();
        assert_gone(who, tool);
    });
    for_each_provider(&[], &[], |who, cwd, session, _events| {
        let tool = tool_pid(cwd);
        drop(session);
        assert_gone(who, tool);
    });
}

#[test]
fn lifecycle_terminate_fast() {
    for_each_provider(
        &[("IGNORE_TERM", "1")],
        &[],
        |who, cwd, session, _events| {
            let tool = tool_pid(cwd);
            let started = Instant::now();
            session.terminate().unwrap();
            assert!(started.elapsed() < Duration::from_secs(2), "{who}");
            assert_gone(who, tool);
        },
    );
}

#[test]
fn lifecycle_close_ends_stream() {
    type End = fn(&dyn HarnessSession) -> Result<(), HarnessError>;
    let ends: [End; 2] = [|session| session.close(), |session| session.terminate()];
    for end in ends {
        for_each_provider(&[], &[], |who, _cwd, session, events| {
            end(session.as_ref()).unwrap();
            let mut last = None;
            let ended = loop {
                match events.recv_timeout(Duration::from_secs(5)) {
                    Ok(event) => last = Some(event),
                    Err(err) => break err,
                }
            };
            assert_eq!(ended, RecvTimeoutError::Disconnected, "{who}");
            assert_eq!(
                last,
                Some(HarnessEvent::SessionStateChanged {
                    state: SessionState::Closed
                }),
                "{who}"
            );
            drop(session);
        });
    }
}

/// Leaves the pipe full but its lock free: the next write blocks however short it is.
#[cfg(target_os = "linux")]
fn fill_acp_stdin(session: &dyn HarnessSession, cwd: &Path) {
    use std::os::fd::AsRawFd;
    let prompt = |text: String| {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session.session_id().as_str(),
                "prompt": [{ "type": "text", "text": text }],
            }
        })
    };
    let agent = fs::read_to_string(cwd.join("agent.pid")).unwrap();
    let stdin = fs::File::open(format!("/proc/{}/fd/0", agent.trim())).unwrap();
    let capacity = unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_GETPIPE_SZ) };
    let capacity = usize::try_from(capacity).unwrap();
    let newline = 1;
    let text = "a".repeat(capacity - newline - prompt(String::new()).to_string().len());
    session.send_turn(normal_input(&text)).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn lifecycle_close_never_blocks() {
    type End = fn(Box<dyn HarnessSession>);
    let ends: [(&str, End); 3] = [
        ("terminate", |session| session.terminate().unwrap()),
        ("close", |session| session.close().unwrap()),
        ("drop", |session| drop(session)),
    ];
    for (how, end) in ends {
        for_each_provider(&[("STALL", "1")], &[], |who, cwd, session, _events| {
            if who != "acp" {
                return;
            }
            let tool = tool_pid(cwd);
            let (done, ended) = std::sync::mpsc::channel();
            let dir = cwd.to_owned();
            std::thread::spawn(move || {
                fill_acp_stdin(session.as_ref(), &dir);
                end(session);
                let _ = done.send(());
            });
            assert!(
                ended.recv_timeout(Duration::from_secs(5)).is_ok(),
                "{how} is stuck"
            );
            assert_gone(who, tool);
        });
    }
}

#[test]
fn lifecycle_crash_turn_failure() {
    for_each_provider(&[("CRASH", "1")], &[], |who, _cwd, session, events| {
        let sent = session.send_turn(normal_input("hi"));

        let mut seen = Vec::new();
        loop {
            match events.recv_timeout(Duration::from_secs(10)) {
                Ok(event) => seen.push(event),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("{who}: stream stayed open: {seen:?}"),
            }
        }
        let finished: Vec<_> = seen
            .iter()
            .filter_map(|event| match event {
                HarnessEvent::TurnFinished {
                    turn_id, status, ..
                } => Some((turn_id.clone(), *status)),
                _ => None,
            })
            .collect();
        assert_eq!(finished.len(), 1, "{who}: {seen:?}");
        assert_eq!(finished[0].1, TurnStatus::Failed, "{who}");
        if let Ok(receipt) = sent {
            assert_eq!(Some(&finished[0].0), receipt.turn_id(), "{who}");
        }
        assert!(
            seen.iter().any(|event| matches!(
                event,
                HarnessEvent::Notice {
                    level: NoticeLevel::Error,
                    ..
                }
            )),
            "{who}"
        );
        assert_eq!(
            seen.last(),
            Some(&HarnessEvent::SessionStateChanged {
                state: SessionState::Error
            }),
            "{who}"
        );
    });
}

#[test]
fn lifecycle_crash_fails_calls_fast() {
    for_each_provider(&[("CRASH", "1")], &[], |who, cwd, session, events| {
        let _ = session.send_turn(normal_input("hi"));
        loop {
            match events.recv_timeout(Duration::from_secs(10)) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("{who}: stream stayed open after crash"),
            }
        }

        let started = Instant::now();
        assert!(
            session.send_turn(normal_input("after crash")).is_err(),
            "{who}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{who}");
        drop(session);
        assert_gone(who, tool_pid(cwd));
    });
}

static LOGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct LogBuffer;

impl io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LOGS.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn lifecycle_credential_redaction() {
    // Global, because the reader threads log too.
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(|| LogBuffer)
        .init();
    let secret = |key: &str, value: &str| BTreeMap::from([(key.to_owned(), value.to_owned())]);
    let servers = [
        McpServerConfig::Http {
            name: "web".into(),
            url: "http://localhost".into(),
            headers: secret("Authorization", "marker-header"),
        },
        McpServerConfig::Stdio {
            name: "local".into(),
            command: "true".into(),
            args: Vec::new(),
            env: secret("TOKEN", "marker-env"),
        },
    ];
    for_each_provider_with_mcp(&servers, &[], &[], |_, _, session, _events| {
        session.close().unwrap();
    });
    let logs = String::from_utf8(LOGS.lock().unwrap().clone()).unwrap();
    for target in ["minah.pi", "minah.acp", "minah.claude", "minah.codex"] {
        assert!(logs.contains(target), "{target} logged nothing");
    }
    for marker in ["marker-header", "marker-env"] {
        let leaks: Vec<_> = logs.lines().filter(|l| l.contains(marker)).collect();
        assert!(leaks.is_empty(), "{leaks:#?}");
    }
}

#[test]
fn session_idle_means_settled() {
    for_each_provider(&[("SETTLE", "1")], &[], |who, _cwd, session, events| {
        drain_until_idle(who, &events);

        for round in ["first", "second"] {
            let receipt = session.send_turn(normal_input(round)).unwrap();
            let turn_id = match receipt {
                TurnReceipt::Started { turn_id } => turn_id,
                other => panic!("{who} ({round}): expected Started receipt, got {other:?}"),
            };
            let seen = drain_until_idle(who, &events);

            let started_pos = seen
                .iter()
                .position(|event| {
                    matches!(event, HarnessEvent::TurnStarted { turn_id: id } if id == &turn_id)
                })
                .unwrap_or_else(|| panic!("{who} ({round}): missing TurnStarted: {seen:?}"));
            let finished_pos = seen
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        HarnessEvent::TurnFinished {
                            turn_id: id,
                            status: TurnStatus::Completed,
                            ..
                        } if id == &turn_id
                    )
                })
                .unwrap_or_else(|| panic!("{who} ({round}): missing TurnFinished: {seen:?}"));
            let idle_pos = seen.len() - 1;
            assert!(
                started_pos < finished_pos && finished_pos < idle_pos,
                "{who} ({round}): expected TurnStarted < TurnFinished < Idle, got {seen:?}"
            );
        }
    });
}
