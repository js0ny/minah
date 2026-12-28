use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;

use chrono::{SecondsFormat, Utc};
use clap::{ArgAction, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

use minah::{
    ForkSource, HarnessError, ProviderId, SessionFilter, SessionId, SessionSpec, StdioCommand,
    StdioEnvelope, TurnId, default_registry,
};

#[derive(Debug, Parser)]
#[command(name = "minah", version, about = "Minah Is Not A Harness")]
struct Cli {
    #[arg(short = 'v', long = "verbose", action = ArgAction::Count, global = true, help = "Increase log verbosity (-v info, -vv debug)")]
    verbose: u8,

    #[arg(short = 'q', long = "quiet", action = ArgAction::Count, global = true, help = "Reduce output (-q errors only, -qq suppress all output)")]
    quiet: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
#[allow(
    clippy::large_enum_variant,
    reason = "The CLI is parsed once per process"
)]
enum Commands {
    /// Check provider availability and capabilities
    Probe {
        #[arg(long = "provider", help = "Probe a single provider by id")]
        provider: Option<String>,

        #[arg(long = "json", help = "Emit machine-readable JSON to stdout")]
        json: bool,
    },

    /// Inspect persisted provider sessions
    Session {
        #[command(subcommand)]
        command: SessionCommands,
    },

    /// Run a JSONL stdio bridge for a live provider session
    #[command(visible_alias = "open")]
    Stdio {
        #[arg(
            long = "provider",
            help = "Provider id (e.g. pi, antigravity, claude, codex)"
        )]
        provider: String,

        #[arg(long = "cwd", help = "Working directory for the session")]
        cwd: Option<PathBuf>,

        #[arg(long = "resume", help = "Existing session id to resume")]
        resume: Option<String>,

        #[arg(long, conflicts_with = "resume", help = "Existing session id to fork")]
        fork_from: Option<String>,

        #[arg(
            long,
            requires = "fork_from",
            help = "Last turn id to include in the fork"
        )]
        fork_at_turn: Option<String>,

        /// Append instructions to the default prompt
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        append_instructions: Option<String>,

        /// Include an additional absolute directory (repeatable)
        #[arg(long = "add-dir", value_name = "PATH")]
        additional_dirs: Vec<PathBuf>,

        #[arg(long = "model", help = "Model identifier")]
        model: Option<String>,

        #[arg(long = "mode", help = "Session mode identifier")]
        mode: Option<String>,

        #[arg(
            long = "provider-opts",
            help = "JSON object of provider-specific options"
        )]
        provider_opts: Option<String>,

        #[arg(long = "no-extensions", help = "Disable extension discovery (pi)")]
        no_extensions: bool,

        #[arg(
            long = "extension",
            help = "Explicit extension path to load (repeatable, pi)"
        )]
        extensions: Vec<String>,

        #[arg(long = "agent-dir", help = "Override agent config directory (pi)")]
        agent_dir: Option<PathBuf>,

        #[arg(long = "session-dir", help = "Override session storage directory (pi)")]
        session_dir: Option<PathBuf>,

        #[arg(
            long = "no-session",
            help = "Run an ephemeral session without saving (pi)"
        )]
        no_session: bool,
    },

    /// Generate shell completion scripts
    Completion {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Debug, Subcommand)]
enum SessionCommands {
    /// List native persisted sessions
    List {
        #[arg(long = "provider", help = "Provider id")]
        provider: String,

        #[arg(long = "cwd", help = "Filter sessions by working directory")]
        cwd: Option<PathBuf>,

        #[arg(long = "limit", help = "Maximum number of sessions to return")]
        limit: Option<usize>,

        #[arg(long = "json", help = "Emit machine-readable JSON to stdout")]
        json: bool,
    },

    /// Cold-read event history for a persisted session
    History {
        #[arg(long = "provider", help = "Provider id")]
        provider: String,

        #[arg(help = "Session identifier")]
        session_id: String,

        #[arg(long = "json", help = "Emit machine-readable JSON to stdout")]
        json: bool,
    },
}

struct MinahLogFormatter;

struct MessageVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl MessageVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: Vec::new(),
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push((field.name().to_owned(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else {
            self.fields
                .push((field.name().to_owned(), value.to_owned()));
        }
    }
}

impl<S, N> FormatEvent<S, N> for MinahLogFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false);
        let level = match *event.metadata().level() {
            Level::ERROR => "ERROR",
            Level::WARN => "WARN",
            Level::INFO => "INFO",
            Level::DEBUG => "DEBUG",
            Level::TRACE => "TRACE",
        };
        let target = event.metadata().target();
        let mut visitor = MessageVisitor::new();
        event.record(&mut visitor);

        write!(writer, "{ts} [{level}] {target} {}", visitor.message)?;
        for (k, v) in visitor.fields {
            write!(writer, " {k}={v}")?;
        }
        writeln!(writer)
    }
}

fn init_logging(verbose: u8, quiet: u8) {
    if quiet >= 2 {
        return;
    }
    let max_level = if quiet == 1 {
        LevelFilter::ERROR
    } else {
        match verbose {
            0 => LevelFilter::WARN,
            1 => LevelFilter::INFO,
            _ => LevelFilter::DEBUG,
        }
    };

    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_max_level(max_level)
        .event_format(MinahLogFormatter)
        .try_init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let suppress_all = cli.quiet >= 2;

    if cli.verbose > 0 && cli.quiet > 0 {
        if !suppress_all {
            eprintln!("error: --verbose and --quiet cannot be used together");
        }
        return ExitCode::from(2);
    }

    init_logging(cli.verbose, cli.quiet);

    match run(cli, suppress_all) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if !suppress_all {
                tracing::error!(target: "minah.cli", "{err}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, suppress_all: bool) -> Result<(), HarnessError> {
    let registry = default_registry();

    match cli.command {
        Commands::Probe { provider, json } => {
            let statuses = if let Some(id) = provider {
                let pid = ProviderId::new(id);
                let p = registry
                    .get(&pid)
                    .ok_or_else(|| HarnessError::ProviderNotFound(pid.to_string()))?;
                vec![p.probe()?]
            } else {
                let mut all = Vec::new();
                for p in registry.list() {
                    all.push(p.probe()?);
                }
                all
            };

            if !suppress_all {
                if json {
                    println!("{}", serde_json::to_string_pretty(&statuses)?);
                } else {
                    for s in statuses {
                        let status = if s.available {
                            "available"
                        } else {
                            "unavailable"
                        };
                        let version = s.version.as_deref().unwrap_or("-");
                        let detail = s.detail.as_deref().unwrap_or("");
                        println!("{}\t{}\t{}\t{}", s.provider_id, status, version, detail);
                    }
                }
            }
            Ok(())
        }

        Commands::Session { command } => match command {
            SessionCommands::List {
                provider,
                cwd,
                limit,
                json,
            } => {
                let pid = ProviderId::new(provider);
                let p = registry
                    .get(&pid)
                    .ok_or_else(|| HarnessError::ProviderNotFound(pid.to_string()))?;
                let filter = SessionFilter { cwd, limit };
                let sessions = p.list_native_sessions(&filter)?;

                if !suppress_all {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&sessions)?);
                    } else {
                        for s in sessions {
                            let updated = s
                                .updated_at
                                .as_deref()
                                .or(s.created_at.as_deref())
                                .unwrap_or("-");
                            let cwd_str = s
                                .cwd
                                .as_deref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "-".into());
                            let title = s.title.as_deref().unwrap_or("");
                            println!("{}\t{}\t{}\t{}", s.session_id, updated, cwd_str, title);
                        }
                    }
                }
                Ok(())
            }

            SessionCommands::History {
                provider,
                session_id,
                json,
            } => {
                let pid = ProviderId::new(provider);
                let p = registry
                    .get(&pid)
                    .ok_or_else(|| HarnessError::ProviderNotFound(pid.to_string()))?;
                let events = p.read_history(&SessionId::new(session_id))?;

                if !suppress_all {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&events)?);
                    } else {
                        for evt in events {
                            println!("{}", serde_json::to_string(&evt)?);
                        }
                    }
                }
                Ok(())
            }
        },

        Commands::Stdio {
            provider,
            cwd,
            resume,
            fork_from,
            fork_at_turn,
            append_instructions,
            additional_dirs,
            model,
            mode,
            provider_opts,
            no_extensions,
            extensions,
            agent_dir,
            session_dir,
            no_session,
        } => {
            let pid = ProviderId::new(provider);
            let p = registry
                .get(&pid)
                .ok_or_else(|| HarnessError::ProviderNotFound(pid.to_string()))?;
            let cwd = match cwd {
                Some(path) => path,
                None => std::env::current_dir()?,
            };

            let mut opts_val = match provider_opts {
                Some(raw) => serde_json::from_str::<Value>(&raw).map_err(|e| {
                    HarnessError::InvalidArgument(format!("invalid --provider-opts JSON: {e}"))
                })?,
                None => json!({}),
            };
            if let Some(obj) = opts_val.as_object_mut() {
                if no_extensions {
                    obj.insert("no_extensions".into(), Value::Bool(true));
                }
                if !extensions.is_empty() {
                    obj.insert("extensions".into(), json!(extensions));
                }
                if let Some(dir) = agent_dir {
                    obj.insert(
                        "agent_dir".into(),
                        Value::String(dir.to_string_lossy().into_owned()),
                    );
                }
                if let Some(dir) = session_dir {
                    obj.insert(
                        "session_dir".into(),
                        Value::String(dir.to_string_lossy().into_owned()),
                    );
                }
                if no_session {
                    obj.insert("no_session".into(), Value::Bool(true));
                }
            }

            let spec = SessionSpec {
                cwd,
                append_instructions,
                additional_dirs,
                resume: resume.map(SessionId::new),
                fork_from: fork_from.map(|id| ForkSource {
                    session_id: SessionId::new(id),
                    at_turn_id: fork_at_turn.map(TurnId::new),
                }),
                model,
                mode,
                mcp_servers: Vec::new(),
                provider_opts: opts_val,
                env: Default::default(),
                env_remove: Vec::new(),
            };

            let (session, events) = p.open_session(spec)?;
            let stdout_lock = Arc::new(Mutex::new(io::stdout()));

            let writer_stdout = Arc::clone(&stdout_lock);
            let event_thread = thread::spawn(move || {
                for event in events {
                    if suppress_all {
                        continue;
                    }
                    let envelope = StdioEnvelope::Event { event };
                    if write_envelope(&writer_stdout, &envelope).is_err() {
                        break;
                    }
                }
            });

            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let cmd: StdioCommand = match serde_json::from_str(trimmed) {
                    Ok(c) => c,
                    Err(err) => {
                        if !suppress_all {
                            let resp = StdioEnvelope::Response {
                                request_id: None,
                                ok: false,
                                data: None,
                                error: Some(format!("invalid command JSON: {err}")),
                            };
                            let _ = write_envelope(&stdout_lock, &resp);
                        }
                        continue;
                    }
                };

                let mut should_break = false;
                let (request_id, result): (Option<String>, Result<Option<Value>, HarnessError>) =
                    match cmd {
                        StdioCommand::SendTurn { request_id, input } => (
                            request_id,
                            session
                                .send_turn(input)
                                .and_then(|receipt| Ok(Some(serde_json::to_value(receipt)?))),
                        ),
                        StdioCommand::Interrupt { request_id } => {
                            (request_id, session.interrupt().map(|()| None))
                        }
                        StdioCommand::RespondInteraction {
                            request_id,
                            response,
                        } => (
                            request_id,
                            session.respond_interaction(response).map(|()| None),
                        ),
                        StdioCommand::UpdateConfig { request_id, patch } => {
                            (request_id, session.update_config(patch).map(|()| None))
                        }
                        StdioCommand::SendExtension {
                            request_id,
                            namespace,
                            payload,
                        } => (
                            request_id,
                            session.send_extension(&namespace, payload).map(Some),
                        ),
                        StdioCommand::Close { request_id } => {
                            should_break = true;
                            (request_id, session.close().map(|()| None))
                        }
                    };

                if !suppress_all {
                    let resp = match result {
                        Ok(data) => StdioEnvelope::Response {
                            request_id,
                            ok: true,
                            data,
                            error: None,
                        },
                        Err(err) => StdioEnvelope::Response {
                            request_id,
                            ok: false,
                            data: None,
                            error: Some(err.to_string()),
                        },
                    };
                    let _ = write_envelope(&stdout_lock, &resp);
                }

                if should_break {
                    break;
                }
            }

            let _ = session.close();
            drop(session);
            let _ = event_thread.join();
            Ok(())
        }

        Commands::Completion { shell } => {
            if !suppress_all {
                let mut cmd = Cli::command();
                clap_complete::generate(shell, &mut cmd, "minah", &mut io::stdout());
            }
            Ok(())
        }
    }
}

fn write_envelope(stdout: &Mutex<io::Stdout>, envelope: &StdioEnvelope) -> io::Result<()> {
    let line = serde_json::to_string(envelope)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut guard = stdout
        .lock()
        .map_err(|_| io::Error::other("stdout mutex poisoned"))?;
    writeln!(guard, "{line}")?;
    guard.flush()
}
