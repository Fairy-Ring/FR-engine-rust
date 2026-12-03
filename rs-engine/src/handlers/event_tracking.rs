#[cfg(before_274)]
use crate::active_player::ActivePlayer;
#[cfg(before_274)]
use crate::handlers::ClientGameHandler;
#[cfg(before_274)]
use rs_protocol::network::game::client::event_tracking::EventTracking;
#[cfg(before_274)]
use rs_vm::ScriptError;

/// The pre-274 input report is accepted and ignored: the anti-cheat recorder
/// that consumed it has been removed.
#[cfg(before_274)]
impl ClientGameHandler for EventTracking {
    fn handle(self, _active: &mut ActivePlayer) -> Result<(), ScriptError> {
        Ok(())
    }
}
