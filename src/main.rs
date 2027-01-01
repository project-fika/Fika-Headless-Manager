mod bundles;
mod logging;
mod patching;
mod paths;
mod runner;
mod server;
mod settings;

use crate::bundles::BundleService;
use crate::logging::ConsoleLogger;
use crate::patching::PatchService;
use crate::paths::AppPaths;
use crate::runner::{HeadlessRunner, RunOutcome, set_console_title};
use crate::server::ServerClient;
use crate::settings::{Settings, run_setup_wizard};
use clap::Parser;
use console::style;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::IsTerminal;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "FikaHeadlessManager",
    version,
    about = "Cross-platform headless client manager for Fika / SPT"
)]
struct Cli {
    /// Patch the client and sync bundles, then exit without starting the game.
    #[arg(long)]
    prepare: bool,

    /// Custom runner command used to launch EscapeFromTarkov.exe (e.g. 'wine64' or 'proton run').
    #[arg(long, value_name = "COMMAND")]
    runner: Option<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let logger = ConsoleLogger::new();

    let paths = match AppPaths::from_current_dir() {
        Ok(p) => p,
        Err(err) => return fatal(&format!("Unable to determine current directory: {err}")),
    };

    let settings = match load_or_create_settings(&paths) {
        Ok(s) => s,
        Err(msg) => return fatal(&msg),
    };

    if let Some(title) = &settings.title {
        set_console_title(&format!("Headless Manager - {title}"));
    }

    let server = match ServerClient::new(settings.backend_url.clone()) {
        Ok(client) => client,
        Err(err) => return fatal(&format!("Failed to initialize HTTP client: {err}")),
    };

    let patcher = PatchService::new(logger.clone());
    let bundles = BundleService::new(logger.clone(), server.clone(), paths.clone());
    let runner = HeadlessRunner::new(
        logger,
        settings,
        paths,
        server,
        patcher,
        bundles,
        cli.runner,
    );

    match runner.run(cli.prepare).await {
        RunOutcome::Completed => ExitCode::SUCCESS,
        RunOutcome::Failed => {
            pause_before_exit();
            ExitCode::FAILURE
        }
    }
}

fn load_or_create_settings(paths: &AppPaths) -> Result<Settings, String> {
    if !paths.client_executable.is_file() {
        return Err(
            "Unable to find 'EscapeFromTarkov.exe'.\n\
             Make sure you are running Fika Headless Manager from a valid SPT install folder!"
                .to_string(),
        );
    }

    if !paths.headless_plugin.is_file() {
        return Err(
            "Unable to find 'Fika.Headless.dll'.\n\
             Please revisit the documentation and install Fika Headless using Fika-Installer!"
                .to_string(),
        );
    }

    if !paths.config.is_file() {
        return run_setup_wizard(&paths.config).map_err(|e| format!("{e:#}"));
    }

    Settings::load(&paths.config).map_err(|e| format!("Error loading configuration: {e:#}"))
}

fn fatal(message: &str) -> ExitCode {
    println!("{}", style(message).red());
    pause_before_exit();
    ExitCode::FAILURE
}

fn pause_before_exit() {
    if !std::io::stdin().is_terminal() {
        return;
    }

    println!("Press any key to exit...");
    let raw_enabled = enable_raw_mode().is_ok();
    loop {
        if let Ok(Event::Key(key)) = event::read()
            && key.kind == KeyEventKind::Press
        {
            break;
        }
    }
    if raw_enabled {
        let _ = disable_raw_mode();
    }
}
