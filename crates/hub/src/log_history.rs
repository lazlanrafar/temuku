//! Searches the logs that the deployer keeps on its server. The hub stores none of it, and hides values as in live logs.
use crate::{
    api::ApiError,
    auth::User,
    deploy, deployer,
    redact::Hidden,
    App, Shared,
};
use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use temuku_proto::deploy::{FindLogs, LogLine};

pub const MOST: u32 = 500;
/// How often the deployer is asked again when a line matched only by what the hub hides.
const ROUNDS: usize = 5;
/// The deployer cuts a line at 8 KB. More than this is not what it promised.
const MAX_LINES: usize = 20_000;

#[derive(Deserialize)]
pub struct Asked {
    #[serde(default)]
    text: String,
    from: Option<i64>,
    before: Option<i64>,
    limit: Option<u32>,
}

#[derive(Serialize)]
pub struct Page {
    /// The newest first. Lines of one millisecond are always on one page, so it can hold more than `limit`.
    pub lines: Vec<LogLine>,
    pub more: bool,
}

pub async fn get(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, query: Result<Query<Asked>, QueryRejection>) -> Result<Json<Page>, ApiError> {
    let Query(q) = query.map_err(|_| ApiError::bad("invalid_search", "from and before are Unix milliseconds, limit is 1 to 500."))?;
    let find = FindLogs { from: q.from, before: q.before, text: q.text, limit: q.limit.unwrap_or(200) };
    search(&app, user, id, find).await.map(Json)
}

/// Only for admins. The caller looks again at a connection that may have ended meanwhile.
pub async fn search(app: &Shared, user: User, id: String, mut find: FindLogs) -> Result<Page, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    if !(1..=MOST).contains(&find.limit) || find.text.chars().count() > 200 || find.text.contains(char::is_control) {
        return Err(ApiError::bad("invalid_search", "Search for up to 200 letters on one line, with a limit of 1 to 500."));
    }
    let look = move |app: &App| {
        let conn = app.conn();
        let row = deploy::find(&conn, &user, &id)?;
        if deploy::older_than(&conn, &row.server_id, deploy::LOGS_SINCE)? {
            return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old to keep logs. Update it with its install command."));
        }
        let hidden = deploy::hidden(app, &conn, &row.id)?;
        Ok((row, hidden))
    };
    let (row, mut hidden) = app.blocking(look.clone()).await?;
    let (mut page, limit) = (Page { lines: vec![], more: true }, find.limit as usize);
    for _ in 0..ROUNDS {
        let (mut lines, more) = deployer::find_logs(app, &row.server_id, row.slug.clone(), find.clone()).await?;
        lines.truncate(MAX_LINES);
        page.more = more && !lines.is_empty();
        find.before = lines.last().map(|l| l.at).or(find.before);
        let (look, text) = (look.clone(), find.text.clone());
        // Again: a deploy may have started meanwhile and brought other values.
        let (seen, lines) = app.blocking(move |app| {
            let hidden = hidden.and(look(app)?.1);
            let lines = shown(&hidden, lines, &text);
            Ok((hidden, lines))
        }).await?;
        hidden = seen;
        page.lines.extend(lines);
        if !page.more || page.lines.len() >= limit {
            break;
        }
    }
    // Nothing to see, but older lines match: that would tell that a hidden value holds the text.
    page.more &= !page.lines.is_empty();
    Ok(page)
}

/// Hides values. A line that matches no more goes: whoever searches could else find out a value letter by letter.
fn shown(hidden: &Hidden, mut lines: Vec<LogLine>, text: &str) -> Vec<LogLine> {
    // As the app wrote them, so that a value over several lines is found.
    lines.reverse();
    // Each long line was cut, whatever comes after it.
    let one = |line: String| if line.len() >= crate::redact::LONG_LINE { hidden.log(&[line], false).concat() } else { line };
    let (times, texts): (Vec<i64>, Vec<String>) = lines.into_iter().map(|l| (l.at, one(l.text))).unzip();
    let want = text.to_lowercase();
    let lines = times.into_iter().zip(hidden.log(&texts, false)).map(|(at, text)| LogLine { at, text });
    let mut lines: Vec<LogLine> = lines.filter(|l| l.text.to_lowercase().contains(&want)).collect();
    lines.reverse();
    lines
}
