//! HTTP handlers for Phantom's endpoints: model-quota failover and
//! checkpoints / rewind. All are thin wrappers around the `_core` functions in
//! `commands::phantom_successor` / `phantom_handoff` / `phantom_checkpoints` —
//! see those modules for the actual logic.

use std::sync::Arc;

use axum::{extract::Extension, Json};
use serde::Deserialize;

use crate::app_error::AppCommandError;
use crate::app_state::AppState;
use crate::chat_channel::relay_return::{self, RelayChat, VerdictOutcome};
use crate::commands::phantom_checkpoints::{
    phantom_checkpoint_preview_core, phantom_checkpoint_restore_core,
};
use crate::commands::phantom_handoff::phantom_handoff_core;
use crate::commands::phantom_successor::phantom_successor_core;
use crate::models::agent::AgentType;
use crate::models::phantom::{PhantomHandoffResponse, PhantomSuccessorResponse};
use crate::phantom::checkpoints::{CheckpointPreview, RestoreResult};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhantomSuccessorParams {
    pub agent_type: AgentType,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<i32>,
}

/// `POST /api/phantom_successor` — body `{"agentType":"claude_code",
/// "model":"claude-sonnet-5"|null,"conversationId":66|null}`. Answers "what
/// should Phantom hand this conversation off to?" from real measured data;
/// see `commands::phantom_successor` for the selection rules.
pub async fn phantom_successor(
    Extension(state): Extension<Arc<AppState>>,
    Json(params): Json<PhantomSuccessorParams>,
) -> Result<Json<PhantomSuccessorResponse>, AppCommandError> {
    let resp = phantom_successor_core(
        &state.db.conn,
        params.agent_type,
        params.model.as_deref(),
        params.conversation_id,
    )
    .await?;
    Ok(Json(resp))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhantomRelayReturnParams {
    pub conversation_id: i32,
    #[serde(default)]
    pub relay_ids: Vec<i32>,
    pub verdict: String,
}

/// `POST /api/phantom_relay_return` — body `{"conversationId":440,
/// "relayIds":[441,442],"verdict":"…"}`. NEXUS's judge hands over what it
/// found: it becomes a turn in the original conversation, goes out on the chat
/// and the chat stays there. See `chat_channel::relay_return`.
pub async fn phantom_relay_return(
    Extension(state): Extension<Arc<AppState>>,
    Json(params): Json<PhantomRelayReturnParams>,
) -> Result<Json<VerdictOutcome>, AppCommandError> {
    let bridge = state.chat_channel_manager.session_bridge();
    let chat = RelayChat {
        db: &state.db.conn,
        conn_mgr: &state.connection_manager,
        emitter: &state.emitter,
        bridge: &bridge,
        data_dir: &state.data_dir,
    };
    let outcome = relay_return::deliver_verdict(
        &chat,
        &state.chat_channel_manager,
        &relay_return::read_all_links(),
        params.conversation_id,
        &params.relay_ids,
        &params.verdict,
    )
    .await?;
    Ok(Json(outcome))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhantomHandoffParams {
    pub conversation_id: i32,
    pub target_agent_type: AgentType,
    #[serde(default)]
    pub target_model: Option<String>,
}

/// `POST /api/phantom_handoff` — body `{"conversationId":66,
/// "targetAgentType":"open_code","targetModel":"opencode/…"|null}`. Creates a
/// new conversation for the target agent in the source conversation's folder
/// and sends it one prompt carrying the full handoff context. See
/// `commands::phantom_handoff` for what that prompt contains.
pub async fn phantom_handoff(
    Extension(state): Extension<Arc<AppState>>,
    Json(params): Json<PhantomHandoffParams>,
) -> Result<Json<PhantomHandoffResponse>, AppCommandError> {
    let resp = phantom_handoff_core(
        &state.db,
        &state.connection_manager,
        &state.emitter,
        &state.data_dir,
        params.conversation_id,
        params.target_agent_type,
        params.target_model,
    )
    .await?;
    Ok(Json(resp))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhantomCheckpointPreviewParams {
    pub conversation_id: i32,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub turn_timestamp: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub turn_text: Option<String>,
}

/// `POST /api/phantom_checkpoint_preview` — body `{"conversationId":66,
/// "messageId":"…"|null,"turnTimestamp":"2026-…Z"|null,"turnText":"…"|null}`.
/// What "Rebobinar aquí" on that user message would restore; see
/// `crate::phantom::checkpoints`.
pub async fn phantom_checkpoint_preview(
    Extension(state): Extension<Arc<AppState>>,
    Json(params): Json<PhantomCheckpointPreviewParams>,
) -> Result<Json<CheckpointPreview>, AppCommandError> {
    let resp = phantom_checkpoint_preview_core(
        &state.db,
        &state.connection_manager,
        params.conversation_id,
        params.message_id,
        params.turn_timestamp,
        params.turn_text,
    )
    .await?;
    Ok(Json(resp))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhantomCheckpointRestoreParams {
    pub conversation_id: i32,
    pub checkpoint_id: i32,
}

/// `POST /api/phantom_checkpoint_restore` — body `{"conversationId":66,
/// "checkpointId":12}`. Restores the working tree (after a safety checkpoint
/// whose id comes back, for undo). 409 while a turn is running.
pub async fn phantom_checkpoint_restore(
    Extension(state): Extension<Arc<AppState>>,
    Json(params): Json<PhantomCheckpointRestoreParams>,
) -> Result<Json<RestoreResult>, AppCommandError> {
    let resp = phantom_checkpoint_restore_core(
        &state.db,
        &state.connection_manager,
        params.conversation_id,
        params.checkpoint_id,
    )
    .await?;
    Ok(Json(resp))
}
