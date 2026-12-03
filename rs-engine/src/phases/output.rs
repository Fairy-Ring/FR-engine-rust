use crate::active_player::EnginePlayer;
use crate::core::Engine;
use crate::phases::shared::panic_message;
use std::panic::{AssertUnwindSafe, catch_unwind};
use tracing::error;

impl Engine {
    /// Encodes and flushes every player's output for this tick. Players that
    /// panic are emergency-removed, and their slots are restored first.
    pub(crate) fn outputs(&mut self) {
        let pids = self.player_list.take_pids();
        let mut start = 0;
        loop {
            let result = catch_unwind(AssertUnwindSafe(|| {
                for &pid in &pids[start..] {
                    self.process_output(pid);
                    start += 1;
                }
            }));
            match result {
                Ok(()) => break,
                Err(panic) => {
                    let pid = pids[start];
                    let msg = panic_message(&panic);
                    error!("panic during output processing for pid {pid}: {msg}");
                    self.emergency_remove_player(pid);
                    start += 1;
                }
            }
        }
        self.player_list.put_pids(pids);
    }

    /// Encodes player `pid`'s output in their slot.
    #[inline(always)]
    fn process_output(&mut self, pid: u16) {
        let Some((active, others)) = self.player_list.split(pid) else {
            return;
        };
        let dx = (active.player.pathing.last_coord.x() as i32
            - active.player.pathing.coord.x() as i32)
            .abs();
        let dz = (active.player.pathing.last_coord.z() as i32
            - active.player.pathing.coord.z() as i32)
            .abs();
        let rebuild = active.player.pathing.last_coord.y() != active.player.pathing.coord.y();

        let player_info = self.player_info.encode(
            &mut self.player_renderer,
            &self.player_snapshots,
            &self.zones,
            active,
            dx,
            dz,
            rebuild,
        );

        let npc_info = self.npc_info.encode(
            &mut self.npc_renderer,
            &mut self.npc_list.npcs,
            &self.npc_snapshots[..],
            &self.zones,
            active,
            dx,
            dz,
            rebuild,
        );

        active.update_map();
        active.player_info_parts(player_info.into());
        active.npc_info_parts(npc_info.into());
        #[cfg(since_647)]
        active.update_chats(&self.player_renderer);
        active.update_zones(&self.zones, &self.zones_tracking, self.clock);
        active.update_invs(&mut self.invs);
        active.update_other_invs(others);
        active.update_stats();
        active.player.update_afk_zones();
        active.encode();
    }
}
