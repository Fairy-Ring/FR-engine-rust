//! `REBUILD_REGION` for revision 377 dynamic regions.
//!
//! The client reads the centre zone, then a bit-packed 4 * 13 * 13 grid of
//! optional 26-bit region templates, then the centre zone's Z coordinate.
//! There are no per-mapsquare key blocks.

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
#[server_prot(RebuildRegion, Immediate, VarShort)]
pub struct RebuildRegion {
    /// The centre zone's absolute X coordinate.
    pub player_x: u16,
    /// The centre zone's absolute Z coordinate.
    pub player_z: u16,
    /// Unused by the 377 wire format; kept for the engine's call site.
    pub player_plane: u8,
    /// Level-major, then zone-X, then zone-Z: 4 * 13 * 13 entries.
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
        buf.p2_alt2(self.player_x);
        self.encode_templates(buf);
        buf.p2_alt2(self.player_z);
    }

    fn sizeof(&self) -> usize {
        4 + self.template_bytes()
    }
}
