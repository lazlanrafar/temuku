mod address;
mod archive;
mod backup;
mod cert;
mod clean;
mod config;
mod cron;
mod docker;
mod domains;
#[cfg(test)]
mod fake;
mod health;
mod job;
mod live;
mod log_store;
mod login;
mod logs;
mod network;
mod route;
mod sandbox;
mod state;
mod tenant;
mod traffic;
mod web;

use std::{env, process::ExitCode, sync::Arc};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn start() -> Result<(), String> {
    let cfg = config::Config::from_env()?;
    // The mode of every file is set where it is written. A stricter mask would hide the files of an app from it.
    unsafe { libc::umask(0o022) };
    state::private_dir(&cfg.state).map_err(|e| format!("{} cannot be used: {e}", cfg.state.display()))?;
    backup::clean(&cfg.state);
    route::base(&cfg).map_err(|e| format!("No route can be written to {} ({e}). That folder and the one above it must be writable and on the same disk. Set TEMUKU_ROUTES.", cfg.routes.display()))?;
    let hub = live::Outbox::new().map_err(|e| e.to_string())?;
    let (url, token) = (cfg.hub.clone(), cfg.token.clone());
    eprintln!("temuku-deployer {VERSION} started for {url}, images: {}", if cfg.images.is_empty() { "none".into() } else { cfg.images.join(", ") });
    let deployer = Arc::new(job::Deployer::new(cfg, hub));
    deployer.recover_backups();
    deployer.recover();
    deployer.watch_networks();
    deployer.schedule();
    deployer.watch_domains();
    deployer.watch_health();
    deployer.keep_logs();
    deployer.count_traffic();
    temuku_link::stay(&url, &token, &live::DOOR, "connection to the hub", |ws, tcp| live::follow(ws, tcp, &deployer))
}

fn main() -> ExitCode {
    match env::args().nth(1).as_deref() {
        Some("--version" | "-V") => println!("temuku-deployer {VERSION}"),
        // After the service stopped, with its settings in the env.
        Some("unpause") => {
            let state = env::var("TEMUKU_STATE").ok().filter(|s| !s.is_empty()).unwrap_or(config::STATE.into());
            archive::unpause(std::path::Path::new(&state));
        }
        Some(archive::EMPTY_VOLUMES) => {
            if let Err(e) = archive::empty_volumes() {
                eprintln!("temuku-deployer: {e}");
                return ExitCode::FAILURE;
            }
        }
        Some(address::HOLD) => std::thread::sleep(std::time::Duration::from_secs(1800)),
        Some(_) => {
            eprintln!("usage: temuku-deployer [--version]");
            return ExitCode::from(2);
        }
        None => {
            if let Err(e) = start() {
                eprintln!("temuku-deployer: {e}");
                return ExitCode::from(2);
            }
        }
    }
    ExitCode::SUCCESS
}
