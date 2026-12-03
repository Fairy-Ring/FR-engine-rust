#[cfg(before_530)]
use crate::network::game::server::ServerProtMessage;
#[cfg(before_530)]
use crate::network::game::server_prot::ServerProt;
#[cfg(before_530)]
use crate::network::game::server_prot_message::ServerProtMessageInfo;
#[cfg(before_530)]
use crate::network::game::server_prot_priority::ServerProtPriority;
#[cfg(before_530)]
use rs_io::{Packet, PacketFrame};
#[cfg(before_530)]
use rs_protocol_macros::server_prot;

#[cfg(before_530)]
#[server_prot(IfOpenFull, Buffered, Fixed)]
pub struct IfOpenFull {
    pub overlay_component: u16,
    pub main_component: u16,
}

#[cfg(before_530)]
impl ServerProtMessage for IfOpenFull {
    fn encode(&self, buf: &mut Packet) {
        buf.p2_alt1(self.overlay_component);
        buf.p2_alt2(self.main_component);
    }

    fn sizeof(&self) -> usize {
        size_of_val(&self.overlay_component) + size_of_val(&self.main_component)
    }
}
