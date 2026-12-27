//! The hashinbox process: reads its command line (`config`) and runs the
//! command it names, each a module with the input it needs: `main_serve`,
//! `main_migrate`. The pool is `db`; the tables and their statements are
//! `models`; the stores, the queue, the transports and the reads on them are
//! `usecase`; the background jobs are `workers`.

mod api;
mod auth;
mod config;
mod db;
mod events;
mod main_migrate;
mod main_serve;
mod models;
mod ui;
mod usecase;

#[cfg(test)]
#[path = "../tests/mod.rs"]
mod tests;

use clap::Parser as _;
use config::{AnyError, Cli, Command};
use main_migrate::{Migrate, migrate};
use main_serve::{Serve, serve};

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    match Cli::parse().command {
        Command::Serve(flags) => {
            flags.validate()?;
            serve(Serve {
                db: flags.storage.url()?,
                bind: flags.bind,
                api_base: config::api_base()?,
                multitenant: flags.multitenant,
                preset: flags.bootstrap,
                log_level: flags.log_level,
                log: flags.log,
                log_db: flags.log_db,
            })
            .await
        }
        Command::Migration(flags) => migrate(Migrate { db: flags.url()? }).await,
        Command::Openapi => {
            println!("{}", serde_json::to_string_pretty(&api::openapi())?);
            Ok(())
        }
    }
}
