//! Optional loopback management API.
//!
//! `GET /shutdown` reports the current reboot countdown; `POST
//! /shutdown?seconds=N` schedules a graceful save-and-reboot.

use anyhow::Result;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Copy, Debug)]
pub struct ShutdownStatus {
    pub pending: bool,
    pub ticks_remaining: i32,
    pub online: usize,
}

impl Default for ShutdownStatus {
    fn default() -> Self {
        Self {
            pending: false,
            ticks_remaining: -1,
            online: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ShutdownCommand {
    Reboot { seconds: u32 },
}

#[derive(Clone)]
struct AppState {
    status: Arc<RwLock<ShutdownStatus>>,
    commands: UnboundedSender<ShutdownCommand>,
}

fn status_json(status: &ShutdownStatus) -> Value {
    json!({
        "pending": status.pending,
        "ticksRemaining": status.ticks_remaining,
        "online": status.online,
    })
}

async fn get_shutdown(State(state): State<AppState>) -> Json<Value> {
    let status = *state.status.read().unwrap();
    Json(status_json(&status))
}

async fn post_shutdown(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Value> {
    let seconds = params
        .get("seconds")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0)
        .min(86_400);
    let ticks = (seconds as i64 * 1000 / 600).clamp(0, i32::MAX as i64) as i32;
    let online = state.status.read().unwrap().online;
    *state.status.write().unwrap() = ShutdownStatus {
        pending: true,
        ticks_remaining: ticks,
        online,
    };
    let _ = state.commands.send(ShutdownCommand::Reboot { seconds });
    let status = *state.status.read().unwrap();
    Json(status_json(&status))
}

pub async fn serve(
    host: String,
    port: u16,
    status: Arc<RwLock<ShutdownStatus>>,
    commands: UnboundedSender<ShutdownCommand>,
) -> Result<()> {
    let state = AppState { status, commands };
    let app = Router::new()
        .route("/shutdown", get(get_shutdown).post(post_shutdown))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    tracing::info!("Management API bound on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_shutdown_has_no_countdown() {
        assert_eq!(
            status_json(&ShutdownStatus::default()),
            json!({"pending": false, "ticksRemaining": -1, "online": 0}),
        );
    }

    #[test]
    fn status_uses_the_management_field_names() {
        let json = status_json(&ShutdownStatus {
            pending: true,
            ticks_remaining: 12,
            online: 3,
        });
        assert_eq!(json["pending"], true);
        assert_eq!(json["ticksRemaining"], 12);
        assert_eq!(json["online"], 3);
    }
}
