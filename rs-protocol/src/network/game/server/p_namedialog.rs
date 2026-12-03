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
#[server_prot(PNameDialog, Buffered, Fixed)]
pub struct PNameDialog;

#[cfg(before_530)]
impl ServerProtMessage for PNameDialog {
    fn encode(&self, _: &mut Packet) {}

    fn sizeof(&self) -> usize {
        0
    }
}
