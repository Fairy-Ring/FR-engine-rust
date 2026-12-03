extern crate alloc;

mod active_npc;
mod active_player;
mod build;
mod clients;
mod core;
pub mod counters;
pub mod db_types;
mod handlers;
/// Headless harness for `rs-test`; see [`harness::HarnessClient`].
#[cfg(all(feature = "harness", since_530))]
pub mod harness;
mod info;
mod map;
mod pathfinding;
mod phases;
#[cfg(since_377)]
mod region;
mod save;
mod script;
#[cfg(since_647)]
pub mod social;
pub mod support;

pub use self::core::{CycleResult, Engine, LoginRequest, TickStats, init_collision, with_engine};
pub use active_player::mute_deadline;
pub use clients::client_db::{
    AuthResult, DB_FENCE, Db, DbClientConfig, DbConfig, DbRequest, DbResponse, LoadResult,
    MAX_AUTH_RUNNING, MAX_AUTH_WAITING, ModOutcome, SaveOutcome, SyncOutcome, TAKEOVER_AFTER_SECS,
    db_client_task, prepare_schema, safe_player_name,
};
pub use clients::client_ether::{
    Broker, EtherInbound, EtherOutbound, EtherRegistration, EtherSession, ether_client_task,
    finish_resync, max_friends_cap,
};
pub use clients::client_game::{ClientHandle, ClientIO, MAX_UNSENT, create_io};
#[cfg(since_530)]
pub use handlers::message_public::{MAX_CHAT_CHARS, chat_bytes, chat_text};
pub use pathfinding::PathStats;
pub use phases::login::MAX_PLAYING_PER_IP;
pub use rs_entity::build::{MAX_NPCS, MAX_PLAYERS};
#[cfg(since_530)]
pub use rs_entity::subs::SubTable;
pub use save::PlayerProfile;

/// Base-37 name hash used by the classic social protocol. Invalid names hash
/// to zero and are ignored by the broker.
pub fn social_name_hash(name: &str) -> Option<u64> {
    let hash = rs_util::base37::to_userhash(name);
    (hash != 0).then_some(hash)
}

pub use db_types::{
    ChatLog, DeviceCheck, LobbyVisit, LogBatch, LoginAdmission, LoginDevice, ModAction,
    PlayedSession, ScriptErrorLog, SessionLog, WealthEvent, is_typeable_password,
};

// Keep this import-compatible name for the login response type.
pub use rs_protocol::LoginResponse;
