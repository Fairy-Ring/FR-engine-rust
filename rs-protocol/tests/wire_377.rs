//! Byte-exact revision-377 server and zone packets.
//!
//! Expected bytes are the client-377 wire format: opcode, framing, then the
//! payload as read by Client-Java 377 (`Packet.g*`).

use rs_io::{Packet, PacketFrame};
use rs_protocol::network::game::info::npc::{
    anim::NpcInfoAnim, changetype::NpcInfoChangeType, damage::NpcInfoDamage,
    damage::NpcInfoDamage2, face_coord::NpcInfoFaceCoord, face_entity::NpcInfoFaceEntity,
    say::NpcInfoSay, spotanim::NpcInfoSpotAnim,
};
use rs_protocol::network::game::info::player::{
    anim::PlayerInfoAnim, appearance::PlayerInfoAppearance, chat::PlayerInfoChat,
    damage::PlayerInfoDamage, damage::PlayerInfoDamage2, exactmove::PlayerInfoExactMove,
    face_coord::PlayerInfoFaceCoord, face_entity::PlayerInfoFaceEntity, say::PlayerInfoSay,
    spotanim::PlayerInfoSpotAnim,
};
use rs_protocol::network::game::info_prot::{NpcInfoProt, PlayerInfoProt};
use rs_protocol::network::game::info_prot_message::InfoMessage;
use rs_protocol::network::game::server::*;
use rs_protocol::network::game::server_prot::ServerProt;
use rs_protocol::network::game::server_prot_message::ServerProtMessage;
use rs_ver::TypeId;

fn wire<M: ServerProtMessage>(msg: M) -> Vec<u8> {
    let mut payload = Packet::new(msg.sizeof() + 16);
    msg.encode(&mut payload);
    let mut out = vec![M::PROT as u8];
    match M::FRAME {
        PacketFrame::Fixed => {}
        PacketFrame::VarByte => out.push(payload.pos as u8),
        PacketFrame::VarShort => out.extend_from_slice(&(payload.pos as u16).to_be_bytes()),
    }
    out.extend_from_slice(&payload.data[..payload.pos]);
    out
}

fn check<M: ServerProtMessage>(msg: M, opcode: u8, expected: &[u8]) {
    assert_eq!(
        M::PROT as u8,
        opcode,
        "opcode for {}",
        std::any::type_name::<M>()
    );
    assert_eq!(
        wire(msg),
        expected,
        "wire for {}",
        std::any::type_name::<M>()
    );
}

fn info<M: InfoMessage>(msg: M) -> Vec<u8> {
    let mut buf = Packet::new(msg.sizeof() + 8);
    msg.encode(&mut buf);
    buf.data[..buf.pos].to_vec()
}

#[test]
fn server_interface_packets() {
    check(
        if_openchat::IfOpenChat { com: 0x1234 },
        109,
        &[109, 0x12, 0x34],
    );
    check(
        if_openmain_side::IfOpenMainSide {
            com: 0x1234,
            side: 0x5678,
        },
        128,
        &[128, 0x12, 0xB4, 0xF8, 0x56],
    );
    check(if_close::IfClose, 29, &[29]);
    check(
        if_settab::IfSetTab {
            com: 0x1234,
            tab: 3,
        },
        10,
        &[10, 0x7D, 0x12, 0xB4],
    );
    check(
        if_settab_active::IfSetTabActive { tab: 6 },
        252,
        &[252, 0xFA],
    );
    check(
        if_openmain::IfOpenMain { com: 0x1234 },
        159,
        &[159, 0xB4, 0x12],
    );
    check(
        if_openside::IfOpenSide { com: 0x1234 },
        246,
        &[246, 0xB4, 0x12],
    );
    check(
        if_openoverlay::IfOpenOverlay { com: 0x1234 },
        50,
        &[50, 0x12, 0x34],
    );
    check(
        if_openfull::IfOpenFull {
            overlay_component: 0x0102,
            main_component: 0x0304,
        },
        253,
        &[253, 0x02, 0x01, 0x03, 0x84],
    );
    check(
        if_setangle::IfSetAngle {
            com: 0x0102,
            x: 0x0304,
            y: 0x0506,
            zoom: 0x0708,
        },
        186,
        &[186, 0x03, 0x84, 0x82, 0x01, 0x07, 0x88, 0x06, 0x05],
    );
    check(
        if_setcolour::IfSetColour {
            com: 0x1111,
            colour: 0x2222,
        },
        218,
        &[218, 0x11, 0x11, 0x22, 0xA2],
    );
    check(
        if_sethide::IfSetHide {
            com: 0x1111,
            hide: true,
        },
        82,
        &[82, 1, 0x11, 0x11],
    );
    check(
        if_setobject::IfSetObject {
            com: 0x1111,
            obj: TypeId::new(0x2222),
            scale: 0x3333,
        },
        21,
        &[21, 0x33, 0x33, 0x22, 0x22, 0x91, 0x11],
    );
    check(
        if_setmodel::IfSetModel {
            com: 0x1111,
            model: TypeId::new(0x2222),
        },
        216,
        &[216, 0xA2, 0x22, 0x91, 0x11],
    );
    check(
        if_setrotation::IfSetRotation {
            x_angle_speed: 0x0102,
            component: 0x0304,
            y_angle_speed: 0x0506,
        },
        18,
        &[18, 0x01, 0x02, 0x03, 0x84, 0x06, 0x05],
    );
    check(
        if_setanim::IfSetAnim {
            com: 0x1111,
            seq: TypeId::new(0x2222),
        },
        2,
        &[2, 0x91, 0x11, 0x22, 0xA2],
    );
    check(
        if_setplayerhead::IfSetPlayerHead { com: 0x1111 },
        255,
        &[255, 0x91, 0x11],
    );
    check(
        if_settext::IfSetText {
            com: 0x1111,
            text: "Hi",
        },
        232,
        &[232, 0, 5, 0x91, 0x11, b'H', b'i', 10],
    );
    check(
        if_setnpchead::IfSetNpcHead {
            com: 0x1111,
            npc: TypeId::new(0x2222),
        },
        162,
        &[162, 0x22, 0xA2, 0x11, 0x11],
    );
    check(
        if_setposition::IfSetPosition {
            com: 0x1111,
            x: 0x2222,
            y: 0x3333,
        },
        166,
        &[166, 0x33, 0x33, 0x22, 0x22, 0x11, 0x11],
    );
    check(
        if_setscrollpos::IfSetScrollPos {
            com: 0x1111,
            y: 0x2222,
        },
        200,
        &[200, 0x11, 0x11, 0xA2, 0x22],
    );
}

#[test]
fn server_inventory_and_camera_packets() {
    check(
        update_inv_stop_transmit::UpdateInvStopTransmit { com: 0x1234 },
        219,
        &[219, 0x34, 0x12],
    );
    let full_objs = [
        Some((TypeId::new(995), 7)),
        None,
        Some((TypeId::new(379), 300)),
    ];
    check(
        update_inv_full::UpdateInvFull {
            com: 0x1234,
            objs: &full_objs,
        },
        206,
        &[
            206, 0, 17, 0x12, 0x34, 0, 3, 0x64, 0x03, 0xF9, 0x80, 0x00, 0x00, 0xFC, 0x01, 0x01,
            0x2C, 0x01, 0x00, 0x00,
        ],
    );
    let partial = [(1u16, Some((TypeId::new(995), 2))), (300, None)];
    check(
        update_inv_partial::UpdateInvPartial {
            com: 0x1234,
            objs: &partial,
        },
        134,
        &[
            134, 0, 11, 0x12, 0x34, 0x01, 0x03, 0xE4, 0x02, 0x81, 0x2C, 0x00, 0x00, 0x00,
        ],
    );
    check(
        cam_look_at::CamLookAt {
            x: 1,
            z: 2,
            height: 0x0304,
            rate: 5,
            rate2: 6,
        },
        167,
        &[167, 1, 2, 3, 4, 5, 6],
    );
    check(
        cam_shake::CamShake {
            axis: 1,
            ran: 2,
            amp: 3,
            rate: 4,
        },
        67,
        &[67, 1, 2, 3, 4],
    );
    check(
        cam_move_to::CamMoveTo {
            x: 1,
            z: 2,
            height: 0x0304,
            rate: 5,
            rate2: 6,
        },
        3,
        &[3, 1, 2, 3, 4, 5, 6],
    );
    check(cam_reset::CamReset, 148, &[148]);
}

#[test]
fn server_social_and_state_packets() {
    check(
        friendlist_loaded::FriendListLoaded { status: 2 },
        251,
        &[251, 2],
    );
    check(
        message_game::MessageGame { text: "Hi" },
        63,
        &[63, 3, b'H', b'i', 10],
    );
    check(
        update_ignorelist::UpdateIgnoreList { users37: &[1, 2] },
        226,
        &[226, 0, 16, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2],
    );
    check(
        chat_filter_settings::ChatFilterSettings {
            public: 0,
            private: 1,
            trade: 2,
        },
        201,
        &[201, 0, 1, 2],
    );
    check(
        message_private::MessagePrivate {
            user37: 0x0102_0304_0506_0708,
            id: 0x1122_3344,
            level: 2,
            bytes: &[0xAA, 0xBB],
        },
        135,
        &[
            135, 15, 1, 2, 3, 4, 5, 6, 7, 8, 0x11, 0x22, 0x33, 0x44, 2, 0xAA, 0xBB,
        ],
    );
    check(
        update_friendlist::UpdateFriendList {
            user37: 0x0102_0304_0506_0708,
            node: 3,
        },
        78,
        &[78, 1, 2, 3, 4, 5, 6, 7, 8, 3],
    );
    check(unset_map_flag::UnsetMapFlag, 61, &[61]);
    check(
        update_runweight::UpdateRunWeight { kg: 64 },
        174,
        &[174, 0x00, 0x40],
    );
    check(
        hint_arrow::HintArrow {
            hint: 2,
            arg1: 0x1122,
            arg2: 0x3344,
            arg3: 0x55,
        },
        199,
        &[199, 2, 0x11, 0x22, 0x33, 0x44, 0x55],
    );
    check(
        update_reboot_timer::UpdateRebootTimer { clocks: 0x1234 },
        190,
        &[190, 0x34, 0x12],
    );
    check(
        update_stat::UpdateStat {
            stat: 3,
            exp: 14_000_000,
            lvl: 99,
        },
        49,
        &[49, 0xFD, 99, 0x00, 0xD5, 0x9F, 0x80],
    );
    check(
        update_runenergy::UpdateRunEnergy { energy: 100 },
        125,
        &[125, 100],
    );
    check(reset_anims::ResetAnims, 13, &[13]);
    check(
        update_pid::UpdatePid {
            pid: 0x1234,
            members: true,
        },
        126,
        &[126, 1, 0x34, 0x12],
    );
    check(
        last_login_info::LastLoginInfo {
            last_login_ip: 0x7F00_0001,
            current_day: 300,
            previous_login_day: 299,
            days_since_password_change: 10,
            days_since_recovery_change: 14,
            unread_message_count: 2,
            members_credit_days: 0,
        },
        76,
        &[
            76, 0x0A, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x01, 0x00, 0x82, 0x01, 0xAB,
            0x00, 0x00, 0x01, 0x00, 0x00, 0x7F, 0x8E, 0x00, 0x80,
        ],
    );
    check(logout::Logout, 5, &[5]);
    check(p_countdialog::PCountDialog, 58, &[58]);
    check(set_multiway::SetMultiway { hide: true }, 233, &[233, 1]);
    check(
        set_player_op::SetPlayerOp {
            op: 2,
            value: "A",
            primary: 1,
        },
        157,
        &[157, 4, 0xFE, b'A', 10, 1],
    );
    check(p_namedialog::PNameDialog, 6, &[6]);
    check(
        minimap_toggle::MinimapToggle { minimap_type: 2 },
        156,
        &[156, 2],
    );
}

#[test]
fn server_var_audio_and_map_packets() {
    check(
        varp_small::VarpSmall {
            id: 0x1234,
            val: 0x56,
        },
        182,
        &[182, 0x12, 0xB4, 0x2A],
    );
    check(
        varp_large::VarpLarge {
            id: 0x1234,
            val: 0x1234_5678,
        },
        115,
        &[115, 0x34, 0x12, 0x78, 0x56, 0x34, 0x12],
    );
    check(reset_client_varcache::ResetClientVarCache, 113, &[113]);
    check(
        synth_sound::SynthSound {
            synth: 0x1234,
            loops: 2,
            delay: 0x5678,
        },
        26,
        &[26, 0x12, 0x34, 2, 0x56, 0x78],
    );
    check(midi_song::MidiSong { id: 0x1234 }, 220, &[220, 0xB4, 0x12]);
    check(
        midi_jingle::MidiJingle {
            id: 0x1234,
            delay: 0x5678,
        },
        249,
        &[249, 0x34, 0x12, 0x56, 0, 0x78],
    );
    check(
        rebuild_normal::RebuildNormal {
            zone_x: 0x1234,
            zone_z: 0x5678,
        },
        222,
        &[222, 0x56, 0x78, 0xB4, 0x12],
    );

    // 13*13 zones on four levels, all absent: 676 zero bits.
    let empty = rebuild_region::RebuildRegion {
        player_x: 807,
        player_z: 1234,
        player_plane: 0,
        templates: vec![None; 4 * 13 * 13],
    };
    let mut expected = vec![53, 0, 89, 0x03, 0xA7];
    expected.extend_from_slice(&[0; 85]);
    expected.extend_from_slice(&[0x04, 0x52]);
    check(empty, 53, &expected);

    // One present template at the first slot: a one bit then 26 zero bits.
    let mut templates = vec![None; 4 * 13 * 13];
    templates[0] = Some(0);
    let one = rebuild_region::RebuildRegion {
        player_x: 807,
        player_z: 1234,
        player_plane: 0,
        templates,
    };
    let mut expected = vec![53, 0, 92, 0x03, 0xA7, 0x80];
    expected.extend_from_slice(&[0; 87]);
    expected.extend_from_slice(&[0x04, 0x52]);
    check(one, 53, &expected);
}

#[test]
fn zone_packets() {
    check(
        loc_merge::LocMerge {
            coord: 0x12,
            shape_angle: 0x34,
            id: TypeId::new(0x5678),
            start: 0x9ABC,
            end: 0xDEF0,
            pid: 0x2468,
            east: 1,
            south: 2,
            west: 3,
            north: 4,
        },
        203,
        &[
            203, 0x56, 0x78, 0x34, 0xFD, 0x92, 0x81, 0xDE, 0x70, 0x68, 0x24, 0x04, 0x82, 0x9A, 0xBC,
        ],
    );
    check(
        loc_anim::LocAnim {
            coord: 0x78,
            shape_angle: 0x56,
            seq: TypeId::new(0x1234),
        },
        142,
        &[142, 0x12, 0x34, 0xD6, 0x78],
    );
    check(
        obj_del::ObjDel {
            coord: 0x56,
            id: TypeId::new(0x1234),
        },
        208,
        &[208, 0x12, 0xB4, 0xD6],
    );
    check(
        obj_reveal::ObjReveal {
            coord: 0x12,
            id: TypeId::new(0x3456),
            count: 0x789A,
            receiver: 0xBCDE,
        },
        106,
        &[106, 0x92, 0x1A, 0x78, 0x34, 0xD6, 0xBC, 0x5E],
    );
    check(
        loc_add_change::LocAddChange {
            coord: 0x78,
            shape_angle: 0x12,
            id: TypeId::new(0x3456),
        },
        152,
        &[152, 0xEE, 0xD6, 0x34, 0xF8],
    );
    check(
        map_projanim::MapProjAnim {
            coord: 0x12,
            dx: -1,
            dz: 2,
            target: -3,
            spotanim: TypeId::new(0x3456),
            src_height: 0x11,
            dst_height: 0x22,
            start_delay: 0x3344,
            end_delay: 0x5566,
            peak: 0x77,
            arc: 0x88,
        },
        181,
        &[
            181, 0x12, 0xFF, 0x02, 0xFF, 0xFD, 0x34, 0x56, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88,
        ],
    );
    check(
        loc_del::LocDel {
            coord: 0x12,
            shape_angle: 0x34,
        },
        88,
        &[88, 0x6E, 0x4C],
    );
    check(
        obj_count::ObjCount {
            coord: 0x12,
            id: TypeId::new(0x3456),
            old_count: 0x789A,
            new_count: 0xBCDE,
        },
        121,
        &[121, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE],
    );
    check(
        map_anim::MapAnim {
            coord: 0x12,
            spotanim: TypeId::new(0x3456),
            height: 0x78,
            delay: 0x9ABC,
        },
        59,
        &[59, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC],
    );
    check(
        obj_add::ObjAdd {
            coord: 0x56,
            id: TypeId::new(0x1234),
            count: 0x789A,
        },
        107,
        &[107, 0x12, 0x34, 0xAA, 0x78, 0x1A],
    );
    check(
        sound_area::SoundArea {
            coord: 0x12,
            sound: 0x3456,
            info: 0x78,
            delay: 0,
        },
        41,
        &[41, 0x12, 0x34, 0x56, 0x78],
    );
    check(
        update_zone_full_follows::UpdateZoneFullFollows { x: 1, z: 2 },
        40,
        &[40, 0x7E, 0xFF],
    );
    check(
        update_zone_partial_follows::UpdateZonePartialFollows { x: 1, z: 2 },
        75,
        &[75, 0xFF, 0x82],
    );
    check(
        update_zone_partial_enclosed::UpdateZonePartialEnclosed {
            x: 1,
            z: 2,
            bytes: &[0xAA, 0xBB],
        },
        183,
        &[183, 0, 4, 1, 0x82, 0xAA, 0xBB],
    );
}

#[test]
fn info_packets_frame_varshort_payloads() {
    check(
        player_info::PlayerInfo { bytes: &[1, 2, 3] },
        90,
        &[90, 0, 3, 1, 2, 3],
    );
    check(npc_info::NpcInfo { bytes: &[4, 5] }, 71, &[71, 0, 2, 4, 5]);
}

#[test]
fn player_info_masks_and_blocks() {
    // Masks above a byte set BIG (0x20) and are written little-endian.
    assert_eq!(
        PlayerInfoProt::header(PlayerInfoProt::Damage as u16),
        ([0x20, 0x04, 0], 2)
    );
    assert_eq!(
        PlayerInfoProt::header(PlayerInfoProt::Appearance as u16 | PlayerInfoProt::Damage2 as u16),
        ([0x84, 0, 0], 1)
    );

    let order = [
        PlayerInfoProt::Anim,
        PlayerInfoProt::Say,
        PlayerInfoProt::ExactMove,
        PlayerInfoProt::FaceEntity,
        PlayerInfoProt::FaceCoord,
        PlayerInfoProt::SpotAnim,
        PlayerInfoProt::Appearance,
        PlayerInfoProt::Damage,
        PlayerInfoProt::Chat,
        PlayerInfoProt::Damage2,
    ];
    for (index, prot) in order.into_iter().enumerate() {
        assert_eq!(prot.to_index(), index);
    }

    assert_eq!(
        info(PlayerInfoAnim {
            seq: TypeId::new(0x1234),
            delay: 5,
        }),
        [0x12, 0x34, 0x7B]
    );
    assert_eq!(info(PlayerInfoSay { say: "Hi" }), [b'H', b'i', 10]);
    assert_eq!(
        info(PlayerInfoExactMove {
            start_x: 1,
            start_z: 2,
            end_x: 3,
            end_z: 4,
            begin: 0x0102,
            finish: 0x0304,
            dir: 5,
        }),
        [0x81, 0xFE, 0x7D, 4, 0x01, 0x02, 0x03, 0x84, 5]
    );
    assert_eq!(info(PlayerInfoFaceEntity { entity: 0x1234 }), [0x12, 0xB4]);
    assert_eq!(
        info(PlayerInfoFaceCoord {
            x: 0x1234,
            z: 0x5678,
        }),
        [0x12, 0x34, 0x56, 0x78]
    );
    assert_eq!(
        info(PlayerInfoSpotAnim {
            spotanim: TypeId::new(0x1234),
            height: 0x5678,
            delay: 0x9ABC,
        }),
        [0x12, 0xB4, 0x9A, 0xBC, 0x56, 0x78]
    );
    let appearance = info(PlayerInfoAppearance {
        bytes: &[1, 2, 3, 4],
    });
    assert_eq!(appearance, [4, 4, 3, 2, 1]);
    // Hitmark type 3 is the disease hitmark and must survive both slots.
    assert_eq!(
        info(PlayerInfoDamage {
            damage: 2,
            damage_type: 3,
            current: 50,
            base: 99,
        }),
        [0x82, 0x7D, 0xCE, 0x63]
    );
    assert_eq!(
        info(PlayerInfoDamage2 {
            damage: 2,
            damage_type: 3,
            current: 50,
            base: 99,
        }),
        [126, 253, 78, 99]
    );
    assert_eq!(
        info(PlayerInfoChat {
            colour: 1,
            effects: 2,
            crown: 3,
            bytes: &[0xAA, 0xBB],
        }),
        [1, 2, 0xFD, 0x82, 0x2A, 0x3B]
    );
}

#[test]
fn npc_info_masks_and_blocks() {
    assert_eq!(NpcInfoProt::header(0x1234), ([0x34, 0, 0], 1));
    let order = [
        NpcInfoProt::ChangeType,
        NpcInfoProt::FaceEntity,
        NpcInfoProt::Damage,
        NpcInfoProt::SpotAnim,
        NpcInfoProt::Say,
        NpcInfoProt::FaceCoord,
        NpcInfoProt::Anim,
        NpcInfoProt::Damage2,
    ];
    for (index, prot) in order.into_iter().enumerate() {
        assert_eq!(prot.to_index(), index);
    }
    assert_eq!(
        info(NpcInfoAnim {
            seq: TypeId::new(0x1234),
            delay: 5,
        }),
        [0x12, 0x34, 0x7B]
    );
    assert_eq!(info(NpcInfoSay { say: "Hi" }), [b'H', b'i', 10]);
    assert_eq!(info(NpcInfoFaceEntity { entity: 0x1234 }), [0x34, 0x12]);
    assert_eq!(
        info(NpcInfoFaceCoord {
            x: 0x1234,
            z: 0x5678,
        }),
        [0xB4, 0x12, 0x78, 0x56]
    );
    assert_eq!(
        info(NpcInfoSpotAnim {
            spotanim: TypeId::new(0x1234),
            height: 0x5678,
            delay: 0x9ABC,
        }),
        [0x12, 0x34, 0x9A, 0xBC, 0x56, 0x78]
    );
    assert_eq!(
        info(NpcInfoChangeType {
            ntype: TypeId::new(0x1234),
        }),
        [0x12, 0xB4]
    );
    assert_eq!(
        info(NpcInfoDamage {
            damage: 2,
            damage_type: 3,
            current: 50,
            base: 99,
        }),
        [0x82, 0x83, 50, 29]
    );
    assert_eq!(
        info(NpcInfoDamage2 {
            damage: 2,
            damage_type: 3,
            current: 50,
            base: 99,
        }),
        [126, 125, 50, 157]
    );
}

#[test]
fn server_opcode_table_is_complete() {
    assert_eq!(ServerProt::NAMES.len(), 64 + 11);
    assert_eq!(ServerProt::IfOpenFull as u8, 253);
    assert_eq!(ServerProt::IfSetAngle as u8, 186);
    assert_eq!(ServerProt::IfSetRotation as u8, 18);
    assert_eq!(ServerProt::RebuildRegion as u8, 53);
    assert_eq!(ServerProt::UpdateZonePartialFollows as u8, 75);
    assert_eq!(ServerProt::UpdateZoneFullFollows as u8, 40);
    assert_eq!(ServerProt::UpdateZonePartialEnclosed as u8, 183);
}
