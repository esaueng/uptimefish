//! `uptimefish`: serve, migrate, create users and check the config.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use uptimefish_server::config::Purpose;
use uptimefish_server::config::env::CONFIG_VAR;
use uptimefish_server::server::{self, Hooks};
use uptimefish_server::{Config, VERSION, commands, logging, report};
use uptimefish_storage::Role;

/// Uptime monitoring in one binary.
#[derive(Debug, Parser)]
#[command(name = "uptimefish", version, about)]
struct Cli {
    /// The TOML config file. Without one, defaults and
    /// UPTIMEFISH_<SECTION>_<KEY> environment variables apply.
    #[arg(long, global = true, env = CONFIG_VAR, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the server and check engine (the default).
    Serve,
    /// Run database migrations and exit, even with [database] migrate =
    /// false.
    Migrate,
    /// Create a user in the default account. The password is read from
    /// UPTIMEFISH_PASSWORD, or asked for on a terminal.
    CreateUser {
        #[arg(long)]
        email: String,
        #[arg(long, value_enum)]
        role: RoleArg,
    },
    /// Validate the configuration and print it, with secrets hidden.
    CheckConfig,
    /// Print the version.
    Version,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RoleArg {
    Owner,
    Admin,
    Viewer,
}

impl From<RoleArg> for Role {
    fn from(role: RoleArg) -> Self {
        match role {
            RoleArg::Owner => Role::Owner,
            RoleArg::Admin => Role::Admin,
            RoleArg::Viewer => Role::Viewer,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Serve);
    if let Command::Version = command {
        println!("uptimefish {VERSION}");
        return ExitCode::SUCCESS;
    }
    // Commands that only use the database skip `[witness]`, whose token is
    // often readable by the service alone.
    let purpose = match command {
        Command::Migrate | Command::CreateUser { .. } => Purpose::Admin,
        Command::Serve | Command::CheckConfig | Command::Version => Purpose::Serve,
    };
    let config = match Config::load_for(purpose, cli.config.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("error: invalid configuration: {}", report(&error));
            return ExitCode::FAILURE;
        }
    };
    if let Command::CheckConfig = command {
        return match commands::check_config(&config) {
            Ok(toml) => {
                println!("{toml}");
                eprintln!("configuration OK");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("error: {}", report(&error));
                ExitCode::FAILURE
            }
        };
    }

    logging::init(&config.log);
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
        match command {
            Command::Serve => serve(&config).await,
            Command::Migrate => commands::migrate(&config).await.map_err(|e| report(&e)),
            Command::CreateUser { email, role } => {
                let user = commands::create_user(&config, &email, role.into())
                    .await
                    .map_err(|e| report(&e))?;
                println!("created {} user {}", user.role, user.email);
                Ok(())
            }
            Command::CheckConfig | Command::Version => Ok(()),
        }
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

async fn serve(config: &Config) -> Result<(), String> {
    tracing::info!(version = VERSION, "starting uptimefish");
    // Installed before listening, so a signal sent once the server answers
    // is always handled gracefully.
    let mut signals = Signals::install().map_err(|e| format!("cannot handle signals: {e}"))?;
    let running = server::start(config, Hooks::default())
        .await
        .map_err(|e| report(&e))?;
    let shutdown = running.shutdown_token();
    tokio::spawn(async move {
        tokio::select! {
            () = signals.recv() => {
                tracing::info!("shutdown requested; press Ctrl-C again to stop at once");
                shutdown.cancel();
            }
            () = shutdown.cancelled() => return,
        }
        signals.recv().await;
        tracing::warn!("stopping at once");
        std::process::exit(1);
    });
    running.wait().await.map_err(|e| report(&e))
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

    /// Resolves on the next signal.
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
    }

    #[test]
    fn serve_is_the_default() {
        let cli = Cli::try_parse_from(["uptimefish"]).unwrap();
        assert!(cli.command.is_none());
        let cli = Cli::try_parse_from([
            "uptimefish",
            "create-user",
            "--email",
            "a@b.c",
            "--role",
            "admin",
            "--config",
            "x.toml",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::CreateUser {
                role: RoleArg::Admin,
                ..
            })
        ));
        assert_eq!(cli.config, Some(PathBuf::from("x.toml")));
    }
}
