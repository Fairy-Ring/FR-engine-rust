//! Classic (pre-530) on-demand cache response codec.
//!
//! Revision 377 fetches cache archives over JAGGRAB/HTTP and individual
//! on-demand groups over the game service. This module intentionally has no
//! 530+ JS5 cache/index code.

use rs_io::Packet;

pub type OnDemandGroup = u16;

pub struct OnDemandResponse<'a> {
    pub archive: u8,
    pub group: OnDemandGroup,
    pub data: &'a [u8],
}

impl OnDemandResponse<'_> {
    pub fn encode(&self, out: &mut Packet) {
        if self.data.is_empty() || self.data.len() > u16::MAX as usize {
            out.p1(self.archive);
            out.p2(self.group);
            out.p2(0);
            out.p1(0);
            return;
        }
        for (part, data) in self.data.chunks(500).enumerate() {
            out.p1(self.archive);
            out.p2(self.group);
            out.p2(self.data.len() as u16);
            out.p1(part as u8);
            out.pdata(data, 0, data.len());
        }
    }

    pub fn encoded_size(&self) -> usize {
        if self.data.is_empty() || self.data.len() > u16::MAX as usize {
            6
        } else {
            self.data.len() + self.data.len().div_ceil(500) * 6
        }
    }
}
