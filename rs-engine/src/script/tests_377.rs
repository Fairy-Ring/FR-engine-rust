use super::register_ops;
use crate::active_npc::ActiveNpc;
use crate::active_player::{ActivePlayer, EnginePlayer};
use crate::clients::client_game::create_io;
use crate::core::CycleResult;
use crate::core::{Engine, with_engine};
use crate::info::NpcSnapshot;
use rs_crypto::isaac::IsaacPair;
use rs_grid::CoordGrid;
use rs_pack::cache::CacheStore;
use rs_pack::cache::dbtable::DbTableIndex;
use rs_pack::cache::font::FontTypeProvider;
use rs_pack::cache::r#if::IfTypeProvider;
use rs_pack::cache::midi::MidiProvider;
use rs_pack::cache::npc::NpcTypeRaw;
use rs_pack::cache::obj::ObjTypeRaw;
use rs_pack::cache::provider::{CacheType, TypeProvider};
use rs_pack::cache::script::{Script, ScriptInfo, ScriptProvider};
use rs_pack::cache::varp::VarPlayerTypeRaw;
use rs_pack::cache::wordenc::WordEncProvider;
use rs_pack::types::NpcMode;
use rs_var::VarSet;
use rs_ver::TypeId;
use rs_vm::state::{ExecutionState, ScriptState};
use rs_vm::subject::ScriptSubject;
use runec::opcodes::{COMMANDS_377, NPC_ADD, POP_VARP, PUSH_CONSTANT_INT, RETURN};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use tokio::sync::{mpsc, watch};

// rs-pathfinder's collision map and pathfinder are process-wide unsynchronized
// `once_cell::sync::Lazy` statics touched via `Lazy::force_mut`. Initialize
// once and serialize tests in this module that construct an `Engine` or touch
// `rsmod::*` so parallel test threads cannot poison the shared `Lazy`.
fn rsmod_guard() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    static INIT: Once = Once::new();
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    INIT.call_once(|| {
        rsmod::find_route(
            0,
            0,
            0,
            0,
            0,
            1,
            1,
            1,
            0,
            -1,
            false,
            0,
            1,
            rsmod::rsmod::collision::collision_strategy::CollisionType::Normal,
            false,
        );
    });
    guard
}

#[test]
fn every_377_command_has_a_handler() {
    let ops = register_ops();
    let missing: Vec<_> = COMMANDS_377
        .iter()
        .filter(|&&(_, opcode)| !ops.contains(opcode))
        .collect();
    assert!(missing.is_empty(), "missing 377 handlers: {missing:?}");
}

#[test]
fn every_compiled_content_instruction_has_a_handler() {
    let content = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../content");
    if !content.is_dir() {
        eprintln!("SKIP: sibling FR-content is absent; compiled opcode coverage was not checked");
        return;
    }
    // The packer compiles script.dat and script.idx in memory and stages
    // generated symbol files in its private pack, not in the content tree.
    let scripts = rs_pack::compile_scripts(&content, &content.join("pack")).unwrap();
    assert!(scripts.count() > 0, "no FR-content scripts compiled");
    eprintln!(
        "Checking opcode dispatch for {} FR-content scripts",
        scripts.count()
    );
    let ops = register_ops();
    for script in scripts.scripts.iter().flatten() {
        for (pc, &opcode) in script.opcodes.iter().enumerate() {
            assert!(
                ops.contains(opcode),
                "{}:{pc}: missing opcode {opcode}",
                script.info.name
            );
        }
    }
}

fn script(id: i32, instructions: &[(u16, i32)]) -> Arc<Script> {
    let (opcodes, int_operands): (Vec<_>, Vec<_>) = instructions.iter().copied().unzip();
    Arc::new(Script {
        id,
        opcodes: opcodes.into_boxed_slice(),
        int_operands: int_operands.into_boxed_slice(),
        strings: Box::new([]),
        switch_tables: Box::new([]),
        int_arg_count: 0,
        string_arg_count: 0,
        int_local_count: 0,
        string_local_count: 0,
        info: ScriptInfo {
            name: "[proc,opcode_fixture]".into(),
            path: "".into(),
            lookup: -1,
            params: Box::new([]),
            pcs: Box::new([]),
            lines: Box::new([]),
        },
    })
}

fn fixture_engine() -> Engine {
    fixture_engine_with_scripts(
        false,
        ScriptProvider {
            names: Default::default(),
            scripts: Box::new([Some(script(0, &[(RETURN, 0)]))]),
            lookups: Default::default(),
        },
    )
}

fn fixture_engine_with_scripts(public_test: bool, scripts: ScriptProvider) -> Engine {
    let id = TypeId::new(0);
    let mut obj = ObjTypeRaw::new(id);
    obj.op = Some(Box::new([
        Some("Take".into()),
        None,
        None,
        None,
        Some("Inspect".into()),
    ]));
    obj.iop = Some(Box::new([Some("Use".into()), None, None, None, None]));
    let mut npc = NpcTypeRaw::new(id);
    npc.defaultmode = NpcMode::None;
    let hidden_varp = VarPlayerTypeRaw::new(id);
    let mut visible_varp = VarPlayerTypeRaw::new(TypeId::new(1));
    visible_varp.transmit = true;
    let cache = CacheStore {
        crctable_bytes: Arc::new([]),
        crc_buffer32: 0,
        ondemand: Vec::new(),
        crcs: Default::default(),
        jags: Default::default(),
        mapsquares: Default::default(),
        mapcrcs: Default::default(),
        spawns: Default::default(),
        objs: TypeProvider {
            debugnames: Default::default(),
            types: Box::new([obj.into()]),
        },
        invs: Default::default(),
        varps: TypeProvider {
            debugnames: Default::default(),
            types: Box::new([hidden_varp.into(), visible_varp.into()]),
        },
        varpbits: Default::default(),
        dbrows: Default::default(),
        dbtables: Default::default(),
        db_index: DbTableIndex::build(&Default::default(), &Default::default()),
        enums: Default::default(),
        flos: Default::default(),
        hunts: Default::default(),
        idks: Default::default(),
        locs: Default::default(),
        mesanims: Default::default(),
        npcs: TypeProvider {
            debugnames: Default::default(),
            types: Box::new([npc.into()]),
        },
        params: Default::default(),
        seqs: Default::default(),
        spotanims: Default::default(),
        structs: Default::default(),
        varns: Default::default(),
        varss: Default::default(),
        categories: Default::default(),
        interfaces: IfTypeProvider {
            names: Default::default(),
            types: Default::default(),
        },
        fonts: FontTypeProvider::from_slots(Vec::new()),
        wordenc: WordEncProvider {
            bads: Box::new([]),
            bad_combinations: Box::new([]),
            fragments: Box::new([]),
            tlds: Box::new([]),
            tld_types: Box::new([]),
            domains: Box::new([]),
        },
        songs: MidiProvider::from_compressed(Default::default()),
        jingles: MidiProvider::from_compressed(Default::default()),
        midi_ids: Default::default(),
        midi_tick_lengths: Box::new([]),
        midi_lengths_ms: Box::new([]),
        static_assets: Default::default(),
        multimap: Default::default(),
        freemap: Default::default(),
    };
    Engine::new(
        false,
        1,
        false,
        public_test,
        mpsc::unbounded_channel().1,
        scripts,
        Arc::new(cache),
        watch::channel(Default::default()).0,
        mpsc::unbounded_channel().0,
        1,
        None,
        mpsc::unbounded_channel().1,
        None,
        mpsc::unbounded_channel().1,
    )
    .0
}

fn player(engine: &mut Engine, pid: u16, name: &str) -> ScriptSubject {
    let io = create_io(IsaacPair::new(&[0; 4], &[0; 4]));
    let mut active = with_engine(engine, |_| {
        ActivePlayer::new(io.handle, pid, name.into(), false, true)
    });
    active.capture = Some(Vec::new());
    let uid = active.player.uid;
    engine.player_list.add(pid, active, i64::from(pid));
    ScriptSubject::Player(uid)
}

fn state(
    opcode: u16,
    operand: i32,
    subject: Option<ScriptSubject>,
    target: Option<ScriptSubject>,
    args: &[i32],
) -> ScriptState {
    let mut s = ScriptState::init(
        script(0, &[(opcode, operand), (RETURN, 0)]),
        subject,
        target,
        None,
    );
    for &arg in args {
        s.push_int(arg);
    }
    s
}

#[test]
fn interface_ops_encode_the_377_packets() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    let primary = player(&mut engine, 1, "model");
    let ScriptSubject::Player(uid) = primary else {
        unreachable!()
    };

    for (opcode, args, bytes) in [
        (
            2035,
            &[0x1234, 0x5678][..],
            &[253, 0x34, 0x12, 0x56, 0xf8][..],
        ),
        (
            2040,
            &[0x1234, 0x5678, 0x2345, 0x6789],
            &[186, 0x56, 0xf8, 0xb4, 0x12, 0x67, 0x09, 0x45, 0x23],
        ),
        (
            2050,
            &[0x1234, -2, 0x2345],
            &[18, 0xff, 0xfe, 0x12, 0xb4, 0x45, 0x23],
        ),
    ] {
        let mut s = state(opcode, 0, None, None, args);
        assert_eq!(
            engine.runescript_vm_execute(&mut s),
            ExecutionState::Aborted
        );
        let mut s = state(opcode, 0, Some(ScriptSubject::Player(uid)), None, args);
        assert_eq!(
            engine.runescript_vm_execute(&mut s),
            ExecutionState::Finished
        );
        let packets = engine
            .player_list
            .get_mut(1)
            .unwrap()
            .capture
            .as_mut()
            .unwrap();
        let written: Vec<_> = packets
            .iter()
            .filter(|packet| matches!(packet[0], 253 | 186 | 18))
            .map(Vec::as_slice)
            .collect();
        assert_eq!(written, [bytes]);
        packets.clear();
    }
    for (opcode, args) in [(2040, &[1, -1, 2, 3][..]), (2050, &[1, 2, -1][..])] {
        let mut s = state(opcode, 0, Some(ScriptSubject::Player(uid)), None, args);
        assert_eq!(
            engine.runescript_vm_execute(&mut s),
            ExecutionState::Aborted
        );
    }
    let packets = engine
        .player_list
        .get_mut(1)
        .unwrap()
        .capture
        .as_mut()
        .unwrap();
    // Ignore any script error message. No model packet may escape validation.
    assert!(!packets.iter().any(|packet| matches!(packet[0], 186 | 18)));
}

#[test]
fn npc_telejump_preserves_the_selected_npcs_path_until_the_next_tick() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    // The fixture has no free-to-play zone flags.
    engine.members = true;
    let old = CoordGrid::new(1239, 0, 1200);
    let dest = [CoordGrid::new(1240, 0, 1200), CoordGrid::new(1232, 1, 1208)];
    for coord in [old, dest[0], dest[1]] {
        rsmod::allocate_if_absent(coord.x(), coord.z(), coord.y());
    }
    let npcs = [0, 1].map(|_| {
        let npc = ActiveNpc::new(
            TypeId::new(0),
            0,
            old,
            1,
            VarSet::new([].into_iter()),
            &engine.cache,
        );
        engine.add_npc(npc).unwrap()
    });
    for (operand, coord) in dest.into_iter().enumerate() {
        let nid = npcs[operand].nid();
        let waypoint = CoordGrid::new(coord.x() + 1, coord.y(), coord.z());
        engine
            .get_npc_mut(nid)
            .unwrap()
            .npc
            .pathing
            .queue_waypoint(waypoint);
        let mut s = state(
            2542,
            operand as i32,
            Some(ScriptSubject::Npc(npcs[0])),
            Some(ScriptSubject::Npc(npcs[1])),
            &[coord.packed() as i32],
        );
        assert_eq!(
            engine.runescript_vm_execute(&mut s),
            ExecutionState::Finished
        );
        let npc = &engine.get_npc(nid).unwrap().npc;
        assert_eq!(npc.pathing.coord, coord);
        assert_eq!(npc.pathing.presence, coord);
        assert!(npc.pathing.tele && npc.pathing.jump);
        assert_eq!(npc.pathing.waypoints.get(0), Some(&waypoint));
        assert!(NpcSnapshot::new(npc, 0).should_remove(coord, coord.y(), 15));
        assert!(
            engine
                .zones
                .zone(coord.x(), coord.y(), coord.z())
                .unwrap()
                .npcs
                .contains(&nid)
        );
        assert!(
            !engine
                .zones
                .zone(old.x(), old.y(), old.z())
                .unwrap()
                .npcs
                .contains(&nid)
        );
        if operand == 0 {
            assert_eq!(
                engine.get_npc(npcs[1].nid()).unwrap().npc.pathing.coord,
                old
            );
        }

        assert!(matches!(engine.cycle(), CycleResult::Continue));
        let npc = &engine.get_npc(nid).unwrap().npc;
        assert_eq!(npc.pathing.coord, coord, "must not walk on the jump tick");
        assert!(npc.pathing.has_waypoints());
        assert_eq!(npc.pathing.waypoints.get(0), Some(&waypoint));

        assert!(matches!(engine.cycle(), CycleResult::Continue));
        assert_eq!(engine.get_npc(nid).unwrap().npc.pathing.coord, waypoint);
    }
    let mut s = state(
        2542,
        1,
        Some(ScriptSubject::Npc(npcs[0])),
        None,
        &[dest[0].packed() as i32],
    );
    assert_eq!(
        engine.runescript_vm_execute(&mut s),
        ExecutionState::Aborted
    );
}

#[test]
fn public_test_startup_spawns_only_when_enabled() {
    let _rsmod = rsmod_guard();
    let coord = CoordGrid::new(1264, 0, 1200);
    rsmod::allocate_if_absent(coord.x(), coord.z(), coord.y());
    for public_test in [false, true] {
        let proc = script(
            0,
            &[
                (PUSH_CONSTANT_INT, coord.packed() as i32),
                (PUSH_CONSTANT_INT, 0),
                (PUSH_CONSTANT_INT, 10),
                (NPC_ADD, 0),
                (RETURN, 0),
            ],
        );
        let mut engine = fixture_engine_with_scripts(
            public_test,
            ScriptProvider {
                names: [("[proc,world_startup_public_test]".into(), 0)]
                    .into_iter()
                    .collect(),
                scripts: Box::new([Some(proc)]),
                lookups: Default::default(),
            },
        );
        let expected = public_test.then_some(coord);
        assert_eq!(engine.get_npc(0).map(|npc| npc.npc.pathing.coord), expected);
        assert!(matches!(engine.cycle(), CycleResult::Continue));
        assert_eq!(engine.npc_list.count(), usize::from(public_test));
    }
}

#[test]
fn transmogrify_read_uses_the_selected_player_without_protected_access() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    let ScriptSubject::Player(primary) = player(&mut engine, 1, "primary") else {
        unreachable!()
    };
    let ScriptSubject::Player(secondary) = player(&mut engine, 2, "secondary") else {
        unreachable!()
    };
    for operand in 0..=1 {
        let make = |opcode, args: &[i32]| {
            state(
                opcode,
                operand,
                Some(ScriptSubject::Player(primary)),
                Some(ScriptSubject::Player(secondary)),
                args,
            )
        };
        for (change, remaining) in [(None, -1), (Some(0), 0), (Some(-1), -1)] {
            if let Some(form) = change {
                let mut s = make(2094, &[form]);
                s.pointers
                    .add(ScriptState::PROTECTED_ACTIVE_PLAYER[operand as usize]);
                assert_eq!(
                    engine.runescript_vm_execute(&mut s),
                    ExecutionState::Finished
                );
            }
            let mut s = make(2142, &[]);
            assert_eq!(
                engine.runescript_vm_execute(&mut s),
                ExecutionState::Finished
            );
            assert_eq!(s.pop_int(), remaining);
            assert_eq!(
                engine
                    .player_list
                    .get(2 - operand as u16)
                    .unwrap()
                    .player
                    .transmog,
                None
            );
        }
    }
    let mut s = state(2142, 1, Some(ScriptSubject::Player(primary)), None, &[]);
    assert_eq!(
        engine.runescript_vm_execute(&mut s),
        ExecutionState::Aborted
    );
}

#[test]
fn stat_enabled_needs_no_player_and_rejects_stats_outside_377() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    for stat in 0..=20 {
        let mut s = state(10010, 0, None, None, &[stat]);
        assert_eq!(
            engine.runescript_vm_execute(&mut s),
            ExecutionState::Finished
        );
        assert_eq!(s.pop_int(), 1);
    }
    // Construction (21) does not exist in 377's table, rather than being a
    // valid but disabled skill. The reference rejects it and other invalid IDs.
    for stat in [-1, 21, 256, i32::MAX] {
        let mut s = state(10010, 0, None, None, &[stat]);
        assert_eq!(
            engine.runescript_vm_execute(&mut s),
            ExecutionState::Aborted
        );
    }
}

#[test]
fn oc_op_reads_one_based_ground_options_not_inventory_options() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    for (option, expected) in [
        (1, "Take"),
        (5, "Inspect"),
        (2, ""),
        (-1, ""),
        (0, ""),
        (6, ""),
        (i32::MIN, ""),
    ] {
        let mut s = state(4208, 0, None, None, &[0, option]);
        assert_eq!(
            engine.runescript_vm_execute(&mut s),
            ExecutionState::Finished
        );
        assert_eq!(s.pop_string(), expected);
    }
    let mut s = state(4208, 0, None, None, &[-1, 1]);
    assert_eq!(
        engine.runescript_vm_execute(&mut s),
        ExecutionState::Aborted
    );
}

#[test]
fn longqueue_retains_delays_wider_than_a_short() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    let primary = player(&mut engine, 1, "queue");
    let mut s = state(2063, 0, Some(primary), None, &[0, 70_000, 7, 3]);
    assert_eq!(
        engine.runescript_vm_execute(&mut s),
        ExecutionState::Finished
    );
    let queue = &mut engine
        .player_list
        .get_mut(1)
        .unwrap()
        .player
        .state
        .queues
        .queue;
    let head = queue.head().unwrap();
    assert_eq!(queue.get(head).delay, 70_000);
}

#[test]
fn server_opcodes_read_their_own_flags() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    for (tutorial_skip, public_test) in [(false, false), (true, false), (false, true)] {
        engine.tutorial_skip = tutorial_skip;
        engine.public_test = public_test;
        for (opcode, expected) in [(1031, tutorial_skip), (1032, public_test)] {
            let mut s = state(opcode, 0, None, None, &[]);
            assert_eq!(
                engine.runescript_vm_execute(&mut s),
                ExecutionState::Finished
            );
            assert_eq!(s.pop_int(), i32::from(expected));
        }
    }
}

#[test]
fn transmit_all_varps_controls_login_reconnect_and_script_writes() {
    let _rsmod = rsmod_guard();
    let mut engine = fixture_engine();
    let ScriptSubject::Player(primary) = player(&mut engine, 1, "varps") else {
        unreachable!()
    };
    let varps = |engine: &mut Engine| {
        engine
            .player_list
            .get_mut(1)
            .unwrap()
            .capture
            .as_mut()
            .unwrap()
            .drain(..)
            .filter(|packet| packet[0] == 182)
            .collect::<Vec<_>>()
    };
    for transmit_all in [false, true] {
        engine.transmit_all_varps = transmit_all;
        let hidden_value = i32::from(transmit_all) + 1;
        for (id, value) in [(0, hidden_value), (1, 3)] {
            let mut s = state(
                POP_VARP,
                id,
                Some(ScriptSubject::Player(primary)),
                None,
                &[value],
            );
            s.pointers.add(ScriptState::PROTECTED_ACTIVE_PLAYER[0]);
            assert_eq!(
                engine.runescript_vm_execute(&mut s),
                ExecutionState::Finished
            );
        }
        let expected: &[[u8; 4]] = if transmit_all {
            &[[182, 0, 128, 126], [182, 0, 129, 125]]
        } else {
            &[[182, 0, 129, 125]]
        };
        assert_eq!(varps(&mut engine), expected);

        with_engine(&mut engine, |engine| {
            engine.player_list.get_mut(1).unwrap().on_login()
        });
        assert_eq!(varps(&mut engine), expected);
        with_engine(&mut engine, |engine| {
            engine.player_list.get_mut(1).unwrap().on_reconnect()
        })
        .unwrap();
        assert_eq!(varps(&mut engine), expected);
    }
}
