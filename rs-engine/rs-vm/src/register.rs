use crate::Result;
use crate::session::HostKind;
use crate::state::ScriptState;

/// Initial opcode table size for the active revision.
#[cfg(before_530)]
const LAST: u16 = 11000;
#[cfg(since_530)]
const LAST: u16 = 50101;

/// A script opcode handler function pointer.
///
/// Each handler executes one opcode against the current [`ScriptState`] and
/// its host, a `K::Host`. Returns `Ok(())` on success or a
/// [`ScriptError`](crate::ScriptError) on failure.
pub type Handler<K> = fn(&mut ScriptState, &mut <K as HostKind>::Host<'_>) -> Result<()>;

/// Direct lookup table from script opcodes to their [`Handler`] functions.
///
/// Starts at the revision's production size. The table grows only when a
/// handler outside that range is registered, such as a harness test command.
///
/// # Call Stack
/// **Called by:** `Engine::new` via `register_ops` (rs-engine/src/script/mod.rs)
/// **Used by:** `vm::run` (rs-vm/src/vm.rs)
pub struct OpsRegistry<K: HostKind> {
    table: Vec<Option<Handler<K>>>,
    count: usize,
}

impl<K: HostKind> OpsRegistry<K> {
    /// Creates a new empty `OpsRegistry` with all opcode slots set to `None`.
    ///
    /// # Returns
    /// An `OpsRegistry` with zero registered handlers and a table of `LAST` empty slots.
    pub fn new() -> Self {
        Self {
            // Built on the heap: at rev 647 the table is ~400 KB, which a
            // `Box::new([None; LAST])` would first lay out on the stack.
            table: vec![None; LAST as usize],
            count: 0,
        }
    }

    /// Registers a handler function for the given opcode.
    ///
    /// If the opcode slot was previously empty, the internal count is incremented.
    /// If a handler was already registered for this opcode, it is silently replaced
    /// without changing the count.
    ///
    /// # Arguments
    /// * `opcode` - The opcode number to register.
    /// * `handler` - The function pointer to invoke when this opcode is executed.
    ///
    /// An opcode outside the current table extends it with empty slots.
    pub fn insert(&mut self, opcode: u16, handler: Handler<K>) {
        if opcode as usize >= self.table.len() {
            self.table.resize(opcode as usize + 1, None);
        }
        let slot = &mut self.table[opcode as usize];
        if slot.is_none() {
            self.count += 1;
        }
        *slot = Some(handler);
    }

    /// Merges all registered handlers from another `OpsRegistry` into this one.
    ///
    /// For each opcode that has a handler in `other`, the handler is copied into
    /// `self`. If `self` already had a handler for that opcode, it is replaced
    /// without double-counting. Opcodes not registered in `other` are left unchanged.
    ///
    /// # Arguments
    /// * `other` - The source registry to merge from. Consumed by this call.
    ///
    /// # Side Effects
    /// Updates the internal handler count to reflect newly added (not replaced) entries.
    pub fn extend(&mut self, other: OpsRegistry<K>) {
        for (i, slot) in other.table.into_iter().enumerate() {
            if let Some(handler) = slot {
                self.insert(i as u16, handler);
            }
        }
    }

    /// Installs the 377 wire namespace after all handler families have joined.
    /// A moved opcode can occupy another handler's old slot, so detach all
    /// displaced handlers before inserting any of them.
    #[cfg(rev = "377")]
    pub fn remap_377(&mut self) {
        let mut moved = Vec::new();
        for (old, slot) in self.table.iter_mut().enumerate() {
            let Some(handler) = *slot else {
                continue;
            };
            let old = old as u16;
            let wire = runec::opcodes::runtime_opcode_377(old);
            if wire == Some(old) {
                continue;
            }
            *slot = None;
            self.count -= 1;
            if let Some(wire) = wire {
                moved.push((wire, handler));
            }
        }
        for (wire, handler) in moved {
            assert!(!self.contains(wire), "duplicate 377 opcode {wire}");
            self.insert(wire, handler);
        }
    }

    /// Looks up the handler registered for the given opcode.
    ///
    /// # Arguments
    /// * `opcode` - The opcode to look up.
    ///
    /// # Returns
    /// `Some(handler)` if a handler is registered for this opcode, or `None` if the
    /// slot is empty or outside the table.
    ///
    /// The opcode comes from compiled script bytes, not from this crate, so it is
    /// bounds-checked: an opcode the table has no slot for (a `#testscript`
    /// command compiled against a smaller table, or a corrupt script) is an
    /// unknown opcode, never a read past the table.
    ///
    /// # Call Stack
    /// **Called by:** `vm::run` during opcode dispatch
    #[inline(always)]
    pub fn get(&self, opcode: u16) -> Option<Handler<K>> {
        self.table.get(opcode as usize).copied().flatten()
    }

    /// Whether a handler is registered for the given opcode.
    ///
    /// # Call Stack
    /// **Called by:** the rs-test guard that every compiled script's opcodes run.
    pub fn contains(&self, opcode: u16) -> bool {
        self.get(opcode).is_some()
    }

    /// Returns the number of opcodes that have registered handlers.
    ///
    /// # Returns
    /// The count of non-`None` slots in the handler table.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.count
    }

    /// Returns `true` if no handlers have been registered.
    ///
    /// # Returns
    /// `true` when the handler count is zero, `false` otherwise.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoHost;

    impl HostKind for NoHost {
        type Host<'a> = ();
    }

    type OpsRegistry = super::OpsRegistry<NoHost>;

    #[test]
    fn new_is_empty() {
        let ops = OpsRegistry::new();
        assert!(ops.is_empty());
        assert_eq!(ops.len(), 0);
    }

    #[test]
    fn insert_and_len() {
        let mut ops = OpsRegistry::new();
        ops.insert(0, |_s, _| Ok(()));
        assert_eq!(ops.len(), 1);
        assert!(!ops.is_empty());
    }

    #[test]
    fn insert_same_opcode_doesnt_double_count() {
        let mut ops = OpsRegistry::new();
        ops.insert(100, |_s, _| Ok(()));
        ops.insert(100, |_s, _| Ok(()));
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn insert_different_opcodes() {
        let mut ops = OpsRegistry::new();
        ops.insert(0, |_s, _| Ok(()));
        ops.insert(1, |_s, _| Ok(()));
        ops.insert(2, |_s, _| Ok(()));
        assert_eq!(ops.len(), 3);
    }

    #[test]
    fn get_existing_returns_some() {
        let mut ops = OpsRegistry::new();
        ops.insert(42, |_s, _| Ok(()));
        assert!(ops.get(42).is_some());
    }

    #[test]
    fn get_missing_returns_none() {
        let ops = OpsRegistry::new();
        assert!(ops.get(42).is_none());
    }

    #[cfg(rev = "377")]
    #[test]
    fn dispatches_377_commands_even_when_their_old_slots_overlap() {
        use crate::state::ExecutionState;
        use rs_pack::cache::script::{Script, ScriptInfo};
        use runec::opcodes::{COMMANDS_377, IF_OPENOVERLAY, IF_SETANIM, RETURN};
        use std::sync::Arc;

        let wire = |name| COMMANDS_377.iter().find(|row| row.0 == name).unwrap().1;
        let mut ops = OpsRegistry::new();
        ops.insert(IF_OPENOVERLAY, |state, _| {
            state.push_int(123);
            Ok(())
        });
        ops.insert(IF_SETANIM, |state, _| {
            state.push_int(456);
            Ok(())
        });
        ops.insert(RETURN, |state, _| {
            state.execution = ExecutionState::Finished;
            Ok(())
        });
        ops.remap_377();

        let script = Arc::new(Script {
            id: 0,
            int_arg_count: 0,
            string_arg_count: 0,
            int_local_count: 0,
            string_local_count: 0,
            opcodes: Box::new([wire("if_openoverlay"), wire("if_setanim"), RETURN]),
            int_operands: Box::new([0; 3]),
            strings: Box::new([]),
            switch_tables: Box::new([]),
            info: ScriptInfo {
                name: "opcode_dispatch".into(),
                path: "".into(),
                lookup: -1,
                params: Box::new([]),
                pcs: Box::new([]),
                lines: Box::new([]),
            },
        });
        let mut state = ScriptState::init(script, None, None, None);
        crate::vm::run(&mut state, &ops, &mut ()).unwrap();
        assert_eq!(state.pop_int(), 456);
        assert_eq!(state.pop_int(), 123);
    }

    #[test]
    fn get_past_the_table_returns_none() {
        let ops = OpsRegistry::new();
        assert!(ops.get(LAST).is_none());
        assert!(ops.get(u16::MAX).is_none());
    }

    #[test]
    fn extend_merges() {
        let mut a = OpsRegistry::new();
        a.insert(0, |_s, _| Ok(()));
        a.insert(1, |_s, _| Ok(()));

        let mut b = OpsRegistry::new();
        b.insert(2, |_s, _| Ok(()));
        b.insert(3, |_s, _| Ok(()));

        a.extend(b);
        assert_eq!(a.len(), 4);
        assert!(a.get(0).is_some());
        assert!(a.get(1).is_some());
        assert!(a.get(2).is_some());
        assert!(a.get(3).is_some());
    }

    #[test]
    fn extend_accepts_high_harness_opcodes_without_replacing_game_handlers() {
        let mut game = OpsRegistry::new();
        game.insert(1, |_s, _| Ok(()));
        let mut harness = OpsRegistry::new();
        let opcode = runec::opcodes::SETUP_PLAYER;
        harness.insert(opcode, |_s, _| Ok(()));
        game.extend(harness);
        assert!(game.get(1).is_some());
        assert!(game.get(opcode).is_some());
        assert!(game.get(opcode - 1).is_none());
    }

    #[test]
    fn extend_overlapping_counts_correctly() {
        let mut a = OpsRegistry::new();
        a.insert(0, |_s, _| Ok(()));

        let mut b = OpsRegistry::new();
        b.insert(0, |_s, _| Ok(())); // same opcode
        b.insert(1, |_s, _| Ok(()));

        a.extend(b);
        assert_eq!(a.len(), 2); // 0 was already counted
    }

    #[test]
    fn extend_empty_into_existing() {
        let mut a = OpsRegistry::new();
        a.insert(0, |_s, _| Ok(()));
        let b = OpsRegistry::new();
        a.extend(b);
        assert_eq!(a.len(), 1);
    }

    #[test]
    fn extend_into_empty() {
        let mut a = OpsRegistry::new();
        let mut b = OpsRegistry::new();
        b.insert(0, |_s, _| Ok(()));
        a.extend(b);
        assert_eq!(a.len(), 1);
    }
}
