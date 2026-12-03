use crate::network::game::client::ClientProtMessage;
#[cfg(before_647)]
use crate::network::game::client::pack_coord;
use crate::network::game::client_prot_category::ClientProtCategory;
use crate::network::game::client_prot_frame::ClientProtFrame;
use crate::network::game::client_prot_message::ClientProtMessageInfo;
use rs_io::Packet;
use rs_protocol_macros::client_prot;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MinimapTrailer {
    pub x: i8,
    pub y: i8,
    pub yaw: u16,
    pub magic1: u8,
    pub angle: i8,
    pub zoom: i8,
    pub magic2: u8,
    pub fine_x: u16,
    pub fine_z: u16,
    #[cfg(before_647)]
    pub nearest: u8,
    pub magic3: u8,
}

#[cfg(since_530)]
impl MinimapTrailer {
    fn decode(buf: &mut Packet) -> Self {
        MinimapTrailer {
            x: buf.g1s(),
            y: buf.g1s(),
            yaw: buf.g2(),
            magic1: buf.g1(),
            angle: buf.g1s(),
            zoom: buf.g1s(),
            magic2: buf.g1(),
            fine_x: buf.g2(),
            fine_z: buf.g2(),
            #[cfg(before_647)]
            nearest: buf.g1(),
            magic3: buf.g1(),
        }
    }
}

#[cfg(before_530)]
#[client_prot(VarByte { min: 19 }, UserEvent)]
pub struct MoveMinimapClick {
    pub path: Vec<u32>,
    pub ctrl: bool,
}

#[cfg(all(since_530, before_647))]
#[client_prot(VarByte { min: 19 }, UserEvent)]
pub struct MoveMinimapClick {
    pub path: Vec<u32>,
    pub ctrl: bool,
    pub trailer: MinimapTrailer,
}

#[cfg(before_530)]
impl ClientProtMessage for MoveMinimapClick {
    fn decode(buf: &mut Packet, len: usize) -> Self {
        let x = buf.g2_alt3();
        let ctrl = buf.g1();
        let z = buf.g2_alt3();

        let waypoints = (len - buf.pos - 14) / 2;
        let mut path = Vec::with_capacity(1 + waypoints.min(24));
        path.push(pack_coord(x, z));

        for _ in 1..=waypoints.min(24) {
            path.push(pack_coord(
                x.wrapping_add_signed(buf.g1s() as i16),
                z.wrapping_add_signed(buf.g1_alt3() as i8 as i16),
            ));
        }
        // The 14 telemetry bytes are not part of the 377 command.
        buf.pos = len - 14;
        MoveMinimapClick {
            path,
            ctrl: ctrl != 0,
        }
    }
}

#[cfg(all(since_530, before_647))]
impl ClientProtMessage for MoveMinimapClick {
    fn decode(buf: &mut Packet, len: usize) -> Self {
        let ctrl = buf.g1_alt1();
        let x = buf.g2();
        let z = buf.g2_alt2();

        let waypoints = (len - buf.pos - 14) / 2;
        let mut path = Vec::with_capacity(1 + waypoints.min(24));
        path.push(pack_coord(x, z));

        for _ in 1..=waypoints.min(24) {
            path.push(pack_coord(
                x.wrapping_add_signed(buf.g1_alt1() as i8 as i16),
                z.wrapping_add_signed(buf.g1_alt3() as i8 as i16),
            ));
        }
        buf.pos = len - 14;
        let trailer = MinimapTrailer::decode(buf);
        MoveMinimapClick {
            path,
            ctrl: ctrl != 0,
            trailer,
        }
    }
}

#[cfg(all(test, before_530))]
mod tests {
    use super::*;

    #[test]
    fn reads_the_path_and_leaves_the_telemetry() {
        let mut data = vec![0x16, 0x0c, 0, 0x12, 0x0c, 2, 0x81];
        data.extend_from_slice(&[
            0xf6, 20, 0x01, 0x00, 57, 0xc4, 0x05, 89, 0x1a, 0x40, 0x19, 0xc0, 1, 63,
        ]);
        let len = data.len();
        let mut packet = Packet::from(data);
        let msg = MoveMinimapClick::decode(&mut packet, len);
        assert_eq!(
            msg.path,
            vec![pack_coord(3222, 3218), pack_coord(3224, 3217)]
        );
        assert!(!msg.ctrl);
        assert_eq!(packet.pos, len - 14);
    }
}

#[cfg(since_647)]
#[client_prot(Fixed(18), UserEvent)]
pub struct MoveMinimapClick {
    pub x: u16,
    pub z: u16,
    pub ctrl: bool,
    pub trailer: MinimapTrailer,
}

#[cfg(since_647)]
impl ClientProtMessage for MoveMinimapClick {
    fn decode(buf: &mut Packet, _: usize) -> Self {
        #[cfg(before_742)]
        let (x, ctrl, z) = (buf.g2_alt1(), buf.g1_alt1() != 0, buf.g2());
        #[cfg(since_742)]
        let (x, z, ctrl) = (buf.g2_alt2(), buf.g2_alt3(), buf.g1_alt3() != 0);
        let trailer = MinimapTrailer::decode(buf);
        MoveMinimapClick {
            x,
            z,
            ctrl,
            trailer,
        }
    }
}
