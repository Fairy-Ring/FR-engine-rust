//! Production 377 movement, zone updates, a Lumbridge door and Hans dialogue.

use super::{coord, frames, interface, texts, ticks};
use rs_engine::Engine;
use rs_io::Packet;
use rs_protocol::network::game::server_prot::ServerProt;
use rs_test::runner;
use rs_ver::TypeId;

const FARM_DOOR: (u16, u16) = (3188, 3272);
// The west-facing wall rotates onto the tile immediately west of its source.
const OPEN_FARM_DOOR: (u16, u16) = (3187, 3272);

fn npc(engine: &Engine, name: &str) -> (u16, u16, u16) {
    let id = engine
        .cache
        .npcs
        .get_by_debugname(name)
        .expect("npc config")
        .id;
    engine
        .npc_list
        .npcs
        .iter()
        .flatten()
        .find(|entry| entry.npc.uid.id() == id)
        .map(|entry| {
            let coord = entry.npc.pathing.coord;
            (entry.npc.uid.nid(), coord.x(), coord.z())
        })
        .unwrap_or_else(|| panic!("{name} is present in the production 377 world"))
}

fn loc_id(engine: &Engine, name: &str) -> TypeId {
    engine
        .cache
        .locs
        .get_by_debugname(name)
        .expect("loc config")
        .id
}

#[test]
fn lumbridge_movement_updates_zone_and_opens_freds_door() {
    runner::on_loaded_engine(|engine| {
        let errors = rs_engine::counters::get(&rs_engine::counters::COUNTERS.script_errors);
        let mut client = engine
            .harness_login_returning_at("m4mover", 3186, 3272)
            .expect("login at Lumbridge farm");
        let start = coord(engine, &client);
        assert_eq!((start.x(), start.z()), (3186, 3272));

        ticks(engine, &mut client, 1);
        client.map_build_complete();
        client.move_gameclick(OPEN_FARM_DOOR.0, OPEN_FARM_DOOR.1);
        let movement_packets = ticks(engine, &mut client, 4);
        let position = coord(engine, &client);
        assert_eq!((position.x(), position.z()), OPEN_FARM_DOOR);
        assert!(
            frames(&movement_packets, ServerProt::PlayerInfo)
                .next()
                .is_some(),
            "movement should produce a player update"
        );

        let door = loc_id(engine, "qip_sheep_shearer_poordoor");
        let zone = engine
            .zones
            .zone(FARM_DOOR.0, 0, FARM_DOOR.1)
            .expect("farm door zone");
        assert!(
            zone.get_loc(FARM_DOOR.0, FARM_DOOR.1, door).is_some(),
            "377 farm door is present at its source tile"
        );
        client.op_loc(1, FARM_DOOR.0, FARM_DOOR.1, door);
        let door_packets = ticks(engine, &mut client, 4);

        let zone = engine
            .zones
            .zone(FARM_DOOR.0, 0, FARM_DOOR.1)
            .expect("farm door zone");
        assert!(
            zone.get_loc(FARM_DOOR.0, FARM_DOOR.1, door).is_none(),
            "door changed through the real loc operation"
        );
        let open = loc_id(engine, "qip_sheep_shearer_poordooropen");
        let open_zone = engine
            .zones
            .zone(OPEN_FARM_DOOR.0, 0, OPEN_FARM_DOOR.1)
            .unwrap();
        assert!(
            open_zone
                .get_loc(OPEN_FARM_DOOR.0, OPEN_FARM_DOOR.1, open)
                .is_some(),
            "open door is at its rotated position"
        );

        let mut expected = Packet::new(5);
        expected.p1(ServerProt::LocAddChange as u8);
        expected.p1_alt2(1); // Straight wall, rotated from west to north.
        expected.p2_alt3(open.g2());
        expected.p1_alt1((((OPEN_FARM_DOOR.0 & 7) << 4) | (OPEN_FARM_DOOR.1 & 7)) as u8);
        assert!(
            frames(&door_packets, ServerProt::UpdateZonePartialEnclosed).any(|p| {
                p[2..]
                    .windows(expected.pos)
                    .any(|event| event == &expected.data[..expected.pos])
            }),
            "the production partial-zone packet carries the opened door: {door_packets:?}"
        );
        assert_eq!(
            rs_engine::counters::get(&rs_engine::counters::COUNTERS.script_errors),
            errors
        );
    });
}
#[test]
fn lumbridge_hans_answers_a_real_talk_to() {
    runner::on_loaded_engine(|engine| {
        let (nid, x, z) = npc(engine, "hans");
        let (px, pz) = [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .map(|(dx, dz)| (x.wrapping_add_signed(dx), z.wrapping_add_signed(dz)))
            .find(|&(px, pz)| !rsmod::is_flagged(px, pz, 0, 0x100 | 0x200000))
            .expect("walkable tile beside Hans");
        let mut client = engine
            .harness_login_returning_at("m4chatter", px, pz)
            .expect("login beside Hans");
        ticks(engine, &mut client, 1);
        client.map_build_complete();
        client.op_npc(1, nid);
        let packets = ticks(engine, &mut client, 12);
        assert!(
            frames(&packets, ServerProt::IfOpenChat)
                .any(|p| p == interface(engine, "npcchat1").to_be_bytes()),
            "Hans's real Talk-to opens the 377 NPC chat interface; packets={packets:?}"
        );
        assert!(
            texts(&packets).any(|(_, text)| text == "Hello. What are you doing here?"),
            "Hans's production script speaks its 377 opening line"
        );
    });
}
