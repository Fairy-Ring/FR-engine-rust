//! Inputs as encoded by the revision 377 client.

use super::HarnessClient;
use rs_io::Packet;
use rs_protocol::network::game::client_prot::ClientProt;
use rs_ver::{STRING_TERMINATOR, TypeId};

impl HarnessClient {
    /// Sends a scene-load acknowledgement after the client builds its map.
    pub fn map_build_complete(&mut self) {
        self.send(ClientProt::MapBuildComplete, &[]);
    }

    /// Sends MOVE_GAMECLICK to an adjacent tile, with no additional waypoints.
    pub fn move_gameclick(&mut self, x: u16, z: u16) {
        let mut packet = Packet::new(5);
        packet.p2_alt3(x);
        packet.p1(0);
        packet.p2_alt3(z);
        self.send(ClientProt::MoveGameClick, &packet.data[..packet.pos]);
    }

    /// Sends the first or second loc menu action.
    pub fn op_loc(&mut self, op: u8, x: u16, z: u16, loc: TypeId) {
        let mut packet = Packet::new(6);
        let prot = match op {
            1 => {
                packet.p2_alt2(x);
                packet.p2_alt1(z);
                packet.p2_alt1(loc.g2());
                ClientProt::OpLoc1
            }
            2 => {
                packet.p2(loc.g2());
                packet.p2(x);
                packet.p2_alt2(z);
                ClientProt::OpLoc2
            }
            _ => panic!("the 377 harness has no OPLOC{op}"),
        };
        self.send(prot, &packet.data[..packet.pos]);
    }

    /// Sends an NPC menu action against the index reported by the server.
    pub fn op_npc(&mut self, op: u8, nid: u16) {
        let mut packet = Packet::new(2);
        let prot = match op {
            1 => {
                packet.p2_alt1(nid);
                ClientProt::OpNpc1
            }
            2 => {
                packet.p2_alt2(nid);
                ClientProt::OpNpc2
            }
            3 => {
                packet.p2_alt3(nid);
                ClientProt::OpNpc3
            }
            _ => panic!("the 377 harness has no OPNPC{op}"),
        };
        self.send(prot, &packet.data[..packet.pos]);
    }

    /// Sends the ground item's third menu action (Take).
    pub fn op_obj(&mut self, op: u8, x: u16, z: u16, obj: TypeId) {
        assert_eq!(op, 3, "the 377 harness has no OPOBJ{op}");
        let mut packet = Packet::new(6);
        packet.p2_alt3(obj.g2());
        packet.p2_alt3(x);
        packet.p2_alt2(z);
        self.send(ClientProt::OpObj3, &packet.data[..packet.pos]);
    }

    /// Sends the held item's fifth menu action (normally Drop).
    pub fn op_held5(&mut self, com: u16, slot: u16, obj: TypeId) {
        let mut packet = Packet::new(6);
        packet.p2_alt1(slot);
        packet.p2_alt3(obj.g2());
        packet.p2_alt3(com);
        self.send(ClientProt::OpHeld5, &packet.data[..packet.pos]);
    }

    /// Clicks one interface component.
    pub fn if1_button(&mut self, com: u16) {
        self.send(ClientProt::IfButton, &com.to_be_bytes());
    }

    /// Clicks a resume button in a dialogue.
    pub fn resume_pausebutton(&mut self, com: u16) {
        self.send(ClientProt::ResumePauseButton, &com.to_be_bytes());
    }

    /// Sends CLIENT_CHEAT as typed in the chat box, without the leading `::`.
    pub fn client_cheat(&mut self, cheat: &str) {
        let mut packet = Packet::new(Packet::sizejstr(cheat));
        packet.pjstr(cheat, STRING_TERMINATOR);
        self.send(ClientProt::ClientCheat, &packet.data[..packet.pos]);
    }
}
