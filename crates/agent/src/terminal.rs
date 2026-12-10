//! Reading a secret typed or pasted at a terminal, with echo off, for
//! `save-token`.
//!
//! No way out of the prompt leaves the terminal with echo off. On success,
//! on an error and at end of input, a guard puts the settings back. For
//! SIGINT, SIGQUIT, SIGTERM and SIGHUP, handlers are installed before the
//! settings are touched; one puts them back, if they were changed, and
//! exits as the signal would have. SIGTSTP (Ctrl+Z) is ignored, so the
//! prompt is never suspended with echo off. In a container the agent is
//! process 1, which the kernel would not stop for these signals without a
//! handler anyway.
//!
//! The settings are changed and the change recorded under one lock, and a
//! handler takes the same lock before it puts them back and exits. So a
//! signal lands either before echo goes off, and the process exits leaving
//! the settings alone, or after the change is recorded, and they are put
//! back first: never in between.

use std::io::{self, BufRead, Read, Write};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};

use rustix::process::Signal;
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};
use tokio::signal::unix::SignalKind;

/// The settings to put back while echo is off; `None` otherwise.
static SAVED: Mutex<Option<Termios>> = Mutex::new(None);

fn saved() -> MutexGuard<'static, Option<Termios>> {
    SAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Puts the saved settings back, if echo is off.
fn restore(saved: &mut Option<Termios>) {
    if let Some(termios) = saved.take() {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &termios);
    }
}

/// Shows `prompt` on standard error and reads one line, of at most
/// `limit` bytes and one more, from standard input, a terminal, without
/// echoing it. The line keeps its newline, if it had one.
pub fn read_secret_line(prompt: &str, limit: u64) -> io::Result<Vec<u8>> {
    watch_signals()?;
    let _restore = Restore;
    {
        let mut saved = saved();
        let stdin = io::stdin();
        let settings = tcgetattr(&stdin)?;
        let mut quiet = settings.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        // Enter still moves to the next line.
        quiet.local_modes.insert(LocalModes::ECHONL);
        // Recorded first, so a failed change is still undone.
        *saved = Some(settings);
        tcsetattr(&stdin, OptionalActions::Now, &quiet)?;
    }

    let mut stderr = io::stderr();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;
    let mut line = Vec::new();
    io::stdin()
        .lock()
        .take(limit + 1)
        .read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        // Ended without Enter, such as by Ctrl-D: end the prompt's line.
        let _ = writeln!(stderr);
    }
    Ok(line)
}

/// Puts the settings back when dropped: on success, an error or a panic.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        restore(&mut saved());
    }
}

/// Starts a thread that handles SIGINT, SIGQUIT, SIGTERM and SIGHUP, and
/// ignores SIGTSTP, for the rest of the process. Returns once every
/// handler is in place.
fn watch_signals() -> io::Result<()> {
    let (ready, is_ready) = mpsc::channel::<io::Result<()>>();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        runtime.block_on(async move {
            let handler =
                |signal: Signal| tokio::signal::unix::signal(SignalKind::from_raw(signal.as_raw()));
            let handlers = (|| {
                Ok::<_, io::Error>((
                    handler(Signal::INT)?,
                    handler(Signal::QUIT)?,
                    handler(Signal::TERM)?,
                    handler(Signal::HUP)?,
                    handler(Signal::TSTP)?,
                ))
            })();
            let (mut interrupt, mut quit, mut terminate, mut hangup, mut stop) = match handlers {
                Ok(handlers) => handlers,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let _ = ready.send(Ok(()));
            let received = loop {
                tokio::select! {
                    _ = interrupt.recv() => break Signal::INT,
                    _ = quit.recv() => break Signal::QUIT,
                    _ = terminate.recv() => break Signal::TERM,
                    _ = hangup.recv() => break Signal::HUP,
                    // Ctrl+Z: not suspended with echo off.
                    _ = stop.recv() => {}
                }
            };
            // The lock is held to the end: echo cannot go off after this,
            // and the settings are back if it had.
            let mut saved = saved();
            restore(&mut saved);
            // Not `eprintln!`, which panics if standard error is closed,
            // and the exit below must happen.
            let _ = writeln!(io::stderr());
            // 128 plus the signal's number, as a shell reports it.
            std::process::exit(128 + received.as_raw());
        });
    });
    is_ready
        .recv()
        .map_err(|_| io::Error::other("could not watch for signals"))?
}
