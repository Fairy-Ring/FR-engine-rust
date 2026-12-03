//! Revision 377 gameplay driven through the packed FR-content world.

#![cfg(rev = "377")]

#[path = "content_377/lumbridge.rs"]
mod lumbridge;
#[path = "content_377/region_save.rs"]
mod region_save;

use rs_engine::counters::{COUNTERS, get};
use rs_engine::harness::HarnessClient;
use rs_engine::{CycleResult, Engine};
use rs_grid::CoordGrid;
use rs_io::Packet;
use rs_protocol::network::game::client_prot::ClientProt;
use rs_protocol::network::game::server_prot::ServerProt;
use rs_test::runner;
use rs_ver::STRING_TERMINATOR;
use rs_vm::state::ScriptArgument;
use rs_vm::subject::ScriptSubject;

const TUTORIAL_SPAWN: (u16, u16) = (3094, 3106);
const LUMBRIDGE_SPAWN: (u16, u16) = (3222, 3222);
const HITPOINTS: usize = 3;

fn ticks(engine: &mut Engine, client: &mut HarnessClient, count: usize) -> Vec<(u16, Vec<u8>)> {
    for _ in 0..count {
        assert!(engine.cycle() != CycleResult::Fatal, "engine tick failed");
    }
    client.packets()
}

fn frames(packets: &[(u16, Vec<u8>)], prot: ServerProt) -> impl Iterator<Item = &[u8]> {
    let opcode = prot as u16;
    packets
        .iter()
        .filter(move |(op, _)| *op == opcode)
        .map(|(_, payload)| payload.as_slice())
}

fn texts(packets: &[(u16, Vec<u8>)]) -> impl Iterator<Item = (u16, String)> + '_ {
    frames(packets, ServerProt::IfSetText).map(|payload| {
        let mut packet = Packet::from(payload.to_vec());
        (packet.g2_alt3(), packet.gjstr(STRING_TERMINATOR))
    })
}

fn interface(engine: &Engine, name: &str) -> u16 {
    engine
        .cache
        .interfaces
        .get_by_debugname(name)
        .unwrap_or_else(|| panic!("missing interface {name}"))
        .id
}

fn coord(engine: &Engine, client: &HarnessClient) -> CoordGrid {
    engine.harness_player(client.pid).unwrap().pathing.coord
}

fn rebuild_centers(packets: &[(u16, Vec<u8>)]) -> impl Iterator<Item = (u16, u16)> + '_ {
    frames(packets, ServerProt::RebuildNormal).map(|payload| {
        let mut packet = Packet::from(payload.to_vec());
        let z = packet.g2();
        (packet.g2_alt3(), z)
    })
}

fn varp(engine: &Engine, client: &HarnessClient, name: &str) -> i32 {
    let id = engine.cache.varps.get_by_debugname(name).unwrap().id.g2();
    engine
        .harness_player(client.pid)
        .unwrap()
        .vars
        .get(id)
        .as_int()
}

fn tutorial_guide(engine: &mut Engine, client: &mut HarnessClient) -> Vec<(u16, Vec<u8>)> {
    client.map_build_complete();
    // The Java client's design accept also sends IF_BUTTON after IF_PLAYERDESIGN.
    client.send(
        ClientProt::IdkSaveDesign,
        &[0, 0, 10, 18, 26, 33, 36, 42, 0, 0, 0, 0, 0],
    );
    client.if1_button(interface(engine, "player_kit:accept"));
    ticks(engine, client, 3);
    assert_eq!(
        varp(engine, client, "tutorial"),
        1,
        "guide stage follows design"
    );
    let guide = engine
        .cache
        .npcs
        .get_by_debugname("newbie_basics_instructor")
        .unwrap()
        .id;
    let nid = engine
        .npc_list
        .npcs
        .iter()
        .flatten()
        .find(|npc| npc.npc.uid.id() == guide)
        .expect("real guide spawned on the map")
        .npc
        .uid
        .nid();
    client.op_npc(1, nid);
    ticks(engine, client, 8)
}

#[test]
fn fresh_login_initializes_tutorial_without_skip() {
    runner::on_fresh_engine(false, |engine| {
        let errors = get(&COUNTERS.script_errors);
        assert_eq!(
            bank_shopkeepers(engine),
            0,
            "ordinary world has no public-test shopkeepers"
        );
        let mut client = engine.harness_login("m4default").expect("fresh login");
        let packets = ticks(engine, &mut client, 1);
        let (x, z) = TUTORIAL_SPAWN;
        assert_eq!(coord(engine, &client), CoordGrid::new(x, 0, z));
        assert_eq!(rebuild_centers(&packets).next(), Some((x >> 3, z >> 3)));
        assert!(
            frames(&packets, ServerProt::PlayerInfo)
                .any(|p| p.first().is_some_and(|b| b & 0x80 != 0))
        );
        assert!(
            frames(&packets, ServerProt::UpdateStat).any(|p| {
                let mut p = Packet::from(p.to_vec());
                p.g1_alt2() == HITPOINTS as u8 && p.g1() == 10 && p.g4s() > 0
            }),
            "initial hitpoints state"
        );
        let brightness = engine
            .cache
            .varps
            .get_by_debugname("option_brightness")
            .unwrap()
            .id
            .g2();
        assert!(
            frames(&packets, ServerProt::VarpSmall).any(|p| {
                let mut p = Packet::from(p.to_vec());
                p.g2_alt2() == brightness && p.g1_alt3() == 2
            }),
            "the login script sends its brightness default"
        );
        let design = interface(engine, "player_kit");
        assert!(
            frames(&packets, ServerProt::IfOpenMain)
                .any(|p| Packet::from(p.to_vec()).g2_alt3() == design)
        );
        assert!(
            HarnessClient::game_messages(&packets)
                .iter()
                .any(|(_, msg)| msg == "Welcome to RuneScape.")
        );
        assert!(
            engine
                .harness_player(client.pid)
                .unwrap()
                .build_area
                .loading
        );

        let guide = tutorial_guide(engine, &mut client);
        assert!(
            !engine
                .harness_player(client.pid)
                .unwrap()
                .build_area
                .loading
        );
        assert!(
            texts(&guide)
                .any(|(_, text)| text.starts_with("Greetings! I see you are a new arrival")),
            "default guide has no skip prompt"
        );
        let location = coord(engine, &client);
        assert!((3053..=3156).contains(&location.x()) && (3056..=3136).contains(&location.z()));
        assert_eq!(
            get(&COUNTERS.script_errors),
            errors,
            "login or tutorial script fault"
        );
    });
}

#[test]
fn tutorial_skip_is_offered_by_the_guide_and_moves_only_after_accept() {
    runner::on_fresh_engine(false, |engine| {
        engine.tutorial_skip = true;
        let errors = get(&COUNTERS.script_errors);
        let mut client = engine.harness_login("m4skip").expect("fresh login");
        ticks(engine, &mut client, 1);
        assert_eq!(
            coord(engine, &client),
            CoordGrid::new(TUTORIAL_SPAWN.0, 0, TUTORIAL_SPAWN.1)
        );
        let guide = tutorial_guide(engine, &mut client);
        assert!(texts(&guide).any(|(_, text)| text == "Do you want to skip the tutorial?"));
        client.resume_pausebutton(interface(engine, "npcchat1:com_3"));
        let options = ticks(engine, &mut client, 2);
        let yes = interface(engine, "multi2:com_1");
        assert!(texts(&options).any(|(com, text)| com == yes && text == "Yes please."));
        assert_eq!(
            varp(engine, &client, "tutorial"),
            1,
            "prompt alone does not skip the tutorial"
        );
        client.resume_pausebutton(yes);
        let packets = ticks(engine, &mut client, 3);
        let (x, z) = LUMBRIDGE_SPAWN;
        assert_eq!(coord(engine, &client), CoordGrid::new(x, 0, z));
        assert_eq!(varp(engine, &client, "tutorial"), 1000);
        assert!(rebuild_centers(&packets).any(|center| center == (x >> 3, z >> 3)));
        assert!(
            frames(&packets, ServerProt::UpdateInvFull).next().is_some(),
            "starter inventory is sent"
        );
        assert_eq!(get(&COUNTERS.script_errors), errors, "skip script fault");
    });
}

#[test]
fn ice_rush_queues_a_delayed_freeze_on_the_other_player() {
    runner::on_loaded_engine(|engine| {
        let mut caster = engine
            .harness_login_returning_at("m4caster", 3222, 3222)
            .unwrap();
        let mut target = engine
            .harness_login_returning_at("m4target", 3223, 3222)
            .unwrap();
        ticks(engine, &mut caster, 1);
        target.packets();
        caster.map_build_complete();
        target.map_build_complete();
        ticks(engine, &mut target, 6);
        let caster_uid = engine.harness_player(caster.pid).unwrap().uid;
        let target_uid = engine.harness_player(target.pid).unwrap().uid;
        let ice_rush = engine
            .cache
            .dbrows
            .get_by_debugname("magic_spell_ice_rush")
            .unwrap()
            .id;
        let errors = get(&COUNTERS.script_errors);
        let unbound = varp(engine, &target, "pk_binder");
        // Enter the production proc after a hit. .queue* passes the spell row
        // and caster UID to ancient_player_impact on the target.
        engine
            .run_script_by_name(
                "[proc,ancient_player_effect_queue]",
                Some(ScriptSubject::Player(caster_uid)),
                Some(ScriptSubject::Player(target_uid)),
                Some(true),
                None,
                Some(vec![
                    ScriptArgument::Int(ice_rush.int()),
                    ScriptArgument::Int(9),
                    ScriptArgument::Int(2),
                ]),
            )
            .expect("schedule Ice Rush impact");
        ticks(engine, &mut target, 1);
        assert_eq!(varp(engine, &target, "frozen"), 0);
        ticks(engine, &mut target, 2);
        assert!(
            varp(engine, &target, "frozen") > 0,
            "the delayed spell row applies a freeze"
        );
        assert_ne!(
            varp(engine, &target, "pk_binder"),
            unbound,
            "the queued caster UID was delivered"
        );
        assert_eq!(
            varp(engine, &caster, "frozen"),
            0,
            "the caster is not frozen"
        );
        let start = coord(engine, &target);
        target.move_gameclick(3224, 3222);
        let packets = ticks(engine, &mut target, 2);
        assert_eq!(coord(engine, &target), start);
        assert!(
            HarnessClient::game_messages(&packets)
                .iter()
                .any(|(_, msg)| { msg == "A magical force stops you from moving." }),
            "the freeze walk trigger found the real caster by its queued UID"
        );
        assert_eq!(
            get(&COUNTERS.script_errors),
            errors,
            "queued spell script fault"
        );
    });
}

#[test]
fn weakqueue_walks_to_the_swamp_stone_before_starting_the_jump() {
    runner::on_loaded_engine(|engine| {
        let start = CoordGrid::new(3204, 0, 9572);
        let landing = CoordGrid::new(3208, 0, 9572);
        let mut client = engine
            .harness_login_returning_at("m4swamp", 3203, 9572)
            .unwrap();
        ticks(engine, &mut client, 1);
        client.map_build_complete();
        ticks(engine, &mut client, 1);
        let errors = get(&COUNTERS.script_errors);
        let uid = engine.harness_player(client.pid).unwrap().uid;
        // Enter the production approach proc one tile before the bank. Observe
        // the jump's first suspension without depending on its Agility roll.
        engine
            .run_script_by_name(
                "[proc,swamp_cave_stone]",
                Some(ScriptSubject::Player(uid)),
                None,
                Some(true),
                None,
                Some(vec![
                    ScriptArgument::Int(start.packed() as i32),
                    ScriptArgument::Int(landing.packed() as i32),
                ]),
            )
            .expect("schedule swamp stone approach");
        assert!(
            engine
                .harness_player(client.pid)
                .unwrap()
                .state
                .active_script
                .is_none()
        );
        assert_ne!(coord(engine, &client), start);
        let jumped = (0..5).any(|_| {
            ticks(engine, &mut client, 1);
            let player = engine.harness_player(client.pid).unwrap();
            player.state.delayed && player.state.active_script.is_some()
        });
        assert!(jumped, "the weak continuation started the jump");
        assert_eq!(coord(engine, &client), start);
        assert_eq!(
            get(&COUNTERS.script_errors),
            errors,
            "queued approach script fault"
        );
    });
}

const BANK_TILES: [(u16, u16); 7] = [
    (49 * 64 + 46, 53 * 64 + 48),
    (50 * 64 + 53, 53 * 64 + 29),
    (48 * 64 + 21, 54 * 64 + 39),
    (48 * 64 + 22, 50 * 64 + 44),
    (41 * 64 + 29, 51 * 64 + 20),
    (40 * 64 + 57, 52 * 64 + 5),
    (42 * 64 + 37, 54 * 64 + 36),
];

fn shopkeepers_at(engine: &Engine, x: u16, z: u16) -> usize {
    let id = engine
        .cache
        .npcs
        .get_by_debugname("generalshopkeeper1")
        .unwrap()
        .id;
    engine
        .npc_list
        .npcs
        .iter()
        .flatten()
        .filter(|npc| npc.npc.uid.id() == id && npc.npc.pathing.coord == CoordGrid::new(x, 0, z))
        .count()
}

fn bank_shopkeepers(engine: &Engine) -> usize {
    BANK_TILES
        .iter()
        .map(|&(x, z)| shopkeepers_at(engine, x, z))
        .sum()
}

#[test]
fn public_test_startup_spawns_a_shopkeeper_in_each_bank() {
    // Re-enter through the runner's real startup environment without changing
    // process-wide variables under the other test threads.
    if std::env::var("NODE_PUBLIC_TEST").as_deref() != Ok("true") {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "public_test_startup_spawns_a_shopkeeper_in_each_bank",
            ])
            .env("NODE_PUBLIC_TEST", "true")
            .env_remove("RS_TEST_PACK_CACHE_DIR")
            .output()
            .expect("start the isolated public-test runner");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    runner::on_loaded_engine(|engine| {
        for (x, z) in BANK_TILES {
            assert_eq!(
                shopkeepers_at(engine, x, z),
                1,
                "public-test shopkeeper at {x},{z}"
            );
        }
        assert_eq!(
            shopkeepers_at(engine, 50 * 64 + 9, 50 * 64 + 47),
            1,
            "the normal Lumbridge shopkeeper remains"
        );
    });
}
