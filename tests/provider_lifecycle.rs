#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use minah::providers::acp::{AcpProvider, AcpProviderConfig};
use minah::providers::claude::{ClaudeConfig, ClaudeProvider};
use minah::providers::codex::{CodexConfig, CodexProvider};
use minah::providers::pi::PiProvider;
use minah::*;
use tempfile::tempdir;

/// Answers every request of the four protocols alike, and dies on a prompt when `CRASH` is set. With `ASK`,
/// a prompt raises permission request 900 (not on pi) and its replies land in `replies.txt`.
const FAKE: &str = r#"#!/bin/sh
env > env.txt
[ -n "$IGNORE_TERM" ] && trap '' TERM
sleep 300 </dev/null >/dev/null 2>&1 &
echo $! > tool.pid
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"\(request_id\|id\)":"\{0,1\}\([^",}]*\)"\{0,1\}.*/\2/p')
  case "$line" in
    *'"type":"control_response"'*|*'"id":900'*) printf '%s\n' "$line" >> replies.txt; continue ;;
  esac
  case "$line" in
    *'"type":"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"'"$id"'","response":{}}}' ;;
    *'"method":"'*)
      [ -n "$id" ] || continue
      case "$line" in *'"session/prompt"'*) ;; *)
        echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"s","thread":{"id":"s"},"turn":{"id":"u"},"data":[]}}' ;;
      esac ;;
    *'"type":"user"'*) ;;
    *)
      echo '{"type":"response","id":"'"$id"'","success":true,"data":{"sessionId":"s"}}' ;;
  esac
  case "$line" in
    *'"type":"prompt"'*) echo '{"type":"turn_start"}' ;;
  esac
  case "$line" in
    *'"type":"prompt"'*|*'"session/prompt"'*|*'"turn/start"'*|*'"type":"user"'*)
      [ -n "$CRASH" ] && kill -9 $$ ;;
  esac
  [ -n "$ASK" ] || continue
  case "$line" in
    *'"session/prompt"'*)
      echo '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"options":[{"optionId":"always","name":"Always","kind":"allow_always"},{"optionId":"once","name":"Once","kind":"allow_once"}]}}' ;;
    *'"turn/start"'*)
      echo '{"id":900,"method":"item/commandExecution/requestApproval","params":{"command":"ls","turnId":"u","itemId":"i"}}' ;;
    *'"type":"user"'*)
      echo '{"type":"control_request","request_id":"900","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"i","input":{"command":"ls"}}}' ;;
  esac
done
"#;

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
    let bin = tempdir().unwrap();
    let binary = bin.path().join("fake-agent");
    fs::write(&binary, FAKE).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    for provider in providers(&binary) {
        let cwd = tempdir().unwrap();
        let (session, events) = provider
            .open_session(SessionSpec {
                cwd: cwd.path().to_path_buf(),
                resume: None,
                model: None,
                mode: None,
                mcp_servers: Vec::new(),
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
        if let Ok(turn_id) = sent {
            assert_eq!(finished[0].0, turn_id, "{who}");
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
