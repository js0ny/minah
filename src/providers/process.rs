use std::process::{Child, Command};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::contract::{HarnessEvent, SessionSpec};

const TERM_GRACE: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Makes the child lead its own process group, so that closing it reaches its tools too.
pub(crate) fn isolate(cmd: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    #[cfg(not(unix))]
    let _ = cmd;
}

pub(crate) fn configure(cmd: &mut Command, spec: &SessionSpec) {
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    cmd.envs(&spec.env);
    isolate(cmd);
}

/// Gives the child up to `exit_grace` to exit by itself, then ends whatever is left of its group.
pub(crate) fn shut_down(child: &mut Child, exit_grace: Duration) {
    let deadline = Instant::now() + exit_grace;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        thread::sleep(POLL_INTERVAL);
    }
    terminate_process_group(child);
}

/// `child` must have been spawned through `isolate`: its pid is taken to be its group's id.
pub(crate) fn terminate_process_group(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        let signal_group = |signal| unsafe { libc::kill(-pid, signal) } == 0;
        signal_group(libc::SIGTERM);
        let deadline = Instant::now() + TERM_GRACE;
        while Instant::now() < deadline {
            // An unreaped leader would keep its group alive.
            let _ = child.try_wait();
            if !signal_group(0) {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
        signal_group(libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The sending half of a session's event stream. Closing it ends the stream for the receiver
/// even while the ended session is still held and could be called.
#[derive(Clone)]
pub(crate) struct EventSink(Arc<Mutex<Option<mpsc::Sender<HarnessEvent>>>>);

pub(crate) struct StreamClosed;

impl EventSink {
    pub fn new(tx: mpsc::Sender<HarnessEvent>) -> Self {
        Self(Arc::new(Mutex::new(Some(tx))))
    }

    pub fn send(&self, event: HarnessEvent) -> Result<(), StreamClosed> {
        let guard = self.0.lock().map_err(|_| StreamClosed)?;
        let tx = guard.as_ref().ok_or(StreamClosed)?;
        tx.send(event).map_err(|_| StreamClosed)
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.0.lock() {
            guard.take();
        }
    }
}

/// The option names of a command line, for logs: the values may hold credentials.
pub(crate) fn option_names(args: &[String]) -> Vec<&str> {
    args.iter()
        .filter(|arg| arg.starts_with('-'))
        .map(|arg| arg.split_once('=').map_or(arg.as_str(), |(name, _)| name))
        .collect()
}

/// For a reader whose provider is gone, before it fails the pending calls: a dying process can
/// close stdout ahead of stdin, and a call written in between would wait for its full timeout.
pub(crate) fn refuse_writes<W>(stdin: &Mutex<Option<W>>) {
    if let Ok(mut stdin) = stdin.lock() {
        stdin.take();
    }
}
