//! `REBUILD_REGION` for revision 377 dynamic regions.
//!
//! TODO(M1-377): the opcode and field layout are the classic-377 module
//! shape; Milestone 1 replaces the borrowed opcode/wire details.

#[cfg(since_377)]
use crate::network::game::server_prot::ServerProt;
#[cfg(since_377)]
use crate::network::game::server_prot_message::{ServerProtMessage, ServerProtMessageInfo};
#[cfg(since_377)]
use crate::network::game::server_prot_priority::ServerProtPriority;
#[cfg(since_377)]
use rs_io::packet::BitWriter;
#[cfg(since_377)]
use rs_io::{Packet, PacketFrame};
#[cfg(since_377)]
use rs_protocol_macros::server_prot;

#[cfg(since_377)]
const LOCAL_ORIGIN: u16 = 6 << 3;

#[cfg(since_377)]
#[server_prot(RebuildRegion, Immediate, VarShort)]
pub struct RebuildRegion {
    pub player_x: u16,
    pub player_z: u16,
    pub player_plane: u8,
    pub templates: Vec<Option<u32>>,
}

#[cfg(since_377)]
impl RebuildRegion {
    fn template_bytes(&self) -> usize {
        let bits: usize = self
            .templates
            .iter()
            .map(|template| if template.is_some() { 27 } else { 1 })
            .sum();
        (bits + 7) >> 3
    }

    fn encode_templates(&self, buf: &mut Packet) {
        let bytes = self.template_bytes();
        let mut bits = Packet::new(bytes);
        let mut writer = BitWriter::new();
        for template in &self.templates {
            match template {
                Some(template) => {
                    writer.pbit::<1>(&mut bits, 1);
                    writer.pbit::<26>(&mut bits, *template as i32);
                }
                None => writer.pbit::<1>(&mut bits, 0),
            }
        }
        writer.finish(&mut bits);
        buf.pdata(&bits.data, 0, bytes);
    }
}

#[cfg(since_377)]
impl ServerProtMessage for RebuildRegion {
    fn encode(&self, buf: &mut Packet) {
        buf.p2_alt3(LOCAL_ORIGIN + (self.player_x & 7));
        buf.p2_alt3(self.player_x >> 3);
        buf.p1_alt3(self.player_plane);
        buf.p2_alt3(LOCAL_ORIGIN + (self.player_z & 7));
        self.encode_templates(buf);
        buf.p2(self.player_z >> 3);
    }

    fn sizeof(&self) -> usize {
        size_of_val(&self.player_x)
            + size_of_val(&self.player_x)
            + size_of_val(&self.player_plane)
            + size_of_val(&self.player_z)
            + self.template_bytes()
            + size_of_val(&self.player_z)
    }
}
