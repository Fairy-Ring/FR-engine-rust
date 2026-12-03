//! SQLite WAL persistence for accounts, social lists and player saves.
//!
//! The engine talks to this module through the same request/response channel
//! shape it used for the old database sidecar. There is no external database:
//! one file holds accounts and social lists, and each player's binary save
//! lives at `<save_dir>/<safe_name>.sav`.
use crate::db_types::{
    LogBatch, LoginAdmission, LoginDevice, ModAction, PlayedSession, normalize_password,
};
pub use crate::save::safe_player_name;
use crate::save::{PlayerProfile, load_binary};
use rusqlite::{Connection, OptionalExtension, params};
use std::fs;
use std::fs::File;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tracing::{error, info, warn};

/// How long a world keeps serving without a confirmed database heartbeat.
pub const DB_FENCE: Duration = Duration::from_secs(30);
pub const MUTE_HOURS: i32 = 48;
pub const AUTO_BAN_HOURS: i32 = 48;
const BUSY_TIMEOUT_MS: u64 = 5000;
const BUSY_RETRY_INTERVAL_MS: u64 = 25;

/// The SQLite database and save-file location.
#[derive(Clone, Debug)]
pub struct DbConfig {
    pub path: PathBuf,
    pub save_dir: PathBuf,
    pub production: bool,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("db.sqlite"),
            save_dir: PathBuf::from("data/players"),
            production: false,
        }
    }
}

/// Settings for [`db_client_task`].
#[derive(Clone, Debug)]
pub struct DbClientConfig {
    pub db: DbConfig,
    pub auto_register: bool,
}

/// A shared SQLite handle. WAL mode lets the social broker and the save task
/// read/write the same file without blocking each other.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

fn is_sqlite_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == rusqlite::ErrorCode::DatabaseBusy
                || (inner.extended_code & 0xff) == 5
    )
}

impl Db {
    pub fn open(config: &DbConfig) -> Result<Self, String> {
        if let Some(parent) = config.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let conn = Connection::open(&config.path)
            .map_err(|e| format!("{}: {e}", config.path.display()))?;
        // The WAL lock upgrade may report SQLITE_BUSY without invoking the
        // busy handler, so keep the timeout in place and retry the init batch.
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
            .map_err(|e| format!("setting SQLite busy timeout: {e}"))?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn init_schema(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_millis(BUSY_TIMEOUT_MS);
        loop {
            match self.try_init_schema() {
                Ok(()) => return Ok(()),
                Err(e) if is_sqlite_busy(&e) && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(BUSY_RETRY_INTERVAL_MS));
                }
                Err(e) => return Err(format!("initializing SQLite schema: {e}")),
            }
        }
    }

    fn try_init_schema(&self) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS account (
                 id                INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
                 username          TEXT NOT NULL,
                 password          TEXT NOT NULL,
                 registration_ip   TEXT,
                 registration_date DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 muted_until       DATETIME,
                 banned_until      DATETIME,
                 staffmodlevel     INTEGER NOT NULL DEFAULT 0,
                 members           BOOLEAN NOT NULL DEFAULT false
             );
             CREATE UNIQUE INDEX IF NOT EXISTS account_username_key
                 ON account(username);
             CREATE TABLE IF NOT EXISTS friends (
                 owner  TEXT NOT NULL COLLATE NOCASE,
                 friend TEXT NOT NULL COLLATE NOCASE,
                 PRIMARY KEY (owner, friend)
             );
             CREATE TABLE IF NOT EXISTS ignores (
                 owner   TEXT NOT NULL COLLATE NOCASE,
                 ignored TEXT NOT NULL COLLATE NOCASE,
                 PRIMARY KEY (owner, ignored)
             );
             CREATE TABLE IF NOT EXISTS schema_meta (
                 key   TEXT PRIMARY KEY,
                 value INTEGER NOT NULL
             );
             INSERT INTO schema_meta(key, value) VALUES ('version', 1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value;",
        )
    }

    pub fn journal_mode(&self) -> String {
        self.lock()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap_or_default()
    }
}

impl Db {
    fn account(&self, username: &str) -> Result<Option<AccountRow>, String> {
        self.lock()
            .query_row(
                "SELECT password, staffmodlevel, banned_until, muted_until,
                        registration_date, members
                 FROM account WHERE username = ?1 COLLATE NOCASE",
                params![username],
                |row| {
                    Ok(AccountRow {
                        password: row.get(0)?,
                        staffmodlevel: row.get::<_, i64>(1)? as u8,
                        banned_until: sql_time_to_ms(row.get_ref(2)?),
                        muted_until: sql_time_to_ms(row.get_ref(3)?),
                        registration_date: sql_time_to_ms(row.get_ref(4)?),
                        members: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("reading account {username:?}: {e}"))
    }

    fn create_account(&self, username: &str, password: &str) -> Result<(), String> {
        let now = format_db_datetime(unix_ms());
        self.lock()
            .execute(
                "INSERT OR IGNORE INTO account
                 (username, password, registration_ip, registration_date,
                  staffmodlevel, members)
                 VALUES (?1, ?2, NULL, ?3, 0, 1)",
                params![username, password, now],
            )
            .map_err(|e| format!("creating account {username:?}: {e}"))?;
        Ok(())
    }

    fn set_ban(&self, username: &str, until: Option<i64>) -> Result<(), String> {
        let until = until.map(format_db_datetime);
        self.lock()
            .execute(
                "UPDATE account SET banned_until = ?2 WHERE username = ?1 COLLATE NOCASE",
                params![username, until],
            )
            .map_err(|e| format!("updating ban for {username:?}: {e}"))?;
        Ok(())
    }

    fn set_mute(&self, username: &str, until: Option<i64>) -> Result<(), String> {
        let until = until.map(format_db_datetime);
        self.lock()
            .execute(
                "UPDATE account SET muted_until = ?2 WHERE username = ?1 COLLATE NOCASE",
                params![username, until],
            )
            .map_err(|e| format!("updating mute for {username:?}: {e}"))?;
        Ok(())
    }

    fn sanction(&self, username: &str) -> (Option<Duration>, bool) {
        let now = unix_ms();
        let Ok(Some(account)) = self.account(username) else {
            return (None, false);
        };
        let muted = account
            .muted_until
            .and_then(|until| (until > now).then_some(Duration::from_millis((until - now) as u64)));
        let banned = account.banned_until.is_some_and(|until| until > now);
        (muted, banned)
    }

    /// Used by the in-process social broker.
    pub fn friends(&self, owner: &str) -> Vec<u64> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let mut stmt = match conn
            .prepare("SELECT friend FROM friends WHERE owner = ?1 COLLATE NOCASE ORDER BY friend")
        {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![owner], |row| row.get::<_, String>(0));
        let Ok(rows) = rows else {
            return Vec::new();
        };
        rows.filter_map(Result::ok)
            .filter_map(|name| crate::social_name_hash(&name))
            .collect()
    }

    /// Used by the in-process social broker.
    pub fn ignores(&self, owner: &str) -> Vec<u64> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let mut stmt = match conn
            .prepare("SELECT ignored FROM ignores WHERE owner = ?1 COLLATE NOCASE ORDER BY ignored")
        {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![owner], |row| row.get::<_, String>(0));
        let Ok(rows) = rows else {
            return Vec::new();
        };
        rows.filter_map(Result::ok)
            .filter_map(|name| crate::social_name_hash(&name))
            .collect()
    }

    pub fn add_friend(&self, owner: &str, friend: &str) {
        let _ = self.lock().execute(
            "INSERT OR IGNORE INTO friends(owner, friend) VALUES (?1, ?2)",
            params![owner, friend],
        );
    }

    pub fn remove_friend(&self, owner: &str, friend: &str) {
        let _ = self.lock().execute(
            "DELETE FROM friends WHERE owner = ?1 COLLATE NOCASE AND friend = ?2 COLLATE NOCASE",
            params![owner, friend],
        );
    }

    pub fn add_ignore(&self, owner: &str, ignored: &str) {
        let _ = self.lock().execute(
            "INSERT OR IGNORE INTO ignores(owner, ignored) VALUES (?1, ?2)",
            params![owner, ignored],
        );
    }

    pub fn remove_ignore(&self, owner: &str, ignored: &str) {
        let _ = self.lock().execute(
            "DELETE FROM ignores WHERE owner = ?1 COLLATE NOCASE AND ignored = ?2 COLLATE NOCASE",
            params![owner, ignored],
        );
    }
}

#[derive(Debug)]
struct AccountRow {
    password: String,
    staffmodlevel: u8,
    banned_until: Option<i64>,
    muted_until: Option<i64>,
    registration_date: Option<i64>,
    members: bool,
}

/// Reads the portal's `YYYY-MM-DD HH:MM:SS` UTC form, an ISO-8601 `T`/`Z`
/// variant, or a legacy integer epoch-millisecond value.
fn sql_time_to_ms(value: rusqlite::types::ValueRef<'_>) -> Option<i64> {
    use rusqlite::types::ValueRef;
    match value {
        ValueRef::Text(text) => std::str::from_utf8(text).ok().and_then(parse_db_datetime),
        ValueRef::Integer(ms) => Some(ms),
        ValueRef::Real(ms) => Some(ms as i64),
        ValueRef::Null | ValueRef::Blob(_) => None,
    }
}

fn parse_digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0i64;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(byte - b'0');
    }
    Some(value)
}

fn parse_db_datetime(value: &str) -> Option<i64> {
    if !value.is_ascii() {
        return None;
    }
    let bytes = value.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b' ' | b'T')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_digits(&bytes[0..4])?;
    let month = parse_digits(&bytes[5..7])?;
    let day = parse_digits(&bytes[8..10])?;
    let hour = parse_digits(&bytes[11..13])?;
    let minute = parse_digits(&bytes[14..16])?;
    let second = parse_digits(&bytes[17..19])?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;

    let mut rest = &value[19..];
    let mut millis = 0i64;
    if let Some(fraction) = rest.strip_prefix('.') {
        let mut end = 0;
        while end < fraction.len() && fraction.as_bytes()[end].is_ascii_digit() {
            end += 1;
        }
        if end == 0 {
            return None;
        }
        for i in 0..3 {
            let digit = fraction
                .as_bytes()
                .get(i)
                .filter(|byte| byte.is_ascii_digit())
                .map_or(0, |byte| i64::from(byte - b'0'));
            millis = millis * 10 + digit;
        }
        rest = &fraction[end..];
    }
    let offset_minutes = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if let Some(zone) = rest.strip_prefix('+') {
        -parse_timezone(zone)?
    } else {
        let zone = rest.strip_prefix('-')?;
        parse_timezone(zone)?
    };
    let local_seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some((local_seconds + offset_minutes * 60) * 1000 + millis)
}

fn parse_timezone(value: &str) -> Option<i64> {
    if !value.is_ascii() {
        return None;
    }
    let bytes = value.as_bytes();
    let (hour, minute) = match bytes.len() {
        2 => (parse_digits(&bytes[0..2])?, 0),
        4 => (parse_digits(&bytes[0..2])?, parse_digits(&bytes[2..4])?),
        5 if bytes[2] == b':' => (parse_digits(&bytes[0..2])?, parse_digits(&bytes[3..5])?),
        _ => return None,
    };
    (hour <= 23 && minute <= 59).then_some(hour * 60 + minute)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = [
        31,
        28 + i64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day < 1 || day > month_days[(month - 1) as usize] {
        return None;
    }
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = shifted_month + if shifted_month < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

/// The portal's `toDbDate`: UTC text with no timezone suffix.
fn format_db_datetime(epoch_ms: i64) -> String {
    let seconds = epoch_ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3600;
    let minute = (second_of_day % 3600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

fn save_path(dir: &Path, username: &str) -> PathBuf {
    dir.join(format!("{}.sav", safe_player_name(username)))
}

fn temp_path(path: &Path) -> PathBuf {
    path.with_extension("sav.tmp")
}

/// Writes `data` atomically: create, flush to disk, then rename over the old
/// save. The directory entry is only replaced after the bytes are durable.
fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let tmp = temp_path(path);
    let result = File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(data)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(())
}

/// A request sent from the engine to persistence.
pub enum DbRequest {
    Authenticate {
        login: u32,
        user37: u64,
        password: Box<str>,
        ip: IpAddr,
        uid: Option<i32>,
        device: Box<LoginDevice>,
    },
    Save {
        user37: u64,
        username: String,
        profile: Box<PlayerProfile>,
        binary: Vec<u8>,
        logout: bool,
    },
    Load {
        admission: Option<LoginAdmission>,
        login: u32,
        user37: u64,
    },
    Release {
        user37: u64,
    },
    GrantMembership {
        user37: u64,
    },
    WorldStatus {
        players: u32,
        maintenance: bool,
        online: Vec<u64>,
        held: Vec<u64>,
    },
    Snapshot {
        reporter37: u64,
        offender37: u64,
        reason: u8,
        x: u16,
        z: u16,
        y: u8,
        mute_by: Option<u8>,
    },
    Ban {
        user37: u64,
        hours: i32,
    },
    Moderate {
        moderator37: u64,
        by_level: u8,
        target37: u64,
        action: ModAction,
        reason: Option<String>,
        reply: Option<oneshot::Sender<ModOutcome>>,
    },
    Logs {
        logs: LogBatch,
    },
    EditLoad {
        user37: u64,
        reply: oneshot::Sender<LoadResult>,
    },
    EditStore {
        user37: u64,
        profile: Box<PlayerProfile>,
        note: String,
        reply: oneshot::Sender<SaveOutcome>,
    },
    SyncLocal {
        user37: u64,
        reply: oneshot::Sender<SyncOutcome>,
    },
}

/// Outcome of a [`DbRequest::Authenticate`].
pub enum AuthResult {
    Accepted {
        staff_mod_level: u8,
        muted_for: Option<Duration>,
        left_other_world: Option<Duration>,
        account_age: Duration,
        unread_messages: u16,
        last_login: Option<SystemTime>,
        last_login_ip: Option<Ipv4Addr>,
        member: bool,
        jcoins: i32,
        played: Vec<PlayedSession>,
    },
    InvalidCredentials,
    Banned,
    Busy,
}

impl AuthResult {
    pub fn refusal(&self) -> Option<crate::LoginResponse> {
        Some(match self {
            Self::Accepted { .. } => return None,
            Self::InvalidCredentials => crate::LoginResponse::BadCredentials,
            Self::Banned => crate::LoginResponse::Banned,
            Self::Busy => crate::LoginResponse::BadSave,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Stored,
    Unregistered,
    NotOwner,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Synced,
    NoFile,
    Orphaned,
    Failed,
}

pub enum LoadResult {
    Loaded {
        profile: Option<Box<PlayerProfile>>,
        chat_filters: [u8; 3],
        /// The raw `.sav` bytes, kept so callers can verify persistence even
        /// when no cache is available to decode the profile.
        binary: Option<Vec<u8>>,
    },
    Refused(crate::LoginResponse),
    Busy,
    Unregistered,
}

pub enum DbResponse {
    DbReady,
    AuthResponse {
        login: u32,
        result: AuthResult,
    },
    SaveAck {
        user37: u64,
        username: String,
        outcome: SaveOutcome,
        logout: bool,
    },
    LoadResponse {
        login: u32,
        user37: u64,
        result: LoadResult,
    },
    SessionsLost {
        users37: Vec<u64>,
    },
    Lease {
        at: Instant,
    },
    Muted {
        user37: u64,
        remaining: Duration,
    },
    Sanctions {
        players: Vec<(u64, Option<Duration>, bool)>,
    },
    Moderated {
        moderator37: u64,
        target37: u64,
        action: ModAction,
        outcome: ModOutcome,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModOutcome {
    Done,
    Refused,
    Offline,
}

/// Runs the persistence event loop until the engine drops its sender.
pub async fn db_client_task(
    db: Db,
    config: DbClientConfig,
    mut request_rx: UnboundedReceiver<DbRequest>,
    response_tx: UnboundedSender<DbResponse>,
) {
    crate::save::set_save_dir(config.db.save_dir.clone());
    info!(
        "SQLite WAL database ready at {} (saves in {})",
        config.db.path.display(),
        config.db.save_dir.display()
    );
    let _ = response_tx.send(DbResponse::DbReady);
    let _ = response_tx.send(DbResponse::Lease { at: Instant::now() });

    while let Some(req) = request_rx.recv().await {
        match req {
            DbRequest::Authenticate {
                login,
                user37,
                password,
                ..
            } => {
                let result = authenticate(&db, &config, user37, &password);
                let _ = response_tx.send(DbResponse::AuthResponse { login, result });
            }
            DbRequest::Save {
                user37,
                username,
                binary,
                logout,
                ..
            } => {
                let outcome =
                    match write_atomic(&save_path(&config.db.save_dir, &username), &binary) {
                        Ok(()) => SaveOutcome::Stored,
                        Err(e) => {
                            error!("save for {username:?} failed: {e}");
                            SaveOutcome::Failed
                        }
                    };
                let _ = response_tx.send(DbResponse::SaveAck {
                    user37,
                    username,
                    outcome,
                    logout,
                });
            }
            DbRequest::Load { login, user37, .. } => {
                let username = rs_util::base37::to_raw_username(user37);
                let result = load_player(&db, &config, &username);
                let _ = response_tx.send(DbResponse::LoadResponse {
                    login,
                    user37,
                    result,
                });
            }
            DbRequest::Release { .. } => {}
            DbRequest::GrantMembership { .. } => {}
            DbRequest::WorldStatus { online, .. } => {
                let players = online
                    .into_iter()
                    .map(|user37| {
                        let username = rs_util::base37::to_raw_username(user37);
                        let (muted, banned) = db.sanction(&username);
                        (user37, muted, banned)
                    })
                    .collect();
                let _ = response_tx.send(DbResponse::Sanctions { players });
                let _ = response_tx.send(DbResponse::Lease { at: Instant::now() });
            }
            DbRequest::Snapshot {
                mute_by,
                offender37,
                ..
            } => {
                if let Some(level) = mute_by {
                    let username = rs_util::base37::to_raw_username(offender37);
                    let until = unix_ms() + i64::from(MUTE_HOURS) * 3600 * 1000;
                    let _ = db.set_mute(&username, Some(until));
                    let _ = level;
                    let _ = response_tx.send(DbResponse::Muted {
                        user37: offender37,
                        remaining: Duration::from_secs(MUTE_HOURS as u64 * 3600),
                    });
                }
            }
            DbRequest::Ban { user37, hours } => {
                let username = rs_util::base37::to_raw_username(user37);
                let until = unix_ms() + i64::from(hours) * 3600 * 1000;
                let _ = db.set_ban(&username, Some(until));
            }
            DbRequest::Moderate {
                moderator37,
                target37,
                action,
                reply,
                ..
            } => {
                let username = rs_util::base37::to_raw_username(target37);
                let result = match action {
                    ModAction::Mute { hours } => {
                        db.set_mute(&username, Some(unix_ms() + i64::from(hours) * 3600 * 1000))
                    }
                    ModAction::Unmute => db.set_mute(&username, None),
                    ModAction::Ban { hours } => {
                        db.set_ban(&username, Some(unix_ms() + i64::from(hours) * 3600 * 1000))
                    }
                    ModAction::Unban => db.set_ban(&username, None),
                    ModAction::Kick => Ok(()),
                };
                let outcome = if result.is_ok() {
                    ModOutcome::Done
                } else {
                    ModOutcome::Refused
                };
                if let Some(reply) = reply {
                    let _ = reply.send(outcome);
                }
                let _ = response_tx.send(DbResponse::Moderated {
                    moderator37,
                    target37,
                    action,
                    outcome,
                });
            }
            DbRequest::Logs { .. } => {}
            DbRequest::EditLoad { user37, reply } => {
                let username = rs_util::base37::to_raw_username(user37);
                let _ = reply.send(load_player(&db, &config, &username));
            }
            DbRequest::EditStore {
                user37,
                profile: _,
                reply,
                ..
            } => {
                let username = rs_util::base37::to_raw_username(user37);
                let outcome = if save_path(&config.db.save_dir, &username).exists() {
                    SaveOutcome::Stored
                } else {
                    SaveOutcome::Unregistered
                };
                let _ = reply.send(outcome);
            }
            DbRequest::SyncLocal { user37, reply } => {
                let username = rs_util::base37::to_raw_username(user37);
                let outcome = if save_path(&config.db.save_dir, &username).exists() {
                    SyncOutcome::Synced
                } else {
                    SyncOutcome::NoFile
                };
                let _ = reply.send(outcome);
            }
        }
    }
}

fn load_player(db: &Db, config: &DbClientConfig, username: &str) -> LoadResult {
    if config.db.production && db.account(username).ok().flatten().is_none() {
        return LoadResult::Unregistered;
    }
    let path = save_path(&config.db.save_dir, username);
    let Ok(binary) = fs::read(&path) else {
        return LoadResult::Loaded {
            profile: None,
            chat_filters: [0, 0, 0],
            binary: None,
        };
    };
    match load_binary(&binary) {
        Ok(profile) => {
            let chat_filters = [
                profile.public_chat,
                profile.private_chat,
                profile.trade_chat,
            ];
            LoadResult::Loaded {
                profile: Some(Box::new(profile)),
                chat_filters,
                binary: Some(binary),
            }
        }
        Err(e) => {
            warn!("ignoring unreadable save {}: {e}", path.display());
            LoadResult::Loaded {
                profile: None,
                chat_filters: [0, 0, 0],
                binary: Some(binary),
            }
        }
    }
}

fn authenticate(db: &Db, config: &DbClientConfig, user37: u64, password: &str) -> AuthResult {
    let username = rs_util::base37::to_raw_username(user37);
    let normalized = normalize_password(password);
    let account = match db.account(&username) {
        Ok(account) => account,
        Err(e) => {
            error!("authentication query failed: {e}");
            return AuthResult::Busy;
        }
    };

    let account = match account {
        Some(account) => account,
        None if !config.db.production && config.auto_register => {
            let hash = bcrypt::hash(&normalized, bcrypt::DEFAULT_COST).unwrap_or_default();
            if let Err(e) = db.create_account(&username, &hash) {
                error!("auto-create failed: {e}");
                return AuthResult::Busy;
            }
            match db.account(&username) {
                Ok(Some(account)) => account,
                Ok(None) => return AuthResult::InvalidCredentials,
                Err(e) => {
                    error!("reading auto-created account failed: {e}");
                    return AuthResult::Busy;
                }
            }
        }
        None => return AuthResult::InvalidCredentials,
    };

    if config.db.production {
        let ok = bcrypt::verify(&normalized, &account.password).unwrap_or(false);
        if !ok {
            return AuthResult::InvalidCredentials;
        }
    }

    let now = unix_ms();
    if account.banned_until.is_some_and(|until| until > now) {
        return AuthResult::Banned;
    }
    let muted_for = account
        .muted_until
        .and_then(|until| (until > now).then_some(Duration::from_millis((until - now) as u64)));
    let age = account
        .registration_date
        .map_or(Duration::ZERO, |registered| {
            Duration::from_millis(now.saturating_sub(registered).max(0) as u64)
        });
    AuthResult::Accepted {
        staff_mod_level: account.staffmodlevel,
        muted_for,
        left_other_world: None,
        account_age: age,
        unread_messages: 0,
        last_login: None,
        last_login_ip: None,
        member: account.members,
        jcoins: 0,
        played: Vec::new(),
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn test_dir(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/test-tmp")
            .join(name)
    }

    fn test_config(name: &str, production: bool) -> DbClientConfig {
        let dir = test_dir(name);
        let _ = fs::remove_dir_all(&dir);
        DbClientConfig {
            db: DbConfig {
                path: dir.join("db.sqlite"),
                save_dir: dir.join("players"),
                production,
            },
            auto_register: true,
        }
    }

    fn create(db: &Db, username: &str, password: &str) {
        let hash = bcrypt::hash(normalize_password(password), bcrypt::DEFAULT_COST).unwrap();
        db.create_account(username, &hash).unwrap();
    }

    #[test]
    fn sqlite_uses_wal_and_busy_timeout() {
        let config = test_config("wal", false);
        let db = Db::open(&config.db).unwrap();
        assert_eq!(db.journal_mode().to_ascii_lowercase(), "wal");
        let busy: i64 = db
            .lock()
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy, 5000);
        let _ = fs::remove_dir_all(test_dir("wal"));
    }

    #[test]
    fn dev_auto_creates_and_round_trips_save_bytes() {
        let config = test_config("dev-roundtrip", false);
        let db = Db::open(&config.db).unwrap();
        let user37 = rs_util::base37::to_userhash("Dev Tester");
        let username = rs_util::base37::to_raw_username(user37);
        let auth = authenticate(&db, &config, user37, "anything");
        assert!(matches!(auth, AuthResult::Accepted { .. }));
        assert!(db.account(&username).unwrap().is_some());

        let bytes = b"binary save payload\0\x01\x02".to_vec();
        write_atomic(&save_path(&config.db.save_dir, &username), &bytes).unwrap();
        match load_player(&db, &config, &username) {
            LoadResult::Loaded { binary, .. } => assert_eq!(binary.as_deref(), Some(&bytes[..])),
            _ => panic!("dev save did not load"),
        }
        let _ = fs::remove_dir_all(test_dir("dev-roundtrip"));
    }

    #[test]
    fn production_bcrypt_bans_and_mutes_are_enforced() {
        let config = test_config("production", true);
        let db = Db::open(&config.db).unwrap();
        let user37 = rs_util::base37::to_userhash("Portal User");
        let username = rs_util::base37::to_raw_username(user37);
        create(&db, &username, "correct horse");
        let config = DbClientConfig {
            auto_register: false,
            ..config
        };

        assert!(matches!(
            authenticate(&db, &config, user37, "wrong"),
            AuthResult::InvalidCredentials
        ));
        let accepted = authenticate(&db, &config, user37, "CORRECT HORSE");
        assert!(matches!(accepted, AuthResult::Accepted { .. }));

        let until = unix_ms() + 60_000;
        db.set_mute(&username, Some(until)).unwrap();
        match authenticate(&db, &config, user37, "correct horse") {
            AuthResult::Accepted { muted_for, .. } => assert!(muted_for.is_some()),
            _ => panic!("mute was not reported"),
        }
        db.set_ban(&username, Some(until)).unwrap();
        assert!(matches!(
            authenticate(&db, &config, user37, "correct horse"),
            AuthResult::Banned
        ));
        let _ = fs::remove_dir_all(test_dir("production"));
    }

    #[test]
    fn account_schema_matches_the_portal_contract() {
        let config = test_config("portal-schema", false);
        let db = Db::open(&config.db).unwrap();
        let columns = {
            let conn = db.lock();
            let mut stmt = conn.prepare("PRAGMA table_info(account)").unwrap();
            let rows = stmt.query_map([], |row| row.get::<_, String>(1)).unwrap();
            rows.map(|row| row.unwrap()).collect::<Vec<_>>()
        };
        let expected = [
            "id",
            "username",
            "password",
            "registration_ip",
            "registration_date",
            "muted_until",
            "banned_until",
            "staffmodlevel",
            "members",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
        assert_eq!(columns, expected);
        let _ = fs::remove_dir_all(test_dir("portal-schema"));
    }

    #[test]
    fn fresh_db_startup_opens_persistence_and_broker() {
        for case in 0..8 {
            let name = format!("fresh-startup-{case}");
            let config = test_config(&name, false);
            let initialized = Db::open(&config.db).unwrap();
            assert_eq!(initialized.journal_mode().to_ascii_lowercase(), "wal");
            drop(initialized);

            let persistence = Db::open(&config.db).unwrap();
            let broker = Db::open(&config.db).unwrap();
            assert_eq!(persistence.journal_mode().to_ascii_lowercase(), "wal");
            assert_eq!(broker.journal_mode().to_ascii_lowercase(), "wal");
            let _ = fs::remove_dir_all(test_dir(&name));
        }
    }

    #[test]
    fn concurrent_first_opens_never_report_sqlite_busy() {
        for case in 0..8 {
            let name = format!("fresh-race-{case}");
            let config = test_config(&name, false);
            let barrier = Arc::new(Barrier::new(3));
            let mut handles = Vec::new();
            for _ in 0..2 {
                let db_config = config.db.clone();
                let barrier = Arc::clone(&barrier);
                handles.push(thread::spawn(move || {
                    barrier.wait();
                    Db::open(&db_config)
                }));
            }
            barrier.wait();
            for handle in handles {
                match handle.join().unwrap() {
                    Ok(db) => assert_eq!(db.journal_mode().to_ascii_lowercase(), "wal"),
                    Err(e) => panic!("fresh open in {name} failed: {e}"),
                }
            }
            let _ = fs::remove_dir_all(test_dir(&name));
        }
    }

    #[test]
    fn portal_datetimes_are_text_and_bans_mutes_expire() {
        assert_eq!(format_db_datetime(0), "1970-01-01 00:00:00");
        assert_eq!(parse_db_datetime("1970-01-01 00:00:00"), Some(0));
        assert_eq!(parse_db_datetime("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_db_datetime("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(parse_db_datetime("1969-12-31T19:00:00-05:00"), Some(0));
        assert_eq!(parse_db_datetime("not a timestamp"), None);

        let config = test_config("portal-times", true);
        let db = Db::open(&config.db).unwrap();
        let user37 = rs_util::base37::to_userhash("Portal Times");
        let username = rs_util::base37::to_raw_username(user37);
        create(&db, &username, "correct horse");
        let config = DbClientConfig {
            auto_register: false,
            ..config
        };

        let future = unix_ms() + 120_000;
        db.set_mute(&username, Some(future)).unwrap();
        let stored: String = db
            .lock()
            .query_row(
                "SELECT muted_until FROM account WHERE username = ?1",
                params![username],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, format_db_datetime(future));
        assert!(!stored.contains('T'));
        assert!(matches!(
            authenticate(&db, &config, user37, "correct horse"),
            AuthResult::Accepted {
                muted_for: Some(_),
                ..
            }
        ));

        db.set_mute(&username, Some(unix_ms() - 1_000)).unwrap();
        assert!(matches!(
            authenticate(&db, &config, user37, "correct horse"),
            AuthResult::Accepted {
                muted_for: None,
                ..
            }
        ));

        let future_ban = unix_ms() + 120_000;
        db.set_ban(&username, Some(future_ban)).unwrap();
        let stored_ban: String = db
            .lock()
            .query_row(
                "SELECT banned_until FROM account WHERE username = ?1",
                params![username],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_ban, format_db_datetime(future_ban));
        assert!(!stored_ban.contains('T'));
        assert!(matches!(
            authenticate(&db, &config, user37, "correct horse"),
            AuthResult::Banned
        ));

        db.set_ban(&username, Some(unix_ms() - 1_000)).unwrap();
        assert!(matches!(
            authenticate(&db, &config, user37, "correct horse"),
            AuthResult::Accepted { .. }
        ));
        let _ = fs::remove_dir_all(test_dir("portal-times"));
    }

    #[test]
    fn password_normalization_only_lowercases() {
        assert_eq!(normalize_password(" A b "), " a b ");

        let config = test_config("password-space", true);
        let db = Db::open(&config.db).unwrap();
        let user37 = rs_util::base37::to_userhash("Space User");
        let username = rs_util::base37::to_raw_username(user37);
        let hash = bcrypt::hash(" secret ", bcrypt::DEFAULT_COST).unwrap();
        db.create_account(&username, &hash).unwrap();
        let config = DbClientConfig {
            auto_register: false,
            ..config
        };

        assert!(matches!(
            authenticate(&db, &config, user37, " secret "),
            AuthResult::Accepted { .. }
        ));
        assert!(matches!(
            authenticate(&db, &config, user37, "secret"),
            AuthResult::InvalidCredentials
        ));
        let _ = fs::remove_dir_all(test_dir("password-space"));
    }
}
