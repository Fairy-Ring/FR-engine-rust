//! In-process world social and session broker.
//!
//! This replaces the old Elixir sidecar. One broker lives inside the server
//! process. It owns the online-session table, login reservations,
//! friends/ignore lists (persisted through [`Db`]) and private-message
//! routing. There is no socket, Erlang cookie, EPMD or child process.

use crate::clients::client_db::Db;
use rs_util::base37::to_raw_username;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

/// The most names an ignore list holds, matching the client.
pub const MAX_IGNORES: usize = 100;
const LOGIN_RESERVATION: Duration = Duration::from_secs(10);

pub fn max_friends_cap(is_member: bool) -> u16 {
    if is_member { 200 } else { 100 }
}

/// World registration retained for the engine's login flow.
#[derive(Clone, Copy, Debug)]
pub struct EtherRegistration {
    pub node_id: u8,
    pub lobby: bool,
}

/// What the broker needs to start a player's session.
pub struct EtherSession {
    pub user37: u64,
    pub pid: u16,
    pub member: bool,
    pub private_mode: u8,
    pub ip: Option<IpAddr>,
}

impl EtherSession {
    pub fn login(self, tx: &UnboundedSender<EtherOutbound>) {
        let user37 = self.user37;
        let _ = tx.send(EtherOutbound::PlayerLogin {
            user37,
            pid: self.pid,
            max_friends: max_friends_cap(self.member),
            ip: self.ip,
        });
        let _ = tx.send(EtherOutbound::ChatModeUpdate {
            user37,
            private_mode: self.private_mode,
        });
        let _ = tx.send(EtherOutbound::RequestLists { user37 });
    }

    pub fn resync(self, tx: &UnboundedSender<EtherOutbound>) {
        let _ = tx.send(EtherOutbound::PlayerResync {
            user37: self.user37,
            pid: self.pid,
            private_mode: self.private_mode,
            max_friends: max_friends_cap(self.member),
            ip: self.ip,
        });
    }
}

pub fn finish_resync(tx: &UnboundedSender<EtherOutbound>, replay: Vec<EtherOutbound>) {
    let _ = tx.send(EtherOutbound::RefreshAll);
    for message in replay {
        let _ = tx.send(message);
    }
}
/// Messages from the engine to its in-process broker.
#[derive(Debug)]
pub enum EtherOutbound {
    WorldRegister(EtherRegistration),
    PlayerLogin {
        user37: u64,
        pid: u16,
        max_friends: u16,
        ip: Option<IpAddr>,
    },
    PlayerLogout {
        user37: u64,
    },
    FriendAdd {
        owner37: u64,
        friend37: u64,
    },
    FriendDel {
        owner37: u64,
        friend37: u64,
    },
    IgnoreAdd {
        owner37: u64,
        ignore37: u64,
    },
    IgnoreDel {
        owner37: u64,
        ignore37: u64,
    },
    PrivateMessage {
        sender37: u64,
        target37: u64,
        level: u8,
        bytes: Vec<u8>,
    },
    RequestLists {
        user37: u64,
    },
    ChatModeUpdate {
        user37: u64,
        private_mode: u8,
    },
    PlayerResync {
        user37: u64,
        pid: u16,
        private_mode: u8,
        max_friends: u16,
        ip: Option<IpAddr>,
    },
    LoginCheck {
        user37: u64,
        max_per_ip: u8,
        ip: Option<IpAddr>,
    },
    LoginAbort {
        user37: u64,
        ip: Option<IpAddr>,
    },
    RefreshAll,
}

/// Messages from the broker back into the engine tick.
#[derive(Debug)]
pub enum EtherInbound {
    UpdateFriendList {
        target37: u64,
        friend37: u64,
        node: u8,
    },
    UpdateIgnoreList {
        target37: u64,
        users37: Vec<u64>,
    },
    MessagePrivate {
        recipient37: u64,
        sender37: u64,
        msg_id: i32,
        level: u8,
        bytes: Vec<u8>,
    },
    FriendListComplete {
        target37: u64,
    },
    LoginCheckResponse {
        user37: u64,
        allowed: bool,
        ip_limited: bool,
        in_lobby: bool,
    },
    WorldReady,
    EtherDisconnected,
    EtherReconnected(Vec<EtherOutbound>),
}

impl EtherInbound {
    pub fn named_target(&self) -> Option<u64> {
        None
    }
}

#[derive(Debug)]
struct Session {
    pid: u16,
    friends: Vec<u64>,
    ignores: Vec<u64>,
    private_mode: u8,
    ip: Option<IpAddr>,
}

#[derive(Debug)]
struct Reservation {
    ip: Option<IpAddr>,
    expires: Instant,
}

/// Owns online social state for one world.
#[derive(Debug)]
pub struct Broker {
    db: Db,
    node_id: u8,
    sessions: HashMap<u64, Session>,
    reservations: HashMap<u64, Reservation>,
    next_message_id: i32,
    dropped_offline: usize,
}

impl Broker {
    pub fn new(db: Db, node_id: u8) -> Self {
        Self {
            db,
            node_id,
            sessions: HashMap::new(),
            reservations: HashMap::new(),
            next_message_id: 1,
            dropped_offline: 0,
        }
    }

    fn username(user37: u64) -> String {
        to_raw_username(user37)
    }

    fn online_node(&self, user37: u64) -> u8 {
        let Some(session) = self.sessions.get(&user37) else {
            return 0;
        };
        if session.private_mode >= 2 {
            0
        } else {
            self.node_id
        }
    }

    fn expire_reservations(&mut self) {
        let now = Instant::now();
        self.reservations
            .retain(|_, reservation| reservation.expires > now);
    }

    fn send_lists(&self, user37: u64, out: &mut Vec<EtherInbound>) {
        let Some(session) = self.sessions.get(&user37) else {
            return;
        };
        for &friend37 in &session.friends {
            out.push(EtherInbound::UpdateFriendList {
                target37: user37,
                friend37,
                node: self.online_node(friend37),
            });
        }
        out.push(EtherInbound::UpdateIgnoreList {
            target37: user37,
            users37: session.ignores.clone(),
        });
        out.push(EtherInbound::FriendListComplete { target37: user37 });
    }

    /// Tells every online player who has `user37` on their list that their
    /// friend came online or went offline.
    fn broadcast_status(&self, user37: u64, out: &mut Vec<EtherInbound>) {
        let node = self.online_node(user37);
        for (&owner37, session) in &self.sessions {
            if session.friends.contains(&user37) {
                out.push(EtherInbound::UpdateFriendList {
                    target37: owner37,
                    friend37: user37,
                    node,
                });
            }
        }
    }

    fn login(
        &mut self,
        user37: u64,
        pid: u16,
        private_mode: u8,
        ip: Option<IpAddr>,
        out: &mut Vec<EtherInbound>,
    ) {
        self.reservations.remove(&user37);
        let username = Self::username(user37);
        let friends = self.db.friends(&username);
        let ignores = self.db.ignores(&username);
        self.sessions.insert(
            user37,
            Session {
                pid,
                friends,
                ignores,
                private_mode,
                ip,
            },
        );
        self.send_lists(user37, out);
        self.broadcast_status(user37, out);
    }

    fn logout(&mut self, user37: u64, out: &mut Vec<EtherInbound>) {
        self.reservations.remove(&user37);
        if self.sessions.remove(&user37).is_some() {
            self.broadcast_status(user37, out);
        }
    }

    fn login_check(
        &mut self,
        user37: u64,
        max_per_ip: u8,
        ip: Option<IpAddr>,
        out: &mut Vec<EtherInbound>,
    ) {
        self.expire_reservations();
        let ip_limited = ip.is_some_and(|ip| {
            let used = self
                .sessions
                .values()
                .filter(|session| session.ip == Some(ip))
                .count()
                + self
                    .reservations
                    .values()
                    .filter(|reservation| reservation.ip == Some(ip))
                    .count();
            used >= usize::from(max_per_ip)
        });
        let allowed = !self.sessions.contains_key(&user37)
            && !self.reservations.contains_key(&user37)
            && !ip_limited;
        if allowed {
            self.reservations.insert(
                user37,
                Reservation {
                    ip,
                    expires: Instant::now() + LOGIN_RESERVATION,
                },
            );
        }
        out.push(EtherInbound::LoginCheckResponse {
            user37,
            allowed,
            ip_limited,
            in_lobby: false,
        });
    }

    fn handle(&mut self, message: EtherOutbound, out: &mut Vec<EtherInbound>) {
        match message {
            EtherOutbound::WorldRegister(_) => {}
            EtherOutbound::LoginCheck {
                user37,
                max_per_ip,
                ip,
            } => self.login_check(user37, max_per_ip, ip, out),
            EtherOutbound::LoginAbort { user37, .. } => {
                self.reservations.remove(&user37);
            }
            EtherOutbound::PlayerLogin {
                user37, pid, ip, ..
            } => {
                let private_mode = self
                    .sessions
                    .get(&user37)
                    .map_or(0, |session| session.private_mode);
                self.login(user37, pid, private_mode, ip, out);
            }
            EtherOutbound::PlayerResync {
                user37,
                pid,
                private_mode,
                ip,
                ..
            } => {
                if !self.sessions.contains_key(&user37) {
                    self.login(user37, pid, private_mode, ip, out);
                } else if let Some(session) = self.sessions.get_mut(&user37) {
                    session.pid = pid;
                    session.private_mode = private_mode;
                    session.ip = ip;
                }
                self.send_lists(user37, out);
            }
            EtherOutbound::PlayerLogout { user37 } => self.logout(user37, out),
            EtherOutbound::RequestLists { user37 } => self.send_lists(user37, out),
            EtherOutbound::ChatModeUpdate {
                user37,
                private_mode,
            } => {
                if let Some(session) = self.sessions.get_mut(&user37) {
                    session.private_mode = private_mode;
                }
                self.broadcast_status(user37, out);
            }
            EtherOutbound::FriendAdd { owner37, friend37 } => {
                if owner37 == friend37 {
                    return;
                }
                let owner = Self::username(owner37);
                let friend = Self::username(friend37);
                if let Some(session) = self.sessions.get_mut(&owner37)
                    && !session.friends.contains(&friend37)
                {
                    session.friends.push(friend37);
                    self.db.add_friend(&owner, &friend);
                    out.push(EtherInbound::UpdateFriendList {
                        target37: owner37,
                        friend37,
                        node: self.online_node(friend37),
                    });
                }
            }
            EtherOutbound::FriendDel { owner37, friend37 } => {
                let owner = Self::username(owner37);
                let friend = Self::username(friend37);
                if let Some(session) = self.sessions.get_mut(&owner37) {
                    session.friends.retain(|&friend| friend != friend37);
                }
                self.db.remove_friend(&owner, &friend);
            }
            EtherOutbound::IgnoreAdd { owner37, ignore37 } => {
                let owner = Self::username(owner37);
                let ignored = Self::username(ignore37);
                if let Some(session) = self.sessions.get_mut(&owner37)
                    && session.ignores.len() < MAX_IGNORES
                    && !session.ignores.contains(&ignore37)
                {
                    session.ignores.push(ignore37);
                    self.db.add_ignore(&owner, &ignored);
                    out.push(EtherInbound::UpdateIgnoreList {
                        target37: owner37,
                        users37: session.ignores.clone(),
                    });
                }
            }
            EtherOutbound::IgnoreDel { owner37, ignore37 } => {
                let owner = Self::username(owner37);
                let ignored = Self::username(ignore37);
                if let Some(session) = self.sessions.get_mut(&owner37) {
                    session.ignores.retain(|&ignore| ignore != ignore37);
                }
                self.db.remove_ignore(&owner, &ignored);
                if let Some(session) = self.sessions.get(&owner37) {
                    out.push(EtherInbound::UpdateIgnoreList {
                        target37: owner37,
                        users37: session.ignores.clone(),
                    });
                }
            }
            EtherOutbound::PrivateMessage {
                sender37,
                target37,
                level,
                bytes,
            } => {
                let Some(target) = self.sessions.get(&target37) else {
                    self.dropped_offline += 1;
                    debug!(
                        "PM from {} to offline {} dropped",
                        Self::username(sender37),
                        Self::username(target37)
                    );
                    return;
                };
                if target.ignores.contains(&sender37) {
                    self.dropped_offline += 1;
                    return;
                }
                let msg_id = self.next_message_id;
                self.next_message_id = self.next_message_id.wrapping_add(1).max(1);
                out.push(EtherInbound::MessagePrivate {
                    recipient37: target37,
                    sender37,
                    msg_id,
                    level,
                    bytes,
                });
            }
            EtherOutbound::RefreshAll => {
                let online: Vec<u64> = self.sessions.keys().copied().collect();
                for user37 in online {
                    self.send_lists(user37, out);
                }
            }
        }
    }
}

/// Starts the in-process broker. `ready_tx` fires as soon as the broker is
/// accepting messages, mirroring the old sidecar's registration handshake.
pub async fn ether_client_task(
    db: Db,
    registration: EtherRegistration,
    mut outbound_rx: UnboundedReceiver<EtherOutbound>,
    inbound_tx: UnboundedSender<EtherInbound>,
    ready_tx: oneshot::Sender<()>,
) {
    let mut broker = Broker::new(db, registration.node_id);
    let _ = ready_tx.send(());
    let _ = inbound_tx.send(EtherInbound::EtherReconnected(Vec::new()));
    info!(
        "In-process social broker ready for world node {}",
        registration.node_id
    );

    while let Some(message) = outbound_rx.recv().await {
        let mut inbound = Vec::new();
        broker.handle(message, &mut inbound);
        for message in inbound {
            if inbound_tx.send(message).is_err() {
                return;
            }
        }
    }
    warn!("Social broker channel closed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clients::client_db::{DbConfig, safe_player_name};
    use rs_util::base37::to_userhash;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn test_dir(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/test-tmp")
            .join(name)
    }

    fn broker(name: &str) -> Broker {
        let dir = test_dir(name);
        let _ = fs::remove_dir_all(&dir);
        let db = Db::open(&DbConfig {
            path: dir.join("db.sqlite"),
            save_dir: dir.join("players"),
            production: false,
        })
        .unwrap();
        Broker::new(db, 1)
    }

    fn login(broker: &mut Broker, user37: u64, out: &mut Vec<EtherInbound>) {
        broker.handle(
            EtherOutbound::PlayerLogin {
                user37,
                pid: 1,
                max_friends: 100,
                ip: None,
            },
            out,
        );
    }

    #[test]
    fn duplicate_login_is_rejected_and_logout_releases() {
        let mut broker = broker("broker-duplicate");
        let user37 = to_userhash("Duplicate");
        let mut out = Vec::new();
        login(&mut broker, user37, &mut out);
        assert!(broker.sessions.contains_key(&user37));

        broker.handle(
            EtherOutbound::LoginCheck {
                user37,
                max_per_ip: 2,
                ip: None,
            },
            &mut out,
        );
        assert!(matches!(
            out.last(),
            Some(EtherInbound::LoginCheckResponse { allowed: false, .. })
        ));

        broker.handle(EtherOutbound::PlayerLogout { user37 }, &mut out);
        assert!(!broker.sessions.contains_key(&user37));
        broker.handle(
            EtherOutbound::LoginCheck {
                user37,
                max_per_ip: 2,
                ip: None,
            },
            &mut out,
        );
        assert!(matches!(
            out.last(),
            Some(EtherInbound::LoginCheckResponse { allowed: true, .. })
        ));
        let _ = fs::remove_dir_all(test_dir("broker-duplicate"));
    }

    #[test]
    fn friend_status_and_pm_routing_are_in_process() {
        let mut broker = broker("broker-social");
        let alice = to_userhash("Alice");
        let bob = to_userhash("Bob");
        let mut out = Vec::new();
        login(&mut broker, alice, &mut out);
        login(&mut broker, bob, &mut out);

        out.clear();
        broker.handle(
            EtherOutbound::FriendAdd {
                owner37: alice,
                friend37: bob,
            },
            &mut out,
        );
        assert!(out.iter().any(|msg| matches!(
            msg,
            EtherInbound::UpdateFriendList { target37, friend37, node }
                if *target37 == alice && *friend37 == bob && *node == 1
        )));
        let alice_name = to_raw_username(alice);
        assert_eq!(broker.db.friends(&alice_name), vec![bob]);

        out.clear();
        broker.handle(
            EtherOutbound::PrivateMessage {
                sender37: alice,
                target37: bob,
                level: 0,
                bytes: vec![1, 2, 3],
            },
            &mut out,
        );
        assert!(out.iter().any(|msg| matches!(
            msg,
            EtherInbound::MessagePrivate { recipient37, sender37, bytes, .. }
                if *recipient37 == bob && *sender37 == alice && bytes == &[1, 2, 3]
        )));

        broker.handle(EtherOutbound::PlayerLogout { user37: bob }, &mut out);
        out.clear();
        broker.handle(
            EtherOutbound::PrivateMessage {
                sender37: alice,
                target37: bob,
                level: 0,
                bytes: vec![9],
            },
            &mut out,
        );
        assert!(
            !out.iter()
                .any(|msg| matches!(msg, EtherInbound::MessagePrivate { .. }))
        );
        assert_eq!(broker.dropped_offline, 1);
        let _ = fs::remove_dir_all(test_dir("broker-social"));
    }

    #[test]
    fn safe_names_stay_file_friendly() {
        assert_eq!(safe_player_name("Alice The_Great!"), "alice_the_great_");
    }
}
