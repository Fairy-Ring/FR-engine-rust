//! The 377 Fight Caves entrypoint builds a dynamic region from the real
//! m37_79 map, and the region, inventory and persistent player state survive
//! the client-visible save/reload paths.

use super::{COUNTERS, Engine, coord, frames, get, ticks};
use rs_engine::harness::HarnessClient;
use rs_entity::StaffModLevel;
use rs_grid::CoordGrid;
use rs_io::Packet;
use rs_pack::cache::varp::VarPlayerScope;
use rs_protocol::network::game::server_prot::ServerProt;
use rs_test::runner;
use rs_ver::TypeId;
use rs_vm::state::ScriptArgument;
use rs_vm::subject::ScriptSubject;

const OUTSIDE: CoordGrid = CoordGrid::new(38 * 64 + 5, 0, 80 * 64 + 49);
const ENTRANCE: (u16, u16) = (38 * 64 + 5, 80 * 64 + 46);
const ENTRY: CoordGrid = CoordGrid::new(37 * 64 + 44, 0, 79 * 64 + 56);
const EXIT: CoordGrid = CoordGrid::new(37 * 64 + 44, 0, 79 * 64 + 62);
const BACKPACK_CAPACITY: u16 = 28;
const REGION_WINDOW_ZONES: u16 = 13;
const REGION_TEMPLATES: usize = 4 * 13 * 13;

fn read_bits(data: &[u8], bit: &mut usize, count: usize) -> u32 {
    let mut value = 0;
    for _ in 0..count {
        let byte = data[*bit >> 3];
        value = (value << 1) | u32::from((byte >> (7 - (*bit & 7))) & 1);
        *bit += 1;
    }
    value
}

/// Decodes the revision-377 payload: alt2 center X, a 4x13x13 bit grid, and
/// alt2 center Z. The server packet has no plane or mapsquare-key suffix.
fn decode_rebuild_region(payload: &[u8]) -> (u16, u16, Vec<Option<u32>>) {
    assert!(payload.len() >= 4, "REBUILD_REGION header and trailer");
    let mut x = Packet::from(payload[..2].to_vec());
    let center_x = x.g2_alt2();

    let mut bit = 0;
    let packed = &payload[2..];
    let mut templates = Vec::with_capacity(REGION_TEMPLATES);
    for _ in 0..REGION_TEMPLATES {
        templates
            .push((read_bits(packed, &mut bit, 1) != 0).then(|| read_bits(packed, &mut bit, 26)));
    }
    let template_bytes = bit.div_ceil(8);
    assert_eq!(
        payload.len(),
        2 + template_bytes + 2,
        "377 REBUILD_REGION ends at its center-Z field"
    );
    let mut z = Packet::from(payload[2 + template_bytes..].to_vec());
    let center_z = z.g2_alt2();
    (center_x, center_z, templates)
}

fn inventory_total(engine: &Engine, pid: u16, obj: TypeId) -> u32 {
    let inv_id = engine.cache.invs.get_by_debugname("inv").unwrap().id;
    engine
        .harness_player(pid)
        .unwrap()
        .invs
        .get(&inv_id)
        .unwrap()
        .slots
        .iter()
        .flatten()
        .filter(|item| item.obj == obj)
        .map(|item| item.num)
        .sum()
}

fn inventory_slot(engine: &Engine, pid: u16, obj: TypeId) -> u16 {
    let inv_id = engine.cache.invs.get_by_debugname("inv").unwrap().id;
    let inventory = engine
        .harness_player(pid)
        .unwrap()
        .invs
        .get(&inv_id)
        .unwrap();
    (0..BACKPACK_CAPACITY)
        .find(|&slot| inventory.get(slot).is_some_and(|item| item.obj == obj))
        .expect("item in backpack")
}

fn disconnect_and_reload(
    engine: &mut Engine,
    client: HarnessClient,
    keeper: &mut HarnessClient,
    username: &str,
    saved: &[u8],
) -> HarnessClient {
    let pid = client.pid;
    client.disconnect();
    for _ in 0..60 {
        if engine.harness_player(pid).is_none() {
            break;
        }
        ticks(engine, keeper, 1);
    }
    assert!(
        engine.harness_player(pid).is_none(),
        "disconnect completes logout"
    );
    engine
        .harness_login_binary(username, saved)
        .expect("reload the saved profile")
}

#[test]
fn fight_caves_region_packets_exit_inventory_and_save_round_trip() {
    runner::on_loaded_engine(|engine| {
        engine.harness_reset();
        let script_errors_before = get(&COUNTERS.script_errors);

        // Enter through the copied city's actual cave entrance. This executes
        // the production region_create/region_set/region_setexitcoord calls.
        let entrance = engine
            .cache
            .locs
            .get_by_debugname("cave_entrance_9356")
            .expect("Fight Caves entrance loc")
            .id;
        let mut owner = engine
            .harness_login_returning_at("region_owner", OUTSIDE.x(), OUTSIDE.z())
            .expect("owner login");
        ticks(engine, &mut owner, 1);
        owner.map_build_complete();
        ticks(engine, &mut owner, 1);
        owner.op_loc(1, ENTRANCE.0, ENTRANCE.1, entrance);
        let packets = ticks(engine, &mut owner, 8);

        let inside = coord(engine, &owner);
        assert!(
            inside.x() >= 6400,
            "the content teleports into region space: {inside:?}"
        );
        let region = engine
            .regions
            .find_coord(inside)
            .expect("live Fight Caves region");
        let uid = region.uid;
        assert_eq!(
            engine.regions.source(inside),
            Some(ENTRY),
            "the player's copied tile maps to Fight Caves' source entry"
        );
        assert_eq!(
            engine.regions.source(EXIT),
            None,
            "the source coordinate is not itself region space"
        );
        let copied_exit = engine
            .harness_region_coord(uid, 0, 44, 62)
            .expect("copied cave exit coordinate");
        assert_eq!(engine.regions.source(copied_exit), Some(EXIT));

        // REGION_UID writes the actual region token into the production
        // Fight Caves varp; the exit action below exercises FINDBYCOORD and
        // REGION_UID again through fightcaves_owned.
        let state_id = engine
            .cache
            .varps
            .get_by_debugname("fightcaves_state")
            .expect("Fight Caves persistent state varp")
            .id
            .g2();
        let state = engine
            .harness_player(owner.pid)
            .unwrap()
            .vars
            .get(state_id)
            .as_int() as u32;
        assert_eq!(state & 0x7f, 1, "entry starts at wave one");
        assert_eq!(
            (state >> 7) & 0x00ff_ffff,
            uid.packed() + 1,
            "content stores REGION_UID"
        );

        // Decode the raw client-facing packet, not just the engine's region
        // table. Compare every template against the live copied-zone map.
        let payload = frames(&packets, ServerProt::RebuildRegion)
            .next()
            .expect("entry sends REBUILD_REGION");
        let (center_x, center_z, templates) = decode_rebuild_region(payload);
        assert_eq!((center_x, center_z), (inside.zone_x(), inside.zone_z()));
        let mut expected = Vec::with_capacity(REGION_TEMPLATES);
        for level in 0..4 {
            for x in 0..REGION_WINDOW_ZONES {
                for z in 0..REGION_WINDOW_ZONES {
                    expected.push(engine.regions.template_at(
                        center_x - 6 + x,
                        level,
                        center_z - 6 + z,
                    ));
                }
            }
        }
        assert_eq!(
            templates, expected,
            "wire templates match every copied zone"
        );
        assert_eq!(
            templates.iter().flatten().count(),
            56,
            "the 8x8 copy intersects this 13x13 view in 8x7 zones"
        );

        // A second ordinary player in the copy has no Fight Caves ownership
        // token, so logout leaves recovery to region_setexitcoord itself.
        let mut guest = engine
            .harness_login_returning_at(
                "region_guest",
                super::LUMBRIDGE_SPAWN.0,
                super::LUMBRIDGE_SPAWN.1,
            )
            .expect("guest login");
        ticks(engine, &mut guest, 1);
        guest.map_build_complete();
        engine.harness_telejump(guest.pid, inside.x(), inside.y(), inside.z());
        ticks(engine, &mut guest, 1);
        assert_eq!(coord(engine, &guest), inside);

        // Produce wave two with the production proc, then leave via the copied
        // exit loc packet. Its reward is not seeded: the real content path adds
        // two Tokkul to the backpack.
        let owner_uid = engine.harness_player(owner.pid).unwrap().uid;
        engine
            .run_script_by_name(
                "[proc,fightcaves_wave]",
                Some(ScriptSubject::Player(owner_uid)),
                None,
                Some(true),
                None,
                Some(vec![ScriptArgument::Int(2)]),
            )
            .expect("advance through the content wave proc");
        let next_state = engine
            .harness_player(owner.pid)
            .unwrap()
            .vars
            .get(state_id)
            .as_int() as u32;
        assert_eq!(next_state & 0x7f, 2, "the content proc records wave two");
        let approach = CoordGrid::new(copied_exit.x() + 1, 0, copied_exit.z() - 1);
        engine.harness_telejump(owner.pid, approach.x(), approach.y(), approach.z());
        ticks(engine, &mut owner, 1);
        owner.map_build_complete();
        ticks(engine, &mut owner, 1);
        let exit_loc = engine
            .cache
            .locs
            .get_by_debugname("cave_entrance_9357")
            .expect("Fight Caves copied exit loc")
            .id;
        owner.op_loc(1, copied_exit.x(), copied_exit.z(), exit_loc);
        ticks(engine, &mut owner, 4);
        assert_eq!(
            coord(engine, &owner),
            OUTSIDE,
            "the real exit loc returns the player"
        );
        assert_eq!(
            engine
                .harness_player(owner.pid)
                .unwrap()
                .vars
                .get(state_id)
                .as_int(),
            0,
            "the exit proc clears Fight Caves ownership"
        );
        let token = engine
            .cache
            .objs
            .get_by_debugname("tzhaar_token")
            .expect("Fight Caves reward item")
            .id;
        assert_eq!(
            inventory_total(engine, owner.pid, token),
            2,
            "content gives the partial Tokkul reward"
        );

        // Drop and retake that content-given stack using the revision-377
        // inventory and ground-object packets.
        let slot = inventory_slot(engine, owner.pid, token);
        let inventory_com = super::interface(engine, "inventory:inv");
        owner.op_held5(inventory_com, slot, token);
        ticks(engine, &mut owner, 2);
        assert_eq!(
            inventory_total(engine, owner.pid, token),
            0,
            "OPHELD5 drops the stack"
        );
        let ground = coord(engine, &owner);
        owner.op_obj(3, ground.x(), ground.z(), token);
        ticks(engine, &mut owner, 4);
        assert_eq!(
            inventory_total(engine, owner.pid, token),
            2,
            "OPOBJ3 takes the dropped stack"
        );
        let guest_save = engine
            .harness_save_binary(guest.pid)
            .expect("serialize guest's saved region profile");
        let mut guest =
            disconnect_and_reload(engine, guest, &mut owner, "region_guest", &guest_save);
        ticks(engine, &mut guest, 1);
        assert_eq!(
            coord(engine, &guest),
            OUTSIDE,
            "the region exit overrides the guest's saved overworld tile"
        );
        engine.harness_telejump(
            guest.pid,
            super::LUMBRIDGE_SPAWN.0,
            0,
            super::LUMBRIDGE_SPAWN.1,
        );
        ticks(engine, &mut guest, 1);

        // Seed the save through the normal varp/varbit setters. The varbit
        // write must retain the adjacent bit set by the base-varp write.
        let (basevar, start_bit, end_bit) = {
            let golem_bit = engine
                .cache
                .varpbits
                .get_by_debugname("golem_a")
                .expect("named Golem quest varbit");
            let golem_varp = engine
                .cache
                .varps
                .get_by_debugname("golem_quest")
                .expect("persistent Golem quest base varp");
            assert_eq!(golem_bit.basevar, golem_varp.id.g2());
            assert_eq!(golem_varp.scope, VarPlayerScope::Perm);
            (golem_bit.basevar, golem_bit.start_bit, golem_bit.end_bit)
        };
        let bit_value = 19;
        let adjacent_bit = 1 << (end_bit + 1);
        let raw_varp = adjacent_bit | (bit_value << start_bit);
        let owner_player = engine.harness_player_mut(owner.pid).unwrap();
        owner_player.staff_mod_level = StaffModLevel::Maintainer;
        owner.client_cheat(&format!("setvar golem_quest {adjacent_bit}"));
        owner.client_cheat(&format!("setvar golem_a {bit_value}"));
        ticks(engine, &mut owner, 1);
        let owner_player = engine.harness_player_mut(owner.pid).unwrap();
        owner_player.staff_mod_level = StaffModLevel::Normal;
        let owner_save = engine
            .harness_save_binary(owner.pid)
            .expect("serialize owner inventory and variable profile");
        let mut owner =
            disconnect_and_reload(engine, owner, &mut guest, "region_owner", &owner_save);
        ticks(engine, &mut owner, 1);
        assert_eq!(
            inventory_total(engine, owner.pid, token),
            2,
            "saved inventory reloads from the binary profile"
        );
        let player = engine.harness_player(owner.pid).unwrap();
        assert_eq!(
            player.vars.get(basevar).as_int(),
            raw_varp,
            "the base varp reloads"
        );
        let width = u32::from(end_bit - start_bit) + 1;
        let mask = (1u32 << width) - 1;
        let reloaded_bit = ((player.vars.get(basevar).as_int() as u32 >> start_bit) & mask) as i32;
        assert_eq!(
            reloaded_bit, bit_value,
            "the named varbit reloads through its persistent base varp"
        );
        assert_eq!(
            get(&COUNTERS.script_errors),
            script_errors_before,
            "region, reward, logout, or login script error"
        );
    });
}
