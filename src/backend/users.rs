//! Logged-on users, plus per-user resource totals (the Users tab).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::actions::Errors;
use super::util::run;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UserInfo {
    pub name: String,
    pub terminal: String,
    pub host: String,
    pub started: f64,
    pub session_id: String,
    pub kind: &'static str,
    pub totals: Totals,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Totals {
    pub procs: i32,
    pub cpu: f64,
    pub rss: u64,
}

/// How long an answer of loginctl's is good for while nobody logs on or off.
const SESSIONS_KEEP: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, PartialEq)]
struct Login {
    name: String,
    terminal: String,
    host: String,
    started: f64,
}

#[derive(Clone)]
struct Session {
    id: String,
    user: String,
    tty: String,
}

/// The login records in utmp.
fn logins() -> Vec<Login> {
    fn text(field: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = field
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
    // getutxent walks one shared cursor, so only one thread may at a time.
    static CURSOR: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = CURSOR.lock();
    let mut out = Vec::new();
    // SAFETY: the record returned stays valid until the next call, and is
    // copied out before that; the lock keeps other threads off the cursor.
    unsafe {
        libc::setutxent();
        while let Some(entry) = libc::getutxent().as_ref() {
            if entry.ut_type == libc::USER_PROCESS {
                out.push(Login {
                    name: text(&entry.ut_user),
                    terminal: text(&entry.ut_line),
                    host: text(&entry.ut_host),
                    started: entry.ut_tv.tv_sec as f64,
                });
            }
        }
        libc::endutxent();
    }
    out
}

fn parse_sessions(json: &str) -> Vec<Session> {
    let rows: Vec<Value> = serde_json::from_str(json).unwrap_or_default();
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    rows.iter()
        .map(|row| Session {
            id: text(&row["session"]),
            user: text(&row["user"]),
            tty: text(&row["tty"]),
        })
        .collect()
}

fn sessions() -> Vec<Session> {
    let args = [
        "list-sessions",
        "--no-pager",
        "--no-legend",
        "--output=json",
    ];
    run("loginctl", &args, Duration::from_secs(5))
        .map(|out| parse_sessions(&out.stdout))
        .unwrap_or_default()
}

/// The sessions behind these logins. Starting loginctl costs more than all
/// else on this tab, so it is only asked when its answer can be a new one.
fn sessions_of(logins: &[Login]) -> Vec<Session> {
    type Answer = (Instant, Vec<Login>, Vec<Session>);
    static LAST: Mutex<Option<Answer>> = Mutex::new(None);
    if logins.is_empty() {
        return Vec::new();
    }
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, of, sessions)) = &*last {
        if of == logins && at.elapsed() < SESSIONS_KEEP {
            return sessions.clone();
        }
    }
    let sessions = sessions();
    *last = Some((Instant::now(), logins.to_vec(), sessions.clone()));
    sessions
}

fn combine(
    logins: Vec<Login>,
    sessions: &[Session],
    by_user: BTreeMap<String, Totals>,
) -> Vec<UserInfo> {
    let mut out: Vec<UserInfo> = logins
        .into_iter()
        .map(|l| {
            let session = sessions
                .iter()
                .find(|s| s.user == l.name && (l.terminal.is_empty() || s.tty == l.terminal));
            let local = l.host.is_empty() || l.host.starts_with(':') || l.host == "localhost";
            UserInfo {
                session_id: session.map(|s| s.id.clone()).unwrap_or_default(),
                kind: if local { "Local" } else { "Remote" },
                totals: by_user.get(&l.name).copied().unwrap_or_default(),
                name: l.name,
                terminal: l.terminal,
                host: l.host,
                started: l.started,
            }
        })
        .collect();
    // Users with processes but no login record - system daemons - still
    // deserve a row.
    for (name, totals) in by_user {
        if !out.iter().any(|u| u.name == name) {
            out.push(UserInfo {
                name,
                kind: "Service",
                totals,
                ..Default::default()
            });
        }
    }
    out
}

/// Asks loginctl, so not for the main loop.
pub fn list_users(by_user: BTreeMap<String, Totals>) -> Vec<UserInfo> {
    let logins = logins();
    let sessions = sessions_of(&logins);
    combine(logins, &sessions, by_user)
}

pub fn logoff(session_id: &str) -> Errors {
    if session_id.is_empty() {
        return vec!["That user has no systemd-logind session to end.".into()];
    }
    let args = ["terminate-session", session_id];
    match run("loginctl", &args, Duration::from_secs(15)) {
        Ok(out) if out.ok => Vec::new(),
        Ok(out) if out.stderr.trim().is_empty() => vec!["Failed.".into()],
        Ok(out) => vec![out.stderr.trim().into()],
        Err(e) => vec![e],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logins_sessions_and_daemons_are_combined() {
        let login = |name: &str, tty: &str, host: &str| Login {
            name: name.into(),
            terminal: tty.into(),
            host: host.into(),
            started: 1.0,
        };
        let sessions = parse_sessions(
            r#"[{"session":"2","uid":1000,"user":"ann","seat":"seat0","tty":"tty1"},
                               {"session":"5","user":"ann","seat":null,"tty":"pts/1"}]"#,
        );
        let totals = Totals {
            procs: 3,
            cpu: 1.5,
            rss: 10,
        };
        let users = combine(
            vec![
                login("ann", "tty1", ":0"),
                login("ann", "pts/1", "10.0.0.9"),
            ],
            &sessions,
            BTreeMap::from([("ann".into(), totals), ("root".into(), totals)]),
        );
        let seen: Vec<_> = users
            .iter()
            .map(|u| (u.name.as_str(), u.session_id.as_str(), u.kind))
            .collect();
        assert_eq!(
            seen,
            [
                ("ann", "2", "Local"),
                ("ann", "5", "Remote"),
                ("root", "", "Service")
            ]
        );
        assert_eq!(users[0].totals, totals);
    }
}
