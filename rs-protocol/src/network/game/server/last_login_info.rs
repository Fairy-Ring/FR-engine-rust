use crate::network::game::server::ServerProtMessage;
use crate::network::game::server_prot::ServerProt;
use crate::network::game::server_prot_message::ServerProtMessageInfo;
use crate::network::game::server_prot_priority::ServerProtPriority;
use rs_io::{Packet, PacketFrame};
use rs_protocol_macros::server_prot;

#[cfg(rev = "225")]
#[server_prot(LastLoginInfo, Buffered, Fixed)]
pub struct LastLoginInfo {
    pub ip: i32,
    pub login: u16,
    pub recovery: u8,
    pub messages: u16,
}

#[cfg(rev = "225")]
impl ServerProtMessage for LastLoginInfo {
    fn encode(&self, buf: &mut Packet) {
        buf.p4(self.ip);
        buf.p2(self.login);
        buf.p1(self.recovery);
        buf.p2(self.messages);
    }

    fn sizeof(&self) -> usize {
        size_of_val(&self.ip)
            + size_of_val(&self.login)
            + size_of_val(&self.recovery)
            + size_of_val(&self.messages)
    }
}

#[cfg(all(since_244, before_530))]
#[server_prot(LastLoginInfo, Buffered, Fixed)]
pub struct LastLoginInfo {
    pub last_login_ip: i32,
    pub current_day: u16,
    pub previous_login_day: u16,
    pub days_since_password_change: u16,
    pub days_since_recovery_change: u16,
    pub unread_message_count: u16,
    pub members_credit_days: u16,
}

#[cfg(all(since_244, before_530))]
impl ServerProtMessage for LastLoginInfo {
    fn encode(&self, buf: &mut Packet) {
        buf.p2_alt1(self.days_since_password_change);
        buf.p2_alt3(0);
        buf.p2(0);
        buf.p2(0);
        buf.p2_alt1(self.current_day);
        buf.p2_alt2(self.unread_message_count);
        buf.p2_alt2(self.previous_login_day);
        buf.p2(self.members_credit_days);
        buf.p4_alt1(self.last_login_ip);
        buf.p2_alt3(self.days_since_recovery_change);
        buf.p1_alt1(0);
    }

    fn sizeof(&self) -> usize {
        23
    }
}

#[cfg(since_530)]
#[server_prot(LastLoginInfo, Buffered, Fixed)]
pub struct LastLoginInfo {
    pub login: i32,
}

#[cfg(all(since_530, before_647))]
impl ServerProtMessage for LastLoginInfo {
    fn encode(&self, buf: &mut Packet) {
        buf.p4_alt2(self.login);
    }

    fn sizeof(&self) -> usize {
        size_of_val(&self.login)
    }
}

#[cfg(since_647)]
impl ServerProtMessage for LastLoginInfo {
    fn encode(&self, buf: &mut Packet) {
        buf.p4(self.login);
    }

    fn sizeof(&self) -> usize {
        size_of_val(&self.login)
    }
}
