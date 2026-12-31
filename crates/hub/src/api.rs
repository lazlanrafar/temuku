//! Routes, errors and request rules. The contract is docs/architecture/contract.md.
use crate::{
    alerts, apps, audit, backup_runs, backups, bucket,
    auth::{self, User},
    cloudflare, connections, cron, db, deploy_api, deployer, disk, github_app,
    live::{self, Viewer},
    log_history, mcp, monitor, notify, oauth, passkey, project_file, projects_api, proposals, traffic, users, App, Shared, VERSION,
};
use axum::{
    body::{to_bytes, Body as Content},
    extract::{FromRequest, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, patch, post, put},
    Extension, Json, Router,
};
use futures_util::stream::{self, Stream};
use rusqlite::{params, types::Value as Sql};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{collections::VecDeque, convert::Infallible, fmt::Display, fs::File, io::Read, sync::Arc, time::Duration};
use tokio::{
    sync::{broadcast::error::RecvError, mpsc},
    time::timeout,
};

// ---- errors

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }
    pub fn bad(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }
    pub fn unauthorized(code: &'static str, message: &str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code, message)
    }
    pub fn conflict(code: &'static str, message: &str) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }
    pub fn admin_only() -> Self {
        Self::new(StatusCode::FORBIDDEN, "admin_only", "Only an admin can do this.")
    }
    pub fn not_found(message: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }
    pub fn too_large(message: &str) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", message)
    }
    pub fn internal(what: &str, e: impl Display) -> Self {
        eprintln!("{what}: {e}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "The hub could not finish this request. Look at the hub log.")
    }
    pub fn counts_as_failed_attempt(&self) -> bool {
        self.status == StatusCode::UNAUTHORIZED && self.code != "totp_required" || self.code == "too_many_codes"
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        Self::internal("database", e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({ "error": { "code": self.code, "message": self.message } });
        (self.status, Json(body)).into_response()
    }
}

// ---- request rules

async fn read_body(req: Request, limit: usize, too_large: &str) -> Result<axum::body::Bytes, ApiError> {
    tokio::time::timeout(Duration::from_secs(30), to_bytes(req.into_body(), limit))
        .await
        .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "timeout", "The request body took too long."))?
        // The only other failure is a connection that broke, and nobody reads that answer.
        .map_err(|_| ApiError::too_large(too_large))
}

/// A JSON body of at most 64 KB.
pub struct Body<T>(pub T);

/// Takes the whole body in first, so that nobody can hold a request open between a check and the handler.
pub async fn with_body(req: Request) -> Result<Request, ApiError> {
    let (parts, body) = req.into_parts();
    let bytes = read_body(Request::new(body), 64 * 1024, "The request is larger than 64 KB.").await?;
    Ok(Request::from_parts(parts, bytes.into()))
}

impl<T: DeserializeOwned> FromRequest<Shared> for Body<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, _: &Shared) -> Result<Self, ApiError> {
        let bytes = read_body(req, 64 * 1024, "The request is larger than 64 KB.").await?;
        serde_json::from_slice(&bytes).map(Body).map_err(|e| ApiError::bad("invalid_body", format!("The request body is not valid: {e}.")))
    }
}

/// False when a page of another site asks. Programs send no Origin.
pub fn same_origin(app: &App, headers: &HeaderMap) -> bool {
    if !headers.contains_key(header::ORIGIN) {
        return true;
    }
    let text = |name: HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
    let origin = text(header::ORIGIN).unwrap_or_default();
    // Without the usual port, as browsers send it.
    let public = app.config.public_url.as_str();
    if public.is_empty() {
        let host = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
        return host.is_some() && host == text(header::HOST);
    }
    origin == public
}

/// A foreign page cannot send JSON or a custom header without a preflight, which the hub never answers.
async fn csrf(State(app): State<Shared>, req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        let h = req.headers();
        let text = |name: HeaderName| h.get(name).and_then(|v| v.to_str().ok());
        let json = text(header::CONTENT_TYPE)
            .is_some_and(|v| v.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json"));
        if !json && !h.contains_key("x-temuku") {
            return ApiError::new(StatusCode::FORBIDDEN, "csrf", "Send Content-Type: application/json or an X-Temuku header.").into_response();
        }
        if !same_origin(&app, h) {
            return ApiError::new(StatusCode::FORBIDDEN, "wrong_origin", "Open Temuku at the address in TEMUKU_PUBLIC_URL.").into_response();
        }
    }
    let mut res = next.run(req).await;
    res.headers_mut().entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    res
}

async fn security_headers(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    // Over http the header would be ignored, and a hub on a LAN address must stay reachable that way. Without
    // includeSubDomains and preload: they would also bind other sites of the owner below this name, which may still speak
    // http, and cannot be taken back for a year. The login cookies need neither, their __Host- prefix keeps them to https.
    if app.config.public_url.starts_with("https://") {
        res.headers_mut().insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    }
    for (name, value) in [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; script-src 'self'; style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data:; \
             object-src 'none'; base-uri 'none'; form-action 'self' https://github.com; frame-ancestors 'none'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        res.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    res
}

// ---- router

pub fn router(app: Shared) -> Router {
    // What a viewer may call. Handlers here that name a server use `monitor::server_for`.
    let everyone = Router::new()
        .route("/api/logout", post(auth::logout))
        .route("/api/me", patch(users::update_me))
        .route("/api/me/password", post(auth::change_password))
        .route("/api/totp/start", post(auth::totp_start))
        .route("/api/totp/enable", post(auth::totp_enable))
        .route("/api/totp/disable", post(auth::totp_disable))
        .route("/api/passkeys", get(passkey::list).post(passkey::add))
        .route("/api/passkeys/challenge", post(passkey::start))
        .route("/api/passkeys/{id}", delete(passkey::remove))
        .route("/api/servers", get(list_servers))
        .route("/api/servers/{id}", get(get_server))
        .route("/api/servers/{id}/history", get(history))
        .route("/api/servers/{id}/apps", get(list_apps))
        .route("/api/servers/{id}/growth", get(growth))
        .route("/api/servers/{id}/deploy", get(deploy_api::overview))
        .route("/api/projects", get(projects_api::list))
        .route("/api/projects/{project}", get(projects_api::get))
        .route("/api/deploy/apps/{app}", get(deploy_api::get))
        .route("/api/deploy/apps/{app}/domains/check", post(deploy_api::check_domains))
        .route("/api/deploy/apps/{app}/traffic", get(traffic::get))
        .route("/api/deploy/apps/{app}/deploys", get(deploy_api::deploys))
        .route("/api/alerts", get(alert_log))
        .route("/api/connections", get(connections::list).post(connections::create))
        .route("/api/connections/{id}", delete(connections::delete))
        .route("/api/oauth/check", post(oauth::check))
        .route("/api/oauth/approve", post(oauth::approve))
        .route("/api/oauth/deny", post(oauth::deny))
        .route("/api/events", get(events));
    let admins = Router::new()
        .route("/api/servers", post(create_server))
        .route("/api/servers/{id}", patch(update_server).delete(delete_server))
        .route("/api/servers/{id}/rotate", post(rotate_token))
        .route("/api/servers/{id}/apps", put(watch_app))
        .route("/api/servers/{id}/mute", post(mute_server))
        .route("/api/servers/{id}/deployer", post(deploy_api::set_deployer).delete(deploy_api::delete_deployer))
        .route("/api/servers/{id}/deploy/activity", get(deploy_api::activity))
        .route("/api/servers/{id}/deploy/docker", get(deploy_api::docker))
        .route("/api/servers/{id}/deploy/cleanup", post(deploy_api::cleanup))
        .route("/api/projects", post(projects_api::create))
        .route("/api/projects/{project}", patch(projects_api::update).delete(projects_api::delete))
        .route("/api/projects/{project}/shared", put(projects_api::set_shared))
        .route("/api/projects/{project}/shared/env", get(projects_api::shared_env))
        .route("/api/projects/file", post(project_file::create))
        .route("/api/projects/{project}/file", get(project_file::get).post(project_file::import))
        .route("/api/projects/{project}/layout", patch(projects_api::layout))
        .route("/api/projects/{project}/apps", post(projects_api::create_app))
        .route("/api/projects/{project}/externals", post(projects_api::create_external))
        .route("/api/projects/{project}/apply", post(projects_api::apply))
        .route("/api/projects/{project}/discard", post(projects_api::discard))
        .route("/api/projects/externals/{external}", patch(projects_api::update_external).delete(projects_api::delete_external))
        .route("/api/projects/externals/{external}/env", put(projects_api::set_external_env).get(projects_api::external_env))
        .route("/api/deploy/apps/{app}", patch(deploy_api::update).delete(deploy_api::delete))
        .route("/api/deploy/apps/{app}/env", put(deploy_api::set_env).get(projects_api::app_env))
        .route("/api/deploy/apps/{app}/files", put(deploy_api::set_files))
        .route("/api/deploy/apps/{app}/deploys", post(deploy_api::deploy))
        .route("/api/deploy/apps/{app}/action", post(deploy_api::action))
        .route("/api/deploy/apps/{app}/token", post(deploy_api::set_token).delete(deploy_api::delete_token))
        .route("/api/deploy/apps/{app}/password", post(deploy_api::regenerate))
        .route("/api/deploy/apps/{app}/tenants", get(deploy_api::tenants))
        .route("/api/deploy/apps/{app}/tenants/{tenant}/password", post(deploy_api::tenant_password))
        .route("/api/deploy/apps/{app}/tenants/{tenant}", delete(deploy_api::drop_tenant))
        .route("/api/deploy/apps/{app}/tenants/{tenant}/use", post(deploy_api::use_tenant))
        .route("/api/deploy/apps/{app}/logs", get(deployer::logs))
        .route("/api/deploy/apps/{app}/logs/history", get(log_history::get))
        .route("/api/deploy/apps/{app}/cron", get(cron::runs))
        .route("/api/deploy/apps/{app}/cron/{name}/run", post(cron::run))
        .route("/api/deploy/apps/{app}/backups", get(backup_runs::get).patch(backup_runs::update).post(backup_runs::start))
        .route("/api/deploy/apps/{app}/backups/restore", post(backup_runs::restore_now))
        .route("/api/deploy/apps/{app}/backups/restore-volume", post(backup_runs::restore_volume_now))
        .route("/api/proposals", get(proposals::list))
        .route("/api/proposals/{id}", get(proposals::get))
        .route("/api/proposals/{id}/approve", post(proposals::approve))
        .route("/api/proposals/{id}/reject", post(proposals::reject))
        .route("/api/mute", post(mute_all))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/settings/test-telegram", post(test_telegram))
        .route("/api/settings/cloudflare", put(cloudflare::save))
        .route("/api/deploy/apps/{app}/domains/cloudflare", post(cloudflare::add))
        .route("/api/settings/test-webhook", post(test_webhook))
        .route("/api/settings/backups", get(backups::get).put(backups::save))
        .route("/api/settings/bucket", get(bucket::get).put(bucket::save).delete(bucket::remove))
        .route("/api/settings/backups/key", post(backups::key))
        .route("/api/settings/backups/github", delete(github_app::disconnect))
        .route("/api/settings/backups/github/start", post(github_app::start))
        .route("/api/settings/backups/github/created", post(github_app::created))
        .route("/api/settings/backups/github/installed", post(github_app::installed))
        .route("/api/audit", get(audit::list))
        .route("/api/users", get(users::list).post(users::invite))
        .route("/api/users/{id}", patch(users::update).delete(users::delete))
        .route("/api/users/{id}/link", post(users::renew_link))
        .route("/api/groups", get(users::list_groups).post(users::create_group))
        .route("/api/groups/{id}", patch(users::update_group).delete(users::delete_group))
        .route_layer(middleware::from_fn(auth::require_admin));
    let private = everyone.merge(admins).route_layer(middleware::from_fn_with_state(app.clone(), auth::require_session));
    let browser = Router::new()
        .route("/api/me", get(auth::me))
        .route("/api/setup", post(auth::setup))
        .route("/api/login", post(auth::login))
        .route("/api/passkey/challenge", post(passkey::start))
        .route("/api/passkey/login", post(passkey::login))
        .route("/api/link/check", post(auth::check_link))
        .route("/api/link/accept", post(auth::accept_link))
        .merge(private)
        .route_layer(middleware::from_fn_with_state(app.clone(), csrf));
    Router::new()
        .merge(browser)
        .route("/api/agent/report", post(report))
        .route("/api/agent/live", get(live::connect))
        .route("/api/deployer/live", get(deployer::connect))
        .route("/api/ci/deploy", post(deploy_api::ci_deploy))
        .route("/api/ci/deploy/{deploy}", get(deploy_api::ci_wait))
        .route("/mcp", post(mcp::serve))
        .route("/.well-known/oauth-protected-resource", get(oauth::resource))
        .route("/.well-known/oauth-protected-resource/mcp", get(oauth::resource))
        .route("/.well-known/oauth-authorization-server", get(oauth::server))
        .route("/oauth/register", post(oauth::register))
        .route("/oauth/authorize", get(oauth::page))
        .route("/oauth/token", post(oauth::token))
        .route("/oauth/revoke", post(oauth::revoke))
        .route("/healthz", get(|| async { "ok" }))
        .route("/install.sh", get(|| async { script(include_str!(concat!(env!("OUT_DIR"), "/agent.sh"))) }))
        .route("/install-deployer.sh", get(|| async { script(include_str!(concat!(env!("OUT_DIR"), "/deployer.sh"))) }))
        .route("/download/{file}", get(download))
        .fallback(web)
        .method_not_allowed_fallback(|| async {
            ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "This path does not take that method.")
        })
        .layer(middleware::from_fn_with_state(app.clone(), security_headers))
        .with_state(app)
}

// ---- public

fn script(text: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")], text)
}

#[derive(rust_embed::RustEmbed)]
#[folder = "../../web/dist"]
struct Web;

pub async fn web(method: Method, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    // A program that looks for a document under .well-known must not get the web app for it.
    if path == "api" || path.starts_with("api/") || path.starts_with(".well-known/") {
        return ApiError::not_found("This API path does not exist.").into_response();
    }
    if !matches!(method, Method::GET | Method::HEAD) {
        return ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "This path takes only GET.").into_response();
    }
    let (file, cache) = match Web::get(path) {
        // Vite puts a hash of the content in every name below assets/.
        Some(file) if path.starts_with("assets/") => (Some(file), "public, max-age=31536000, immutable"),
        Some(file) => (Some(file), "no-cache"),
        None => (Web::get("index.html"), "no-cache"),
    };
    let Some(file) = file else { return ApiError::not_found("The web app is not part of this build.").into_response() };
    let mime = match file.metadata.mimetype() {
        m if m.starts_with("text/") => format!("{m}; charset=utf-8"),
        m => m.to_owned(),
    };
    ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, cache.into())], file.data).into_response()
}

async fn download(State(app): State<Shared>, Path(file): Path<String>) -> Response {
    const FILES: [&str; 8] = [
        "temuku-agent-linux-amd64",
        "temuku-agent-linux-arm64",
        "temuku-agent-linux-amd64.sha256",
        "temuku-agent-linux-arm64.sha256",
        "temuku-deployer-linux-amd64",
        "temuku-deployer-linux-arm64",
        "temuku-deployer-linux-amd64.sha256",
        "temuku-deployer-linux-arm64.sha256",
    ];
    if !FILES.contains(&file.as_str()) {
        return ApiError::not_found("This download does not exist. Agent and deployer run on Linux, amd64 and arm64.").into_response();
    }
    if let Some(answer) = own_file(&app, &file).await {
        return answer;
    }
    let url = format!("{}/releases/download/v{VERSION}/{file}", env!("CARGO_PKG_REPOSITORY"));
    (StatusCode::FOUND, [(header::LOCATION, url)]).into_response()
}

/// Anybody can ask for a file and then not read it, so only so many at once, and not for long.
pub const DOWNLOADS: usize = 16;
const DOWNLOAD: Duration = Duration::from_secs(300);

/// Sends a file in pieces. None when the hub does not have it or sends too many already: GitHub has the same ones.
async fn own_file(app: &Shared, name: &str) -> Option<Response> {
    let path = app.config.agent_dir.as_ref()?.join(name);
    let place = app.downloads.clone().try_acquire_owned().ok()?;
    let open = move || File::open(path).and_then(|file| Ok((file.metadata()?.len(), file))).ok();
    let (size, mut file) = app.blocking(move |_| Ok(open())).await.ok()??;
    let (pieces, rest) = mpsc::channel(1);
    let app = app.clone();
    // A task of its own: the server does not ask for the next piece while the client does not read.
    tokio::spawn(timeout(DOWNLOAD, async move {
        let _place = place;
        loop {
            let read = move |_: &App| {
                let mut piece = vec![0; 64 * 1024];
                let n = file.read(&mut piece).map_err(|e| ApiError::internal("download", e))?;
                piece.truncate(n);
                Ok((file, piece))
            };
            let Ok((again, piece)) = app.blocking(read).await else { return };
            file = again;
            if piece.is_empty() || pieces.send(Ok::<_, Infallible>(piece)).await.is_err() {
                return;
            }
        }
    }));
    let body = Content::from_stream(stream::unfold(rest, |mut rest| async { rest.recv().await.map(|piece| (piece, rest)) }));
    Some(([(header::CONTENT_TYPE, "application/octet-stream".to_owned()), (header::CONTENT_LENGTH, size.to_string())], body).into_response())
}

/// The hash of the token in the Authorization header.
pub fn agent_token(headers: &HeaderMap) -> Result<[u8; 32], ApiError> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(auth::sha256)
        .ok_or_else(|| ApiError::unauthorized("invalid_token", "Send the agent token as a Bearer token."))
}

async fn report(State(app): State<Shared>, req: Request) -> Result<StatusCode, ApiError> {
    let hash = agent_token(req.headers())?;
    // Before the body is read, so strangers cannot make the hub inflate anything.
    app.blocking(move |app| monitor::server_by_token(&app.conn(), &hash).map(drop)).await?;
    if req.headers().get(header::CONTENT_ENCODING).is_none_or(|v| v != "gzip") {
        return Err(ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "gzip_required", "Send the report with Content-Encoding: gzip."));
    }
    let body = read_body(req, 1024 * 1024, "The report is larger than 1 MB.").await?;
    app.blocking(move |app| monitor::ingest(app, &hash, monitor::inflate(&body)?, app.now())).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- servers

/// An id from a path or a query: a CUID2. Anything else is a server that does not exist.
pub fn parse_id(id: &str) -> Result<String, ApiError> {
    match temuku_proto::deploy::check::job(id) {
        true => Ok(id.into()),
        false => Err(ApiError::not_found("This server does not exist.")),
    }
}

pub fn clean_name(name: &str) -> Result<String, ApiError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.contains(char::is_control) {
        return Err(ApiError::bad("invalid_name", "Use a name of 1 to 64 characters."));
    }
    Ok(name.into())
}

#[derive(Serialize)]
struct Enrolled {
    server: monitor::Summary,
    install_command: String,
}

fn enroll_command(app: &App) -> Result<(String, String), ApiError> {
    install_command(app, "install.sh", "tmk")
}

/// A new token and the command that holds it. The server's name must never be part of the command.
pub fn install_command(app: &App, script: &str, prefix: &str) -> Result<(String, String), ApiError> {
    let url = app.public_url()?;
    let token = format!("{prefix}_{}", auth::random_hex(32));
    // Through the pipe, because every user of the server can read the arguments of a program.
    let command = format!("(echo temuku_token={token}; curl -fsSL {url}/{script}) | sudo sh -s -- --hub {url}");
    Ok((token, command))
}

async fn list_servers(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<Json<Vec<monitor::Summary>>, ApiError> {
    app.blocking(move |app| Ok(Json(summaries(app, user.viewer())?))).await
}

fn summaries(app: &App, viewer: Option<&str>) -> Result<Vec<monitor::Summary>, ApiError> {
    let conn = app.conn();
    monitor::servers(&conn, viewer)?.into_iter().map(|s| monitor::load_summary(&conn, s, app.now())).collect()
}

#[derive(Deserialize)]
struct NewServer {
    name: String,
}

async fn create_server(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewServer>) -> Result<Json<Enrolled>, ApiError> {
    app.blocking(move |app| {
        let name = clean_name(&body.name)?;
        let (token, install_command) = enroll_command(app)?;
        let conn = app.conn();
        let id: String = conn.query_row(
            "INSERT INTO servers (name, token_hash, created_at) VALUES (?, ?, ?) RETURNING id",
            params![name, auth::sha256(&token), app.now()],
            |r| r.get(0),
        )?;
        audit::note(&conn, &user, &format!("added the server \"{name}\""), app.now())?;
        let server = monitor::load_summary(&conn, monitor::server(&conn, &id)?, app.now())?;
        app.publish(&server);
        Ok(Json(Enrolled { server, install_command }))
    })
    .await
}

async fn get_server(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<serde_json::Value>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let conn = app.conn();
        let server = monitor::server_for(&conn, &user, &id)?;
        let report = monitor::latest_report(&conn, &id)?;
        let disk_usage = disk::latest(&conn, &id)?;
        let server = monitor::summary(&conn, server, report.as_ref(), app.now())?;
        Ok(Json(serde_json::json!({ "server": server, "report": report, "disk_usage": disk_usage })))
    })
    .await
}

#[derive(Deserialize)]
struct ServerPatch {
    name: Option<String>,
    thresholds: Option<monitor::Thresholds>,
    /// '' clears it.
    public_address: Option<String>,
}

async fn update_server(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<ServerPatch>,
) -> Result<Json<monitor::Summary>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let mut server = monitor::server(&tx, &id)?;
        if let Some(name) = &body.name {
            server.name = clean_name(name)?;
        }
        let report = monitor::latest_report(&tx, &id)?;
        if let Some(t) = body.thresholds {
            if ![t.cpu, t.mem, t.disk].iter().all(|p| (1.0..=100.0).contains(p)) || !(30..=86_400).contains(&t.offline_secs) {
                return Err(ApiError::bad(
                    "invalid_thresholds",
                    "Use 1 to 100 for cpu, mem and disk, and 30 to 86400 seconds for offline_secs.",
                ));
            }
            server.thresholds = t;
            if let Some(report) = &report {
                alerts::evaluate(&tx, &server, report, app.now(), 0.0)?;
                alerts::announce(&tx, app.now())?;
            }
        }
        if let Some(address) = body.public_address.as_deref().map(str::trim) {
            if !address.is_empty() && !address.parse::<std::net::IpAddr>().is_ok_and(|ip| !ip.is_loopback() && !ip.is_unspecified()) {
                return Err(ApiError::bad("invalid_address", "Use the public IPv4 or IPv6 address of the server, like 203.0.113.7."));
            }
            server.public_address = address.to_string();
        }
        let t = &server.thresholds;
        tx.execute(
            "UPDATE servers SET name = ?, cpu_limit = ?, mem_limit = ?, disk_limit = ?, offline_secs = ?, public_address = ? WHERE id = ?",
            params![server.name, t.cpu, t.mem, t.disk, t.offline_secs, server.public_address, id],
        )?;
        audit::note(&tx, &user, &format!("changed the settings of the server \"{}\"", server.name), app.now())?;
        let summary = monitor::summary(&tx, server, report.as_ref(), app.now())?;
        tx.commit()?;
        app.publish(&summary);
        Ok(Json(summary))
    })
    .await
}

async fn delete_server(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let conn = app.conn();
        let server = monitor::server(&conn, &id)?;
        conn.execute("DELETE FROM servers WHERE id = ?", [&id])?;
        audit::note(&conn, &user, &format!("deleted the server \"{}\"", server.name), app.now())?;
        live::disconnect(app, &id);
        deployer::disconnect(app, &id);
        // An error only means that no browser is listening.
        let _ = app.events.send(live::Event::Deleted { id });
        app.access_changed();
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn rotate_token(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Enrolled>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let (token, install_command) = enroll_command(app)?;
        let conn = app.conn();
        let server = monitor::server(&conn, &id)?;
        conn.execute("UPDATE servers SET token_hash = ? WHERE id = ?", params![auth::sha256(&token), id])?;
        audit::note(&conn, &user, &format!("made a new agent token for the server \"{}\"", server.name), app.now())?;
        live::disconnect(app, &id);
        Ok(Json(Enrolled { server: monitor::load_summary(&conn, server, app.now())?, install_command }))
    })
    .await
}

#[derive(Deserialize)]
struct HistoryQuery {
    range: String,
    group: Option<String>,
}

/// cpu, mem and disk are percentages, rx and tx bytes per second.
#[derive(Serialize)]
struct Point {
    t: i64,
    cpu: f64,
    mem: f64,
    disk: f64,
    rx: f64,
    tx: f64,
}

#[derive(Serialize)]
struct GroupPoint {
    t: i64,
    cpu: f64,
    mem_bytes: i64,
}

async fn history(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    query: Result<Query<HistoryQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    let bad_range = || ApiError::bad("invalid_range", "Use a range of 1h, 24h, 7d or 30d.");
    let Query(q) = query.map_err(|_| bad_range())?;
    // The bucket keeps raw ranges at about 400 points.
    let (range, suffix, bucket) = match q.range.as_str() {
        "1h" => (db::HOUR, "", 9),
        "24h" => (db::DAY, "", 216),
        "7d" => (7 * db::DAY, "_hourly", db::HOUR),
        "30d" => (30 * db::DAY, "_hourly", db::HOUR),
        _ => return Err(bad_range()),
    };
    app.blocking(move |app| {
        let conn = app.conn();
        monitor::server_for(&conn, &user, &id)?;
        let from = app.now() - range;
        let Some(group) = q.group else {
            let points: Vec<Point> = conn
                .prepare_cached(&format!(
                    "SELECT min(t), avg(cpu), avg(mem), avg(disk), avg(rx), avg(tx) FROM samples{suffix}
                     WHERE server_id = ? AND t >= ? GROUP BY t / ? ORDER BY 1"
                ))?
                .query_map(params![id, from, bucket], |r| {
                    Ok(Point { t: r.get(0)?, cpu: r.get(1)?, mem: r.get(2)?, disk: r.get(3)?, rx: r.get(4)?, tx: r.get(5)? })
                })?
                .collect::<Result<_, _>>()?;
            return Ok(Json(points).into_response());
        };
        let points: Vec<GroupPoint> = conn
            .prepare_cached(&format!(
                "SELECT min(t), avg(cpu), avg(mem) FROM group_samples{suffix}
                 WHERE group_id = (SELECT id FROM groups WHERE server_id = ? AND name = ?) AND t >= ? GROUP BY t / ? ORDER BY 1"
            ))?
            .query_map(params![id, group, from, bucket], |r| {
                Ok(GroupPoint { t: r.get(0)?, cpu: r.get(1)?, mem_bytes: r.get::<_, f64>(2)? as i64 })
            })?
            .collect::<Result<_, _>>()?;
        Ok(Json(points).into_response())
    })
    .await
}

async fn list_apps(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Vec<apps::WatchedApp>>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let conn = app.conn();
        Ok(Json(apps::list(&conn, &monitor::server_for(&conn, &user, &id)?)?))
    })
    .await
}

#[derive(Deserialize)]
struct Watch {
    key: String,
    watched: bool,
}

async fn watch_app(
    State(app): State<Shared>,
    Path(id): Path<String>,
    Body(body): Body<Watch>,
) -> Result<Json<Vec<apps::WatchedApp>>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let server = monitor::server(&tx, &id)?;
        apps::watch(&tx, &server, &body.key, body.watched, app.now())?;
        let list = apps::list(&tx, &server)?;
        let summary = monitor::load_summary(&tx, server, app.now())?;
        tx.commit()?;
        app.publish(&summary);
        Ok(Json(list))
    })
    .await
}

#[derive(Deserialize)]
struct GrowthQuery {
    days: Option<i64>,
}

async fn growth(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    query: Result<Query<GrowthQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<disk::Growth>, ApiError> {
    let id = parse_id(&id)?;
    let days = query.ok().map(|q| q.days.unwrap_or(7)).filter(|d| (1..=30).contains(d));
    let days = days.ok_or_else(|| ApiError::bad("invalid_days", "Use 1 to 30 days."))?;
    app.blocking(move |app| {
        let conn = app.conn();
        monitor::server_for(&conn, &user, &id)?;
        Ok(Json(disk::growth(&conn, &id, days)?))
    })
    .await
}

#[derive(Deserialize)]
struct AlertQuery {
    server: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
}

async fn alert_log(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    query: Result<Query<AlertQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<alerts::AlertPage>, ApiError> {
    let Query(q) = query.map_err(|_| ApiError::bad("invalid_query", "Use an id from next for before, and a whole number for limit."))?;
    let server = q.server.as_deref().map(parse_id).transpose()?;
    if q.before.as_deref().is_some_and(|before| !temuku_proto::deploy::check::job(before)) {
        return Err(ApiError::bad("invalid_query", "Use an id from next for before, and a whole number for limit."));
    }
    app.blocking(move |app| {
        let conn = app.conn();
        if let Some(id) = &server {
            monitor::server_for(&conn, &user, id)?;
        }
        Ok(Json(alerts::page(&conn, user.viewer(), server.as_deref(), false, q.before.as_deref(), q.limit.unwrap_or(50).clamp(1, 200))?))
    })
    .await
}

#[derive(Deserialize)]
struct Mute {
    minutes: i64,
}

impl Mute {
    fn verb(&self) -> &'static str {
        if self.minutes == 0 { "unmuted" } else { "muted" }
    }

    /// 0 when the mute ends.
    fn until(&self, now: i64) -> Result<i64, ApiError> {
        match self.minutes {
            0 => Ok(0),
            m @ 1..=10_080 => Ok(now + m * 60),
            _ => Err(ApiError::bad("invalid_minutes", "Use 0 to 10080 minutes. 0 ends the mute.")),
        }
    }
}

async fn mute_server(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Mute>) -> Result<Json<monitor::Summary>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let now = app.now();
        let until = body.until(now)?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        tx.execute("UPDATE servers SET muted_until = ? WHERE id = ?", params![until, id])?;
        let summary = monitor::load_summary(&tx, monitor::server(&tx, &id)?, now)?;
        audit::note(&tx, &user, &format!("{} the alerts of the server \"{}\"", body.verb(), summary.name), now)?;
        alerts::announce(&tx, now)?;
        tx.commit()?;
        app.publish(&summary);
        Ok(Json(summary))
    })
    .await
}

async fn mute_all(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<Mute>) -> Result<Json<Settings>, ApiError> {
    app.blocking(move |app| {
        let now = app.now();
        let until = body.until(now)?;
        {
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            tx.execute("UPDATE settings SET muted_until = ?", [&until])?;
            audit::note(&tx, &user, &format!("{} all alerts", body.verb()), now)?;
            alerts::announce(&tx, now)?;
            tx.commit()?;
        }
        summaries(app, None)?.iter().for_each(|s| app.publish(s));
        load_settings(app)
    })
    .await
}

// ---- settings

#[derive(Serialize)]
struct Settings {
    telegram_token_set: bool,
    telegram_chat_id: String,
    ping_url: String,
    webhook_set: bool,
    muted_until: Option<i64>,
    cloudflare_set: bool,
}

fn load_settings(app: &App) -> Result<Json<Settings>, ApiError> {
    let ping_url = notify::secret(app, "ping_url")?;
    Ok(Json(app.conn().query_row("SELECT telegram_token <> '', telegram_chat_id, webhook_url <> '', muted_until, cloudflare_token <> '' FROM settings", [], |r| {
        Ok(Settings {
            telegram_token_set: r.get(0)?,
            telegram_chat_id: r.get(1)?,
            ping_url,
            webhook_set: r.get(2)?,
            muted_until: Some(r.get(3)?).filter(|t| *t > app.now()),
            cloudflare_set: r.get(4)?,
        })
    })?))
}

async fn get_settings(State(app): State<Shared>) -> Result<Json<Settings>, ApiError> {
    app.blocking(load_settings).await
}

#[derive(Deserialize)]
struct NewSettings {
    telegram_token: Option<String>,
    webhook_url: Option<String>,
    telegram_chat_id: String,
    ping_url: String,
}

async fn put_settings(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewSettings>) -> Result<Json<Settings>, ApiError> {
    let token = body.telegram_token.map(|t| t.trim().to_owned());
    // The token becomes part of a URL path.
    let token_ok = |t: &str| t.len() <= 128 && t.bytes().all(|b| b.is_ascii_alphanumeric() || b":_-".contains(&b));
    if token.as_deref().is_some_and(|t| !token_ok(t)) {
        return Err(ApiError::bad("invalid_telegram_token", "Copy the whole bot token from BotFather, like 123456:ABC-def."));
    }
    let chat_id = body.telegram_chat_id.trim().to_owned();
    if chat_id.len() > 64 || chat_id.contains(char::is_whitespace) {
        return Err(ApiError::bad("invalid_chat_id", "Use the numeric chat id or the @name of a channel."));
    }
    let ping_url = body.ping_url.trim().to_owned();
    let url_ok = |url: &str| url.is_empty() || notify::url_ok(url);
    if !url_ok(&ping_url) {
        return Err(ApiError::bad("invalid_ping_url", "Use a ping URL that starts with http:// or https:// and does not lead to a link-local or cloud metadata address."));
    }
    let webhook_url = body.webhook_url.map(|u| u.trim().to_owned());
    if webhook_url.as_deref().is_some_and(|u| !url_ok(u)) {
        return Err(ApiError::bad("invalid_webhook_url", "Use a webhook URL that starts with http:// or https:// and does not lead to a link-local or cloud metadata address."));
    }
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let (old_chat, old_ping): (String, Sql) = tx.query_row("SELECT telegram_chat_id, ping_url FROM settings", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let changed = [
            ("the Telegram token", token.is_some()),
            ("the Telegram chat", old_chat != chat_id),
            ("the webhook URL", webhook_url.is_some()),
            ("the ping URL", notify::revealed(app, &tx, "ping_url", old_ping)? != ping_url),
        ];
        for (setting, _) in changed.iter().filter(|c| c.1) {
            audit::note(&tx, &user, &format!("changed {setting}"), app.now())?;
        }
        let seal = |column, plain: Option<String>| plain.map(|plain| notify::sealed(app, &tx, column, &plain)).transpose();
        let (token, webhook_url, ping_url) = (seal("telegram_token", token)?, seal("webhook_url", webhook_url)?, seal("ping_url", Some(ping_url))?);
        tx.execute(
            "UPDATE settings SET telegram_token = coalesce(?, telegram_token), webhook_url = coalesce(?, webhook_url), telegram_chat_id = ?, ping_url = ?",
            params![token, webhook_url, chat_id, ping_url],
        )?;
        tx.commit()?;
        drop(conn);
        load_settings(app)
    })
    .await
}

async fn test_telegram(State(app): State<Shared>) -> Result<StatusCode, ApiError> {
    app.blocking(|app| {
        let Some((token, chat_id)) = notify::telegram_settings(app)? else {
            return Err(ApiError::conflict("telegram_not_set", "Save a bot token and a chat id first."));
        };
        notify::send_telegram(&app.telegram_api, &token, &chat_id, "Temuku: this is a test message.")
            .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "telegram_failed", format!("{e}. Check the bot token and the chat id.")))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn test_webhook(State(app): State<Shared>) -> Result<StatusCode, ApiError> {
    app.blocking(|app| {
        let Some(url) = notify::webhook_url(app)? else {
            return Err(ApiError::conflict("webhook_not_set", "Save a webhook URL first."));
        };
        let event = serde_json::json!({
            "event": "test", "kind": null, "server": null, "subject": null, "message": "Temuku: this is a test message.", "at": app.now(),
        });
        notify::send_webhook(&url, &event)
            .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "webhook_failed", format!("{e}. Check the webhook URL.")))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- events

#[derive(Deserialize)]
struct EventQuery {
    server: Option<String>,
}

/// A stream ends on shutdown, when its session ends and when its user may see other servers; the browser then reconnects.
async fn events(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    query: Result<Query<EventQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<(HeaderMap, Sse<impl Stream<Item = Result<Event, Infallible>>>), ApiError> {
    let mut rx = app.events.subscribe();
    let mut stopping = app.stopping.subscribe();
    // Subscribed before the access is read, so no change falls in between.
    let mut access = app.access.subscribe();
    let session = user.session;
    let look = move |app: &App| {
        let conn = app.conn();
        let user = auth::user_of(&conn, session)?;
        user.map(|user| Ok::<_, ApiError>((users::scope(&conn, &user)?, user))).transpose().map(|found| found.map(|(scope, user)| (user, scope)))
    };
    let Some((user, scope)) = app.blocking(look).await? else { return Err(ApiError::unauthorized("unauthenticated", "Log in to continue.")) };
    // Sessions expire without a signal.
    let mut recheck = tokio::time::interval(Duration::from_secs(60));
    recheck.reset();
    let chosen: Option<String> = query.ok().and_then(|q| q.0.server);
    let viewer = Viewer::new(&app, &user, chosen.clone())?;
    let mut queue: VecDeque<(&str, Arc<str>)> = VecDeque::new();
    let mut doubt = false;
    let next = async move || loop {
        let _ = &viewer;
        // First, so that nothing waiting in the queue gets out after the access is gone.
        if doubt || access.has_changed().unwrap_or(true) {
            access.mark_unchanged();
            doubt = false;
            if !matches!(app.blocking(look).await, Ok(Some((_, now))) if now == scope) {
                return None;
            }
        }
        if let Some((name, json)) = queue.pop_front() {
            return Some(Ok(Event::default().event(name).data(&*json)));
        }
        let allowed = |id: &str| scope.as_ref().is_none_or(|scope| scope.contains(id));
        tokio::select! {
            event = rx.recv() => match event {
                Ok(live::Event::Server { id, json }) if allowed(&id) => queue.push_back(("server", json)),
                Ok(live::Event::Deleted { id }) if allowed(&id) => queue.push_back(("server_deleted", serde_json::json!({ "id": id }).to_string().into())),
                Ok(live::Event::Live { id, brief, full }) if allowed(&id) => queue.push_back(("live", if chosen.as_ref() == Some(&id) { full } else { brief })),
                Ok(live::Event::Deploy { id, json }) if allowed(&id) => queue.push_back(("deploy", json)),
                Ok(live::Event::Project { id, json }) if allowed(&id) => queue.push_back(("project", json)),
                // Only an admin has no limits.
                Ok(live::Event::Proposal { json }) if scope.is_none() => queue.push_back(("proposal", json)),
                Ok(_) => {}
                // Also of a slow browser that missed updates: it connects again and asks for everything, as after any
                // break. So one that never reads costs the hub nothing.
                Err(RecvError::Lagged(_) | RecvError::Closed) => return None,
            },
            _ = recheck.tick() => doubt = true,
            _ = access.changed() => doubt = true,
            () = async { let _ = stopping.wait_for(|s| *s).await; } => return None,
        }
    };
    let stream = stream::unfold(next, |mut next| async move { next().await.map(|event| (event, next)) });
    // Nginx would otherwise hold events back.
    let headers = HeaderMap::from_iter([(HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no"))]);
    Ok((headers, Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))))
}
