//! Maps client errors to a [`Failure`] kind, dropping their text.

use std::error::Error;
use std::io;

use uptimeworker_core::Failure;

use crate::resolve::{Blocked, DnsFailed};

/// The failure kind for a request or body error.
pub(crate) fn classify(error: &reqwest::Error) -> Failure {
    let mut next: Option<&(dyn Error + 'static)> = Some(error);
    let mut by_io_kind = None;
    while let Some(err) = next {
        if let Some(failure) = recognise(err) {
            return failure;
        }
        next = match err.downcast_ref::<io::Error>() {
            // A custom io::Error's source() skips its payload, which can be
            // another io::Error around the error that says what went wrong.
            Some(io) => {
                by_io_kind = by_io_kind.or(from_io_kind(io.kind()));
                io.get_ref().map(|inner| inner as &(dyn Error + 'static))
            }
            None => err.source(),
        };
    }
    if let Some(failure) = by_io_kind {
        return failure;
    }
    if error.is_timeout() {
        Failure::Timeout
    } else if error.is_connect() {
        Failure::Connect
    } else if error.is_redirect() {
        Failure::Redirect
    } else {
        Failure::Protocol
    }
}

fn recognise(err: &(dyn Error + 'static)) -> Option<Failure> {
    if err.is::<Blocked>() {
        Some(Failure::BlockedAddress)
    } else if err.is::<DnsFailed>() {
        Some(Failure::Dns)
    } else if err.is::<rustls::Error>() {
        Some(Failure::Tls)
    } else if let Some(hyper) = err.downcast_ref::<hyper::Error>() {
        if hyper.is_incomplete_message() {
            // The server closed the connection without a response.
            Some(Failure::Connect)
        } else if hyper.is_parse() || hyper.is_parse_status() {
            Some(Failure::Protocol)
        } else if hyper.is_timeout() {
            Some(Failure::Timeout)
        } else {
            None
        }
    } else {
        None
    }
}

fn from_io_kind(kind: io::ErrorKind) -> Option<Failure> {
    use io::ErrorKind::*;
    match kind {
        TimedOut => Some(Failure::Timeout),
        ConnectionRefused | ConnectionReset | ConnectionAborted | NotConnected | BrokenPipe
        | AddrNotAvailable | HostUnreachable | NetworkUnreachable | NetworkDown | UnexpectedEof => {
            Some(Failure::Connect)
        }
        _ => None,
    }
}
