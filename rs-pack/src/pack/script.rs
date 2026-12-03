#[cfg(since_647)]
use crate::pack::incremental::lobby_files_under;
use crate::pack::incremental::{
    Cached, LOBBY_COMMANDS, Registry, Stage, bundle, dir_key, game_files_under, unbundle,
};
#[cfg(rev = "377")]
use crate::pack::pack::FileCache;
use crate::pack::pack_dir::PrivatePack;
#[cfg(rev = "377")]
use crate::pack::pack_registry::{GENERATED_377, PackRegistry};
use anyhow::Result;
use runec::ScriptIds;
use std::collections::HashMap;
#[cfg(rev = "377")]
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use tracing::debug;

type IdMaps = LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<ScriptIds>>>>>;

static IDS: IdMaps = LazyLock::new(Mutex::default);
#[cfg(since_647)]
static LOBBY_IDS: IdMaps = LazyLock::new(Mutex::default);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct ScriptRegistry(Mutex<ScriptIds>);

impl Registry for ScriptRegistry {
    fn recording(&self) -> Self {
        Self(Mutex::new(lock(&self.0).clone()))
    }

    fn recorded(&self) -> Vec<u8> {
        serde_json::to_vec(&*lock(&self.0)).unwrap()
    }

    fn unchanged(&self, recorded: &[u8]) -> bool {
        let Ok(recorded) = serde_json::from_slice::<ScriptIds>(recorded) else {
            return false;
        };
        let ids = lock(&self.0);
        let occupied: HashMap<_, _> = ids.iter().map(|(name, id)| (*id, name)).collect();
        recorded.iter().all(|(name, id)| {
            ids.get(name).is_none_or(|current| current == id)
                && occupied.get(id).is_none_or(|current| *current == name)
        })
    }
}

struct CompiledScripts {
    dat: Vec<u8>,
    idx: Vec<u8>,
    ids: ScriptIds,
}

impl Cached for CompiledScripts {
    fn encode(&self) -> Vec<u8> {
        bundle(&[
            &self.dat,
            &self.idx,
            &serde_json::to_vec(&self.ids).unwrap(),
        ])
    }

    fn decode(bytes: Vec<u8>) -> Option<Self> {
        let [dat, idx, ids] = <[Vec<u8>; 3]>::try_from(unbundle(&bytes)?).ok()?;
        Some(Self {
            dat,
            idx,
            ids: serde_json::from_slice(&ids).ok()?,
        })
    }
}

type Compiler = fn(&Path, &Path, &mut ScriptIds) -> Result<(Vec<u8>, Vec<u8>)>;

pub(crate) fn compile(source: &Path, pack: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    compile_with(
        source,
        pack,
        &IDS,
        "scripts",
        &[LOBBY_COMMANDS],
        game_files_under,
        |scripts, pack, ids| {
            let compiled = runec::compile_memory_with_ids(scripts, Some(pack), ids)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let _ = runec::lint(scripts, Some(pack));
            Ok(compiled)
        },
    )
}

#[cfg(since_647)]
pub(crate) fn compile_lobby(source: &Path, pack: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    compile_with(
        source,
        pack,
        &LOBBY_IDS,
        "lobby scripts",
        &[],
        lobby_files_under,
        |scripts, pack, ids| {
            let compiled = runec::compile_lobby_memory_with_ids(scripts, Some(pack), ids)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let _ = runec::lint_lobby(scripts, Some(pack));
            Ok(compiled)
        },
    )
}

fn compile_with(
    source: &Path,
    pack: &Path,
    id_maps: &IdMaps,
    name: &str,
    skip: &[&str],
    inputs: fn(&[PathBuf]) -> Vec<PathBuf>,
    compiler: Compiler,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let project = fs::canonicalize(source)?;
    let ids = lock(id_maps).entry(project).or_default().clone();
    let mut ids = lock(&ids);
    let registry = ScriptRegistry(Mutex::new(ids.clone()));
    let scripts = source.join("scripts");
    let private = compiler_pack(&scripts, pack)?;
    let stage = Stage::new(
        name,
        vec![("pack".to_owned(), dir_key(private.path(), skip))],
    );
    let start = Instant::now();
    let compiled = stage.unit_with(
        &registry,
        0,
        &inputs(&runec::sources::roots(&scripts)),
        |registry| {
            let mut ids = lock(&registry.0);
            let (dat, idx) = compiler(&scripts, private.path(), &mut ids)?;
            Ok(CompiledScripts {
                dat,
                idx,
                ids: ids.clone(),
            })
        },
    )?;
    ids.extend(compiled.ids);
    stage.finish(Vec::new());
    debug!("Compiled {name} in {:.2}s", start.elapsed().as_secs_f64());
    Ok((compiled.dat, compiled.idx))
}

#[cfg(rev = "377")]
fn compiler_pack(scripts: &Path, pack: &Path) -> Result<PrivatePack> {
    let private = PrivatePack::copy_selected(pack, |name| {
        !matches!(name.file_stem().and_then(|stem| stem.to_str()), Some(kind) if
            kind == "command" || kind == "varpbit" || GENERATED_377.contains(&kind))
    })?;
    stage_377_symbols(scripts, pack, private.path())?;
    Ok(private)
}

#[cfg(not(rev = "377"))]
fn compiler_pack(_: &Path, pack: &Path) -> Result<PrivatePack> {
    PrivatePack::copy(pack)
}

pub(crate) fn compile_tests(scripts: &Path, pack: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let private = compiler_pack(scripts, pack)?;
    runec::compile_memory_with_tests(scripts, Some(private.path()), false, true)
        .map_err(|err| anyhow::anyhow!("{err}"))
}

#[cfg(rev = "377")]
fn stage_377_symbols(scripts: &Path, source_pack: &Path, private_pack: &Path) -> Result<()> {
    use anyhow::Context;
    use runec::opcodes::{COMMANDS_377_HEADER, opcode_377};

    let config_files = FileCache::new(scripts);
    let registry = PackRegistry::load_for_configs(source_pack, &config_files)?;
    for (kind, file) in registry
        .generated()
        .chain(std::iter::once(("varpbit", &registry.varpbit)))
    {
        let mut packed = String::new();
        for id in 0..file.max {
            if let Some(name) = file.get_by_id(id) {
                writeln!(packed, "{id}={name}").unwrap();
            }
        }
        fs::write(private_pack.join(format!("{kind}.pack")), packed)?;
    }

    let mut commands = format!("{COMMANDS_377_HEADER}\n");
    if let Some(engine_path) = runec::sources::engine_file(scripts, runec::sources::Scope::Rune)? {
        let engine = fs::read_to_string(&engine_path)
            .with_context(|| format!("reading {}", engine_path.display()))?;
        for (index, line) in engine.lines().enumerate() {
            let Some((name, _)) = line
                .trim()
                .strip_prefix("[command,")
                .and_then(|line| line.split_once(']'))
            else {
                continue;
            };
            let name = name.trim();
            let opcode = opcode_377(name).with_context(|| {
                format!(
                    "{}:{}: no 377 opcode for {name}",
                    engine_path.display(),
                    index + 1
                )
            })?;
            writeln!(commands, "{opcode}={name}").unwrap();
        }
    }
    fs::write(private_pack.join("command.pack"), commands)?;
    Ok(())
}
