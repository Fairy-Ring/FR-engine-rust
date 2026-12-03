use crate::cache::idk::IdkTypeRaw;
use crate::cache::r#if::IfTypeRaw;
use crate::cache::loc::LocTypeRaw;
use crate::cache::map::parse_npc_spawn_binary;
use crate::cache::npc::NpcTypeRaw;
use crate::cache::obj::ObjTypeRaw;
use crate::cache::provider::CacheType;
use crate::cache::spotanim::SpotAnimTypeRaw;
use crate::pack::pack_registry::PackedFile;
use crate::pack::packed_data::PackedData;
use crate::types::{IfComponentType, MapSquares};
use anyhow::Result;
use rs_io::Packet;
use rs_ver::TypeId;
use std::collections::{HashMap, HashSet};

fn entries<T>(
    file: &PackedFile,
    mut read: impl FnMut(TypeId, &mut Packet) -> T,
) -> Result<impl Iterator<Item = T>> {
    let table = file.client.as_ref().expect("transmitted model config");
    let mut packet = Packet::from(Vec::new());
    Ok(
        PackedData::entries(&table.dat, &table.idx)?.map(move |(id, data)| {
            packet.data.clear();
            packet.data.extend_from_slice(data);
            packet.pos = 0;
            read(TypeId::new(id as u16), &mut packet)
        }),
    )
}

fn configs<T: CacheType>(
    file: &PackedFile,
    init: impl Fn(TypeId) -> T,
) -> Result<impl Iterator<Item = T>> {
    entries(file, move |id, packet| {
        let mut raw = init(id);
        raw.decode(packet);
        raw
    })
}

pub(crate) fn build(
    model_count: usize,
    assets: &mut HashMap<String, PackedFile>,
    spawns: &MapSquares,
) -> Result<Vec<u8>> {
    let mut flags = vec![0; model_count];
    let mut mark = |id: TypeId, bits| {
        if !id.is_null() {
            flags[id.index()] |= bits;
        }
    };

    for idk in configs(&assets["idk"], IdkTypeRaw::new)? {
        for model in idk.models.into_iter().chain(idk.heads).flatten() {
            mark(model, 0x80);
        }
    }
    for loc in configs(&assets["loc"], LocTypeRaw::new)? {
        for model in loc.models.into_iter().chain(loc.hd_models).flatten() {
            mark(model.model, 0x4);
        }
    }
    let placed = spawns
        .iter()
        .filter(|((kind, _, _), _)| *kind == 'n')
        .flat_map(|(_, bytes)| parse_npc_spawn_binary(bytes))
        .map(|spawn| TypeId::new(spawn.npc_id))
        .collect::<HashSet<_>>();
    for npc in configs(&assets["npc"], NpcTypeRaw::new)? {
        let bits = if placed.contains(&npc.id) { 0x6 } else { 0x2 };
        for model in npc.models.into_iter().chain(npc.heads).flatten() {
            mark(model, bits);
        }
    }
    // A single item can transmit several model opcodes for the same field.
    // The client uses the last one, but the version list classifies all of them.
    let mut obj_models = Vec::new();
    entries(&assets["obj"], |id, packet| {
        let mut obj = ObjTypeRaw::new(id);
        while packet.get_space() > 0 {
            let code = packet.g1();
            let group = match code {
                0 => break,
                1 => 0x20,
                23..=26 | 78 | 79 => 0x08,
                90..=93 => 0x80,
                _ => 0,
            };
            if group != 0 {
                let model = TypeId::new(packet.g2());
                packet.pos -= 2;
                obj_models.push((model, group));
            }
            obj.decode_opcode(packet, code);
        }
        for (model, group) in obj_models.drain(..) {
            mark(
                model,
                if obj.members && group != 0x80 {
                    group << 1
                } else {
                    group
                },
            );
        }
    })?
    .for_each(|()| {});
    for spot in configs(&assets["spotanim"], |id| {
        let mut spot = SpotAnimTypeRaw::new(id);
        spot.model = TypeId::NULL;
        spot
    })? {
        mark(spot.model, 0x2);
    }

    let interface = &mut assets
        .get_mut("interface")
        .unwrap()
        .client
        .as_mut()
        .unwrap()
        .dat;
    let mut buf = Packet::from(std::mem::take(interface));
    buf.g2(); // table capacity; root markers delimit the records
    let mut root = -1;
    while buf.get_space() > 0 {
        let mut id = buf.g2();
        if id == u16::MAX {
            root = i32::from(buf.g2());
            id = buf.g2();
        }
        let com = IfTypeRaw::decode(&mut buf, id, root, false);
        if com.com_type == IfComponentType::Model {
            mark(com.model, 0x2);
            mark(com.active_model, 0x2);
        }
    }
    *interface = buf.data;
    Ok(flags)
}
