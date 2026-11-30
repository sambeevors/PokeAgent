//! `pokeagent-server` — the server on its own, configured from the environment
//! and an optional `.env` file.

use std::process::ExitCode;

use pokeagent_server::{Config, Server};

/// Print each record as the message it is: stdout, or stderr for warnings and errors.
struct ConsoleLogger;

impl log::Log for ConsoleLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if record.level() <= log::Level::Warn {
            eprintln!("{}", record.args());
        } else {
            println!("{}", record.args());
        }
    }

    fn flush(&self) {}
}

/// Resolves on Ctrl+C or SIGTERM.
async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    static LOGGER: ConsoleLogger = ConsoleLogger;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }

    // A `.env` beside the server (or above it) sets what the environment
    // doesn't — the documented home for `PORT`, `CLIENT_URL` and `POKEAGENT_LAN`.
    let _ = dotenvy::dotenv();

    let config = Config::from_env();
    let port = config.port;
    let server = match Server::bind(config) {
        Ok(server) => server,
        Err(err) => {
            eprintln!("[Server] could not listen on port {port}: {err}");
            return ExitCode::FAILURE;
        }
    };
    match server.serve(shutdown_signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("[Server] {err}");
            ExitCode::FAILURE
        }
    }
}
