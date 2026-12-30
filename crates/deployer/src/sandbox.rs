//! The weekly restore test in a Postgres of its own: a container of the same image as the database, without a network and
//! without a port, with a memory limit, and with a volume that goes when it goes. It gets the roles of the backup first,
//! because policies and grants in a dump name them, then the dump as the superuser, who is nobody outside of it. So
//! databases that Temuku did not make are tested too, and nothing in a dump ever runs beside the real data.
use crate::{
    archive::{image, remove_helpers, HELPER},
    backup::{fed, fetch, psql, tables},
    docker,
    job::{certain, Deployer},
    tenant::ident,
};
use serde_json::json;
use std::{
    thread::sleep,
    time::{Duration, Instant},
};
use temuku_age::Identity;
use temuku_proto::deploy::{check::TEST_DATABASE, Restore, Sandbox};

const NAME: &str = "temuku-sandbox";
/// Postgres makes its files first.
const START: Duration = Duration::from_secs(120);
const MEMORY: u64 = 512 << 20;

impl Deployer {
    /// The number of tables that came back. The container is gone on every path, after a crash with the next start.
    pub fn sandboxed(&self, app: &str, r: &Restore, s: &Sandbox, key: &Identity) -> Result<u64, String> {
        let (folder, current) = self.deployed(app)?;
        drop(folder);
        let globals = s.globals.as_ref().map(|(asset, sha256)| fetch(&self.cfg.state, r, *asset, sha256)).transpose()?;
        let file = fetch(&self.cfg.state, r, r.asset, &r.sha256)?;
        let command = |program: &str, more: &[&str], database: &str| [program].iter().chain(more).map(|a| a.to_string()).chain(["--username=postgres".into(), format!("--dbname={database}")]).collect::<Vec<_>>();
        let result = started(&image(&current)).and_then(|()| {
            let owner = ident(&r.owner);
            let mut sql = String::new();
            match &globals {
                // It goes on after an error: `postgres` is there already.
                Some(globals) => fed(NAME, &command("psql", &["-X", "-q", "--no-password"], "postgres"), key, globals).map_err(|e| format!("The roles could not be restored. {e}"))?,
                None if r.owner == "postgres" => {}
                None => sql = format!("CREATE ROLE {owner};\n"),
            }
            psql(NAME, &format!("{sql}CREATE DATABASE {} OWNER {owner} TEMPLATE template0;\n", ident(TEST_DATABASE))).map_err(|e| format!("The database for the test could not be made: {e} The role {} may be missing in the backup of the roles.", r.owner))?;
            fed(NAME, &command("pg_restore", &["--single-transaction", "--exit-on-error", "--no-password"], TEST_DATABASE), key, &file)?;
            tables(NAME, "postgres", TEST_DATABASE)
        });
        let _ = certain(app, remove_helpers);
        result
    }
}

/// Makes it and waits until it answers. While the image sets itself up, Postgres listens only on its socket.
fn started(image: &str) -> Result<(), String> {
    let failed = |e: docker::Error| format!("The Postgres for the test did not start. {e}.");
    remove_helpers().map_err(failed)?;
    docker::create(NAME, &json!({
        "Image": image, "Labels": { HELPER: "true", "traefik.enable": "false" }, "Healthcheck": { "Test": ["NONE"] },
        // Nobody can reach it, and nothing in it has to survive. An index that is built by several workers needs more shared
        // memory than Docker gives.
        "Env": ["POSTGRES_HOST_AUTH_METHOD=trust"], "Cmd": ["postgres", "-c", "fsync=off", "-c", "max_parallel_maintenance_workers=0"],
        "HostConfig": { "NetworkMode": "none", "Memory": MEMORY, "PidsLimit": 256, "CapDrop": ["ALL"], "CapAdd": ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETGID", "SETUID"],
            "SecurityOpt": ["no-new-privileges"], "LogConfig": { "Type": "json-file", "Config": { "max-size": "1m", "max-file": "1" } } },
    }))
    .and_then(|()| docker::start(NAME))
    .map_err(failed)?;
    let until = Instant::now() + START;
    let ready = ["pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"].map(String::from);
    while !matches!(docker::exec(NAME, &ready, &[], None, Duration::from_secs(10)), Ok(0)) {
        match docker::inspect(NAME).map_err(failed)? {
            Some(c) if c.state.running && Instant::now() < until => sleep(Duration::from_millis(500)),
            Some(c) if c.state.running => return Err(format!("The Postgres for the test was not ready within {} seconds.", START.as_secs())),
            c => return Err(format!("The Postgres for the test stopped (exit code {}).", c.map_or(-1, |c| c.state.exit_code))),
        }
    }
    Ok(())
}
