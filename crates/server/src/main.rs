//! `uptimefish`: serve, migrate, create users, check the config and theme
//! packs.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use uptimefish_api::actions::ImportMode;
use uptimefish_server::config::env::CONFIG_VAR;
use uptimefish_server::config::{LogConfig, LogFormat, Purpose};
use uptimefish_server::demo::DemoOptions;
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
    /// Inspect, replay or discard pending standby journals.
    #[command(subcommand)]
    Spool(commands::SpoolCommand),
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
    /// Work on theme pack files offline: start from the Fish colours,
    /// check a pack, or compile it. No configuration or database is read.
    #[command(subcommand)]
    Theme(commands::ThemeCommand),
    /// Export the default account's configuration as portable JSON.
    Export {
        /// Write to this file instead of standard output.
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
        /// Include notification channel secrets (webhook URLs, tokens, keys).
        #[arg(long)]
        include_secrets: bool,
    },
    /// Import monitors, groups, tags, channels, status pages and maintenance
    /// from an Uptime Fish export, legacy Uptime Worker JSON, or Uptime Kuma
    /// backup.
    Import {
        /// The JSON file to import, or - for standard input.
        file: PathBuf,
        /// How to handle existing items with matching names or slugs.
        #[arg(long, value_enum, default_value_t = ImportModeArg::Skip)]
        mode: ImportModeArg,
        /// Validate and preview changes without writing to the database.
        #[arg(long)]
        dry_run: bool,
        /// Print the full import report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Serve the public demo from a temporary SQLite file. Everyone who
    /// signs in with the login on its login page gets a copy of their own
    /// with made-up monitors, to change as they like for two hours.
    /// Monitors they add are checked for real, at public addresses only;
    /// nothing is ever sent: alerts and emails land in the copy's inbox.
    /// It reads no config file or database. Restart it to start over.
    Demo {
        /// The address to listen on.
        #[arg(long, default_value = "127.0.0.1:8081")]
        listen: std::net::SocketAddr,
        /// Where visitors reach the demo, such as https://demo.uptime.fish.
        #[arg(long, default_value = "http://localhost:8081/")]
        base_url: url::Url,
        /// A header a trusted reverse proxy sets to the client's address,
        /// such as CF-Connecting-IP. Only set it behind a proxy that
        /// overwrites the header.
        #[arg(long, value_name = "HEADER")]
        trusted_proxy_header: Option<axum::http::HeaderName>,
    },
    /// Print the version.
    Version,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ImportModeArg {
    Skip,
    Overwrite,
}

impl From<ImportModeArg> for ImportMode {
    fn from(mode: ImportModeArg) -> Self {
        match mode {
            ImportModeArg::Skip => Self::Skip,
            ImportModeArg::Overwrite => Self::Overwrite,
        }
    }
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
    if let Command::Spool(commands::SpoolCommand::Status) = command {
        return match commands::spool_status() {
            Ok(summary) => {
                println!("{summary}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("error: {}", report(&error));
                ExitCode::FAILURE
            }
        };
    }
    if let Command::Theme(action) = &command {
        return match commands::theme(action, std::io::stdin().lock()) {
            Ok(output) => {
                println!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if let Command::Version = command {
        println!("uptimefish {VERSION}");
        return ExitCode::SUCCESS;
    }
    if let Command::Demo {
        listen,
        base_url,
        trusted_proxy_header,
    } = command
    {
        return demo(DemoOptions {
            listen,
            base_url,
            client_ip_header: trusted_proxy_header,
        });
    }
    // Commands that only use the database skip `[witness]`, whose token is
    // often readable by the service alone.
    let purpose = match command {
        Command::Spool(_)
        | Command::Migrate
        | Command::CreateUser { .. }
        | Command::Export { .. }
        | Command::Import { .. } => Purpose::Admin,
        Command::Serve
        | Command::CheckConfig
        | Command::Version
        | Command::Demo { .. }
        | Command::Theme(_) => Purpose::Serve,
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
            Command::Spool(action) => {
                let summary = commands::spool(&config, action)
                    .await
                    .map_err(|e| report(&e))?;
                println!("{summary}");
                Ok(())
            }
            Command::Migrate => commands::migrate(&config).await.map_err(|e| report(&e)),
            Command::CreateUser { email, role } => {
                let user = commands::create_user(&config, &email, role.into())
                    .await
                    .map_err(|e| report(&e))?;
                println!("created {} user {}", user.role, user.email);
                Ok(())
            }
            Command::Export {
                output,
                include_secrets,
            } => {
                let json = commands::export(&config, include_secrets)
                    .await
                    .map_err(|e| report(&e))?;
                match output {
                    Some(path) if path != std::path::Path::new("-") => {
                        std::fs::write(&path, format!("{json}\n"))
                            .map_err(|e| format!("could not write {}: {e}", path.display()))?;
                        eprintln!("exported to {}", path.display());
                    }
                    _ => println!("{json}"),
                }
                Ok(())
            }
            Command::Import {
                file,
                mode,
                dry_run,
                json,
            } => {
                let summary = commands::import(
                    &config,
                    &file,
                    std::io::stdin().lock(),
                    mode.into(),
                    dry_run,
                )
                .await
                .map_err(|e| report(&e))?;
                if json {
                    let rendered = serde_json::to_string_pretty(&summary)
                        .map_err(|e| format!("could not format report JSON: {e}"))?;
                    println!("{rendered}");
                } else {
                    println!("{}", commands::format_report(&summary));
                }
                Ok(())
            }
            Command::CheckConfig | Command::Version | Command::Demo { .. } | Command::Theme(_) => {
                Ok(())
            }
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

/// `uptimefish demo`: needs no config, and logs at `info` as text.
fn demo(options: DemoOptions) -> ExitCode {
    logging::init(&LogConfig {
        level: "info".into(),
        format: LogFormat::Text,
    });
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
        let mut signals = Signals::install().map_err(|e| format!("cannot handle signals: {e}"))?;
        uptimefish_server::demo::run(options, async move { signals.recv().await }).await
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
    fn spool_commands_require_explicit_discard_and_parse_replay_flags() {
        assert!(Cli::try_parse_from(["uptimefish", "spool", "discard"]).is_err());
        assert!(
            Cli::try_parse_from(["uptimefish", "spool", "discard", "--session", "../x"]).is_err()
        );
        assert!(Cli::try_parse_from(["uptimefish", "spool", "status"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "uptimefish",
                "spool",
                "replay",
                "--dry-run",
                "--session",
                "b-7-1000",
                "--skip-corrupt",
                "--force"
            ])
            .is_ok()
        );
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
