//! Reading a secret typed or pasted at a terminal, with echo off, for
//! `save-token`.
//!
//! The terminal's settings are put back when the line has been read, when
//! reading fails, and on SIGINT, SIGTERM or SIGHUP: a handler for those
//! puts them back and exits. In a container the agent is process 1, which
//! the kernel would not stop for Ctrl-C without a handler anyway.

use std::io::{self, BufRead, Read, Write};
use std::sync::mpsc;

use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};

/// Shows `prompt` on standard error and reads one line, of at most
/// `limit` bytes and one more, from standard input, a terminal, without
/// echoing it. The line keeps its newline, if it had one.
pub fn read_secret_line(prompt: &str, limit: u64) -> io::Result<Vec<u8>> {
    let stdin = io::stdin();
    let saved = tcgetattr(&stdin)?;
    let mut quiet = saved.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    // Enter still moves to the next line.
    quiet.local_modes.insert(LocalModes::ECHONL);
    restore_on_signal(saved.clone())?;
    let _restore = Restore(saved);
    tcsetattr(&stdin, OptionalActions::Now, &quiet)?;

    let mut stderr = io::stderr();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;
    let mut line = Vec::new();
    stdin.lock().take(limit + 1).read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        // Ended without Enter, such as by Ctrl-D: end the prompt's line.
        let _ = writeln!(stderr);
    }
    Ok(line)
}

/// Puts the terminal's settings back when dropped.
struct Restore(Termios);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}

/// Starts a thread that, on SIGINT, SIGTERM or SIGHUP, puts `saved` back
/// and exits as the signal would have. Returns once the handlers are in
/// place.
fn restore_on_signal(saved: Termios) -> io::Result<()> {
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
        let code = runtime.block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let handlers = (|| {
                Ok::<_, io::Error>((
                    signal(SignalKind::interrupt())?,
                    signal(SignalKind::terminate())?,
                    signal(SignalKind::hangup())?,
                ))
            })();
            let (mut interrupt, mut terminate, mut hangup) = match handlers {
                Ok(handlers) => handlers,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return None;
                }
            };
            let _ = ready.send(Ok(()));
            // 128 plus the signal's number, as a shell reports it.
            tokio::select! {
                _ = interrupt.recv() => Some(130),
                _ = terminate.recv() => Some(143),
                _ = hangup.recv() => Some(129),
            }
        });
        if let Some(code) = code {
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, &saved);
            eprintln!();
            std::process::exit(code);
        }
    });
    is_ready
        .recv()
        .map_err(|_| io::Error::other("could not watch for signals"))?
}
