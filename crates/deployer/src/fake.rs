//! A Docker for the tests: enough of its API for one deploy, and a place to make it fail.
use crate::{config::tests::config, docker, job::Deployer, live::Outbox};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixListener,
    path::PathBuf,
    sync::{
        atomic::{AtomicU32, Ordering::SeqCst},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

thread_local!(static SOCKET: RefCell<PathBuf> = RefCell::default());

/// Each test has a Docker of its own.
pub fn socket() -> PathBuf {
    SOCKET.with_borrow(Clone::clone)
}

/// For a thread that a test starts.
pub fn set_socket(path: PathBuf) {
    SOCKET.set(path);
}

pub struct Fake {
    pub deployer: Arc<Deployer>,
    pub root: PathBuf,
    /// As Docker lists them.
    pub containers: Arc<Mutex<Vec<Value>>>,
    /// As Docker lists them. Removed by reference.
    pub images: Arc<Mutex<Vec<Value>>>,
    /// What each exec was made with, and its stdin.
    pub execs: Arc<Mutex<Vec<(Value, String)>>>,
    /// The tar of every volume, and what was unpacked into one.
    pub tar: Arc<Mutex<Vec<u8>>>,
    pub unpacked: Arc<Mutex<Vec<Vec<u8>>>>,
}

pub fn container(job: &str, name: &str, state: &str, status: &str) -> Value {
    json!({ "Id": format!("id-{job}"), "Names": [format!("/{name}")], "State": state, "Status": status,
        "Labels": { docker::APP: "shop", docker::JOB: job, docker::MANAGED: "true" } })
}

impl Fake {
    /// `fails` gets every request, like `POST /containers/id-1/start`, and answers with a message of Docker to refuse it.
    pub fn start(containers: Vec<Value>, mut fails: impl FnMut(&str) -> Option<&'static str> + Send + 'static) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!("temuku-fake-{}-{}", std::process::id(), COUNT.fetch_add(1, SeqCst)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("proxy/dynamic")).unwrap();
        let listener = UnixListener::bind(root.join("sock")).unwrap();
        SOCKET.set(root.join("sock"));
        let containers = Arc::new(Mutex::new(containers));
        let images = Arc::new(Mutex::new(vec![]));
        let execs = Arc::new(Mutex::new(vec![]));
        let (all, stored, made) = (containers.clone(), images.clone(), execs.clone());
        let (tar, unpacked) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])));
        let (volume, taken) = (tar.clone(), unpacked.clone());
        thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut from = BufReader::new(s.try_clone().unwrap());
                let (mut first, mut length, mut upgrade, mut chunked) = (String::new(), 0, false, false);
                from.read_line(&mut first).unwrap();
                for line in from.by_ref().lines().map_while(Result::ok).take_while(|l| !l.is_empty()) {
                    if let Some(n) = line.strip_prefix("Content-Length: ") {
                        length = n.parse().unwrap();
                    }
                    upgrade |= line == "Upgrade: tcp";
                    chunked |= line == "Transfer-Encoding: chunked";
                }
                let mut body = vec![0; length];
                from.read_exact(&mut body).unwrap();
                let mut whole = !chunked;
                while !whole {
                    let mut size = String::new();
                    // The other side hung up.
                    let Some(size) = from.read_line(&mut size).ok().and_then(|_| usize::from_str_radix(size.trim(), 16).ok()) else { break };
                    let mut chunk = vec![0; size + 2];
                    from.read_exact(&mut chunk).unwrap();
                    body.extend_from_slice(&chunk[..size]);
                    whole = size == 0;
                }
                let asked = first.trim_end().trim_end_matches(" HTTP/1.0").trim_end_matches(" HTTP/1.1").replacen("/v1.44", "", 1);
                let refused = fails(&asked);
                if asked.starts_with("GET /containers/") && asked.contains("/archive?") && refused.is_none() {
                    let _ = write!(s, "HTTP/1.0 200 X\r\n\r\n").and_then(|()| s.write_all(&volume.lock().unwrap()));
                    continue;
                }
                if asked.starts_with("PUT ") && refused.is_none() && whole {
                    taken.lock().unwrap().push(body.clone());
                }
                if asked.starts_with("POST /containers/") && asked.ends_with("/exec") && refused.is_none() {
                    made.lock().unwrap().push((serde_json::from_slice::<Value>(&body).unwrap(), String::new()));
                }
                // Like Docker: what comes after the answer is the stdin of the command, until our side closes.
                if upgrade {
                    let _ = write!(s, "HTTP/1.0 101 UPGRADED\r\n\r\n");
                    // A dump comes in the frames of Docker; a database named `broken` gets an error on stderr instead.
                    let made_with: Value = made.lock().unwrap().last().map(|(b, _)| b.clone()).unwrap_or_default();
                    let cmd: Vec<String> = made_with["Cmd"].as_array().into_iter().flatten().filter_map(|a| Some(a.as_str()?.to_string())).collect();
                    // pg_restore takes stdin to its end, and a role named `broken` gets an error on stderr.
                    if made_with["AttachStdout"] == true && made_with["AttachStdin"] == true {
                        let mut input = vec![];
                        let _ = from.read_to_end(&mut input);
                        made.lock().unwrap().last_mut().unwrap().1 = String::from_utf8_lossy(&input).into_owned();
                        if cmd.iter().any(|a| a == "--username=broken") {
                            let text = "pg_restore: error: could not execute query: ERROR:  role \"broken\" cannot do this\n";
                            let _ = s.write_all(&[&[2, 0, 0, 0][..], &(text.len() as u32).to_be_bytes(), text.as_bytes()].concat());
                        }
                        continue;
                    }
                    if cmd[0] == "redis-cli" || cmd[0] == "cat" {
                        let saves = made.lock().unwrap().iter().filter(|(b, _)| b["Cmd"][2] == "BGSAVE").count();
                        let text = if cmd[0] == "cat" { "REDIS0012 the data".into() } else { format!("# Persistence\r\nrdb_bgsave_in_progress:0\r\nrdb_last_bgsave_status:ok\r\nrdb_saves:{saves}\r\n") };
                        let _ = s.write_all(&[&[1, 0, 0, 0][..], &(text.len() as u32).to_be_bytes(), text.as_bytes()].concat());
                        continue;
                    }
                    // psql that lists the databases with their owners, or counts the tables of a restored database.
                    if made_with["AttachStdout"] == true && cmd[0] == "psql" {
                        const LIST: &[u8] = br#"[["bad name","keeper"],["broken","keeper"],["left-alone","keeper"],["legacy","postgres"],["my-shop","my-shop"],["postgres","postgres"],["temuku_restore_test","postgres"]]"#;
                        let rows: &[u8] = if cmd.last().is_some_and(|sql| sql.contains("pg_database")) { LIST } else { b"3\n" };
                        let _ = s.write_all(&[&[1, 0, 0, 0][..], &(rows.len() as u32).to_be_bytes(), rows].concat());
                        continue;
                    }
                    if made_with["AttachStdout"] == true {
                        let db = made_with["Cmd"].as_array().unwrap().iter().find_map(|a| a.as_str()?.strip_prefix("--dbname=")).unwrap_or_default().to_string();
                        let (kind, text) = match db.as_str() {
                            "forced" => (2, "pg_dump: error: query failed: ERROR:  query would be affected by row-level security policy for table \"t\"\n".to_string()),
                            "broken" => (2, "pg_dump: error: database \"broken\" does not exist\n".to_string()),
                            _ => (1, format!("PGDMP {db} ").repeat(1000)),
                        };
                        let _ = s.write_all(&[&[kind, 0, 0, 0][..], &(text.len() as u32).to_be_bytes(), text.as_bytes()].concat());
                        continue;
                    }
                    let mut input = String::new();
                    from.read_to_string(&mut input).unwrap();
                    made.lock().unwrap().last_mut().unwrap().1 = input;
                    continue;
                }
                let (code, answer) = match refused {
                    Some(why) => (500, json!({ "message": why })),
                    None => answer(&mut all.lock().unwrap(), &mut stored.lock().unwrap(), &asked, &body),
                };
                // A command that does not end: the answer starts, and its end never comes.
                if code == 0 {
                    thread::spawn(move || write!(s, "HTTP/1.0 200 X\r\n\r\n").map(|()| thread::sleep(Duration::from_secs(3))));
                    continue;
                }
                // A log comes in the frames of Docker.
                let body = match answer {
                    Value::String(log) => [&[1, 0, 0, 0][..], &(log.len() as u32).to_be_bytes(), log.as_bytes()].concat(),
                    other => other.to_string().into_bytes(),
                };
                let _ = write!(s, "HTTP/1.0 {code} X\r\n\r\n").and_then(|()| s.write_all(&body));
            }
        });
        let path = |p: &str| root.join(p).display().to_string();
        // Nothing listens on port 1, so every route counts as gone.
        let cfg = config(&[("TEMUKU_STATE", &path("state")), ("TEMUKU_ROUTES", &path("proxy/dynamic")), ("TEMUKU_PROXY", "http://127.0.0.1:1")]).unwrap();
        Self { deployer: Arc::new(Deployer::new(cfg, Outbox::new().unwrap())), root, containers, images, execs, tar, unpacked }
    }

    /// Name and state of the container of a job.
    pub fn find(&self, job: &str) -> Option<(String, String)> {
        let text = |v: &Value| v.as_str().unwrap().to_string();
        let all = self.containers.lock().unwrap();
        all.iter().find(|c| c["Id"] == format!("id-{job}")).map(|c| (text(&c["Names"][0]), text(&c["State"])))
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn answer(all: &mut Vec<Value>, images: &mut Vec<Value>, asked: &str, body: &[u8]) -> (u16, Value) {
    let (method, path) = asked.split_once(' ').unwrap();
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let name = query.strip_prefix("name=").map(|n| format!("/{n}"));
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    match (method, &parts[..]) {
        ("GET", ["info"]) => return (200, json!({ "DockerRootDir": "/tmp" })),
        ("GET", ["volumes", v]) => return (200, json!({ "Name": v, "Driver": "local", "Labels": { docker::APP: "shop", docker::MANAGED: "true" }, "Options": null })),
        ("GET", ["containers", "json"]) => return (200, json!(all)),
        // One of ours, one that only carries our labels with options, and one of another app.
        ("GET", ["volumes"]) => {
            let ours = json!({ docker::APP: "shop", docker::MANAGED: "true" });
            return (200, json!({ "Volumes": [
                { "Name": "temuku-shop-data", "Driver": "local", "Labels": ours, "Options": null },
                { "Name": "temuku-shop-host", "Driver": "local", "Labels": ours, "Options": { "device": "/etc" } },
                { "Name": "temuku-shop-x-data", "Driver": "local", "Labels": { docker::APP: "shop-x", docker::MANAGED: "true" }, "Options": null },
            ] }));
        }
        ("DELETE", ["volumes", _]) => return (204, Value::Null),
        // An exec of `false` ends with 1, like the program of that name.
        ("POST", ["exec", _, "start"]) => return (200, json!({})),
        ("GET", ["exec", id, "json"]) => return (200, json!({ "Running": false, "ExitCode": i64::from(id.ends_with('1')) })),
        ("POST", ["containers", "create"]) => {
            let body = serde_json::from_slice::<Value>(body).unwrap();
            let labels = &body["Labels"];
            // Cmd and RestartPolicy only for the tests to look at: Docker does not list them.
            let (cmd, restart) = (&body["Cmd"], &body["HostConfig"]["RestartPolicy"]);
            all.push(json!({ "Id": format!("id-{}", labels[docker::JOB].as_str().or(name.as_deref()).unwrap().trim_start_matches('/')), "Names": [name], "State": "created", "Status": "Created", "Labels": labels, "Cmd": cmd, "RestartPolicy": restart, "Body": body }));
            return (201, Value::Null);
        }
        ("GET", ["images", "json"]) => return (200, json!(images)),
        ("DELETE", ["images", reference @ ..]) => {
            let reference = json!(reference.join("/"));
            images.retain(|i| !i["RepoDigests"].as_array().is_some_and(|d| d.contains(&reference)));
            return (200, json!([]));
        }
        ("GET", ["images", ..]) => return (200, json!({})),
        _ => {}
    }
    let Some(i) = all.iter().position(|c| c["Id"] == parts[1] || c["Names"][0] == format!("/{}", parts[1])) else {
        return (404, json!({ "message": "No such container" }));
    };
    match (method, &parts[2..]) {
        ("DELETE", []) => drop(all.remove(i)),
        ("POST", ["start"]) => all[i]["State"] = json!("running"),
        ("POST", ["stop"]) => all[i]["State"] = json!("exited"),
        ("POST", ["pause"]) => all[i]["State"] = json!("paused"),
        ("POST", ["unpause"]) if all[i]["State"] == "paused" => all[i]["State"] = json!("running"),
        ("PUT", ["archive"]) => return (200, Value::Null),
        ("POST", ["rename"]) => all[i]["Names"] = json!([name]),
        ("POST", ["update"]) => {}
        ("POST", ["exec"]) => {
            let cmd = serde_json::from_slice::<Value>(body).unwrap()["Cmd"].clone();
            let fails = cmd[0] == "false" || cmd.as_array().unwrap().iter().any(|a| a == "--dbname=broken" || a == "--username=broken" || a == "--dbname=forced");
            return (201, json!({ "Id": format!("exec{}", i64::from(fails)) }));
        }
        ("POST", ["wait"]) if all[i]["Cmd"][0] == "sleep" => return (0, Value::Null),
        // A command `false` fails, like the program of that name.
        ("POST", ["wait"]) => {
            all[i]["State"] = json!("exited");
            return (200, json!({ "StatusCode": i64::from(all[i]["Cmd"][0] == "false") }));
        }
        ("GET", ["logs"]) => return (200, json!(format!("migrating\nthe password is s3cret-value\n{}\nfailed\n", "x".repeat(400)))),
        ("GET", ["json"]) => {
            let state = json!({ "Running": all[i]["State"] == "running", "Restarting": false, "ExitCode": 0, "StartedAt": "", "Health": { "Status": "healthy" } });
            let body = &all[i]["Body"];
            let (config, host) = (json!({ "Env": body["Env"] }), body.get("HostConfig").cloned().unwrap_or(json!({})));
            return (200, json!({ "RestartCount": 0, "State": state, "NetworkSettings": { "Networks": {} }, "Config": config, "HostConfig": host }));
        }
        _ => return (400, json!({ "message": asked })),
    }
    (204, Value::Null)
}
