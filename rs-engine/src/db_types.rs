//! Small value types shared by login, chat, moderation and persistence.
//!
//! These replace the old `rs-db` crate's public surface without pulling in a
//! database driver. The SQLite implementation lives in
//! [`crate::clients::client_db`].

use std::net::IpAddr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceCheck {
    Sealed,
    Broken,
    Missing,
}

/// Browser/device metadata supplied by the web client. It is descriptive, not
/// trusted, but it keeps the login record useful for moderation.
#[derive(Clone, Debug, Default)]
pub struct LoginDevice {
    pub web: bool,
    pub user_agent: Option<String>,
    pub platform: Option<String>,
    pub language: Option<String>,
    pub touch: bool,
    pub fingerprint: Option<u8>,
    pub engine: Option<String>,
    pub js_platform: Option<String>,
    pub gpu: Option<String>,
    pub check: Option<DeviceCheck>,
    pub agent_differs: bool,
}

impl LoginDevice {
    pub fn tampering(&self) -> Vec<&'static str> {
        match self.check {
            Some(DeviceCheck::Sealed) if !self.agent_differs => Vec::new(),
            Some(DeviceCheck::Sealed) => vec!["agent_differs"],
            Some(DeviceCheck::Broken) => vec!["broken_check"],
            Some(DeviceCheck::Missing) => vec!["no_check"],
            None => Vec::new(),
        }
    }
}

/// Per-address admission data attached to a login claim.
#[derive(Clone, Debug)]
pub struct LoginAdmission {
    pub ip: IpAddr,
    pub max_per_ip: u8,
    pub allow_direct: bool,
    pub lobby_instance: Option<u64>,
    pub visit: Option<LobbyVisit>,
}

#[derive(Clone, Copy, Debug)]
pub struct LobbyVisit {
    pub client_session: i64,
    pub revision: u16,
}

/// A recent play session used by the login UI.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlayedSession {
    pub started_ms: i64,
    pub duration_ms: i32,
    pub return_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModAction {
    Mute { hours: i32 },
    Unmute,
    Ban { hours: i32 },
    Unban,
    Kick,
}

pub mod chat_channel {
    pub const PUBLIC: i16 = 0;
    pub const PRIVATE: i16 = 1;
    pub const FRIENDS_CHAT: i16 = 2;
    pub const CLAN: i16 = 3;
}

pub mod log_type {
    pub const STAFF_COMMAND: i16 = 1;
}

pub mod transfer {
    pub const SPAWNED: i16 = 1;
    pub const TRADE: i16 = 2;
    pub const STAKE: i16 = 3;
    pub const GIVE: i16 = 4;
    pub const TAKE: i16 = 5;
    pub const DROP: i16 = 6;
}

#[derive(Clone, Debug)]
pub struct ChatLog {
    pub name_hash: u64,
    pub channel: i16,
    pub to_name_hash: Option<u64>,
    pub x: i16,
    pub z: i16,
    pub y: i16,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct SessionLog {
    pub name_hash: u64,
    pub x: i16,
    pub z: i16,
    pub y: i16,
    pub event_type: i16,
    pub event: String,
}

#[derive(Clone, Debug)]
pub struct WealthEvent {
    pub name_hash: u64,
    pub x: i16,
    pub z: i16,
    pub y: i16,
    pub event_type: i16,
    pub item: String,
    pub count: i32,
    pub value: i32,
    pub counterpart: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ScriptErrorLog {
    pub first_ms: i64,
    pub last_ms: i64,
    pub count: u32,
    pub script: String,
    pub file: String,
    pub line: i32,
    pub message: String,
    pub trace: String,
    pub name_hash: Option<u64>,
    pub npc: Option<String>,
    pub x: i16,
    pub z: i16,
    pub y: i16,
    pub replay_id: Option<i64>,
    pub replay_ms: Option<i32>,
}

#[derive(Clone, Debug, Default)]
pub struct LogBatch {
    pub chat: Vec<ChatLog>,
    pub sessions: Vec<SessionLog>,
    pub wealth: Vec<WealthEvent>,
    pub script_errors: Vec<ScriptErrorLog>,
}

impl LogBatch {
    pub fn is_empty(&self) -> bool {
        self.chat.is_empty()
            && self.sessions.is_empty()
            && self.wealth.is_empty()
            && self.script_errors.is_empty()
    }
}

/// Passwords clients can actually type, as opposed to malformed login blocks.
pub fn is_typeable_password(password: &str) -> bool {
    (1..=32).contains(&password.len())
        && password.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
}

/// The account-level form of a password: the portal stores bcrypt hashes of
/// this normalized value.
pub fn normalize_password(password: &str) -> String {
    password.trim().to_lowercase()
}
