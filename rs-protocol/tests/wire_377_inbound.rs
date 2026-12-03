//! Revision-377 client packet framing, opcodes and decoded fields.
//! Every expected value is taken from the 377 client's send sites and the
//! matching `ClientGameProt` decoder.

#![cfg(rev = "377")]

#[path = "support/client_packet.rs"]
mod client_packet;

use client_packet::ClientPacket;
use rs_crypto::isaac::{Isaac, IsaacPair};
use rs_crypto::rsa::{RsaKey, parse_rsa_key_from_pem};
use rs_io::Packet;
use rs_io::crc::getcrc;
use rs_io::packet::RsaFrame;
use rs_protocol::login::{LOGIN_MAX_PAYLOAD, LoginBlock};
use rs_protocol::network::game::client::event_mouse_move::Cursor;
use rs_protocol::network::game::client::{ClientProtMessage, pack_coord};
use rs_protocol::network::game::client_prot::*;
use rs_protocol::network::game::client_prot_frame::ClientProtFrame;
use rs_protocol::network::game::client_prot_message::ClientProtMessageInfo;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Frame {
    Fixed(u8),
    VarByte(u8),
    VarShort(u8),
}

fn assert_frame<M: ClientProtMessageInfo>(expected: Frame) {
    let actual = match M::FRAME {
        ClientProtFrame::Fixed(len) => Frame::Fixed(len),
        ClientProtFrame::VarByte { min } => Frame::VarByte(min),
        ClientProtFrame::VarShort { min } => Frame::VarShort(min),
    };
    assert_eq!(actual, expected, "{}", std::any::type_name::<M>());
}

fn payload(write: impl FnOnce(&mut ClientPacket)) -> Vec<u8> {
    let mut packet = ClientPacket::new();
    write(&mut packet);
    packet.finish()
}

fn hex(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0);
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

macro_rules! check {
    ($ty:ty, $frame:expr, $payload:expr, |$m:ident| $body:block) => {{
        let data = $payload;
        assert_frame::<$ty>($frame);
        assert!(
            <$ty as ClientProtMessage>::validate(&data),
            "{} rejected {:?}",
            stringify!($ty),
            data
        );
        let mut packet = Packet::from(data.clone());
        let $m = <$ty as ClientProtMessage>::decode(&mut packet, data.len());
        (|$m: $ty| $body)($m);
    }};
}

macro_rules! unit {
    ($ty:ty, $frame:expr, $payload:expr) => {
        check!($ty, $frame, $payload, |m| {
            let _ = m;
        })
    };
}

#[test]
fn client_opcode_table_is_complete() {
    use Frame::*;
    let expected: &[(u8, &str, Frame)] = &[
        (1, "OpHeldU", Fixed(12)),
        (3, "InvButton1", Fixed(6)),
        (4, "OpHeld5", Fixed(6)),
        (6, "MapBuildComplete", Fixed(0)),
        (8, "OpNpc5", Fixed(2)),
        (13, "OpNpc3", Fixed(2)),
        (19, "EventMouseClick", Fixed(4)),
        (22, "AnticheatCycleLogic6", Fixed(2)),
        (24, "OpHeld2", Fixed(6)),
        (28, "MoveGameClick", VarByte(5)),
        (31, "OpPlayerT", Fixed(4)),
        (36, "OpHeldT", Fixed(8)),
        (40, "NoTimeout", Fixed(0)),
        (42, "OpNpc4", Fixed(2)),
        (45, "OpPlayer5", Fixed(2)),
        (49, "MessagePublic", VarByte(2)),
        (50, "OpLoc3", Fixed(6)),
        (54, "OpObj4", Fixed(6)),
        (55, "OpLoc5", Fixed(6)),
        (56, "ClientCheat", VarByte(1)),
        (57, "OpNpcU", Fixed(8)),
        (67, "OpNpc2", Fixed(2)),
        (71, "OpObj3", Fixed(6)),
        (75, "ResumePCountDialog", Fixed(4)),
        (77, "OpObj1", Fixed(6)),
        (78, "EventHasWindow", Fixed(4)),
        (79, "IfButton", Fixed(2)),
        (80, "EventSynthError", Fixed(2)),
        (83, "OpObjT", Fixed(8)),
        (91, "InvButton3", Fixed(6)),
        (95, "AnticheatOpLogic1", Fixed(4)),
        (100, "OpObj2", Fixed(6)),
        (104, "OpNpcT", Fixed(4)),
        (110, "CloseModal", Fixed(0)),
        (112, "OpNpc1", Fixed(2)),
        (116, "OpPlayer4", Fixed(2)),
        (119, "TutClickSide", Fixed(1)),
        (120, "FriendListAdd", Fixed(8)),
        (123, "InvButtonD", Fixed(7)),
        (126, "AnticheatOpLogic5", Fixed(1)),
        (136, "OpLoc4", Fixed(6)),
        (140, "EventCameraPosition", Fixed(4)),
        (141, "FriendListDel", Fixed(8)),
        (143, "OpPlayerU", Fixed(8)),
        (152, "OpLocU", Fixed(12)),
        (157, "AnticheatOpLogic3", Fixed(4)),
        (158, "InvButton5", Fixed(6)),
        (160, "IgnoreListDel", Fixed(8)),
        (161, "OpHeld3", Fixed(6)),
        (163, "IdkSaveDesign", Fixed(13)),
        (165, "AnticheatOpLogic2", Fixed(1)),
        (168, "AnticheatCycleLogic2", Fixed(0)),
        (171, "EventMouseMove", VarByte(0)),
        (173, "AnticheatCycleLogic4", Fixed(3)),
        (176, "ChatSetMode", Fixed(3)),
        (177, "InvButton2", Fixed(6)),
        (181, "OpLoc1", Fixed(6)),
        (184, "SendSnapshot", Fixed(10)),
        (187, "EventAppletFocus", Fixed(1)),
        (194, "OpPlayer3", Fixed(2)),
        (197, "AnticheatCycleLogic3", Fixed(4)),
        (202, "IdleTimer", Fixed(0)),
        (203, "OpHeld1", Fixed(6)),
        (206, "ResumePNameDialog", Fixed(8)),
        (210, "OpLocT", Fixed(8)),
        (211, "OpObjU", Fixed(12)),
        (213, "MoveMinimapClick", VarByte(19)),
        (217, "IgnoreListAdd", Fixed(8)),
        (222, "AnticheatOpLogic4", Fixed(3)),
        (226, "ResumePauseButton", Fixed(2)),
        (227, "MessagePrivate", VarByte(8)),
        (228, "OpHeld4", Fixed(6)),
        (230, "OpObj5", Fixed(6)),
        (231, "InvButton4", Fixed(6)),
        (233, "OpPlayer2", Fixed(2)),
        (241, "OpLoc2", Fixed(6)),
        (244, "AnticheatCycleLogic1", VarByte(0)),
        (245, "OpPlayer1", Fixed(2)),
        (247, "MoveOpClick", VarByte(5)),
        (248, "AnticheatCycleLogic5", Fixed(0)),
    ];
    assert_eq!(ClientProt::ALL.len(), expected.len());
    for &(opcode, name, frame) in expected {
        let prot = ClientProt::try_from(opcode).unwrap();
        assert_eq!(format!("{prot:?}"), name, "opcode {opcode}");
        let actual = match prot.info().frame {
            ClientProtFrame::Fixed(len) => Frame::Fixed(len),
            ClientProtFrame::VarByte { min } => Frame::VarByte(min),
            ClientProtFrame::VarShort { min } => Frame::VarShort(min),
        };
        assert_eq!(actual, frame, "{name}");
    }
    for &prot in ClientProt::ALL {
        assert!(
            expected
                .iter()
                .any(|&(_, name, _)| name == format!("{prot:?}"))
        );
    }
}

#[test]
fn event_and_anticheat_packets() {
    unit!(NoTimeout, Frame::Fixed(0), vec![]);
    unit!(IdleTimer, Frame::Fixed(0), vec![]);
    unit!(CloseModal, Frame::Fixed(0), vec![]);
    unit!(MapBuildComplete, Frame::Fixed(0), vec![]);

    check!(
        EventMouseClick,
        Frame::Fixed(4),
        payload(|p| {
            p.p4(0x12345678);
        }),
        |m| {
            let v = 0x12345678u32;
            let pos = v & 0x7ffff;
            match m.at {
                Cursor::At { x, y } => {
                    assert_eq!(x, (pos % 765) as i16);
                    assert_eq!(y, (pos / 765) as i16);
                }
                Cursor::Outside => panic!("expected an in-window cursor"),
            }
            assert_eq!(m.right, (v >> 19) & 1 == 1);
            assert_eq!(m.gap, (v >> 20) as u16);
        }
    );
    check!(
        EventMouseMove,
        Frame::VarByte(0),
        vec![1, 2, 3, 4, 5],
        |m| {
            assert_eq!(m.data, vec![1, 2, 3, 4, 5]);
        }
    );
    check!(
        EventAppletFocus,
        Frame::Fixed(1),
        payload(|p| {
            p.p1(1);
        }),
        |m| {
            assert!(m.focused);
        }
    );
    check!(
        EventCameraPosition,
        Frame::Fixed(4),
        payload(|p| {
            p.p2_alt1(0x1234);
            p.p2_alt1(0x5678);
        }),
        |m| {
            assert_eq!(m.pitch, 0x1234);
            assert_eq!(m.yaw, 0x5678);
        }
    );
    check!(
        EventHasWindow,
        Frame::Fixed(4),
        payload(|p| {
            p.p4(0x12345678);
        }),
        |m| {
            assert_eq!(m.value, 0x12345678);
        }
    );
    check!(
        EventSynthError,
        Frame::Fixed(2),
        payload(|p| {
            p.p2(0x1234);
        }),
        |m| {
            assert_eq!(m.code, 0x1234);
        }
    );

    unit!(AnticheatOpLogic1, Frame::Fixed(4), vec![0; 4]);
    unit!(AnticheatOpLogic2, Frame::Fixed(1), vec![0; 1]);
    unit!(AnticheatOpLogic3, Frame::Fixed(4), vec![0; 4]);
    unit!(AnticheatOpLogic4, Frame::Fixed(3), vec![0; 3]);
    unit!(AnticheatOpLogic5, Frame::Fixed(1), vec![0; 1]);
    unit!(AnticheatCycleLogic1, Frame::VarByte(0), vec![]);
    unit!(AnticheatCycleLogic2, Frame::Fixed(0), vec![]);
    unit!(AnticheatCycleLogic3, Frame::Fixed(4), vec![0; 4]);
    unit!(AnticheatCycleLogic4, Frame::Fixed(3), vec![0; 3]);
    unit!(AnticheatCycleLogic5, Frame::Fixed(0), vec![]);
    unit!(AnticheatCycleLogic6, Frame::Fixed(2), vec![0; 2]);
}

#[test]
fn object_and_location_packets() {
    check!(OpObj1, Frame::Fixed(6), hex("12b42345d634"), |m| {
        assert_eq!((m.x, m.z, m.obj.g2()), (4660, 9029, 13398));
    });
    check!(OpObj2, Frame::Fixed(6), hex("123423c5d634"), |m| {
        assert_eq!((m.x, m.z, m.obj.g2()), (4660, 9029, 13398));
    });
    check!(OpObj3, Frame::Fixed(6), hex("d634b41223c5"), |m| {
        assert_eq!((m.x, m.z, m.obj.g2()), (4660, 9029, 13398));
    });
    check!(OpObj4, Frame::Fixed(6), hex("34d645231234"), |m| {
        assert_eq!((m.x, m.z, m.obj.g2()), (4660, 9029, 13398));
    });
    check!(OpObj5, Frame::Fixed(6), hex("563412b42345"), |m| {
        assert_eq!((m.x, m.z, m.obj.g2()), (4660, 9029, 13398));
    });
    check!(OpObjT, Frame::Fixed(8), hex("563423458967b412"), |m| {
        assert_eq!((m.x, m.z, m.obj.g2(), m.com), (4660, 9029, 13398, 26505));
    });
    check!(
        OpObjU,
        Frame::Fixed(12),
        hex("2b89781ac523b412bc9a5634"),
        |m| {
            assert_eq!(
                (m.x, m.z, m.obj.g2(), m.use_obj.g2(), m.slot, m.com),
                (4660, 9029, 13398, 30874, 35243, 39612)
            );
        }
    );

    check!(OpLoc1, Frame::Fixed(6), hex("12b445235634"), |m| {
        assert_eq!((m.x, m.z, m.loc.g2()), (4660, 9029, 13398));
    });
    check!(OpLoc2, Frame::Fixed(6), hex("3456123423c5"), |m| {
        assert_eq!((m.x, m.z, m.loc.g2()), (4660, 9029, 13398));
    });
    check!(OpLoc3, Frame::Fixed(6), hex("23c55634b412"), |m| {
        assert_eq!((m.x, m.z, m.loc.g2()), (4660, 9029, 13398));
    });
    check!(OpLoc4, Frame::Fixed(6), hex("123445233456"), |m| {
        assert_eq!((m.x, m.z, m.loc.g2()), (4660, 9029, 13398));
    });
    check!(OpLoc5, Frame::Fixed(6), hex("563445231234"), |m| {
        assert_eq!((m.x, m.z, m.loc.g2()), (4660, 9029, 13398));
    });
    check!(OpLocT, Frame::Fixed(8), hex("6789563412b44523"), |m| {
        assert_eq!((m.x, m.z, m.loc.g2(), m.com), (4660, 9029, 13398, 26505));
    });
    check!(
        OpLocU,
        Frame::Fixed(12),
        hex("5634bc9a9a78452389abb412"),
        |m| {
            assert_eq!(
                (m.x, m.z, m.loc.g2(), m.obj.g2(), m.slot, m.com),
                (4660, 9029, 13398, 30874, 35243, 39612)
            );
        }
    );
}

#[test]
fn npc_and_player_packets() {
    check!(OpNpc1, Frame::Fixed(2), hex("5634"), |m| {
        assert_eq!(m.nid, 13398);
    });
    check!(OpNpc2, Frame::Fixed(2), hex("34d6"), |m| {
        assert_eq!(m.nid, 13398);
    });
    check!(OpNpc3, Frame::Fixed(2), hex("d634"), |m| {
        assert_eq!(m.nid, 13398);
    });
    check!(OpNpc4, Frame::Fixed(2), hex("5634"), |m| {
        assert_eq!(m.nid, 13398);
    });
    check!(OpNpc5, Frame::Fixed(2), hex("5634"), |m| {
        assert_eq!(m.nid, 13398);
    });
    check!(OpNpcT, Frame::Fixed(4), hex("67095634"), |m| {
        assert_eq!((m.nid, m.com), (13398, 26505));
    });
    check!(OpNpcU, Frame::Fixed(8), hex("34569a783c9a89ab"), |m| {
        assert_eq!(
            (m.nid, m.obj.g2(), m.slot, m.com),
            (13398, 30874, 35243, 39612)
        );
    });

    check!(OpPlayer1, Frame::Fixed(2), hex("d634"), |m| {
        assert_eq!(m.pid, 13398);
    });
    check!(OpPlayer2, Frame::Fixed(2), hex("34d6"), |m| {
        assert_eq!(m.pid, 13398);
    });
    check!(OpPlayer3, Frame::Fixed(2), hex("5634"), |m| {
        assert_eq!(m.pid, 13398);
    });
    check!(OpPlayer4, Frame::Fixed(2), hex("5634"), |m| {
        assert_eq!(m.pid, 13398);
    });
    check!(OpPlayer5, Frame::Fixed(2), hex("34d6"), |m| {
        assert_eq!(m.pid, 13398);
    });
    check!(OpPlayerT, Frame::Fixed(4), hex("34568967"), |m| {
        assert_eq!((m.pid, m.com), (13398, 26505));
    });
    check!(OpPlayerU, Frame::Fixed(8), hex("9a782b899abc34d6"), |m| {
        assert_eq!(
            (m.pid, m.obj.g2(), m.slot, m.com),
            (13398, 30874, 35243, 39612)
        );
    });
}

#[test]
fn held_and_interface_button_packets() {
    check!(OpHeld1, Frame::Fixed(6), hex("56f867455634"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(OpHeld2, Frame::Fixed(6), hex("7856563445e7"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(OpHeld3, Frame::Fixed(6), hex("e745d6347856"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(OpHeld4, Frame::Fixed(6), hex("674534d65678"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(OpHeld5, Frame::Fixed(6), hex("6745d634f856"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(OpHeldT, Frame::Fixed(8), hex("678956f845e734d6"), |m| {
        assert_eq!(
            (m.obj.g2(), m.slot, m.com, m.com2),
            (13398, 17767, 22136, 26505)
        );
    });
    check!(
        OpHeldU,
        Frame::Fixed(12),
        hex("3456ab899a783c9a45e756f8"),
        |m| {
            assert_eq!(
                (m.obj.g2(), m.slot, m.com, m.obj2.g2(), m.slot2, m.com2),
                (13398, 17767, 22136, 30874, 35243, 39612)
            );
        }
    );

    check!(InvButton1, Frame::Fixed(6), hex("34d656784567"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(InvButton2, Frame::Fixed(6), hex("45e756347856"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(InvButton3, Frame::Fixed(6), hex("5634e7455678"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(InvButton4, Frame::Fixed(6), hex("f85667453456"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(InvButton5, Frame::Fixed(6), hex("e745d6347856"), |m| {
        assert_eq!((m.obj.g2(), m.slot, m.com), (13398, 17767, 22136));
    });
    check!(InvButtonD, Frame::Fixed(7), hex("b4128156f86745"), |m| {
        assert_eq!((m.com, m.slot, m.slot2, m.mode), (22136, 17767, 4660, 1));
    });
    check!(IfButton, Frame::Fixed(2), hex("5678"), |m| {
        assert_eq!(m.com, 22136);
    });
    check!(ResumePauseButton, Frame::Fixed(2), hex("5678"), |m| {
        assert_eq!(m.com, 22136);
    });
}

#[test]
fn dialogue_and_social_packets() {
    check!(ResumePCountDialog, Frame::Fixed(4), hex("12345678"), |m| {
        assert_eq!(m.input, 0x12345678);
    });
    check!(TutClickSide, Frame::Fixed(1), hex("0c"), |m| {
        assert_eq!(m.tab, 12);
    });
    check!(
        ResumePNameDialog,
        Frame::Fixed(8),
        hex("0123456789abcdef"),
        |m| {
            assert_eq!(m.user37, 0x0123456789abcdef);
        }
    );
    check!(
        SendSnapshot,
        Frame::Fixed(10),
        hex("0123456789abcdef0c01"),
        |m| {
            assert_eq!(m.offender, 0x0123456789abcdef);
            assert_eq!(m.reason, 12);
            assert!(m.mute);
        }
    );
    check!(
        IgnoreListDel,
        Frame::Fixed(8),
        hex("0123456789abcdef"),
        |m| {
            assert_eq!(m.user37, 0x0123456789abcdef);
        }
    );
    check!(
        IgnoreListAdd,
        Frame::Fixed(8),
        hex("0123456789abcdef"),
        |m| {
            assert_eq!(m.user37, 0x0123456789abcdef);
        }
    );
    check!(
        FriendListDel,
        Frame::Fixed(8),
        hex("0123456789abcdef"),
        |m| {
            assert_eq!(m.user37, 0x0123456789abcdef);
        }
    );
    check!(
        FriendListAdd,
        Frame::Fixed(8),
        hex("0123456789abcdef"),
        |m| {
            assert_eq!(m.user37, 0x0123456789abcdef);
        }
    );
    check!(
        IdkSaveDesign,
        Frame::Fixed(13),
        hex("01020304050607ff0102030405"),
        |m| {
            assert_eq!(m.gender, 1);
            assert_eq!(m.idkit, [2, 3, 4, 5, 6, 7, u8::MAX]);
            assert_eq!(m.colour, [1, 2, 3, 4, 5]);
        }
    );
    check!(ChatSetMode, Frame::Fixed(3), hex("010200"), |m| {
        assert_eq!((m.public, m.private, m.trade), (1, 2, 0));
    });
}

#[test]
fn chat_and_movement_packets() {
    check!(
        MessagePrivate,
        Frame::VarByte(8),
        hex("0123456789abcdef61bb40"),
        |m| {
            assert_eq!(m.user37, 0x0123456789abcdef);
            assert_eq!(m.bytes, vec![0x61, 0xBB, 0x40]);
        }
    );
    check!(MessagePublic, Frame::VarByte(2), hex("fb8561bb40"), |m| {
        assert_eq!((m.colour, m.effect), (5, 5));
        assert_eq!(m.bytes, vec![0x61, 0xBB, 0x40]);
    });
    check!(ClientCheat, Frame::VarByte(1), hex("746573740a"), |m| {
        assert_eq!(m.cheat, "test");
    });

    let path = hex("b41201c5237f82fd7c");
    let expected_path = vec![
        pack_coord(4660, 9029),
        pack_coord(4787, 9027),
        pack_coord(4657, 9033),
    ];
    check!(MoveGameClick, Frame::VarByte(5), path.clone(), |m| {
        assert!(m.ctrl);
        assert_eq!(m.path, expected_path);
    });
    check!(MoveOpClick, Frame::VarByte(5), path, |m| {
        assert!(m.ctrl);
        assert_eq!(m.path, expected_path);
    });

    let data = hex("b41201c5237f82fd7c0102012304390506070812342345");
    let len = data.len();
    let mut packet = Packet::from(data);
    assert_frame::<MoveMinimapClick>(Frame::VarByte(19));
    let msg = MoveMinimapClick::decode(&mut packet, len);
    assert!(msg.ctrl);
    assert_eq!(msg.path, expected_path);
    assert_eq!(packet.pos, len - 14);
}

static LOGIN_KEY: LazyLock<RsaKey> = LazyLock::new(|| {
    parse_rsa_key_from_pem(include_str!("../../.keys/classic/private.pem")).unwrap()
});
const LOGIN_SEED: [i32; 4] = [1, -2, 3, i32::MIN];

fn login_rsa_block(uid: i32) -> Packet {
    let mut buf = Packet::new(256);
    buf.p1(10);
    for key in LOGIN_SEED {
        buf.p4(key);
    }
    buf.p4(uid);
    buf.pjstr("Player", 10);
    buf.pjstr("Password£", 10);
    buf.rsaencrypt(RsaFrame::Byte, &LOGIN_KEY);
    buf.data.truncate(buf.pos);
    buf
}

fn login_payload(uid: i32) -> Packet {
    let rsa = login_rsa_block(uid);
    let mut buf = Packet::new(300);
    buf.p1(255);
    buf.p2(377);
    buf.p1(1);
    for crc in 0..9 {
        buf.p4(crc);
    }
    buf.pdata(&rsa.data, 0, rsa.pos);
    buf.data.truncate(buf.pos);
    buf.pos = 0;
    buf
}

#[test]
fn login_handshake_new_login_and_reconnect() {
    assert_eq!(LOGIN_MAX_PAYLOAD, u8::MAX as usize);
    for kind in [16u8, 18] {
        let payload = login_payload(123456);
        let mut frame = vec![kind, payload.data.len() as u8];
        frame.extend_from_slice(&payload.data);
        assert_eq!(frame[0], kind);
        let len = frame[1] as usize;
        assert_eq!(len, payload.data.len());
        let crc = getcrc(&frame[2 + 4..2 + 4 + 9 * 4], 0, 9 * 4);
        let login =
            LoginBlock::decode(Packet::from(frame[2..2 + len].to_vec()), &LOGIN_KEY, crc).unwrap();
        assert_eq!(login.username, "Player");
        assert_eq!(login.password, "Password£");
        assert_eq!(login.seed, LOGIN_SEED);
        assert!(login.low_memory);
        assert_eq!(login.uid, Some(123456));

        let mut pair = IsaacPair::from_client_seeds(&login.seed);
        let mut decode = Isaac::new(&LOGIN_SEED.map(|seed| seed as u32));
        let mut encode = Isaac::new(&LOGIN_SEED.map(|seed| seed.wrapping_add(50) as u32));
        assert_eq!(pair.decode.take_next_value(), decode.take_next_value());
        assert_eq!(pair.encode.take_next_value(), encode.take_next_value());
    }
}
