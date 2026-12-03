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
#[server_prot(IfSetRotation, Buffered, Fixed)]
pub struct IfSetRotation {
    pub x_angle_speed: u16,
    pub component: u16,
    pub y_angle_speed: u16,
}

#[cfg(before_530)]
impl ServerProtMessage for IfSetRotation {
    fn encode(&self, buf: &mut Packet) {
        buf.p2(self.x_angle_speed);
        buf.p2_alt2(self.component);
        buf.p2_alt1(self.y_angle_speed);
    }

    fn sizeof(&self) -> usize {
        size_of_val(&self.x_angle_speed)
            + size_of_val(&self.component)
            + size_of_val(&self.y_angle_speed)
    }
}
