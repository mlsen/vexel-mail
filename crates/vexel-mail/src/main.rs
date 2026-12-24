mod app;
mod cli;
mod daemon;
mod frame;
mod images;
mod instance;
mod notify;
mod picker;
mod print;
mod save;
mod settings;
mod spell;
mod textarea;
mod theme;
mod ui;
mod views;
mod waker;
mod wizard;
mod worker;

use clap::Parser;
use tracing_subscriber::EnvFilter;
use vexel_mail_core::parse_mailto_uri;

use crate::cli::{run_account_cli, run_desktop_cli, Cli, CliCommand};

fn main() {
    vexel_ui::mem::tune_allocator();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Some(CliCommand::Account { action }) => {
            std::process::exit(run_account_cli(action));
        }
        Some(CliCommand::Desktop { action }) => {
            std::process::exit(run_desktop_cli(action));
        }
        Some(CliCommand::Daemon) => {
            std::process::exit(daemon::run_background_daemon());
        }
        None => {}
    }

    let mailto_intent = cli.mailto_uri.as_deref().and_then(parse_mailto_uri);

    app::run::run_window(&cli, mailto_intent);
}
