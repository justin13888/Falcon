//! Single-binary entrypoint for Falcon.

#![allow(clippy::print_stdout)] // CLI subcommands need to print to stdout.

mod camera_registry;
mod cli;
mod mqtt;
mod signal;
mod ui;
mod wiring;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use clap::Parser as _;
use eyre::Result;
use falcon_core::{FalconConfig, init, init_minimal};
use rand::RngCore as _;

use crate::cli::{Cli, Command};

fn main() -> Result<()> {
    color_eyre::install()?;
    let args = Cli::parse();
    match args.command {
        Command::Serve => run_serve(args.config),
        Command::Migrate => run_migrate(args.config),
        Command::ConfigValidate => run_config_validate(args.config),
        Command::GenerateKey => run_generate_key(),
    }
}

fn run_serve(config_path: Option<std::path::PathBuf>) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    let guard = init(&cfg.observability)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async { wiring::run_server(cfg, guard).await })
}

fn run_migrate(config_path: Option<std::path::PathBuf>) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    let _g = init_minimal(&cfg.observability.log_filter)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let pool = falcon_db::Pool::connect(&cfg.database).await?;
        pool.migrate().await?;
        Ok::<(), eyre::Report>(())
    })
}

fn run_config_validate(config_path: Option<std::path::PathBuf>) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    println!(
        "config OK ({} cameras, bind {})",
        cfg.cameras.len(),
        cfg.server.bind
    );
    Ok(())
}

fn run_generate_key() -> Result<()> {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    println!("{}", B64.encode(buf));
    Ok(())
}
