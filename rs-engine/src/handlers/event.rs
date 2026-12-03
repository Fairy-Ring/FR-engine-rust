#[cfg(any(rev = "225", since_254))]
use crate::active_player::ActivePlayer;
#[cfg(any(rev = "225", since_254))]
use crate::handlers::ClientGameHandler;
#[cfg(since_254)]
use rs_protocol::network::game::client::event_applet_focus::EventAppletFocus;
#[cfg(any(rev = "225", since_254))]
use rs_protocol::network::game::client::event_camera_position::EventCameraPosition;
#[cfg(since_254)]
use rs_protocol::network::game::client::event_mouse_click::EventMouseClick;
#[cfg(since_254)]
use rs_protocol::network::game::client::event_mouse_move::EventMouseMove;
#[cfg(any(rev = "225", since_254))]
use rs_vm::ScriptError;

/// Client input reports are accepted; the replay/anti-cheat recorder that
/// used to consume them has been removed.
#[cfg(since_254)]
impl ClientGameHandler for EventMouseClick {
    fn handle(self, _active: &mut ActivePlayer) -> Result<(), ScriptError> {
        Ok(())
    }
}

#[cfg(since_254)]
impl ClientGameHandler for EventMouseMove {
    fn handle(self, _active: &mut ActivePlayer) -> Result<(), ScriptError> {
        Ok(())
    }
}

#[cfg(since_254)]
impl ClientGameHandler for EventAppletFocus {
    fn handle(self, _active: &mut ActivePlayer) -> Result<(), ScriptError> {
        Ok(())
    }
}

#[cfg(any(rev = "225", since_254))]
impl ClientGameHandler for EventCameraPosition {
    fn handle(self, _active: &mut ActivePlayer) -> Result<(), ScriptError> {
        Ok(())
    }
}
