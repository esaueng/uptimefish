//! `uptimefish-agent`: run checks inside a private network for an Uptime
//! Fish server, or check the configuration.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;
use uptimefish_agent::config::{
    CONFIG_VAR, Config, MAX_TOKEN_BYTES, SaveTokenError, read_token, save_token,
    token_file_location,
};
use uptimefish_agent::{Hooks, VERSION, init_logging, report, run};

/// Runs an Uptime Fish server's checks inside this network and pushes the
/// results back.
#[derive(Debug, Parser)]
#[command(name = "uptimefish-agent", version, about)]
struct Cli {
    /// The TOML config file. Without one, UPTIMEFISH_AGENT_<KEY>
    /// environment variables apply.
    #[arg(long, global = true, env = CONFIG_VAR, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the agent (the default).
    Run,
    /// Validate the configuration and the token file, and show the
    /// effective network policy, without contacting the server.
    CheckConfig,
    /// Read one token from standard input and save it as the token file.
    /// Needs no other setting. A token already there is kept unless
    /// --replace is given.
    SaveToken {
        /// Replace a token already saved, to rotate it.
        #[arg(long)]
        replace: bool,
    },
    /// Print the version.
    Version,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Run);
    if let Command::Version = command {
        println!("uptimefish-agent {VERSION}");
        return ExitCode::SUCCESS;
    }
    if let Command::SaveToken { replace } = command {
        return save_token_command(cli.config.as_deref(), replace);
    }
    let config = match Config::load(cli.config.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("error: invalid configuration: {}", report(&error));
            return ExitCode::FAILURE;
        }
    };
    if let Command::CheckConfig = command {
        return check_config(&config);
    }

    init_logging(&config.log);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: could not start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(async {
        let shutdown = CancellationToken::new();
        let mut signals = Signals::install().map_err(|e| format!("cannot handle signals: {e}"))?;
        let on_signal = shutdown.clone();
        tokio::spawn(async move {
            signals.recv().await;
            tracing::info!(
                "shutdown requested; pushing what is left. Signal again to stop at once"
            );
            on_signal.cancel();
            signals.recv().await;
            tracing::warn!("stopping at once");
            std::process::exit(1);
        });
        run(config, Hooks::default(), shutdown)
            .await
            .map_err(|e| report(&e))
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "exiting");
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Prints the effective configuration and policy. Reads the token file to
/// check it, but never prints the token.
fn check_config(config: &Config) -> ExitCode {
    println!("{config}");
    println!();
    println!("# network policy");
    for line in config.describe_network() {
        println!("#   {line}");
    }
    if config.is_insecure() {
        eprintln!(
            "warning: server_url is plain http: the token and results would cross the network \
             unencrypted. For local testing only"
        );
    }
    match read_token(&config.token_file) {
        Ok(_) => {
            eprintln!("token file OK");
            eprintln!("configuration OK");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {}", report(&error));
            ExitCode::FAILURE
        }
    }
}

/// Saves the token piped in. Never prints it.
fn save_token_command(config: Option<&std::path::Path>, replace: bool) -> ExitCode {
    use std::io::IsTerminal;

    let path = match token_file_location(config) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("error: invalid configuration: {}", report(&error));
            return ExitCode::FAILURE;
        }
    };
    let stdin = std::io::stdin();
    // At a terminal, as `docker run -it` gives it, the token is pasted at
    // a prompt with echo off, and one line is enough. Otherwise, as in a
    // pipe or a script, it is read to the end.
    let saved = if stdin.is_terminal() {
        read_from_terminal().and_then(|line| save_token(line.as_slice(), &path, replace))
    } else {
        save_token(stdin.lock(), &path, replace)
    };
    match saved {
        Ok(()) => {
            eprintln!("token saved to {}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {}", report(&error));
            ExitCode::FAILURE
        }
    }
}

/// One line from the terminal, not echoed.
#[cfg(unix)]
fn read_from_terminal() -> Result<Vec<u8>, SaveTokenError> {
    uptimefish_agent::terminal::read_secret_line("Paste the agent token: ", MAX_TOKEN_BYTES)
        .map_err(SaveTokenError::Input)
}

#[cfg(not(unix))]
fn read_from_terminal() -> Result<Vec<u8>, SaveTokenError> {
    Err(SaveTokenError::Input(std::io::Error::other(
        "cannot turn off echo here: pipe the token in instead",
    )))
}

/// SIGTERM and Ctrl-C (SIGINT).
struct Signals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl Signals {
    #[cfg(unix)]
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    #[cfg(not(unix))]
    fn install() -> std::io::Result<Self> {
        Ok(Self {})
    }

    #[cfg(unix)]
    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }

    #[cfg(not(unix))]
    async fn recv(&mut self) {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(%error, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_cli_is_well_formed() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["uptimefish-agent"]).unwrap();
        assert!(cli.command.is_none());
        let cli = Cli::try_parse_from(["uptimefish-agent", "check-config", "--config", "a.toml"])
            .unwrap();
        assert!(matches!(cli.command, Some(Command::CheckConfig)));
        let cli = Cli::try_parse_from(["uptimefish-agent", "save-token"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::SaveToken { replace: false })
        ));
        let cli = Cli::try_parse_from(["uptimefish-agent", "save-token", "--replace"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::SaveToken { replace: true })
        ));
        // save-token takes the token on standard input alone.
        assert!(Cli::try_parse_from(["uptimefish-agent", "save-token", "uwa_x"]).is_err());
        // There is no way to pass the token on the command line.
        assert!(Cli::try_parse_from(["uptimefish-agent", "--token", "uwa_x"]).is_err());
    }
}
