//! NEXUS: la vuelta del relevo.
//!
//! Cuando el agente del chat general se queda sin cuota, `nexus_chat` pasa el trabajo a otro
//! agente en una conversación nueva y lo anota en `~/.local/share/nexus/ausencia.jsonl`. Aquí
//! está el camino de regreso:
//!
//! - saber de qué conversación original salió cada relevo ([`origin_of`]);
//! - volver a la original cuando su agente puede trabajar otra vez
//!   ([`return_if_agent_is_back`]), o cuando el relevo no puede seguir ([`retreat_to_origin`]);
//! - meter en la original, como un turno, el veredicto del juez de NEXUS
//!   ([`deliver_verdict`]);
//! - no dejar que una sesión que el usuario ya soltó le mueva el chat ([`is_current_route`]).
//!
//! Vive en un archivo propio para que las fusiones de upstream solo conserven unas llamadas.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use sea_orm::DatabaseConnection;
use tokio::sync::Mutex;

use super::i18n::Lang;
use super::manager::ChatChannelManager;
use super::session_bridge::SessionBridge;
use super::session_commands::{self, ConversationTurn, FollowupRequest};
use super::types::{ChannelMessageTarget, RichMessage};
use crate::acp::manager::ConnectionManager;
use crate::app_error::AppCommandError;
use crate::commands::phantom_successor::ClaudeMeter;
use crate::db::service::{
    app_metadata_service, chat_channel_service, conversation_service, sender_context_service,
};
use crate::models::message::{ContentBlock, MessageTurn, TurnRole};
use crate::models::AgentType;
use crate::web::event_bridge::EventEmitter;

/// Cuánto del trabajo de un relevo se le pasa a la original (lo último dicho).
const WORK_MAX_CHARS: usize = 3000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayLink {
    pub from: i32,
    pub to: Option<i32>,
    pub channel_id: Option<i32>,
    pub sender_id: Option<String>,
}

/// Las líneas de `ausencia.jsonl`; las que no se entienden se saltan.
pub fn parse_links(text: &str) -> Vec<RelayLink> {
    text.lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            let int = |key: &str| v.get(key)?.as_i64().and_then(|n| i32::try_from(n).ok());
            Some(RelayLink {
                from: int("conversacion")?,
                to: int("nueva"),
                channel_id: int("canal"),
                sender_id: v
                    .get("remitente")
                    .and_then(|s| s.as_str())
                    .map(str::to_string),
            })
        })
        .collect()
}

fn read_file(name: &str) -> Vec<RelayLink> {
    std::fs::read_to_string(super::nexus_chat::nexus_data().join(name))
        .map(|text| parse_links(&text))
        .unwrap_or_default()
}

/// Los relevos que el juez aún no ha revisado.
pub fn read_links() -> Vec<RelayLink> {
    read_file("ausencia.jsonl")
}

/// Todos los relevos anotados: los revisados y los pendientes. El juez borra los
/// pendientes antes de entregar su veredicto.
pub fn read_all_links() -> Vec<RelayLink> {
    let mut links = read_file("ausencia-revisada.jsonl");
    links.extend(read_links());
    links
}

/// La primera conversación de la cadena de la que sale `conversation_id`
/// (440 → 441 → 442: todas son de la 440).
pub fn origin_of(links: &[RelayLink], conversation_id: i32) -> i32 {
    let parent: HashMap<i32, i32> = links
        .iter()
        .filter_map(|l| l.to.map(|to| (to, l.from)))
        .collect();
    let mut root = conversation_id;
    let mut seen = HashSet::from([root]);
    while let Some(&up) = parent.get(&root) {
        if !seen.insert(up) {
            break;
        }
        root = up;
    }
    root
}

/// Las conversaciones de relevo que salieron de `origin`, en el orden anotado.
fn relays_of(links: &[RelayLink], origin: i32) -> Vec<i32> {
    links
        .iter()
        .filter_map(|l| l.to)
        .filter(|&to| to != origin && origin_of(links, to) == origin)
        .collect()
}

/// Lo que un relevo respondió y editó; `None` si solo recibió el traspaso.
pub fn relay_work(turns: &[MessageTurn]) -> Option<String> {
    let answers: Vec<&str> = turns
        .iter()
        .filter(|t| matches!(t.role, TurnRole::Assistant))
        .flat_map(|t| &t.blocks)
        .filter_map(|b| match b {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
        .collect();
    let said = answers.join("\n\n");
    let skip = said.chars().count().saturating_sub(WORK_MAX_CHARS);
    let mut work: String = said.chars().skip(skip).collect();
    let files = crate::commands::phantom_handoff::edited_files(turns);
    if !files.is_empty() {
        if !work.is_empty() {
            work.push_str("\n\n");
        }
        work.push_str("Archivos que modificó: ");
        work.push_str(&files.join(", "));
    }
    (!work.is_empty()).then_some(work)
}

/// El trabajo de cada una de `conversations` que sí haya hecho algo.
pub async fn work_of(db: &DatabaseConnection, conversations: &[i32]) -> Vec<(i32, String)> {
    let mut out = Vec::new();
    for &id in conversations {
        let Ok((detail, _)) =
            crate::commands::conversations::get_folder_conversation_core(db, id).await
        else {
            continue;
        };
        if let Some(work) = relay_work(&detail.turns) {
            out.push((id, work));
        }
    }
    out
}

/// El turno que recibe la conversación original. El mensaje de Julian va al
/// final, tal cual; sin nada que contar, es lo único que se envía.
pub fn return_prompt(
    origin: i32,
    work: &[(i32, String)],
    verdict: Option<&str>,
    user_text: Option<&str>,
) -> String {
    if work.is_empty() && verdict.is_none() {
        return user_text.unwrap_or_default().to_string();
    }
    let mut out = format!(
        "[Phantom] Mientras no podías trabajar, la conversación #{origin} la siguió un relevo. \
         Ten en cuenta lo que hizo y compruébalo antes de darlo por bueno."
    );
    for (id, done) in work {
        out.push_str(&format!("\n\nRelevo #{id}:\n{done}"));
    }
    if let Some(verdict) = verdict {
        out.push_str(&format!("\n\nVeredicto del juez de NEXUS:\n{verdict}"));
    }
    match user_text {
        Some(text) => out.push_str(&format!("\n\nMensaje de Julian:\n{text}")),
        None => out.push_str(
            "\n\nResponde en pocas líneas en qué quedó el trabajo. No cambies nada hasta que \
             Julian lo pida.",
        ),
    }
    out
}

/// Si `agent` puede trabajar ya: sin límite vivo y, si es Claude, con cuota.
pub async fn agent_is_back(
    db: &DatabaseConnection,
    agent: AgentType,
    model: Option<&str>,
    claude: ClaudeMeter,
) -> bool {
    use crate::acp::model_limits as ml;
    if agent == AgentType::ClaudeCode && claude.exhausted {
        return false;
    }
    let limits = ml::load_all(db).await;
    let wire = agent.as_wire();
    if ml::account_limit(&limits, &wire).is_some() {
        return false;
    }
    match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(model) => ml::limit_applying(&limits, &wire, model).is_none(),
        // Sin saber qué modelo usará, cualquier límite vivo del agente cuenta.
        None => ml::agent_entries(&limits, &wire).is_empty(),
    }
}

/// El medidor de Claude ahora mismo.
pub async fn claude_meter() -> ClaudeMeter {
    let usage = crate::commands::usage_meter::claude_usage_effective().await;
    ClaudeMeter::from_usage(usage.as_ref())
}

/// Si `connection_id` es la sesión por la que va el chat del remitente. Una
/// sesión que dejó (con `/resume` o por un relevo) no puede moverle el chat.
pub async fn is_current_route(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    connection_id: &str,
    conversation_id: i32,
) -> bool {
    let Ok(ctx) = sender_context_service::get_or_create(db, channel_id, sender_id).await else {
        return true;
    };
    match (ctx.current_connection_id, ctx.current_conversation_id) {
        (Some(current), _) => current == connection_id,
        (None, Some(current)) => current == conversation_id,
        (None, None) => true,
    }
}

fn pick_key(channel_id: i32, sender_id: &str) -> String {
    format!("phantom.relay_pick:{channel_id}:{sender_id}")
}

/// El usuario eligió esta conversación con `/resume`: si es un relevo, el chat
/// no lo saca de ahí aunque la original ya pueda seguir.
pub async fn note_explicit_pick(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    conversation_id: i32,
) {
    if let Err(e) = app_metadata_service::upsert_value(
        db,
        &pick_key(channel_id, sender_id),
        &conversation_id.to_string(),
    )
    .await
    {
        tracing::warn!("[relay] could not remember the picked conversation: {e}");
    }
}

async fn picked_by_hand(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    conversation_id: i32,
) -> bool {
    app_metadata_service::get_value(db, &pick_key(channel_id, sender_id))
        .await
        .ok()
        .flatten()
        .is_some_and(|v| v == conversation_id.to_string())
}

/// Lo que hace falta para meter un turno en una conversación y moverle el chat.
pub struct RelayChat<'a> {
    pub db: &'a DatabaseConnection,
    pub conn_mgr: &'a ConnectionManager,
    pub emitter: &'a EventEmitter,
    pub bridge: &'a Arc<Mutex<SessionBridge>>,
    pub data_dir: &'a Path,
}

async fn turn_in_flight(conn_mgr: &ConnectionManager, connection_id: &str) -> bool {
    match conn_mgr.get_state(connection_id).await {
        Some(state) => state.read().await.turn_in_flight,
        None => false,
    }
}

/// Saca del puente (y corta) las sesiones del remitente sobre `conversations`.
async fn retire_sessions(
    db: &DatabaseConnection,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    channel_id: i32,
    sender_id: &str,
    conversations: &[i32],
) {
    let gone: Vec<String> = {
        let mut guard = bridge.lock().await;
        let ids: Vec<String> = guard
            .all_sessions()
            .filter(|s| {
                s.channel_id == channel_id
                    && s.sender_id == sender_id
                    && !s.target.is_telegram_forum_topic()
                    && conversations.contains(&s.conversation_id)
            })
            .map(|s| s.connection_id.clone())
            .collect();
        for id in &ids {
            guard.remove(id);
        }
        ids
    };
    for id in gone {
        let _ = conn_mgr.cancel(db, &id).await;
    }
}

/// Lo que `handle_followup` pregunta antes de escribirle a un relevo: solo
/// mira el medidor de Claude si el chat está en uno.
pub async fn return_before_followup(req: &FollowupRequest<'_>) -> Option<RichMessage> {
    let links = read_links();
    let current = sender_context_service::get_or_create(req.db, req.channel_id, req.sender_id)
        .await
        .ok()?
        .current_conversation_id?;
    if origin_of(&links, current) == current {
        return None;
    }
    return_if_agent_is_back(req, &links, claude_meter().await).await
}

/// Antes de seguir en un relevo: si la conversación original ya puede trabajar,
/// el mensaje va a ella (con lo que hizo el relevo) y el chat se queda ahí.
/// `None` = el mensaje sigue su camino de siempre.
pub async fn return_if_agent_is_back(
    req: &FollowupRequest<'_>,
    links: &[RelayLink],
    claude: ClaudeMeter,
) -> Option<RichMessage> {
    if req.target.is_telegram_forum_topic() {
        return None;
    }
    let ctx = sender_context_service::get_or_create(req.db, req.channel_id, req.sender_id)
        .await
        .ok()?;
    let current = ctx.current_conversation_id?;
    let origin = origin_of(links, current);
    if origin == current || picked_by_hand(req.db, req.channel_id, req.sender_id, current).await {
        return None;
    }
    let conv = conversation_service::get_by_id(req.db, origin).await.ok()?;
    if !agent_is_back(req.db, conv.agent_type, conv.model.as_deref(), claude).await {
        return None;
    }
    // Un relevo a mitad de turno se deja terminar.
    if let Some(connection) = ctx.current_connection_id.as_deref() {
        if turn_in_flight(req.conn_mgr, connection).await {
            return None;
        }
    }
    let relays = relays_of(links, origin);
    let work = work_of(req.db, &relays).await;
    let prompt = return_prompt(origin, &work, None, Some(req.text));
    let chat = RelayChat {
        db: req.db,
        conn_mgr: req.conn_mgr,
        emitter: req.emitter,
        bridge: req.bridge,
        data_dir: req.data_dir,
    };
    let turn = ConversationTurn {
        channel_id: req.channel_id,
        sender_id: req.sender_id,
        target: req.target,
        text: &prompt,
        take_chat: true,
        voice_reply_lang: req.voice_reply_lang.clone(),
        lang: req.lang,
    };
    let resumed = session_commands::send_turn_to_conversation(&chat, &conv, turn).await;
    if let Err(message) = resumed {
        tracing::warn!(origin, "[relay] could not go back: {}", message.body);
        let _ = sender_context_service::update_session(
            req.db,
            req.channel_id,
            req.sender_id,
            Some(current),
            ctx.current_connection_id,
        )
        .await;
        return None;
    }
    retire_sessions(
        req.db,
        req.conn_mgr,
        req.bridge,
        req.channel_id,
        req.sender_id,
        &relays,
    )
    .await;
    Some(RichMessage::info(if matches!(req.lang, Lang::Es) {
        format!(
            "{} volvió: sigo en #{origin}, la conversación original.",
            agent_name(conv.agent_type)
        )
    } else {
        format!(
            "{} is back: continuing in #{origin}, the original conversation.",
            agent_name(conv.agent_type)
        )
    }))
}

/// El nombre con el que se le habla a Julian de un agente.
pub fn agent_name(agent: AgentType) -> String {
    if agent == AgentType::ClaudeCode {
        "Claude".to_string()
    } else {
        agent.as_wire().into_owned()
    }
}

/// El relevo `failed` no puede seguir: el chat vuelve a la original (sin
/// conexión; el próximo mensaje la reanuda). `None` si `failed` no es un relevo
/// o el chat ya está en otra cosa.
pub async fn retreat_to_origin(
    db: &DatabaseConnection,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    links: &[RelayLink],
    channel_id: i32,
    sender_id: &str,
    failed_conversation_id: i32,
) -> Option<i32> {
    let origin = origin_of(links, failed_conversation_id);
    if origin == failed_conversation_id {
        return None;
    }
    conversation_service::get_by_id(db, origin).await.ok()?;
    let ctx = sender_context_service::get_or_create(db, channel_id, sender_id)
        .await
        .ok()?;
    if ctx
        .current_conversation_id
        .is_some_and(|c| c != failed_conversation_id)
    {
        return None;
    }
    retire_sessions(
        db,
        conn_mgr,
        bridge,
        channel_id,
        sender_id,
        &[failed_conversation_id],
    )
    .await;
    sender_context_service::update_session(db, channel_id, sender_id, Some(origin), None)
        .await
        .ok()?;
    Some(origin)
}

/// El relevo `conversation_id` se quedó sin cuota y nadie más lo puede tomar:
/// el chat vuelve a la original y se dice. Devuelve la conversación (y su
/// agente) que hay que reanudar cuando haya cuota.
#[allow(clippy::too_many_arguments)]
pub async fn retreat_dead_relay(
    db: &DatabaseConnection,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    channel_id: i32,
    sender_id: &str,
    conversation_id: i32,
    agent: AgentType,
    target: &ChannelMessageTarget,
    manager: &ChatChannelManager,
) -> (i32, AgentType) {
    let links = read_links();
    let Some(origin) = retreat_to_origin(
        db,
        conn_mgr,
        bridge,
        &links,
        channel_id,
        sender_id,
        conversation_id,
    )
    .await
    else {
        return (conversation_id, agent);
    };
    let notice = format!(
        "{} también se quedó sin cuota y no hay relevo disponible. El chat sigue en #{origin}.",
        agent_name(agent)
    );
    let _ = manager
        .send_to_target(target, &RichMessage::info(notice))
        .await;
    let origin_agent = conversation_service::get_by_id(db, origin)
        .await
        .map(|c| c.agent_type)
        .unwrap_or(agent);
    (origin, origin_agent)
}

/// Por dónde se le escribe al chat de un canal sin un mensaje entrante delante.
async fn chat_target(db: &DatabaseConnection, channel_id: i32) -> ChannelMessageTarget {
    let config = chat_channel_service::get_by_id(db, channel_id)
        .await
        .ok()
        .flatten()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c.config_json).ok());
    let topic_mode = config
        .as_ref()
        .and_then(|c| c.get("topic_mode")?.as_bool())
        .unwrap_or(false);
    match config.as_ref().and_then(|c| c.get("chat_id")?.as_str()) {
        Some(chat_id) if topic_mode => ChannelMessageTarget::telegram_general(channel_id, chat_id),
        _ => ChannelMessageTarget::channel(channel_id),
    }
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerdictOutcome {
    /// El veredicto quedó como turno en la original.
    pub delivered: bool,
    /// Ya se mandó por el chat (el juez no debe repetirlo).
    pub notified: bool,
    /// El chat quedó en la original.
    pub switched: bool,
}

/// Mete el veredicto del juez como un turno en la conversación original, lo
/// manda por el chat y deja el chat ahí, salvo que ya esté en otra cosa.
pub async fn deliver_verdict(
    chat: &RelayChat<'_>,
    manager: &ChatChannelManager,
    links: &[RelayLink],
    origin: i32,
    relays: &[i32],
    verdict: &str,
) -> Result<VerdictOutcome, AppCommandError> {
    let conv = conversation_service::get_by_id(chat.db, origin)
        .await
        .map_err(|e| AppCommandError::not_found(e.to_string()))?;
    let mut chain = vec![origin];
    chain.extend(relays.iter().copied().filter(|&r| r != origin));

    // Los chats que están en la cadena, y los que la lanzaron.
    let mut chats: Vec<(i32, String)> =
        sender_context_service::list_on_conversations(chat.db, &chain)
            .await
            .map_err(AppCommandError::from)?
            .into_iter()
            .map(|ctx| (ctx.channel_id, ctx.sender_id))
            .collect();
    for link in links {
        if chain.contains(&link.from) || link.to.is_some_and(|to| chain.contains(&to)) {
            if let (Some(channel), Some(sender)) = (link.channel_id, link.sender_id.clone()) {
                if !chats.contains(&(channel, sender.clone())) {
                    chats.push((channel, sender));
                }
            }
        }
    }

    let mut moving = Vec::new();
    for (channel_id, sender_id) in &chats {
        let ctx = sender_context_service::get_or_create(chat.db, *channel_id, sender_id)
            .await
            .map_err(AppCommandError::from)?;
        if ctx
            .current_conversation_id
            .is_none_or(|c| chain.contains(&c))
        {
            moving.push((*channel_id, sender_id.clone()));
        }
    }

    let prompt = return_prompt(
        origin,
        &work_of(chat.db, &chain[1..]).await,
        Some(verdict),
        None,
    );
    let mut outcome = VerdictOutcome {
        switched: !moving.is_empty(),
        ..VerdictOutcome::default()
    };
    // El turno va una sola vez; la sesión se ata al primer chat que vuelve,
    // para que la respuesta del agente salga en su hilo.
    let (channel_id, sender_id) = moving.first().cloned().unwrap_or((0, "juez".to_string()));
    let target = chat_target(chat.db, channel_id).await;
    let turn = ConversationTurn {
        channel_id,
        sender_id: &sender_id,
        target: &target,
        text: &prompt,
        take_chat: !moving.is_empty(),
        voice_reply_lang: None,
        lang: Lang::Es,
    };
    let sent = session_commands::send_turn_to_conversation(chat, &conv, turn).await;
    let connection_id = match sent {
        Ok(connection_id) => {
            outcome.delivered = true;
            Some(connection_id)
        }
        Err(e) => {
            tracing::warn!(
                origin,
                "[relay] could not put the verdict in the conversation: {}",
                e.body
            );
            None
        }
    };

    for (index, (channel_id, sender_id)) in moving.iter().enumerate() {
        retire_sessions(
            chat.db,
            chat.conn_mgr,
            chat.bridge,
            *channel_id,
            sender_id,
            &chain[1..],
        )
        .await;
        sender_context_service::update_session(
            chat.db,
            *channel_id,
            sender_id,
            Some(origin),
            connection_id.clone().filter(|_| index == 0),
        )
        .await
        .map_err(AppCommandError::from)?;
    }

    let message = RichMessage::info(format!("#{origin} · {verdict}"));
    for (channel_id, _) in &chats {
        let target = chat_target(chat.db, *channel_id).await;
        outcome.notified |= manager.send_to_target(&target, &message).await.is_ok();
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
