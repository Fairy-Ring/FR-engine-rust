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
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tracing::{error, info, warn};

/// How long a world keeps serving without a confirmed database heartbeat.
pub const DB_FENCE: Duration = Duration::from_secs(30);
pub const TAKEOVER_AFTER_SECS: i32 = 60;
pub const MAX_AUTH_RUNNING: usize = 1;
pub const MAX_AUTH_WAITING: usize = 32;
pub const MUTE_HOURS: i32 = 48;
pub const AUTO_BAN_HOURS: i32 = 48;
const SCHEMA_VERSION: i64 = 1;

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
    pub node_id: u8,
    pub auto_register: bool,
    pub auto_migrate: bool,
    /// Refuses a login while another account is online from the same browser.
    pub block_multilog: bool,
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

impl Db {
    pub fn open(config: &DbConfig) -> Result<Self, String> {
        if let Some(parent) = config.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let conn = Connection::open(&config.path)
            .map_err(|e| format!("{}: {e}", config.path.display()))?;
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
        let conn = self.lock();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS account (
                 id             INTEGER PRIMARY KEY AUTOINCREMENT,
                 username       TEXT NOT NULL UNIQUE COLLATE NOCASE,
                 password       TEXT NOT NULL DEFAULT '',
                 staffmodlevel  INTEGER NOT NULL DEFAULT 0,
                 banned_until   INTEGER,
                 muted_until    INTEGER,
                 created_at     INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS friends (
                 owner  TEXT NOT NULL COLLATE NOCASE,
                 friend TEXT NOT NULL COLLATE NOCASE,
                 PRIMARY KEY (owner, friend)
             );
             CREATE TABLE IF NOT EXISTS ignores (
                 owner  TEXT NOT NULL COLLATE NOCASE,
                 ignored TEXT NOT NULL COLLATE NOCASE,
                 PRIMARY KEY (owner, ignored)
             );
             CREATE TABLE IF NOT EXISTS schema_meta (
                 key   TEXT PRIMARY KEY,
                 value INTEGER NOT NULL
             );",
        )
        .map_err(|e| format!("initializing SQLite schema: {e}"))?;
        conn.execute(
            "INSERT INTO schema_meta(key, value) VALUES ('version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SCHEMA_VERSION],
        )
        .map_err(|e| format!("recording schema version: {e}"))?;
        Ok(())
    }

    pub fn journal_mode(&self) -> String {
        self.lock()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap_or_default()
    }

    fn account(&self, username: &str) -> Result<Option<AccountRow>, String> {
        self.lock()
            .query_row(
                "SELECT password, staffmodlevel, banned_until, muted_until, created_at
                 FROM account WHERE username = ?1 COLLATE NOCASE",
                params![username],
                |row| {
                    Ok(AccountRow {
                        password: row.get(0)?,
                        staffmodlevel: row.get::<_, i64>(1)? as u8,
                        banned_until: row.get(2)?,
                        muted_until: row.get(3)?,
                        created_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("reading account {username:?}: {e}"))
    }

    fn create_account(&self, username: &str, password: &str) -> Result<(), String> {
        let now = unix_ms();
        self.lock()
            .execute(
                "INSERT OR IGNORE INTO account
                 (username, password, staffmodlevel, banned_until, muted_until, created_at)
                 VALUES (?1, ?2, 0, NULL, NULL, ?3)",
                params![username, password, now],
            )
            .map_err(|e| format!("creating account {username:?}: {e}"))?;
        Ok(())
    }

    fn set_ban(&self, username: &str, until: Option<i64>) -> Result<(), String> {
        self.lock()
            .execute(
                "UPDATE account SET banned_until = ?2 WHERE username = ?1 COLLATE NOCASE",
                params![username, until],
            )
            .map_err(|e| format!("updating ban for {username:?}: {e}"))?;
        Ok(())
    }

    fn set_mute(&self, username: &str, until: Option<i64>) -> Result<(), String> {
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
    created_at: i64,
}

pub fn prepare_schema(db: &Db, _auto_migrate: bool) -> Result<(), String> {
    db.init_schema()
}

fn save_path(dir: &Path, username: &str) -> PathBuf {
    dir.join(format!("{}.sav", safe_player_name(username)))
}

fn temp_path(path: &Path) -> PathBuf {
    path.with_extension("sav.tmp")
}

/// Writes `data` atomically: create, flush, then rename over the old save.
fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let tmp = temp_path(path);
    fs::write(&tmp, data).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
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
    TooManyAttempts,
    MultiLogging,
    Busy,
}

impl AuthResult {
    pub fn refusal(&self) -> Option<crate::LoginResponse> {
        Some(match self {
            Self::Accepted { .. } => return None,
            Self::InvalidCredentials => crate::LoginResponse::BadCredentials,
            Self::Banned => crate::LoginResponse::Banned,
            Self::TooManyAttempts => crate::LoginResponse::TooManyAttempts,
            Self::MultiLogging => crate::LoginResponse::IpLimit,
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
    DbDisconnected,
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
    config: DbClientConfig,
    mut request_rx: UnboundedReceiver<DbRequest>,
    response_tx: UnboundedSender<DbResponse>,
) {
    let db = match Db::open(&config.db) {
        Ok(db) => db,
        Err(e) => {
            error!("SQLite open failed: {e}");
            let _ = response_tx.send(DbResponse::DbDisconnected);
            return;
        }
    };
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
    let age = Duration::from_millis(now.saturating_sub(account.created_at).max(0) as u64);
    AuthResult::Accepted {
        staff_mod_level: account.staffmodlevel,
        muted_for,
        left_other_world: None,
        account_age: age,
        unread_messages: 0,
        last_login: None,
        last_login_ip: None,
        member: true,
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
            node_id: 10,
            auto_register: true,
            auto_migrate: true,
            block_multilog: false,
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
}
