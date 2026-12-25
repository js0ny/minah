#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use minah::providers::acp::{AcpProvider, AcpProviderConfig};
use minah::providers::claude::{ClaudeConfig, ClaudeProvider};
use minah::providers::codex::{CodexConfig, CodexProvider};
use minah::providers::pi::PiProvider;
use minah::*;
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
        let (session, events) = provider
            .open_session(SessionSpec {
                cwd: cwd.path().to_path_buf(),
                resume: None,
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
            .unwrap_or_else(|err| panic!("{}: {err}", provider.id()));
        check(provider.id().as_str(), cwd.path(), session, events);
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
fn spec_env_is_injected_after_inherited_variables_are_removed() {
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
fn ending_a_session_leaves_no_tool_processes() {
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
fn terminate_is_prompt_even_when_sigterm_is_ignored() {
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
fn a_crash_mid_turn_fails_the_turn_and_ends_the_event_stream() {
    for_each_provider(&[("CRASH", "1")], &[], |who, cwd, session, events| {
        let input = || TurnInput {
            blocks: vec![ContentBlock::Text { text: "hi".into() }],
            mode: TurnMode::Normal,
        };
        let sent = session.send_turn(input());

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

        let started = Instant::now();
        assert!(session.send_turn(input()).is_err(), "{who}");
        assert!(started.elapsed() < Duration::from_secs(5), "{who}");
        drop(session);
        assert_gone(who, tool_pid(cwd));
    });
}

#[test]
fn a_rejected_answer_keeps_the_request_and_only_one_valid_answer_consumes_it() {
    for_each_provider(&[("ASK", "1")], &[], |who, cwd, session, events| {
        if who == "pi" {
            return;
        }
        session
            .send_turn(TurnInput {
                blocks: vec![ContentBlock::Text { text: "hi".into() }],
                mode: TurnMode::Normal,
            })
            .unwrap();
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
fn a_codex_turn_that_completes_at_once_does_not_block_the_next() {
    for_each_provider(&[("QUICK", "1")], &[], |who, _cwd, session, events| {
        if who != "codex" {
            return;
        }
        for _ in 0..200 {
            let receipt = session
                .send_turn(TurnInput {
                    blocks: vec![ContentBlock::Text { text: "hi".into() }],
                    mode: TurnMode::Normal,
                })
                .unwrap();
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
fn debug_logs_never_show_mcp_credentials() {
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
    session
        .send_turn(TurnInput {
            blocks: vec![ContentBlock::Text { text }],
            mode: TurnMode::Normal,
        })
        .unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn ending_an_acp_session_never_waits_for_a_full_pipe() {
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
fn ending_a_session_that_is_still_held_ends_the_event_stream() {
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

#[test]
fn pi_receipts_only_name_turns_that_events_will_carry() {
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
