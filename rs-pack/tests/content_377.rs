#![cfg(rev = "377")]

use rs_io::{crc, jag::JagFile};
use rs_pack::archive::JAG_ARCHIVES;
use rs_pack::cache::loc::LocTypeRaw;
use rs_pack::cache::map::parse_npc_spawn_binary;
use rs_pack::cache::provider::TypeProvider;
use rs_pack::pack::pack_registry::PackRegistry;
use rs_pack::types::MultiVar;
use rs_ver::TypeId;
use std::path::Path;

#[test]
fn packs_sibling_content_for_a_377_client() {
    let content = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(rs_pack::CONTENT_DIR);
    if !content.is_dir() {
        return;
    }

    let pack = content.join("pack");
    let (store, scripts) = rs_pack::pack_all(&content, &pack, None, false, true).unwrap();
    let script_count = scripts.count();
    assert!(script_count > 1000, "compiled only {script_count} scripts");
    assert_eq!(store.crctable_bytes.len(), 40);
    let mut wire = store
        .crctable_bytes
        .chunks_exact(4)
        .map(|bytes| i32::from_be_bytes(bytes.try_into().unwrap()));
    assert_eq!(wire.next(), Some(0));
    let mut footer = 1234i32 << 1;
    for archive in JAG_ARCHIVES {
        let name = archive.name();
        let payload = &store.jags[name];
        let crc = crc::getcrc(payload, 0, payload.len());
        assert_eq!(wire.next(), Some(crc), "{name}");
        footer = (footer << 1).wrapping_add(crc);
    }
    assert_eq!(wire.next(), Some(footer));

    let registry = PackRegistry::load(&pack).unwrap();
    let prime = scripts
        .get_by_name("[proc,waterbirth_prime_attack]")
        .unwrap();
    let splash = registry.synth.get_by_debugname("dagganoth_splash").unwrap();
    let sound_synth_377 = 2111;
    // The sound is passed through a symbolic constant, not as a string. The
    // 377 player command follows its three arguments (sound, loops, delay).
    assert!(prime.opcodes.windows(4).enumerate().any(|(pc, opcodes)| {
        opcodes == [0, 0, 33, sound_synth_377] && prime.int_operands[pc] == i32::from(splash)
    }));

    let version = JagFile::from(store.jags["versionlist"].to_vec());
    let model_index = version.read("model_index").unwrap();
    // Both objects declare a later inventory model; the earlier model must
    // still be classified by the on-demand loader.
    for (name, bit) in [("obj_grinder", 0x20), ("obj_fd_icediamond", 0x40)] {
        let id = registry.model.get_by_debugname(name).unwrap();
        assert_ne!(model_index.data[id as usize] & bit, 0, "{name}");
    }

    let config = JagFile::from(store.jags["config"].to_vec());
    let loc_dat = config.read("loc.dat").unwrap();
    let loc_idx = config.read("loc.idx").unwrap();
    let locs = TypeProvider::<LocTypeRaw>::from_indexed_bytes::<LocTypeRaw>(
        &loc_dat.data,
        &loc_idx.data,
        (),
    )
    .unwrap();
    let cases = [
        (
            "millbase",
            MultiVar::Varp(TypeId::new(
                registry.varp.get_by_debugname("millcheck_multi").unwrap(),
            )),
        ),
        (
            "barrows_ladder_a",
            MultiVar::VarpBit(TypeId::new(
                registry
                    .varpbit
                    .get_by_debugname("barrows_chamber_a")
                    .unwrap(),
            )),
        ),
    ];
    for (name, expected) in cases {
        let id = TypeId::new(registry.loc.get_by_debugname(name).unwrap());
        let loc = locs.get_by_id(id).unwrap();
        assert_eq!(
            MultiVar::new(loc.transform_varpbit, loc.transform_varp),
            Some(expected)
        );
        assert_eq!(store.locs.get_by_id(id).unwrap().multivar, Some(expected));
    }

    let spider = registry.npc.get_by_debugname("giantspider1").unwrap();
    let spawns = parse_npc_spawn_binary(&store.spawns[&('n', 50, 50)]);
    assert!(
        spawns
            .iter()
            .any(|spawn| { (spawn.level, spawn.x, spawn.z, spawn.npc_id) == (0, 0, 38, spider) })
    );
}
