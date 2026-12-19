use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use tokio::sync::Mutex;

use super::i18n::{self, Lang};
use super::manager::ChatChannelManager;
use super::permission_buttons;
use super::question_buttons;
use super::relay_return::RelayChat;
use super::session_bridge::{ActiveSession, SessionBridge};
use super::types::{
    ButtonStyle, ChannelMessageTarget, InteractiveMessage, MessageButton, MessageLevel, RichMessage,
};
use crate::acp::manager::ConnectionManager;
use crate::acp::registry::all_acp_agents;
use crate::acp::types::{PermissionAnswerOrigin, PermissionOptionInfo, PromptInputBlock};
use crate::db::entities::{chat_channel_thread_binding, conversation};
use crate::db::service::{
    chat_channel_service, conversation_service, folder_service, sender_context_service,
    thread_binding_service,
};
use crate::db::AppDatabase;
use crate::models::agent::AgentType;
use crate::models::conversation::DbConversationSummary;
use crate::models::folder::FolderDetail;
use crate::web::event_bridge::EventEmitter;

pub struct FollowupRequest<'a> {
    pub db: &'a DatabaseConnection,
    pub text: &'a str,
    pub channel_id: i32,
    pub sender_id: &'a str,
    pub target: &'a ChannelMessageTarget,
    pub conn_mgr: &'a ConnectionManager,
    pub emitter: &'a EventEmitter,
    pub bridge: &'a Arc<Mutex<SessionBridge>>,
    pub data_dir: &'a Path,
    pub lang: Lang,
    pub prefix: &'a str,
    /// `Some(lang)` when `text` was transcribed from a voice note — see
    /// `IncomingCommand::voice_reply_lang`. Set on the (possibly
    /// newly-registered) `ActiveSession` so its `TurnComplete` reply is also
    /// synthesized back as a voice message.
    pub voice_reply_lang: Option<String>,
}

pub struct CommandMessageResult {
    pub message: RichMessage,
    pub response_target: ChannelMessageTarget,
    pub extra_responses: Vec<(RichMessage, ChannelMessageTarget)>,
    pub post_action: Option<CommandPostAction>,
}

impl CommandMessageResult {
    fn current_target(message: RichMessage, target: &ChannelMessageTarget) -> Self {
        Self {
            message,
            response_target: target.clone(),
            extra_responses: Vec::new(),
            post_action: None,
        }
    }
}

pub enum CommandPostAction {
    SendLinkedPrompt {
        connection_id: String,
        folder_id: i32,
        conversation_id: i32,
        text: String,
        channel_id: i32,
        sender_id: String,
        response_target: ChannelMessageTarget,
        lang: Lang,
        /// `true` for a brand-new Telegram-channel session's first prompt:
        /// prepends the general-chat preamble (see `chat_preamble`) as its
        /// own prompt block ahead of `text`.
        inject_chat_preamble: bool,
    },
}

pub enum SessionCommandMessage {
    Rich(RichMessage),
    Interactive(InteractiveMessage),
}

impl From<RichMessage> for SessionCommandMessage {
    fn from(message: RichMessage) -> Self {
        Self::Rich(message)
    }
}

struct CommandSessionRef {
    connection_id: String,
    conversation_id: Option<i32>,
    binding_id: Option<i32>,
}

// ── /folder ──

pub async fn handle_folder(
    db: &DatabaseConnection,
    args: &str,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    if args.is_empty() {
        return list_folders(db, channel_id, sender_id, lang, prefix).await;
    }

    // Try parse as index (1-based)
    if let Ok(idx) = args.parse::<usize>() {
        return select_folder_by_index(db, idx, channel_id, sender_id, lang, prefix).await;
    }

    // Treat as path
    select_folder_by_path(db, args, channel_id, sender_id, lang).await
}

pub async fn handle_folder_picker(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> SessionCommandMessage {
    let folders = match folder_service::list_folders(db).await {
        Ok(f) => f,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_list_folders_label(lang)))
                .into();
        }
    };

    if folders.is_empty() {
        return RichMessage::info(i18n::no_folders_found(lang))
            .with_title(i18n::folder_title(lang))
            .into();
    }

    let ctx = sender_context_service::get_or_create(db, channel_id, sender_id)
        .await
        .ok();

    let mut body = String::new();
    let mut buttons = Vec::new();
    for (i, f) in folders.iter().take(10).enumerate() {
        let current = ctx
            .as_ref()
            .and_then(|c| c.current_folder_id)
            .map(|id| id == f.id)
            .unwrap_or(false);
        let marker = if current { " [*]" } else { "" };
        body.push_str(&format!("{}. {}{} ({})\n", i + 1, f.name, marker, f.path));
        buttons.push(MessageButton {
            id: format!("cfg:folder:{}", f.id),
            label: truncate_button_label(&format!("{}. {}", i + 1, f.name), 40),
            style: ButtonStyle::Default,
        });
    }

    body.push_str(&format!("\n{}", i18n::folder_select_hint(lang, prefix)));

    SessionCommandMessage::Interactive(InteractiveMessage {
        base: RichMessage::info(body.trim_end()).with_title(i18n::folder_title(lang)),
        buttons,
        callback_context: serde_json::json!({ "kind": "folder" }),
    })
}

async fn list_folders(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    let folders = match folder_service::list_folders(db).await {
        Ok(f) => f,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_list_folders_label(lang)));
        }
    };

    if folders.is_empty() {
        return RichMessage::info(i18n::no_folders_found(lang))
            .with_title(i18n::folder_title(lang));
    }

    let ctx = sender_context_service::get_or_create(db, channel_id, sender_id)
        .await
        .ok();

    let mut body = String::new();
    for (i, f) in folders.iter().take(10).enumerate() {
        let current = ctx
            .as_ref()
            .and_then(|c| c.current_folder_id)
            .map(|id| id == f.id)
            .unwrap_or(false);
        let marker = if current { " [*]" } else { "" };
        body.push_str(&format!("{}. {}{} ({})\n", i + 1, f.name, marker, f.path));
    }

    body.push_str(&format!("\n{}", i18n::folder_select_hint(lang, prefix)));

    RichMessage::info(body.trim_end()).with_title(i18n::folder_title(lang))
}

async fn select_folder_by_index(
    db: &DatabaseConnection,
    idx: usize,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    if idx == 0 {
        return RichMessage::info(i18n::index_starts_from_one(lang));
    }

    let folders = match folder_service::list_folders(db).await {
        Ok(f) => f,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_list_folders_label(lang)));
        }
    };

    let Some(folder) = folders.get(idx - 1) else {
        return RichMessage::info(i18n::folder_index_out_of_range(lang, prefix));
    };

    let _ = sender_context_service::update_folder(db, channel_id, sender_id, Some(folder.id)).await;

    RichMessage::info(format!("{} ({})", folder.name, folder.path))
        .with_title(i18n::folder_selected_title(lang))
}

async fn select_folder_by_id(
    db: &DatabaseConnection,
    folder_id: i32,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
) -> RichMessage {
    let folder = match folder_service::get_folder_by_id(db, folder_id).await {
        Ok(Some(folder)) => folder,
        _ => {
            return RichMessage::info(i18n::folder_not_found(lang));
        }
    };

    let _ = sender_context_service::update_folder(db, channel_id, sender_id, Some(folder.id)).await;

    RichMessage::info(format!("{} ({})", folder.name, folder.path))
        .with_title(i18n::folder_selected_title(lang))
}

async fn select_folder_by_path(
    db: &DatabaseConnection,
    path: &str,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
) -> RichMessage {
    let entry = match folder_service::add_folder(db, path).await {
        Ok(e) => e,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_add_folder_label(lang)));
        }
    };

    let _ = sender_context_service::update_folder(db, channel_id, sender_id, Some(entry.id)).await;

    RichMessage::info(format!("{} ({})", entry.name, entry.path))
        .with_title(i18n::folder_selected_title(lang))
}

// ── /agent ──

pub async fn handle_agent(
    db: &DatabaseConnection,
    args: &str,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    if args.is_empty() {
        return list_agents(db, channel_id, sender_id, lang, prefix).await;
    }

    // Try parse as index
    if let Ok(idx) = args.parse::<usize>() {
        return select_agent_by_index(db, idx, channel_id, sender_id, lang, prefix).await;
    }

    // Try parse as agent type name
    select_agent_by_name(db, args, channel_id, sender_id, lang).await
}

pub async fn handle_agent_picker(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> SessionCommandMessage {
    let agents = all_acp_agents();
    let ctx = sender_context_service::get_or_create(db, channel_id, sender_id)
        .await
        .ok();

    let mut body = String::new();
    let mut buttons = Vec::new();
    for (i, at) in agents.iter().enumerate() {
        let at_str = agent_type_to_string(*at);
        let current = ctx
            .as_ref()
            .and_then(|c| c.current_agent_type.as_deref())
            .map(|s| s == at_str)
            .unwrap_or(false);
        let marker = if current { " [*]" } else { "" };
        body.push_str(&format!("{}. {}{}\n", i + 1, at, marker));
        buttons.push(MessageButton {
            id: format!("cfg:agent:{at_str}"),
            label: truncate_button_label(&at.to_string(), 40),
            style: ButtonStyle::Default,
        });
    }

    body.push_str(&format!("\n{}", i18n::agent_select_hint(lang, prefix)));

    SessionCommandMessage::Interactive(InteractiveMessage {
        base: RichMessage::info(body.trim_end()).with_title(i18n::agent_title(lang)),
        buttons,
        callback_context: serde_json::json!({ "kind": "agent" }),
    })
}

async fn list_agents(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    let agents = all_acp_agents();
    let ctx = sender_context_service::get_or_create(db, channel_id, sender_id)
        .await
        .ok();

    let mut body = String::new();
    for (i, at) in agents.iter().enumerate() {
        let at_str = agent_type_to_string(*at);
        let current = ctx
            .as_ref()
            .and_then(|c| c.current_agent_type.as_deref())
            .map(|s| s == at_str)
            .unwrap_or(false);
        let marker = if current { " [*]" } else { "" };
        body.push_str(&format!("{}. {}{}\n", i + 1, at, marker));
    }

    body.push_str(&format!("\n{}", i18n::agent_select_hint(lang, prefix)));

    RichMessage::info(body.trim_end()).with_title(i18n::agent_title(lang))
}

async fn select_agent_by_index(
    db: &DatabaseConnection,
    idx: usize,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    let agents = all_acp_agents();
    if idx == 0 || idx > agents.len() {
        return RichMessage::info(i18n::agent_index_out_of_range(lang, prefix));
    }

    let at = agents[idx - 1];
    let at_str = agent_type_to_string(at);
    let _ = sender_context_service::update_agent(db, channel_id, sender_id, Some(at_str)).await;

    RichMessage::info(at.to_string()).with_title(i18n::agent_selected_title(lang))
}

async fn select_agent_by_name(
    db: &DatabaseConnection,
    name: &str,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
) -> RichMessage {
    let at = match parse_agent_type(name) {
        Some(a) => a,
        None => {
            return RichMessage::info(format!("{}{}", i18n::unknown_agent_label(lang), name));
        }
    };

    let at_str = agent_type_to_string(at);
    let _ = sender_context_service::update_agent(db, channel_id, sender_id, Some(at_str)).await;

    RichMessage::info(at.to_string()).with_title(i18n::agent_selected_title(lang))
}

pub async fn handle_callback(
    db: &DatabaseConnection,
    data: &str,
    channel_id: i32,
    sender_id: &str,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    if let Some(folder_id) = data.strip_prefix("cfg:folder:") {
        let Ok(folder_id) = folder_id.parse::<i32>() else {
            return RichMessage::info(callback_expired_or_invalid(lang, prefix));
        };
        return select_folder_by_id(db, folder_id, channel_id, sender_id, lang).await;
    }

    if let Some(agent) = data.strip_prefix("cfg:agent:") {
        return select_agent_by_name(db, agent, channel_id, sender_id, lang).await;
    }

    RichMessage::info(callback_expired_or_invalid(lang, prefix))
}

// ── /task ──

#[allow(clippy::too_many_arguments)]
pub async fn handle_task(
    db: &DatabaseConnection,
    task_description: &str,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    manager: &ChatChannelManager,
    conn_mgr: &ConnectionManager,
    emitter: &EventEmitter,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
    prefix: &str,
    data_dir: &Path,
    voice_reply_lang: Option<String>,
) -> CommandMessageResult {
    handle_task_with(
        db,
        task_description,
        channel_id,
        sender_id,
        target,
        manager,
        conn_mgr,
        emitter,
        bridge,
        lang,
        prefix,
        data_dir,
        voice_reply_lang,
        TaskOverrides::default(),
    )
    .await
}

/// Optional overrides for [`handle_task_with`], used by the quota failover
/// to start the successor with a chosen agent/model in the source folder.
#[derive(Debug, Clone, Default)]
pub struct TaskOverrides {
    pub agent_type: Option<AgentType>,
    pub model: Option<String>,
    pub folder_id: Option<i32>,
    pub title: Option<String>,
    /// A relay that cannot start leaves no empty conversation behind.
    pub discard_on_failure: bool,
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_task_with(
    db: &DatabaseConnection,
    task_description: &str,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    manager: &ChatChannelManager,
    conn_mgr: &ConnectionManager,
    emitter: &EventEmitter,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
    prefix: &str,
    data_dir: &Path,
    voice_reply_lang: Option<String>,
    overrides: TaskOverrides,
) -> CommandMessageResult {
    if task_description.is_empty() {
        return CommandMessageResult::current_target(
            RichMessage::info(i18n::task_usage(lang, prefix)),
            target,
        );
    }

    if has_active_topic_session(db, bridge, target).await {
        return CommandMessageResult::current_target(
            RichMessage::info(topic_has_active_session(lang, prefix)),
            target,
        );
    }

    // 1. Load sender context
    let ctx = match sender_context_service::get_or_create(db, channel_id, sender_id).await {
        Ok(c) => c,
        Err(e) => {
            return CommandMessageResult::current_target(
                RichMessage::error(format!("{}{e}", i18n::failed_to_load_context_label(lang))),
                target,
            );
        }
    };

    let folder_id = match overrides.folder_id.or(ctx.current_folder_id) {
        Some(id) => id,
        None => match general_chat_default_folder(db, channel_id, sender_id).await {
            // General chat (Telegram): no `/folder` needed; start in the
            // channel's default folder and remember it for this sender.
            Some(id) => id,
            None => {
                return CommandMessageResult::current_target(
                    RichMessage::info(i18n::no_folder_selected(lang, prefix)),
                    target,
                );
            }
        },
    };

    // 2. Get folder info
    let folder = match folder_service::get_folder_by_id(db, folder_id).await {
        Ok(Some(f)) => f,
        _ => {
            return CommandMessageResult::current_target(
                RichMessage::info(i18n::folder_not_found_with_hint(lang, prefix)),
                target,
            );
        }
    };

    // 3. Resolve agent type: sender's pick, else folder default, else this
    // channel's configured (or default) lead agent — see `resolve_agent_type`.
    let channel = chat_channel_service::get_by_id(db, channel_id)
        .await
        .ok()
        .flatten();
    let channel_default = channel
        .as_ref()
        .map(|c| channel_default_agent_type(&c.config_json))
        .unwrap_or(AgentType::ClaudeCode);
    let agent_type = overrides.agent_type.unwrap_or_else(|| {
        resolve_agent_type(
            &ctx.current_agent_type,
            &folder.default_agent_type,
            channel_default,
        )
    });
    let task_title = overrides
        .title
        .clone()
        .unwrap_or_else(|| truncate_title(task_description));
    // The general-chat preamble (feature: Telegram becomes a general chat
    // into Phantom) only applies to Telegram channels — it explicitly tells
    // the agent it is fielding Phantom's Telegram chat.
    let is_telegram_channel = channel
        .as_ref()
        .map(|c| c.channel_type == "telegram")
        .unwrap_or(false);

    let runtime_env = match build_chat_session_runtime_env(db, agent_type, None, data_dir).await {
        Ok(env) => env,
        Err(e) => {
            return CommandMessageResult::current_target(
                RichMessage::error(format!("{}{e}", i18n::failed_to_start_agent_label(lang))),
                target,
            );
        }
    };

    let mut session_target = target.clone();
    if target.is_telegram_general_topic() {
        match manager
            .create_thread(channel_id, &truncate_topic_title(&task_title))
            .await
        {
            Ok(created) => {
                session_target = created;
            }
            Err(e) => {
                return CommandMessageResult::current_target(
                    RichMessage::error(topic_create_failed(lang, &e.to_string())),
                    target,
                );
            }
        }
    }

    // 4. Create conversation record (extensions hear of it as a new
    // conversation from this chat channel)
    let conv = match crate::commands::conversation_ops::create_chat_channel_conversation_core(
        db,
        folder_id,
        agent_type,
        Some(task_title.clone()),
        folder.git_branch.clone(),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return CommandMessageResult::current_target(
                RichMessage::error(format!(
                    "{}{e}",
                    i18n::failed_to_create_conversation_label(lang)
                )),
                target,
            );
        }
    };

    // Marked with the channel it came from (`telegram`), for the sidebar.
    if let Some(ch) = channel.as_ref() {
        if let Err(e) = conversation_service::set_source(db, conv.id, &ch.channel_type).await {
            tracing::warn!("[chat] could not mark conversation {}: {e}", conv.id);
        }
    }

    // 5. Spawn ACP agent (a failover picks the successor's model through
    // the model-category alias, resolved against this agent's own list).
    let owner_label = owner_label_for(channel_id, sender_id, &session_target);
    let mut preferred_config_values = BTreeMap::new();
    if let Some(model) = overrides.model.as_ref().filter(|m| !m.trim().is_empty()) {
        preferred_config_values.insert(
            crate::acp::connection::MODEL_CATEGORY_CONFIG_KEY.to_string(),
            model.clone(),
        );
    } else {
        preferred_config_values = lead_chat_config_values(db, agent_type).await;
    }
    let connection_id = match conn_mgr
        .spawn_agent(
            crate::acp::ext_launch::LaunchPurpose::Session,
            agent_type,
            Some(folder.path.clone()),
            None,
            runtime_env,
            owner_label,
            emitter.clone(),
            None,
            preferred_config_values,
        )
        .await
    {
        Ok(id) => id,
        Err(e) => {
            // Clean up the conversation record
            if overrides.discard_on_failure {
                let _ = conversation_service::soft_delete(db, conv.id).await;
            } else {
                let _ = conversation_service::update_status(
                    db,
                    conv.id,
                    conversation::ConversationStatus::Cancelled,
                )
                .await;
            }
            return CommandMessageResult::current_target(
                RichMessage::error(format!("{}{e}", i18n::failed_to_start_agent_label(lang))),
                target,
            );
        }
    };

    if session_target.is_telegram_forum_topic() {
        if let Err(e) = thread_binding_service::upsert_for_target(
            db,
            &session_target,
            "telegram",
            conv.id,
            Some(connection_id.clone()),
            sender_id,
            conv.title.clone(),
        )
        .await
        {
            let _ = conn_mgr.cancel(db, &connection_id).await;
            let _ = conversation_service::update_status(
                db,
                conv.id,
                conversation::ConversationStatus::Cancelled,
            )
            .await;
            return CommandMessageResult::current_target(
                RichMessage::error(format!("Failed to bind topic: {e}")),
                target,
            );
        }
        if let Some(title) = conv.title.as_deref() {
            manager.sync_conversation_title(db, conv.id, title).await;
        }
    }

    // 6. Register in bridge (prompt will be sent after SessionStarted event)
    {
        let session = ActiveSession {
            channel_id,
            sender_id: sender_id.to_string(),
            target: session_target.clone(),
            conversation_id: conv.id,
            connection_id: connection_id.clone(),
            agent_type,
            content_buffer: String::new(),
            tool_calls: Vec::new(),
            tool_call_inputs: std::collections::HashMap::new(),
            delegation_rendered: std::collections::HashSet::new(),
            last_flushed: Instant::now(),
            pending_prompt: None,
            permission_pending: None,
            pending_voice_reply_lang: voice_reply_lang.clone(),
        };
        bridge.lock().await.register(connection_id.clone(), session);
    }

    // 7. Update sender context only for legacy non-topic routing.
    if !session_target.is_telegram_forum_topic() {
        let _ = sender_context_service::update_session(
            db,
            channel_id,
            sender_id,
            Some(conv.id),
            Some(connection_id.clone()),
        )
        .await;
    }

    let started_message =
        RichMessage::info(format!("[{}] #{} @ {}", agent_type, conv.id, folder.name,))
            .with_title(i18n::task_started_title(lang));
    let extra_responses = if target.is_telegram_general_topic() && session_target != *target {
        vec![(
            general_topic_task_created_message(lang, agent_type, conv.id, &folder.name),
            target.clone(),
        )]
    } else {
        Vec::new()
    };

    CommandMessageResult {
        message: started_message,
        response_target: session_target.clone(),
        extra_responses,
        post_action: Some(CommandPostAction::SendLinkedPrompt {
            connection_id,
            folder_id,
            conversation_id: conv.id,
            text: task_description.to_string(),
            channel_id,
            sender_id: sender_id.to_string(),
            response_target: session_target,
            lang,
            inject_chat_preamble: is_telegram_channel,
        }),
    }
}

pub async fn handle_post_action(
    action: CommandPostAction,
    db: &DatabaseConnection,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    emitter: &EventEmitter,
) -> Option<(RichMessage, ChannelMessageTarget)> {
    match action {
        CommandPostAction::SendLinkedPrompt {
            connection_id,
            folder_id,
            conversation_id,
            text,
            channel_id,
            sender_id,
            response_target,
            lang,
            inject_chat_preamble,
        } => {
            if let Err(e) = send_chat_prompt_linked(
                db,
                conn_mgr,
                &connection_id,
                folder_id,
                conversation_id,
                &text,
                inject_chat_preamble,
            )
            .await
            {
                // Refused by an extension: whether the session `/task` started
                // for this prompt is still untouched, read before the teardown.
                let unused = if matches!(e, crate::acp::error::AcpError::PromptDenied(_)) {
                    unused_session(conn_mgr, &connection_id).await
                } else {
                    None
                };
                bridge.lock().await.remove(&connection_id);
                if response_target.is_telegram_forum_topic() {
                    if let Ok(Some(binding)) =
                        thread_binding_service::get_by_target(db, &response_target).await
                    {
                        let _ = thread_binding_service::clear_connection(db, binding.id).await;
                    }
                } else {
                    let _ = sender_context_service::clear_session(db, channel_id, &sender_id).await;
                }
                let _ = conn_mgr.cancel(db, &connection_id).await;
                // Refused by an extension before anything changed (plan §7.3):
                // while nothing else used its session, the row `/task` created
                // for this prompt holds nothing, so it goes rather than staying
                // behind as an empty cancelled task, and so does the topic's
                // binding to it (the topic then asks for a new `/task`, as an
                // unbound one does). Otherwise it is cancelled, as before.
                if let crate::acp::error::AcpError::PromptDenied(reason) = &e {
                    // Checked again after the teardown's awaits: a send that
                    // took the session meanwhile keeps the row.
                    let still = match unused {
                        Some(_) => unused_session(conn_mgr, &connection_id).await,
                        None => None,
                    };
                    let discarded = match unused.filter(|before| still.as_ref() == Some(before)) {
                        Some(own_session) => {
                            crate::commands::conversations::discard_refused_conversation(
                                emitter,
                                db,
                                conversation_id,
                                own_session.as_deref(),
                            )
                            .await
                        }
                        None => false,
                    };
                    if !discarded {
                        let _ = conversation_service::update_status(
                            db,
                            conversation_id,
                            conversation::ConversationStatus::Cancelled,
                        )
                        .await;
                    } else if response_target.is_telegram_forum_topic() {
                        if let Ok(Some(binding)) =
                            thread_binding_service::get_by_target(db, &response_target).await
                        {
                            if binding.conversation_id == conversation_id {
                                let _ =
                                    chat_channel_thread_binding::Entity::delete_by_id(binding.id)
                                        .exec(db)
                                        .await;
                            }
                        }
                    }
                    return Some((prompt_denied_message(lang, reason), response_target));
                }
                let _ = conversation_service::update_status(
                    db,
                    conversation_id,
                    conversation::ConversationStatus::Cancelled,
                )
                .await;
                return Some((
                    RichMessage::error(format!(
                        "{}{}",
                        i18n::failed_to_send_message_label(lang),
                        e
                    )),
                    response_target,
                ));
            }
            None
        }
    }
}

// ── /sessions ──

pub async fn handle_sessions(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    lang: Lang,
    prefix: &str,
) -> RichMessage {
    let ctx = match sender_context_service::get_or_create(db, channel_id, sender_id).await {
        Ok(c) => c,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_load_context_label(lang)));
        }
    };

    let topic_conversation_id = if target.is_telegram_forum_topic() {
        thread_binding_service::get_by_target(db, target)
            .await
            .ok()
            .flatten()
            .map(|b| b.conversation_id)
    } else {
        None
    };
    let current_conversation_id =
        if target.is_telegram_forum_topic() || target.is_telegram_general_topic() {
            topic_conversation_id
        } else {
            ctx.current_conversation_id
        };

    let folder_id = match ctx.current_folder_id {
        Some(id) => id,
        None => {
            return RichMessage::info(i18n::no_folder_selected(lang, prefix));
        }
    };

    let folder = match folder_service::get_folder_by_id(db, folder_id).await {
        Ok(Some(f)) => f,
        _ => {
            return RichMessage::info(i18n::folder_not_found(lang));
        }
    };

    let convs = match conversation_service::list_by_folder(
        db,
        folder_id,
        None,
        None,
        None,
        Some("in_progress".to_string()),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_list_sessions_label(lang)));
        }
    };

    if convs.is_empty() {
        return RichMessage::info(i18n::no_active_sessions_in_folder(lang)).with_title(format!(
            "{} - {}",
            i18n::sessions_title(lang),
            folder.name
        ));
    }

    let mut body = String::new();
    for (i, c) in convs.iter().take(10).enumerate() {
        let title = c.title.as_deref().unwrap_or("(untitled)");
        let current = current_conversation_id
            .map(|id| id == c.id)
            .unwrap_or(false);
        let marker = if current { " [*]" } else { "" };
        body.push_str(&format!(
            "{}. [{}] {} (#{}){}  \n",
            i + 1,
            c.agent_type,
            title,
            c.id,
            marker,
        ));
    }

    body.push_str(&format!("\n{}", i18n::sessions_resume_hint(lang, prefix)));

    RichMessage::info(body.trim_end()).with_title(format!(
        "{} - {}",
        i18n::sessions_title(lang),
        folder.name
    ))
}

// ── /resume ──

#[allow(clippy::too_many_arguments)]
pub async fn handle_resume(
    db: &DatabaseConnection,
    args: &str,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    manager: &ChatChannelManager,
    conn_mgr: &ConnectionManager,
    emitter: &EventEmitter,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
    prefix: &str,
    data_dir: &Path,
) -> RichMessage {
    if args.is_empty() {
        return list_recent_sessions(db, lang, prefix).await;
    }

    let conversation_id: i32 = match args.parse() {
        Ok(id) => id,
        Err(_) => {
            return list_recent_sessions(db, lang, prefix).await;
        }
    };

    if target.is_telegram_general_topic() {
        return RichMessage::info(no_topic_session_use_task_or_resume(lang, prefix));
    }

    let conv = match conversation_service::get_by_id(db, conversation_id).await {
        Ok(c) => c,
        Err(_) => {
            return RichMessage::info(i18n::conversation_not_found(lang));
        }
    };

    if has_active_topic_session(db, bridge, target).await {
        return RichMessage::info(topic_has_active_session(lang, prefix));
    }

    let folder = match folder_service::get_folder_by_id(db, conv.folder_id).await {
        Ok(Some(f)) => f,
        _ => {
            return RichMessage::info(i18n::folder_not_found(lang));
        }
    };

    let runtime_env = match build_chat_session_runtime_env(
        db,
        conv.agent_type,
        conv.external_id.as_deref(),
        data_dir,
    )
    .await
    {
        Ok(env) => env,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_start_agent_label(lang)));
        }
    };

    // Spawn agent with session_id for resume
    let owner_label = owner_label_for(channel_id, sender_id, target);
    // The conversation's own stored selection is replayed (codeg#1179).
    let connection_id = match crate::commands::acp::spawn_with_conversation_selection(
        conn_mgr,
        db,
        conv.agent_type,
        Some(folder.path.clone()),
        conv.external_id.clone(),
        runtime_env,
        owner_label,
        emitter.clone(),
        Some(conv.id),
        None,
        lead_chat_config_values(db, conv.agent_type).await,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_start_agent_label(lang)));
        }
    };

    // Register in bridge (no pending prompt for resume)
    {
        let session = ActiveSession {
            channel_id,
            sender_id: sender_id.to_string(),
            target: target.clone(),
            conversation_id: conv.id,
            connection_id: connection_id.clone(),
            agent_type: conv.agent_type,
            content_buffer: String::new(),
            tool_calls: Vec::new(),
            tool_call_inputs: std::collections::HashMap::new(),
            delegation_rendered: std::collections::HashSet::new(),
            last_flushed: Instant::now(),
            pending_prompt: None,
            permission_pending: None,
            pending_voice_reply_lang: None,
        };
        bridge.lock().await.register(connection_id.clone(), session);
    }

    if target.is_telegram_forum_topic() {
        if let Err(e) = thread_binding_service::upsert_for_target(
            db,
            target,
            "telegram",
            conv.id,
            Some(connection_id.clone()),
            sender_id,
            conv.title.clone(),
        )
        .await
        {
            let _ = conn_mgr.cancel(db, &connection_id).await;
            bridge.lock().await.remove(&connection_id);
            return RichMessage::error(format!("Failed to bind topic: {e}"));
        }
        if let Some(title) = conv.title.as_deref() {
            manager.sync_conversation_title(db, conv.id, title).await;
        }
    }

    // Update sender context only for legacy non-topic routing.
    if !target.is_telegram_forum_topic() {
        super::relay_return::note_explicit_pick(db, channel_id, sender_id, conv.id).await;
        let _ = sender_context_service::update_session(
            db,
            channel_id,
            sender_id,
            Some(conv.id),
            Some(connection_id),
        )
        .await;
    }
    let _ = sender_context_service::update_folder(db, channel_id, sender_id, Some(conv.folder_id))
        .await;

    let title = conv.title.as_deref().unwrap_or("(untitled)");
    RichMessage::info(format!(
        "[{}] #{} {} @ {}",
        conv.agent_type, conv.id, title, folder.name,
    ))
    .with_title(i18n::session_resumed_title(lang))
}

// ── /cancel ──

pub async fn handle_cancel(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
) -> RichMessage {
    let session_ref = match command_session_ref(db, bridge, channel_id, sender_id, target).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return RichMessage::info(i18n::no_active_session_to_cancel(lang));
        }
        Err(e) => {
            return RichMessage::error(format!("{}{e}", i18n::failed_to_load_context_label(lang)));
        }
    };

    // Cancel the ACP connection (also CAS-updates the row to Cancelled and
    // emits ConversationStatusChanged when the row is still InProgress).
    // A plain turn cancel leaves delegated sub-agents running; `/cancel` also
    // unbinds the session from the channel, so it stops them with the turn.
    let _ = conn_mgr
        .cancel_with_delegated_children(db, &session_ref.connection_id)
        .await;

    // Remove from bridge
    bridge.lock().await.remove(&session_ref.connection_id);

    // Update conversation status
    if let Some(conv_id) = session_ref.conversation_id {
        let _ = conversation_service::update_status(
            db,
            conv_id,
            conversation::ConversationStatus::Cancelled,
        )
        .await;
    }

    // Clear session from context
    if let Some(binding_id) = session_ref.binding_id {
        let _ = thread_binding_service::clear_connection(db, binding_id).await;
    } else {
        let _ = sender_context_service::clear_session(db, channel_id, sender_id).await;
    }

    RichMessage::info(i18n::task_cancelled_body(lang)).with_title(i18n::task_cancelled_title(lang))
}

// ── /approve, /deny ──

/// An IM `/approve` or `/deny` whose answer the connection has taken and
/// will settle. [`Self::finish`] waits for the settlement, then does what
/// depends on it and builds the reply.
///
/// The command dispatcher serves every channel and sender from one loop, so
/// it runs [`Self::finish`] on a task of its own: a connection busy awaiting
/// an agent RPC must not hold up everyone else's commands.
pub struct SubmittedPermissionResponse {
    pending: crate::acp::ext_permission::PendingSettlement,
    approve: bool,
    always: bool,
    channel_id: i32,
    sender_id: String,
    tool_description: String,
    lang: Lang,
}

/// What [`submit_permission_response`] did.
pub enum PermissionResponseStep {
    /// Nothing was sent to a connection; this is the reply.
    Replied(RichMessage),
    /// The answer was handed to the connection, in command order.
    Submitted(SubmittedPermissionResponse),
}

/// The first half of [`handle_permission_response`]: finds the pending
/// request, picks the one-time option and hands the answer to the
/// connection, without waiting for it to settle. Run it in the dispatcher's
/// own loop, so answers reach their connections in the order the commands
/// came in.
#[allow(clippy::too_many_arguments)]
pub async fn submit_permission_response(
    approve: bool,
    always: bool,
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
) -> PermissionResponseStep {
    let session_ref = match command_session_ref(db, bridge, channel_id, sender_id, target).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return PermissionResponseStep::Replied(RichMessage::info(i18n::no_active_session(
                lang,
            )));
        }
        Err(e) => {
            return PermissionResponseStep::Replied(RichMessage::error(format!(
                "{}{e}",
                i18n::failed_to_load_context_label(lang)
            )));
        }
    };

    let (pending, option_id) = {
        let mut bridge_guard = bridge.lock().await;
        let session = match bridge_guard.get_mut(&session_ref.connection_id) {
            Some(s) => s,
            None => {
                if let Some(binding_id) = session_ref.binding_id {
                    let _ = thread_binding_service::clear_connection(db, binding_id).await;
                }
                return PermissionResponseStep::Replied(RichMessage::info(
                    i18n::no_active_session_found(lang),
                ));
            }
        };
        let Some(pending) = session.permission_pending.take() else {
            return PermissionResponseStep::Replied(RichMessage::info(
                i18n::no_pending_permission(lang),
            ));
        };
        // A one-time answer, found by kind: see `allow_once_in`.
        let option = if approve {
            PermissionOptionInfo::allow_once_in(&pending.options)
        } else {
            PermissionOptionInfo::reject_once_in(&pending.options)
        };
        let Some(option_id) = option.map(|o| o.option_id.clone()) else {
            // Left waiting, for the card in codeg or the other command.
            session.permission_pending = Some(pending);
            return PermissionResponseStep::Replied(RichMessage::info(if approve {
                i18n::no_allow_once_option(lang)
            } else {
                i18n::no_reject_once_option(lang)
            }));
        };
        (pending, option_id)
    };

    match conn_mgr
        .submit_permission_answer(
            &session_ref.connection_id,
            &pending.request_id,
            &option_id,
            PermissionAnswerOrigin::ChatChannel,
        )
        .await
    {
        Ok(settlement) => PermissionResponseStep::Submitted(SubmittedPermissionResponse {
            pending: settlement,
            approve,
            always,
            channel_id,
            sender_id: sender_id.to_string(),
            tool_description: pending.tool_description,
            lang,
        }),
        Err(e) => PermissionResponseStep::Replied(RichMessage::error(format!(
            "{}{e}",
            i18n::failed_permission_response_label(lang)
        ))),
    }
}

impl SubmittedPermissionResponse {
    /// The second half of [`handle_permission_response`]: waits for the
    /// connection to settle the answer, saves `auto_approve` for
    /// `/approve always` only when it settled, and returns the reply.
    ///
    /// Ends when the connection settles the answer or goes away (its loop
    /// drops the reply: `ProcessExited`).
    pub async fn finish(self, db: &DatabaseConnection) -> RichMessage {
        let lang = self.lang;
        match self.pending.settled().await {
            Ok(crate::acp::ext_permission::PermissionSettlement::Settled) => {}
            // Answered first elsewhere, withdrawn, or ended with its turn: this
            // answer did nothing, so nothing that depends on it happens either.
            Ok(crate::acp::ext_permission::PermissionSettlement::NotFound) => {
                return RichMessage::info(i18n::no_pending_permission(lang));
            }
            Ok(crate::acp::ext_permission::PermissionSettlement::InvalidState { reason }) => {
                return RichMessage::error(format!(
                    "{}{reason}",
                    i18n::failed_permission_response_label(lang)
                ));
            }
            Err(e) => {
                return RichMessage::error(format!(
                    "{}{e}",
                    i18n::failed_permission_response_label(lang)
                ));
            }
        }

        // Update auto_approve if requested
        if self.always && self.approve {
            let _ = sender_context_service::update_auto_approve(
                db,
                self.channel_id,
                &self.sender_id,
                true,
            )
            .await;
        }

        let action = if self.approve {
            i18n::approved_label(lang)
        } else {
            i18n::denied_label(lang)
        };

        let mut msg = RichMessage::info(format!("{}: {}", action, self.tool_description));
        if self.always && self.approve {
            msg = msg.with_field("", i18n::auto_approve_enabled(lang));
        }
        msg.with_title(i18n::permission_response_title(lang))
    }
}

/// `/approve` and `/deny` from start to reply: [`submit_permission_response`]
/// then [`SubmittedPermissionResponse::finish`]. Waits for the settlement, so
/// do not call it from a loop shared with other connections (the command
/// dispatcher splits the two halves instead).
#[allow(clippy::too_many_arguments)]
pub async fn handle_permission_response(
    approve: bool,
    always: bool,
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
) -> RichMessage {
    match submit_permission_response(
        approve, always, db, channel_id, sender_id, target, conn_mgr, bridge, lang,
    )
    .await
    {
        PermissionResponseStep::Replied(message) => message,
        PermissionResponseStep::Submitted(submitted) => submitted.finish(db).await,
    }
}

/// A tap on a question button (`q:<token>:<index|x>`).
pub async fn handle_question_button(
    data: &str,
    conn_mgr: &ConnectionManager,
    lang: Lang,
) -> RichMessage {
    let es = lang == Lang::Es;
    let Some(t) = question_buttons::take(data) else {
        return RichMessage::info(if es {
            "Esa pregunta ya no está pendiente."
        } else {
            "That question is no longer pending."
        });
    };
    if let Err(e) = conn_mgr
        .answer_question(&t.connection_id, &t.question_id, t.answer)
        .await
    {
        return RichMessage::error(format!("{e}"));
    }
    RichMessage::info(format!(
        "{} {}",
        if es { "Respondido:" } else { "Answered:" },
        t.label
    ))
}

/// A tap on a permission button (`perm:<token>:<index>`). Works for any
/// session — desktop, web or chat-started — because the token carries the
/// connection and request it belongs to.
pub async fn handle_permission_button(
    data: &str,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
) -> RichMessage {
    let Some(r) = permission_buttons::take(data) else {
        return RichMessage::info(i18n::no_pending_permission(lang));
    };
    if let Err(e) = conn_mgr
        .respond_permission(&r.connection_id, &r.request_id, &r.option.option_id)
        .await
    {
        return RichMessage::error(format!(
            "{}{e}",
            i18n::failed_permission_response_label(lang)
        ));
    }
    // A chat-started session also tracks the request for `/approve`; it's
    // answered now, so drop it there too.
    if let Some(session) = bridge.lock().await.get_mut(&r.connection_id) {
        if session
            .permission_pending
            .as_ref()
            .is_some_and(|p| p.request_id == r.request_id)
        {
            session.permission_pending = None;
        }
    }
    let action = if r.approved() {
        i18n::approved_label(lang)
    } else {
        i18n::denied_label(lang)
    };
    RichMessage::info(format!("{}: {}", action, r.tool_description))
        .with_title(i18n::permission_response_title(lang))
}

// ── follow-up (non-command text) ──

pub async fn handle_followup(req: FollowupRequest<'_>) -> RichMessage {
    if req.target.is_telegram_forum_topic() {
        return handle_topic_followup(req).await;
    }
    // NEXUS: on a relay with the original agent back, continue in the original.
    if let Some(reply) = super::relay_return::return_before_followup(&req).await {
        return reply;
    }

    let session_ref = match command_session_ref(
        req.db,
        req.bridge,
        req.channel_id,
        req.sender_id,
        req.target,
    )
    .await
    {
        Ok(Some(s)) => s,
        Ok(None) => {
            if let Some(conversation_id) = persisted_general_chat_conversation(&req).await {
                return resume_sender_session_and_send_followup(req, conversation_id).await;
            }
            let body = if req.target.is_telegram_forum_topic() {
                no_topic_session_use_task_or_resume(req.lang, req.prefix)
            } else {
                i18n::no_active_session_use_task(req.lang, req.prefix)
            };
            return RichMessage::info(body);
        }
        Err(e) => {
            return RichMessage::error(format!(
                "{}{e}",
                i18n::failed_to_load_context_label(req.lang)
            ));
        }
    };

    let connection_id = session_ref.connection_id;

    // Check connection exists in bridge
    {
        let bridge_guard = req.bridge.lock().await;
        if bridge_guard.get(&connection_id).is_none() {
            drop(bridge_guard);
            // General chat keeps one conversation across restarts until
            // `/endchat`: a lost connection (server restart, reboot) is
            // resumed from the persisted conversation instead of dropped.
            if session_ref.binding_id.is_none() {
                if let Some(conversation_id) = session_ref.conversation_id {
                    if is_general_chat_channel(req.db, req.channel_id).await {
                        return resume_sender_session_and_send_followup(req, conversation_id)
                            .await;
                    }
                }
            }
            // Connection lost, clear context
            if let Some(binding_id) = session_ref.binding_id {
                let _ = thread_binding_service::clear_connection(req.db, binding_id).await;
            } else {
                let _ =
                    sender_context_service::clear_session(req.db, req.channel_id, req.sender_id)
                        .await;
            }
            return RichMessage::info(i18n::session_connection_lost(req.lang, req.prefix));
        }
    }

    if req.voice_reply_lang.is_some() {
        if let Some(session) = req.bridge.lock().await.get_mut(&connection_id) {
            session.pending_voice_reply_lang = req.voice_reply_lang.clone();
        }
    }

    // Send prompt to agent
    if let Err(e) = send_chat_prompt(req.conn_mgr, &connection_id, req.text).await {
        // A turn is already in flight on this (shared) connection — another
        // client, or a previous prompt still running. This is transient: the
        // connection is alive, so do NOT tear down the bridge/session. Tell the
        // user to retry once the current turn finishes.
        if matches!(e, crate::acp::error::AcpError::TurnInProgress) {
            return queue_chat_prompt(req.bridge, req.conn_mgr, &connection_id, req.text, req.lang)
                .await;
        }
        // An extension refused the message before anything changed: the
        // session is as it was, so it stays bound. Say why.
        if let crate::acp::error::AcpError::PromptDenied(reason) = &e {
            return prompt_denied_message(req.lang, reason);
        }
        // Otherwise the connection may have died — clean up.
        req.bridge.lock().await.remove(&connection_id);
        if let Some(binding_id) = session_ref.binding_id {
            let _ = thread_binding_service::clear_connection(req.db, binding_id).await;
        } else {
            let _ =
                sender_context_service::clear_session(req.db, req.channel_id, req.sender_id).await;
        }
        return RichMessage::error(format!(
            "{}{e}",
            i18n::failed_to_send_message_label(req.lang)
        ));
    }

    RichMessage::info(i18n::message_sent(req.lang))
}

/// The conversation a general-chat sender was in before the connection went
/// away (it survives restarts in the sender context), if any.
async fn persisted_general_chat_conversation(req: &FollowupRequest<'_>) -> Option<i32> {
    if req.target.is_telegram_forum_topic() || !is_general_chat_channel(req.db, req.channel_id).await
    {
        return None;
    }
    sender_context_service::get_or_create(req.db, req.channel_id, req.sender_id)
        .await
        .ok()?
        .current_conversation_id
}

/// Whether this general-chat sender has a conversation to continue.
pub(crate) async fn general_chat_has_conversation(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
) -> bool {
    sender_context_service::get_or_create(db, channel_id, sender_id)
        .await
        .ok()
        .and_then(|ctx| ctx.current_conversation_id)
        .is_some()
}

/// Drop a direct-chat bridge session whose persisted route was cleared.
///
/// NEXUS (juez.py `soltar`, canal.py daily cut) clears
/// `chat_channel_sender_context` straight in the database. The in-memory
/// bridge still finds a session for the sender, so plain text went to
/// `handle_followup`, which saw no route and answered "No active session. Use
/// /task…", and `/endchat` found no route either: the chat stayed stuck until
/// Phantom restarted. Returns true when such a session was dropped (and its
/// connection cancelled), so the caller can start a fresh one.
pub(crate) async fn drop_stale_sender_session(
    db: &DatabaseConnection,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
) -> bool {
    if target.is_telegram_forum_topic() {
        return false;
    }
    let Ok(ctx) = sender_context_service::get_or_create(db, channel_id, sender_id).await else {
        return false;
    };
    if ctx.current_connection_id.is_some() || ctx.current_conversation_id.is_some() {
        return false;
    }
    let stale = {
        let mut guard = bridge.lock().await;
        let Some(connection_id) = guard
            .find_by_sender(channel_id, sender_id)
            .filter(|s| !s.target.is_telegram_forum_topic())
            .map(|s| s.connection_id.clone())
        else {
            return false;
        };
        guard.remove(&connection_id);
        connection_id
    };
    tracing::warn!(
        channel_id,
        connection = %stale,
        "[ChatChannel] dropped a bridge session the sender context no longer routes to"
    );
    let _ = conn_mgr.cancel(db, &stale).await;
    true
}

/// Respawn the agent on a general-chat sender's persisted conversation and
/// send `req.text` into it — the direct-chat twin of
/// [`resume_topic_binding_and_send_followup`].
async fn resume_sender_session_and_send_followup(
    req: FollowupRequest<'_>,
    conversation_id: i32,
) -> RichMessage {
    let conv = match conversation_service::get_by_id(req.db, conversation_id).await {
        Ok(conv) => conv,
        Err(_) => {
            let _ = sender_context_service::clear_session(req.db, req.channel_id, req.sender_id)
                .await;
            return RichMessage::info(i18n::conversation_not_found(req.lang));
        }
    };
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
        text: req.text,
        take_chat: true,
        voice_reply_lang: req.voice_reply_lang.clone(),
        lang: req.lang,
    };
    match send_turn_to_conversation(&chat, &conv, turn).await {
        Ok(_) => RichMessage::info(i18n::message_sent(req.lang)),
        Err(message) => message,
    }
}

/// One prompt for a conversation, as a given sender of a channel.
pub(crate) struct ConversationTurn<'a> {
    pub channel_id: i32,
    pub sender_id: &'a str,
    pub target: &'a ChannelMessageTarget,
    pub text: &'a str,
    /// Move the sender's chat there, so the answer comes out in its thread.
    pub take_chat: bool,
    pub voice_reply_lang: Option<String>,
    pub lang: Lang,
}

/// Resume (or reuse) `conv`'s agent and send it one turn. Returns the
/// connection it went to; the error is what to tell the chat.
pub(crate) async fn send_turn_to_conversation(
    chat: &RelayChat<'_>,
    conv: &DbConversationSummary,
    turn: ConversationTurn<'_>,
) -> Result<String, RichMessage> {
    let (connection_id, folder) = spawn_chat_connection_for_conversation(
        chat.db,
        conv,
        turn.channel_id,
        turn.sender_id,
        turn.target,
        chat.conn_mgr,
        chat.emitter,
        chat.data_dir,
    )
    .await
    .map_err(|e| RichMessage::error(topic_resume_failed(turn.lang, conv.id, &e)))?;

    if turn.take_chat {
        let session = ActiveSession {
            channel_id: turn.channel_id,
            sender_id: turn.sender_id.to_string(),
            target: turn.target.clone(),
            conversation_id: conv.id,
            connection_id: connection_id.clone(),
            agent_type: conv.agent_type,
            content_buffer: String::new(),
            tool_calls: Vec::new(),
            tool_call_inputs: std::collections::HashMap::new(),
            delegation_rendered: std::collections::HashSet::new(),
            last_flushed: Instant::now(),
            pending_prompt: None,
            permission_pending: None,
            pending_voice_reply_lang: turn.voice_reply_lang,
        };
        chat.bridge
            .lock()
            .await
            .register(connection_id.clone(), session);
        let _ = sender_context_service::update_session(
            chat.db,
            turn.channel_id,
            turn.sender_id,
            Some(conv.id),
            Some(connection_id.clone()),
        )
        .await;
    }

    let sent = send_chat_prompt_linked(
        chat.db,
        chat.conn_mgr,
        &connection_id,
        folder.id,
        conv.id,
        turn.text,
        false,
    )
    .await;
    match sent {
        Ok(()) => Ok(connection_id),
        // Someone else is mid-turn on this conversation: queue behind it.
        Err(crate::acp::error::AcpError::TurnInProgress) if turn.take_chat => {
            queue_chat_prompt(chat.bridge, chat.conn_mgr, &connection_id, turn.text, turn.lang)
                .await;
            Ok(connection_id)
        }
        Err(e) => {
            if turn.take_chat {
                chat.bridge.lock().await.remove(&connection_id);
            }
            // A turn in flight belongs to someone else: leave it running.
            if !matches!(e, crate::acp::error::AcpError::TurnInProgress) {
                let _ = chat.conn_mgr.cancel(chat.db, &connection_id).await;
            }
            Err(RichMessage::error(format!(
                "{}{e}",
                i18n::failed_to_send_message_label(turn.lang)
            )))
        }
    }
}

// ── Quota failover (Telegram) ──

/// A pending "continue with the successor?" offer. Telegram caps
/// `callback_data` at 64 bytes, so buttons carry only a short id into this
/// in-memory table (offers die with the process, which is fine: after a
/// restart the user simply writes again).
#[derive(Debug, Clone)]
pub(crate) struct FailoverOffer {
    channel_id: i32,
    sender_id: String,
    source_conversation_id: i32,
    primary: (AgentType, String),
    alternative: Option<(AgentType, String)>,
    /// The rest of the fallback chain (Hermes and the others), tried when the two
    /// on offer cannot start.
    rest: Vec<(AgentType, String)>,
    created_at: Instant,
}

fn failover_offers() -> &'static std::sync::Mutex<(u64, std::collections::HashMap<u64, FailoverOffer>)>
{
    static OFFERS: std::sync::OnceLock<
        std::sync::Mutex<(u64, std::collections::HashMap<u64, FailoverOffer>)>,
    > = std::sync::OnceLock::new();
    OFFERS.get_or_init(|| std::sync::Mutex::new((0, std::collections::HashMap::new())))
}

const FAILOVER_OFFER_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// What to do about a conversation whose agent just ran out of tokens.
pub enum FailoverProposal {
    /// A successor exists: the buttons to offer (or follow, in automatic mode),
    /// plus when the soonest recorded limit lifts (for the relay-cap fallback).
    Offer {
        message: InteractiveMessage,
        earliest_reset: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// Nothing to do: an offer for this conversation is already pending, or the
    /// successor could not be computed.
    Skip,
    /// No agent can take the conversation (all out of quota): wait, once, for
    /// `earliest_reset`.
    NoSuccessor {
        earliest_reset: Option<chrono::DateTime<chrono::Utc>>,
    },
}

/// Build the offer message for a conversation whose agent just ran out of
/// tokens: the best measured successor (and runner-up) from
/// `phantom_successor_core`, as buttons. [`FailoverProposal::NoSuccessor`]
/// when there is none — the caller must then say so instead of staying silent.
pub async fn failover_offer_message(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    source_conversation_id: i32,
    agent_type: AgentType,
    hit: &crate::acp::model_limits::LimitHit,
    lang: Lang,
) -> FailoverProposal {
    {
        let Ok(guard) = failover_offers().lock() else {
            return FailoverProposal::Skip;
        };
        if guard.1.values().any(|o| {
            o.source_conversation_id == source_conversation_id
                && o.created_at.elapsed() < FAILOVER_OFFER_TTL
        }) {
            return FailoverProposal::Skip;
        }
    }
    // The model that failed, so the successor never lands on it again (an
    // account limit rules out the whole agent regardless).
    let failing_model = conversation::Entity::find_by_id(source_conversation_id)
        .one(db)
        .await
        .ok()
        .flatten()
        .and_then(|c| c.model);
    let Ok(response) = crate::commands::phantom_successor::phantom_successor_core(
        db,
        agent_type,
        failing_model.as_deref(),
        Some(source_conversation_id),
    )
    .await
    else {
        return FailoverProposal::Skip;
    };
    let earliest_reset = response.earliest_reset.or(hit.resets_at);
    let Some(successor) = response.successor else {
        return FailoverProposal::NoSuccessor { earliest_reset };
    };
    let Some(message) = build_failover_offer(
        channel_id,
        sender_id,
        source_conversation_id,
        agent_type,
        hit,
        lang,
        successor,
        response.runner_up,
        response.fallbacks,
    ) else {
        return FailoverProposal::Skip;
    };
    FailoverProposal::Offer {
        message,
        earliest_reset,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_failover_offer(
    channel_id: i32,
    sender_id: &str,
    source_conversation_id: i32,
    agent_type: AgentType,
    hit: &crate::acp::model_limits::LimitHit,
    lang: Lang,
    successor: crate::models::phantom::PhantomSuccessorCandidate,
    runner_up: Option<crate::models::phantom::PhantomSuccessorCandidate>,
    fallbacks: Vec<crate::models::phantom::PhantomSuccessorCandidate>,
) -> Option<InteractiveMessage> {
    let primary_agent = parse_agent_type(&successor.agent_type)?;
    let alternative = runner_up.as_ref().and_then(|r| {
        parse_agent_type(&r.agent_type).map(|a| (a, r.model.clone(), r.reason.clone()))
    });

    let id = {
        let mut guard = failover_offers().lock().ok()?;
        guard.1.retain(|_, o| o.created_at.elapsed() < FAILOVER_OFFER_TTL);
        guard.0 += 1;
        let id = guard.0;
        guard.1.insert(
            id,
            FailoverOffer {
                channel_id,
                sender_id: sender_id.to_string(),
                source_conversation_id,
                primary: (primary_agent, successor.model.clone()),
                alternative: alternative.as_ref().map(|(a, m, _)| (*a, m.clone())),
                rest: fallbacks
                    .iter()
                    .filter_map(|c| Some((parse_agent_type(&c.agent_type)?, c.model.clone())))
                    .collect(),
                created_at: Instant::now(),
            },
        );
        id
    };

    let label = |agent: AgentType, model: &str| {
        let short = model.rsplit('/').next().unwrap_or(model);
        format!("{} · {short}", agent.as_wire())
    };
    let resets = hit
        .resets_hint
        .as_deref()
        .map(|h| format!(" ({h})"))
        .unwrap_or_default();
    let es = matches!(lang, Lang::Es);
    let mut body = if es {
        format!(
            "{} se quedó sin tokens{resets}.\nSugerencia medida: {} — {}\nSi continúo, abro una conversación nueva con el contexto completo de esta y sigo donde quedó.",
            agent_type.as_wire(),
            label(primary_agent, &successor.model),
            successor.reason
        )
    } else {
        format!(
            "{} ran out of tokens{resets}.\nMeasured suggestion: {} — {}\nIf I continue, a new conversation starts with this one's full context and picks up where it stopped.",
            agent_type.as_wire(),
            label(primary_agent, &successor.model),
            successor.reason
        )
    };
    let mut buttons = vec![MessageButton {
        id: format!("fo:{id}:go"),
        label: truncate_button_label(
            &format!(
                "{} {}",
                if es { "Continuar con" } else { "Continue with" },
                label(primary_agent, &successor.model)
            ),
            40,
        ),
        style: ButtonStyle::Primary,
    }];
    if let Some((alt_agent, alt_model, alt_reason)) = alternative.as_ref() {
        body.push_str(&format!(
            "\n{} {} — {}",
            if es { "Otra opción:" } else { "Other option:" },
            label(*alt_agent, alt_model),
            alt_reason
        ));
        buttons.push(MessageButton {
            id: format!("fo:{id}:alt"),
            label: truncate_button_label(&label(*alt_agent, alt_model), 40),
            style: ButtonStyle::Default,
        });
    }
    buttons.push(MessageButton {
        id: format!("fo:{id}:wait"),
        label: if es { "Esperar" } else { "Wait" }.to_string(),
        style: ButtonStyle::Default,
    });
    Some(InteractiveMessage {
        base: RichMessage::info(body).with_title(if es {
            "Sin tokens"
        } else {
            "Out of tokens"
        }),
        buttons,
        callback_context: serde_json::json!({ "kind": "failover" }),
    })
}

/// Who to try, in order: the pressed choice, then the other one on offer, then the
/// rest of the chain (Hermes and the others, one per agent) — never the agent that
/// just failed, and never a spent Claude. The chain is what keeps a relay from
/// giving up after Antigravity and Gemini (15 dic).
fn successor_candidates(
    offer: &FailoverOffer,
    chosen: (AgentType, String),
    failed_agent: Option<AgentType>,
    claude_spent: bool,
) -> Vec<(AgentType, String)> {
    let other = std::iter::once(offer.primary.clone())
        .chain(offer.alternative.clone())
        .filter(|c| *c != chosen && Some(c.0) != failed_agent);
    let mut out: Vec<(AgentType, String)> = std::iter::once(chosen.clone())
        .chain(other)
        .filter(|c| !(claude_spent && c.0 == AgentType::ClaudeCode))
        .collect();
    for c in &offer.rest {
        if Some(c.0) == failed_agent
            || (claude_spent && c.0 == AgentType::ClaudeCode)
            || out.iter().any(|o| o.0 == c.0)
        {
            continue;
        }
        out.push(c.clone());
    }
    out
}

/// Start the successor of `offer` and give it the context. When the chosen
/// agent cannot start, the other one on offer is tried; when neither can, the
/// chat stays on the original conversation instead of a dead one.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_successor(
    offer: FailoverOffer,
    chosen: (AgentType, String),
    meter: crate::commands::phantom_successor::ClaudeMeter,
    links: &[super::relay_return::RelayLink],
    db: &DatabaseConnection,
    target: &ChannelMessageTarget,
    manager: &ChatChannelManager,
    conn_mgr: &ConnectionManager,
    emitter: &EventEmitter,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
    prefix: &str,
    data_dir: &Path,
) -> CommandMessageResult {
    let es = matches!(lang, Lang::Es);
    let (channel_id, sender_id) = (offer.channel_id, offer.sender_id.as_str());
    let source = offer.source_conversation_id;
    let origin = super::relay_return::origin_of(links, source);
    // A relay that did nothing has nothing to hand over: use the original, not
    // a handoff wrapped inside another.
    let handoff_from = if origin != source
        && super::relay_return::work_of(db, &[source]).await.is_empty()
    {
        origin
    } else {
        source
    };

    // Retire the exhausted session; its conversation stays in history.
    if let Ok(Some(old)) = command_session_ref(db, bridge, channel_id, sender_id, target).await {
        let _ = conn_mgr.cancel(db, &old.connection_id).await;
        bridge.lock().await.remove(&old.connection_id);
    }
    let _ = sender_context_service::clear_session(db, channel_id, sender_id).await;

    let failed_agent = conversation_service::get_by_id(db, source)
        .await
        .ok()
        .map(|c| c.agent_type);
    let candidates = successor_candidates(&offer, chosen, failed_agent, meter.exhausted);
    let mut tried = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let failure = match crate::commands::phantom_handoff::prepare_handoff(db, handoff_from).await {
        Ok(context) => {
            let title = format!(
                "{} #{source} · {}",
                if es { "Relevo de" } else { "Handoff of" },
                context.source_title.as_deref().unwrap_or("")
            );
            let mut failure = String::new();
            for (agent_type, model) in candidates {
                // An agent whose breaker opened (or whose quota ran out) while this
                // very chain was being tried is skipped, not retried.
                let live = crate::acp::model_limits::load_all(db).await;
                if let Some(limit) =
                    crate::acp::model_limits::account_limit(&live, &agent_type.as_wire())
                {
                    tracing::warn!(
                        target: "codeg_lib::chat_channel",
                        "[respaldo] se salta {}: {}",
                        agent_type.as_wire(),
                        limit.message
                    );
                    skipped.push(format!(
                        "{} ({})",
                        super::relay_return::agent_name(agent_type),
                        limit.message
                    ));
                    continue;
                }
                tried.push(super::relay_return::agent_name(agent_type));
                let result = handle_task_with(
                    db,
                    &context.prompt,
                    channel_id,
                    sender_id,
                    target,
                    manager,
                    conn_mgr,
                    emitter,
                    bridge,
                    lang,
                    prefix,
                    data_dir,
                    None,
                    TaskOverrides {
                        agent_type: Some(agent_type),
                        model: Some(model),
                        folder_id: Some(context.folder_id),
                        title: Some(truncate_title(&title)),
                        discard_on_failure: true,
                    },
                )
                .await;
                if let Some(CommandPostAction::SendLinkedPrompt {
                    connection_id,
                    conversation_id,
                    ..
                }) =
                    result.post_action.as_ref()
                {
                    watch_for_stall(
                        db,
                        conn_mgr,
                        bridge,
                        connection_id.clone(),
                        *conversation_id,
                        agent_type,
                        channel_id,
                        sender_id.to_string(),
                        origin,
                    )
                    .await;
                }
                if result.post_action.is_some() {
                    return result;
                }
                // Only the agent failing to start counts against it, not a DB error
                // or a missing folder.
                if result
                    .message
                    .body
                    .starts_with(i18n::failed_to_start_agent_label(lang))
                {
                    crate::acp::agent_breaker::note_failure(
                        agent_type,
                        crate::acp::agent_breaker::FailureKind::SpawnFailed,
                    );
                }
                failure = result.message.body;
            }
            failure
        }
        Err(e) => e.to_string(),
    };

    let _ = sender_context_service::update_session(db, channel_id, sender_id, Some(origin), None)
        .await;
    let mut body = if es {
        format!(
            "No hay relevo disponible. El chat sigue en #{origin}: cuando su agente vuelva, \
             escriba y continúo ahí."
        )
    } else {
        format!(
            "No relay available. The chat stays on #{origin}: once its agent is back, write \
             and it continues there."
        )
    };
    if !tried.is_empty() {
        body.push_str(&format!(
            "\n{} {}.",
            if es { "No pudo arrancar:" } else { "Could not start:" },
            tried.join(", ")
        ));
    }
    if !skipped.is_empty() {
        body.push_str(&format!(
            "\n{} {}.",
            if es { "Fuera de la cadena:" } else { "Out of the chain:" },
            skipped.join("; ")
        ));
    }
    if !failure.is_empty() {
        body.push_str(&format!("\n{failure}"));
    }
    CommandMessageResult::current_target(RichMessage::error(body), target)
}

/// A relay whose connection never gets past `Connecting` is a hang, not work in
/// progress (15 dic: Antigravity #491 stayed `in_progress` for good). After
/// [`STALL_SECS`](crate::acp::agent_breaker::STALL_SECS) it opens the agent's
/// breaker, cancels the dead conversation and hands the chat back to the original
/// one, so nothing keeps spinning and the next relay skips that agent.
#[allow(clippy::too_many_arguments)]
async fn watch_for_stall(
    db: &DatabaseConnection,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    connection_id: String,
    conversation_id: i32,
    agent_type: AgentType,
    channel_id: i32,
    sender_id: String,
    origin: i32,
) {
    let Some(state) = conn_mgr.get_state(&connection_id).await else {
        return;
    };
    let (db, bridge) = (db.clone(), bridge.clone());
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(
            crate::acp::agent_breaker::STALL_SECS,
        ))
        .await;
        let status = state.read().await.status.clone();
        if !stalled_status(&status) {
            return;
        }
        tracing::warn!(
            target: "codeg_lib::chat_channel",
            "[respaldo] {} no pasó de {status:?} en {}s: se marca caído y el chat vuelve a #{origin}",
            agent_type.as_wire(),
            crate::acp::agent_breaker::STALL_SECS
        );
        crate::acp::agent_breaker::note_failure(
            agent_type,
            crate::acp::agent_breaker::FailureKind::Stalled,
        );
        let _ = conversation_service::update_status(
            &db,
            conversation_id,
            conversation::ConversationStatus::Cancelled,
        )
        .await;
        bridge.lock().await.remove(&connection_id);
        // Only if the chat is still on this relay: the user may have moved on.
        let still_here = sender_context_service::get_or_create(&db, channel_id, &sender_id)
            .await
            .map(|ctx| ctx.current_conversation_id == Some(conversation_id))
            .unwrap_or(false);
        if still_here {
            let _ = sender_context_service::update_session(
                &db,
                channel_id,
                &sender_id,
                Some(origin),
                None,
            )
            .await;
        }
    });
}

/// Whether a connection that is still here after the grace period never started.
fn stalled_status(status: &crate::acp::types::ConnectionStatus) -> bool {
    matches!(status, crate::acp::types::ConnectionStatus::Connecting)
}

/// Handle a `fo:<id>:go|alt|wait` button: on go/alt, close the exhausted
/// session and start the successor with the source conversation's full
/// context (it becomes the sender's active general chat).
#[allow(clippy::too_many_arguments)]
pub async fn handle_failover_callback(
    data: &str,
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    manager: &ChatChannelManager,
    conn_mgr: &ConnectionManager,
    emitter: &EventEmitter,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
    prefix: &str,
    data_dir: &Path,
) -> CommandMessageResult {
    let es = matches!(lang, Lang::Es);
    let mut parts = data.splitn(3, ':').skip(1);
    let (Some(id), Some(action)) = (
        parts.next().and_then(|s| s.parse::<u64>().ok()),
        parts.next(),
    ) else {
        return CommandMessageResult::current_target(RichMessage::info("?"), target);
    };
    let offer = failover_offers()
        .lock()
        .ok()
        .and_then(|mut g| g.1.remove(&id))
        .filter(|o| o.channel_id == channel_id && o.sender_id == sender_id);
    let Some(offer) = offer else {
        return CommandMessageResult::current_target(
            RichMessage::info(if es {
                "Esa propuesta ya no está vigente."
            } else {
                "That offer is no longer valid."
            }),
            target,
        );
    };
    let (agent_type, model) = match action {
        "go" => offer.primary.clone(),
        "alt" => match offer.alternative.clone() {
            Some(alt) => alt,
            None => offer.primary.clone(),
        },
        _ => {
            return CommandMessageResult::current_target(
                RichMessage::info(if es {
                    "De acuerdo, espero. Cuando se restablezca, sigue escribiendo aquí y continúo la misma conversación."
                } else {
                    "OK, waiting. Once the limit resets, keep writing here and I'll continue the same conversation."
                }),
                target,
            );
        }
    };

    start_successor(
        offer,
        (agent_type, model),
        super::relay_return::claude_meter().await,
        &super::relay_return::read_links(),
        db,
        target,
        manager,
        conn_mgr,
        emitter,
        bridge,
        lang,
        prefix,
        data_dir,
    )
    .await
}

// ── /endchat ──

/// End the general-chat conversation: stop its agent and forget it, so the
/// next plain message starts a fresh conversation. The conversation itself
/// stays in history (resumable with `/resume <id>`).
pub async fn handle_endchat(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    conn_mgr: &ConnectionManager,
    bridge: &Arc<Mutex<SessionBridge>>,
    lang: Lang,
) -> RichMessage {
    let session_ref = command_session_ref(db, bridge, channel_id, sender_id, target)
        .await
        .ok()
        .flatten();
    let had_conversation = general_chat_has_conversation(db, channel_id, sender_id).await;
    if let Some(session_ref) = session_ref.as_ref() {
        let _ = conn_mgr.cancel(db, &session_ref.connection_id).await;
        bridge.lock().await.remove(&session_ref.connection_id);
        if let Some(binding_id) = session_ref.binding_id {
            let _ = thread_binding_service::clear_connection(db, binding_id).await;
        }
    }
    // A bridge session left behind after its route was cleared from outside.
    let dropped_stale = session_ref.is_none()
        && drop_stale_sender_session(db, conn_mgr, bridge, channel_id, sender_id, target).await;
    let _ = sender_context_service::clear_session(db, channel_id, sender_id).await;
    let body = if session_ref.is_some() || had_conversation || dropped_stale {
        endchat_done(lang)
    } else {
        endchat_nothing(lang)
    };
    RichMessage::info(body)
}

fn endchat_done(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "Chat cerrado. Tu próximo mensaje empieza una conversación nueva.",
        _ => "Chat closed. Your next message starts a new conversation.",
    }
}

fn endchat_nothing(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "No hay un chat abierto. Escribe cualquier cosa para empezar uno.",
        _ => "There is no open chat. Write anything to start one.",
    }
}

async fn handle_topic_followup(req: FollowupRequest<'_>) -> RichMessage {
    let binding = match thread_binding_service::get_by_target(req.db, req.target).await {
        Ok(binding) => binding,
        Err(e) => {
            return RichMessage::error(format!(
                "{}{}",
                i18n::failed_to_load_context_label(req.lang),
                e
            ));
        }
    };

    let Some(binding) = binding else {
        return RichMessage::info(no_topic_session_use_task_or_resume(req.lang, req.prefix));
    };

    let bridge_session = {
        let guard = req.bridge.lock().await;
        guard
            .find_by_target(req.target)
            .map(|session| CommandSessionRef {
                connection_id: session.connection_id.clone(),
                conversation_id: Some(session.conversation_id),
                binding_id: Some(binding.id),
            })
    };

    if let Some(session_ref) = bridge_session {
        return send_followup_to_session(req, session_ref).await;
    }

    if let Some(connection_id) = binding.connection_id.as_deref() {
        let bridge_has_connection = {
            let guard = req.bridge.lock().await;
            guard.get(connection_id).is_some()
        };
        if bridge_has_connection {
            return send_followup_to_session(
                req,
                CommandSessionRef {
                    connection_id: connection_id.to_string(),
                    conversation_id: Some(binding.conversation_id),
                    binding_id: Some(binding.id),
                },
            )
            .await;
        }
        let _ = thread_binding_service::clear_connection(req.db, binding.id).await;
    }

    resume_topic_binding_and_send_followup(req, binding).await
}

async fn send_followup_to_session(
    req: FollowupRequest<'_>,
    session_ref: CommandSessionRef,
) -> RichMessage {
    let connection_id = session_ref.connection_id;
    {
        let bridge_guard = req.bridge.lock().await;
        if bridge_guard.get(&connection_id).is_none() {
            drop(bridge_guard);
            if let Some(binding_id) = session_ref.binding_id {
                let _ = thread_binding_service::clear_connection(req.db, binding_id).await;
            } else {
                let _ =
                    sender_context_service::clear_session(req.db, req.channel_id, req.sender_id)
                        .await;
            }
            return RichMessage::info(i18n::session_connection_lost(req.lang, req.prefix));
        }
    }

    if req.voice_reply_lang.is_some() {
        if let Some(session) = req.bridge.lock().await.get_mut(&connection_id) {
            session.pending_voice_reply_lang = req.voice_reply_lang.clone();
        }
    }

    if let Err(e) = send_chat_prompt(req.conn_mgr, &connection_id, req.text).await {
        if matches!(e, crate::acp::error::AcpError::TurnInProgress) {
            return queue_chat_prompt(req.bridge, req.conn_mgr, &connection_id, req.text, req.lang)
                .await;
        }
        if let crate::acp::error::AcpError::PromptDenied(reason) = &e {
            return prompt_denied_message(req.lang, reason);
        }
        req.bridge.lock().await.remove(&connection_id);
        if let Some(binding_id) = session_ref.binding_id {
            let _ = thread_binding_service::clear_connection(req.db, binding_id).await;
        } else {
            let _ =
                sender_context_service::clear_session(req.db, req.channel_id, req.sender_id).await;
        }
        return RichMessage::error(format!(
            "{}{}",
            i18n::failed_to_send_message_label(req.lang),
            e
        ));
    }

    RichMessage::info(i18n::message_sent(req.lang))
}

async fn resume_topic_binding_and_send_followup(
    req: FollowupRequest<'_>,
    binding: chat_channel_thread_binding::Model,
) -> RichMessage {
    let conv = match conversation_service::get_by_id(req.db, binding.conversation_id).await {
        Ok(conv) => conv,
        Err(_) => return RichMessage::info(i18n::conversation_not_found(req.lang)),
    };
    let (connection_id, folder) = match spawn_chat_connection_for_conversation(
        req.db,
        &conv,
        req.channel_id,
        req.sender_id,
        req.target,
        req.conn_mgr,
        req.emitter,
        req.data_dir,
    )
    .await
    {
        Ok(started) => started,
        Err(e) => return RichMessage::error(topic_resume_failed(req.lang, conv.id, &e)),
    };

    let session = ActiveSession {
        channel_id: req.channel_id,
        sender_id: req.sender_id.to_string(),
        target: req.target.clone(),
        conversation_id: conv.id,
        connection_id: connection_id.clone(),
        agent_type: conv.agent_type,
        content_buffer: String::new(),
        tool_calls: Vec::new(),
        tool_call_inputs: std::collections::HashMap::new(),
        delegation_rendered: std::collections::HashSet::new(),
        last_flushed: Instant::now(),
        pending_prompt: None,
        permission_pending: None,
        pending_voice_reply_lang: req.voice_reply_lang.clone(),
    };
    req.bridge
        .lock()
        .await
        .register(connection_id.clone(), session);

    if let Err(e) = thread_binding_service::upsert_for_target(
        req.db,
        req.target,
        "telegram",
        conv.id,
        Some(connection_id.clone()),
        req.sender_id,
        conv.title.clone(),
    )
    .await
    {
        let _ = req.conn_mgr.cancel(req.db, &connection_id).await;
        req.bridge.lock().await.remove(&connection_id);
        return RichMessage::error(format!("Failed to bind topic: {e}"));
    }

    let _ = sender_context_service::update_folder(
        req.db,
        req.channel_id,
        req.sender_id,
        Some(conv.folder_id),
    )
    .await;

    if let Err(e) = send_chat_prompt_linked(
        req.db,
        req.conn_mgr,
        &connection_id,
        folder.id,
        conv.id,
        req.text,
        // Resuming an existing conversation, not a new session — the
        // preamble (feature: general-chat instruction) only applies to a
        // session's very first prompt.
        false,
    )
    .await
    {
        // Refused by an extension: nothing changed, and the reply says why.
        // The topic lets go of the connection as on any failure, so the next
        // message resumes afresh through a linked send (its admission names
        // the conversation and folder again); the topic stays bound. Only a
        // connection still untouched — started for this resume — is
        // cancelled: one the resume reused (a tab's, an earlier chat
        // session's) may be running someone else's turn.
        if let crate::acp::error::AcpError::PromptDenied(reason) = &e {
            let untouched = unused_session(req.conn_mgr, &connection_id).await.is_some();
            req.bridge.lock().await.remove(&connection_id);
            let _ = thread_binding_service::clear_connection(req.db, binding.id).await;
            if untouched {
                let _ = req.conn_mgr.cancel(req.db, &connection_id).await;
            }
            return prompt_denied_message(req.lang, reason);
        }
        // With extensions on, a message refused on a busy reused connection
        // comes back here on its next try (above, the topic let go of the
        // connection): a turn still running there is someone else's, so it
        // is not stopped — the topic lets go again and the user retries, as
        // on a busy follow-up. Extensions off: as it always was.
        if matches!(e, crate::acp::error::AcpError::TurnInProgress)
            && crate::acp::prompt_admission::enabled()
        {
            req.bridge.lock().await.remove(&connection_id);
            let _ = thread_binding_service::clear_connection(req.db, binding.id).await;
            return RichMessage::info(i18n::agent_busy_retry(req.lang).to_string());
        }
        req.bridge.lock().await.remove(&connection_id);
        let _ = thread_binding_service::clear_connection(req.db, binding.id).await;
        let _ = req.conn_mgr.cancel(req.db, &connection_id).await;
        return RichMessage::error(format!(
            "{}{}",
            i18n::failed_to_send_message_label(req.lang),
            e
        ));
    }

    RichMessage::info(i18n::message_sent(req.lang))
}

// ── /resume (list recent) ──

async fn list_recent_sessions(db: &DatabaseConnection, lang: Lang, prefix: &str) -> RichMessage {
    let recent = match conversation::Entity::find()
        .filter(conversation::Column::DeletedAt.is_null())
        .order_by_desc(conversation::Column::CreatedAt)
        .limit(10)
        .all(db)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            return RichMessage {
                title: Some(i18n::query_failed_title(lang).to_string()),
                body: e.to_string(),
                fields: Vec::new(),
                level: MessageLevel::Error,
            };
        }
    };

    if recent.is_empty() {
        return RichMessage::info(i18n::no_conversations_found(lang))
            .with_title(i18n::recent_conversations_title(lang));
    }

    let mut body = String::new();
    for conv in &recent {
        let title = conv.title.as_deref().unwrap_or(i18n::untitled(lang));
        let agent = &conv.agent_type;
        let time = conv.created_at.format("%m-%d %H:%M");
        body.push_str(&format!("#{} [{}] {} ({})\n", conv.id, agent, title, time,));
    }

    body.push_str(&format!("\n{}", i18n::recent_resume_hint(lang, prefix)));

    RichMessage::info(body.trim_end()).with_title(i18n::recent_conversations_title(lang))
}

async fn has_active_topic_session(
    db: &DatabaseConnection,
    bridge: &Arc<Mutex<SessionBridge>>,
    target: &ChannelMessageTarget,
) -> bool {
    if !target.is_telegram_forum_topic() {
        return false;
    }

    let binding = thread_binding_service::get_by_target(db, target)
        .await
        .ok()
        .flatten();

    {
        let guard = bridge.lock().await;
        if guard.find_by_target(target).is_some() {
            return true;
        }
        if let Some(binding) = &binding {
            if let Some(connection_id) = binding.connection_id.as_deref() {
                if guard.get(connection_id).is_some() {
                    return true;
                }
            }
        }
    }

    false
}

async fn command_session_ref(
    db: &DatabaseConnection,
    bridge: &Arc<Mutex<SessionBridge>>,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
) -> Result<Option<CommandSessionRef>, crate::db::error::DbError> {
    if target.is_telegram_forum_topic() {
        let binding = thread_binding_service::get_by_target(db, target).await?;
        let bridge_session = {
            let guard = bridge.lock().await;
            guard
                .find_by_target(target)
                .map(|session| CommandSessionRef {
                    connection_id: session.connection_id.clone(),
                    conversation_id: Some(session.conversation_id),
                    binding_id: binding.as_ref().map(|b| b.id),
                })
        };
        if bridge_session.is_some() {
            return Ok(bridge_session);
        }

        return Ok(binding.and_then(|b| {
            let conversation_id = b.conversation_id;
            let binding_id = b.id;
            b.connection_id.map(|connection_id| CommandSessionRef {
                connection_id,
                conversation_id: Some(conversation_id),
                binding_id: Some(binding_id),
            })
        }));
    }

    let ctx = sender_context_service::get_or_create(db, channel_id, sender_id).await?;
    Ok(ctx
        .current_connection_id
        .map(|connection_id| CommandSessionRef {
            connection_id,
            conversation_id: ctx.current_conversation_id,
            binding_id: None,
        }))
}

fn owner_label_for(channel_id: i32, sender_id: &str, target: &ChannelMessageTarget) -> String {
    if target.is_telegram_forum_topic() {
        let thread_key = target.thread_key.as_deref().unwrap_or_default();
        format!("chat_channel:{channel_id}:{sender_id}:thread:{thread_key}")
    } else {
        format!("chat_channel:{channel_id}:{sender_id}")
    }
}

fn truncate_topic_title(task_description: &str) -> String {
    let title = truncate_title(task_description);
    format!("Phantom: {title}").chars().take(128).collect()
}

/// Model + effort the router picks for a lead chat session on `agent_type`,
/// as spawn config values. Empty when the router has nothing for that agent,
/// so the agent's own default applies.
async fn lead_chat_config_values(
    db: &DatabaseConnection,
    agent_type: AgentType,
) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let routing = crate::acp::delegation::routing::DbRouting::new(db.clone());
    let Some(plan) = routing.plan_lead_chat(agent_type).await else {
        return values;
    };
    if let Some(model) = plan.model {
        values.insert(crate::acp::connection::MODEL_CATEGORY_CONFIG_KEY.to_string(), model);
    }
    if let Some(effort) = plan.effort {
        values.insert(crate::acp::connection::EFFORT_CATEGORY_CONFIG_KEY.to_string(), effort);
    }
    if let Some(info) = plan.info {
        tracing::info!(
            "[Router] lead chat on {}: {} effort {} ({})",
            info.agent_type, info.model, info.effort, info.reason
        );
    }
    values
}

async fn build_chat_session_runtime_env(
    db: &DatabaseConnection,
    agent_type: AgentType,
    session_id: Option<&str>,
    data_dir: &Path,
) -> Result<BTreeMap<String, String>, crate::acp::error::AcpError> {
    crate::commands::acp::build_session_runtime_env(
        &AppDatabase { conn: db.clone() },
        agent_type,
        session_id,
        data_dir,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn spawn_chat_connection_for_conversation(
    db: &DatabaseConnection,
    conv: &DbConversationSummary,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    conn_mgr: &ConnectionManager,
    emitter: &EventEmitter,
    data_dir: &Path,
) -> Result<(String, FolderDetail), String> {
    let folder = folder_service::get_folder_by_id(db, conv.folder_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| i18n::folder_not_found(Lang::En).to_string())?;
    let runtime_env =
        build_chat_session_runtime_env(db, conv.agent_type, conv.external_id.as_deref(), data_dir)
            .await
            .map_err(|e| e.to_string())?;
    let owner_label = owner_label_for(channel_id, sender_id, target);
    // The conversation's own stored selection is replayed (codeg#1179).
    let connection_id = crate::commands::acp::spawn_with_conversation_selection(
        conn_mgr,
        db,
        conv.agent_type,
        Some(folder.path.clone()),
        conv.external_id.clone(),
        runtime_env,
        owner_label,
        emitter.clone(),
        Some(conv.id),
        None,
        lead_chat_config_values(db, conv.agent_type).await,
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok((connection_id, folder))
}

/// Join `text` onto a queued prompt: queued messages go out together, oldest
/// first, as one prompt (the way Claude Code merges what you type mid-turn).
fn append_queued(queued: Option<String>, text: &str) -> String {
    match queued {
        Some(prev) if !prev.trim().is_empty() => format!("{prev}\n\n{text}"),
        _ => text.to_string(),
    }
}

/// A turn is in flight: queue `text` on the session instead of asking the user
/// to resend. The `TurnComplete` handler sends the queue as the next prompt.
async fn queue_chat_prompt(
    bridge: &Arc<Mutex<SessionBridge>>,
    conn_mgr: &ConnectionManager,
    connection_id: &str,
    text: &str,
    lang: Lang,
) -> RichMessage {
    {
        let mut guard = bridge.lock().await;
        let Some(session) = guard.get_mut(connection_id) else {
            return RichMessage::info(i18n::agent_busy_retry(lang).to_string());
        };
        session.pending_prompt = Some(append_queued(session.pending_prompt.take(), text));
    }
    // The turn may have ended between the rejected send and the queueing
    // above; then no TurnComplete is left to flush the queue, so try once now.
    let queued = bridge
        .lock()
        .await
        .get_mut(connection_id)
        .and_then(|s| s.pending_prompt.take());
    if let Some(prompt) = queued {
        match send_chat_prompt(conn_mgr, connection_id, &prompt).await {
            Ok(()) => return RichMessage::info(i18n::prompt_sent_from_queue(lang).to_string()),
            Err(_) => {
                // Still busy (or failing): keep it for the next TurnComplete,
                // ahead of anything queued meanwhile.
                if let Some(s) = bridge.lock().await.get_mut(connection_id) {
                    let later = s.pending_prompt.take();
                    s.pending_prompt = Some(match later {
                        Some(later) => append_queued(Some(prompt), &later),
                        None => prompt,
                    });
                }
            }
        }
    }
    RichMessage::info(i18n::prompt_queued(lang).to_string())
}

/// The session `connection_id` runs, while it is still untouched: no send
/// linked the connection to a row and no turn ran or runs on it. `Some` with
/// its session id (which the subscriber may already have bound the `/task`
/// row to, `SessionStarted`), or `Some(None)` before it has one; `None` once
/// anything used it, or when the connection is gone.
async fn unused_session(
    conn_mgr: &ConnectionManager,
    connection_id: &str,
) -> Option<Option<String>> {
    let state = conn_mgr.get_state(connection_id).await?;
    let s = state.read().await;
    let unused = s.conversation_id.is_none() && !s.turn_in_flight && s.turns_completed == 0;
    let session = s.external_id.clone();
    drop(s);
    unused.then_some(session)
}

/// What the user is told when an extension refused their message (plan §7.3):
/// the refusal and its reason. Informational, like a busy turn — nothing was
/// sent and the session is untouched.
fn prompt_denied_message(lang: Lang, reason: &str) -> RichMessage {
    RichMessage::info(format!("{}{reason}", i18n::prompt_denied_label(lang)))
}

async fn send_chat_prompt(
    conn_mgr: &ConnectionManager,
    connection_id: &str,
    text: &str,
) -> Result<(), crate::acp::error::AcpError> {
    conn_mgr
        .send_prompt(
            connection_id,
            vec![PromptInputBlock::Text {
                text: text.to_string(),
            }],
            crate::acp::prompt_admission::PromptSource::chat_channel(),
        )
        .await
        .and_then(crate::acp::types::PromptSendOutcome::into_result)
        .map(|_| ())
}

async fn send_chat_prompt_linked(
    db: &DatabaseConnection,
    conn_mgr: &ConnectionManager,
    connection_id: &str,
    folder_id: i32,
    conversation_id: i32,
    text: &str,
    inject_chat_preamble: bool,
) -> Result<(), crate::acp::error::AcpError> {
    let mut blocks = Vec::with_capacity(2);
    // Instructions first, in natural reading order, so the agent sees them
    // before the user's ask. Wrapped in its own markers (see
    // `chat_preamble`) so a title fallback derived from this prompt never
    // shows the preamble instead of the user's real request.
    if inject_chat_preamble {
        blocks.push(PromptInputBlock::Text {
            text: super::chat_preamble::wrap_chat_preamble(),
        });
    }
    blocks.push(PromptInputBlock::Text {
        text: text.to_string(),
    });
    conn_mgr
        .send_prompt_linked_with_message_id(
            &AppDatabase { conn: db.clone() },
            connection_id,
            blocks,
            Some(folder_id),
            Some(conversation_id),
            None,
            None,
            crate::acp::prompt_admission::PromptSource::chat_channel(),
        )
        .await
        .and_then(crate::acp::types::PromptSendOutcome::into_result)
        .map(|_| ())
}

fn topic_has_active_session(lang: Lang, prefix: &str) -> String {
    match lang {
        Lang::ZhCn | Lang::ZhTw => {
            format!("当前 topic 已有活跃会话。请继续发送 follow-up，或先使用 {prefix}cancel。")
        }
        _ => format!(
            "This topic already has an active session. Send a follow-up or use {prefix}cancel first."
        ),
    }
}

fn no_topic_session_use_task_or_resume(lang: Lang, prefix: &str) -> String {
    match lang {
        Lang::ZhCn | Lang::ZhTw => {
            format!("当前 topic 尚未绑定会话。使用 {prefix}task <描述> 开始，或 {prefix}resume <id> 恢复。")
        }
        _ => format!(
            "This topic is not bound to a session. Use {prefix}task <description> or {prefix}resume <id>."
        ),
    }
}

fn topic_create_failed(lang: Lang, detail: &str) -> String {
    match lang {
        Lang::ZhCn | Lang::ZhTw => format!(
            "创建 Telegram topic 失败：{detail}\n请确认当前 chat 是 forum supergroup，且 bot 拥有管理 topics 权限。"
        ),
        _ => format!(
            "Failed to create Telegram topic: {detail}\nMake sure this chat is a forum supergroup and the bot can manage topics."
        ),
    }
}

fn topic_resume_failed(lang: Lang, conversation_id: i32, detail: &str) -> String {
    match lang {
        Lang::ZhCn | Lang::ZhTw => {
            format!("当前 topic 已绑定会话 #{conversation_id}，但恢复 agent 失败：{detail}")
        }
        _ => format!(
            "This topic is bound to conversation #{conversation_id}, but failed to resume the agent: {detail}"
        ),
    }
}

fn general_topic_task_created_message(
    lang: Lang,
    agent_type: AgentType,
    conversation_id: i32,
    folder_name: &str,
) -> RichMessage {
    let body = match lang {
        Lang::ZhCn | Lang::ZhTw => {
            format!(
                "已创建新 topic 并启动任务：[{}] #{} @ {}",
                agent_type, conversation_id, folder_name
            )
        }
        _ => format!(
            "Created a new topic and started task: [{}] #{} @ {}",
            agent_type, conversation_id, folder_name
        ),
    };
    RichMessage::info(body).with_title(i18n::task_started_title(lang))
}

fn callback_expired_or_invalid(lang: Lang, prefix: &str) -> String {
    match lang {
        Lang::ZhCn | Lang::ZhTw => {
            format!("这个按钮已失效。请重新发送 {prefix}folder 或 {prefix}agent。")
        }
        _ => format!("This button is no longer valid. Send {prefix}folder or {prefix}agent again."),
    }
}

fn truncate_button_label(label: &str, max_chars: usize) -> String {
    if label.chars().count() <= max_chars {
        label.to_string()
    } else {
        let mut truncated: String = label.chars().take(max_chars.saturating_sub(3)).collect();
        truncated.push_str("...");
        truncated
    }
}

// ── Helpers ──

fn agent_type_to_string(at: AgentType) -> String {
    serde_json::to_value(at)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

fn parse_agent_type(name: &str) -> Option<AgentType> {
    let trimmed = name.trim();
    // Custom agents are `custom:<registry-id>` and their ids legitimately
    // contain `-` (`custom:qwen-code`), which the built-in normalization below
    // would mangle. Accept both the full wire form and the bare id shown in the
    // agent list — but only for ids the user has actually registered:
    // `AgentType::from_wire` validates the slug's SHAPE, not its existence, so
    // without this gate any typo would resolve to a phantom agent.
    let custom_candidate = trimmed
        .strip_prefix(crate::models::agent::CUSTOM_AGENT_WIRE_PREFIX)
        .unwrap_or(trimmed);
    if crate::acp::custom_registry::is_registered(custom_candidate) {
        if let Some(custom) = AgentType::custom(custom_candidate) {
            return Some(custom);
        }
    }
    // Built-in names are snake_case; accept the spaced/dashed spellings a user
    // is likely to type ("Claude Code", "claude-code").
    let normalized = trimmed.to_lowercase().replace([' ', '-'], "_");
    match AgentType::from_wire(&normalized) {
        Some(agent) if !agent.is_custom() => Some(agent),
        _ => None,
    }
}

/// Resolve which agent a `/task` invocation should spawn: the sender's own
/// pick, else the folder's configured default, else the chat channel's
/// `default_agent_type` (see [`channel_default_agent_type`]) — which itself
/// falls back to `claude_code`, so this always resolves to something now.
/// Feature: a brand new sender with nothing configured "starts on
/// claude_code" rather than being told to pick an agent first.
fn resolve_agent_type(
    sender_agent: &Option<String>,
    folder_default: &Option<AgentType>,
    channel_default: AgentType,
) -> AgentType {
    if let Some(ref at_str) = sender_agent {
        if let Some(at) = parse_agent_type(at_str) {
            return at;
        }
    }
    folder_default.unwrap_or(channel_default)
}

/// The chat channel's configured default lead agent (`config_json.default_agent_type`),
/// falling back to `claude_code` when the key is absent, blank, or unparsable —
/// which covers every channel that predates this setting.
/// Whether this channel works as a general chat: plain text with no active
/// session starts a new one instead of showing the help card. Telegram
/// channels default to it; `"general_chat": false` in `config_json` restores
/// the command-only behavior.
pub(crate) async fn is_general_chat_channel(db: &DatabaseConnection, channel_id: i32) -> bool {
    let Some(channel) = chat_channel_service::get_by_id(db, channel_id).await.ok().flatten()
    else {
        return false;
    };
    channel.channel_type == "telegram" && general_chat_enabled(&channel.config_json)
}

fn general_chat_enabled(config_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(config_json)
        .ok()
        .and_then(|v| v.get("general_chat")?.as_bool())
        .unwrap_or(true)
}

/// Folder a general-chat sender starts in when they never ran `/folder`:
/// `default_folder_path` from the channel config, else the user's home. The
/// folder row is created if missing and stored as the sender's current folder.
async fn general_chat_default_folder(
    db: &DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
) -> Option<i32> {
    if !is_general_chat_channel(db, channel_id).await {
        return None;
    }
    let channel = chat_channel_service::get_by_id(db, channel_id).await.ok().flatten()?;
    let path = serde_json::from_str::<serde_json::Value>(&channel.config_json)
        .ok()
        .and_then(|v| v.get("default_folder_path")?.as_str().map(str::to_string))
        .filter(|p| std::path::Path::new(p).is_dir())
        .or_else(|| dirs::home_dir().map(|h| h.to_string_lossy().to_string()))?;
    let folder = folder_service::ensure_folder_for_path(db, &path).await.ok()?;
    let _ = sender_context_service::update_folder(db, channel_id, sender_id, Some(folder.id)).await;
    Some(folder.id)
}

fn channel_default_agent_type(config_json: &str) -> AgentType {
    serde_json::from_str::<serde_json::Value>(config_json)
        .ok()
        .and_then(|v| v.get("default_agent_type")?.as_str().map(str::to_string))
        .and_then(|s| parse_agent_type(&s))
        .unwrap_or(AgentType::ClaudeCode)
}

fn truncate_title(s: &str) -> String {
    if s.chars().count() <= 80 {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(77).collect();
        format!("{truncated}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::connection::ConnectionCommand;
    use crate::chat_channel::session_bridge::PendingPermission;
    use crate::db::service::{agent_setting_service, chat_channel_service, sender_context_service};
    use crate::db::test_helpers::{fresh_in_memory_db, seed_conversation, seed_folder};

    async fn seed_chat_channel(db: &crate::db::AppDatabase) -> i32 {
        chat_channel_service::create(
            &db.conn,
            "Telegram test".to_string(),
            "telegram".to_string(),
            serde_json::json!({ "chat_id": "-100123", "topic_mode": true }).to_string(),
            true,
            false,
            None,
        )
        .await
        .expect("seed chat channel")
        .id
    }

    #[tokio::test]
    async fn callback_folder_selection_updates_sender_context() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-callback-folder").await;

        let message = handle_callback(
            &db.conn,
            &format!("cfg:folder:{folder_id}"),
            channel_id,
            "sender-1",
            Lang::En,
            "/",
        )
        .await;
        let ctx = sender_context_service::get_or_create(&db.conn, channel_id, "sender-1")
            .await
            .expect("context");

        assert_eq!(ctx.current_folder_id, Some(folder_id));
        assert_eq!(message.title.as_deref(), Some("Folder Selected"));
    }

    #[tokio::test]
    async fn callback_agent_selection_updates_sender_context() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;

        let message = handle_callback(
            &db.conn,
            "cfg:agent:codex",
            channel_id,
            "sender-1",
            Lang::En,
            "/",
        )
        .await;
        let ctx = sender_context_service::get_or_create(&db.conn, channel_id, "sender-1")
            .await
            .expect("context");

        assert_eq!(ctx.current_agent_type.as_deref(), Some("codex"));
        assert_eq!(message.title.as_deref(), Some("Agent Selected"));
    }

    #[tokio::test]
    async fn folder_picker_button_label_separates_index_and_name() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        seed_folder(&db, "/tmp/codeg-picker-label").await;

        let message = handle_folder_picker(&db.conn, channel_id, "sender-1", Lang::En, "/").await;
        let SessionCommandMessage::Interactive(message) = message else {
            panic!("folder picker should return interactive message");
        };

        assert_eq!(message.buttons[0].label, "1. codeg-picker-label");
    }

    #[tokio::test]
    async fn sessions_in_general_topic_do_not_mark_sender_context_session_current() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-general").await;
        let legacy_conv = seed_conversation(&db, folder_id, AgentType::Codex).await;
        let _other_conv = seed_conversation(&db, folder_id, AgentType::OpenCode).await;
        sender_context_service::update_folder(&db.conn, channel_id, "sender-1", Some(folder_id))
            .await
            .expect("folder context");
        sender_context_service::update_session(
            &db.conn,
            channel_id,
            "sender-1",
            Some(legacy_conv),
            Some("legacy-connection".to_string()),
        )
        .await
        .expect("session context");

        let message = handle_sessions(
            &db.conn,
            channel_id,
            "sender-1",
            &ChannelMessageTarget::telegram_general(channel_id, "-100123"),
            Lang::En,
            "/",
        )
        .await;

        assert!(!message.body.contains("[*]"));
    }

    #[tokio::test]
    async fn sessions_in_forum_topic_mark_bound_conversation_not_sender_context() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-bound").await;
        let legacy_conv = seed_conversation(&db, folder_id, AgentType::Codex).await;
        let topic_conv = seed_conversation(&db, folder_id, AgentType::OpenCode).await;
        sender_context_service::update_folder(&db.conn, channel_id, "sender-1", Some(folder_id))
            .await
            .expect("folder context");
        sender_context_service::update_session(
            &db.conn,
            channel_id,
            "sender-1",
            Some(legacy_conv),
            Some("legacy-connection".to_string()),
        )
        .await
        .expect("session context");
        let target = ChannelMessageTarget::telegram_forum_topic(channel_id, "-100123", "2");
        thread_binding_service::upsert_for_target(
            &db.conn,
            &target,
            "telegram",
            topic_conv,
            Some("topic-connection".to_string()),
            "sender-1",
            Some("Topic session".to_string()),
        )
        .await
        .expect("thread binding");

        let message =
            handle_sessions(&db.conn, channel_id, "sender-1", &target, Lang::En, "/").await;

        assert!(message.body.contains(&format!("(#{topic_conv}) [*]")));
        assert!(!message.body.contains(&format!("(#{legacy_conv}) [*]")));
    }

    #[tokio::test]
    async fn resume_rejects_active_topic_even_for_same_conversation() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-resume-active").await;
        let conv_id = seed_conversation(&db, folder_id, AgentType::Codex).await;
        let target = ChannelMessageTarget::telegram_forum_topic(channel_id, "-100123", "2");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        bridge.lock().await.register(
            "active-connection".to_string(),
            ActiveSession {
                channel_id,
                sender_id: "sender-1".to_string(),
                target: target.clone(),
                conversation_id: conv_id,
                connection_id: "active-connection".to_string(),
                agent_type: AgentType::Codex,
                content_buffer: String::new(),
                tool_calls: Vec::new(),
                tool_call_inputs: std::collections::HashMap::new(),
                delegation_rendered: std::collections::HashSet::new(),
                last_flushed: Instant::now(),
                pending_prompt: None,
                permission_pending: None,
                pending_voice_reply_lang: None,
            },
        );

        let message = handle_resume(
            &db.conn,
            &conv_id.to_string(),
            channel_id,
            "sender-1",
            &target,
            &ChatChannelManager::new(),
            &ConnectionManager::new(),
            &EventEmitter::Noop,
            &bridge,
            Lang::En,
            "/",
            std::path::Path::new("/tmp/codeg-topic-resume-data"),
        )
        .await;

        assert!(message.body.contains("already has an active session"));
        assert_eq!(bridge.lock().await.all_sessions().count(), 1);
    }

    #[tokio::test]
    async fn permission_response_clears_stale_topic_binding_connection() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-stale-permission").await;
        let conv_id = seed_conversation(&db, folder_id, AgentType::Codex).await;
        let target = ChannelMessageTarget::telegram_forum_topic(channel_id, "-100123", "2");
        let binding = thread_binding_service::upsert_for_target(
            &db.conn,
            &target,
            "telegram",
            conv_id,
            Some("missing-connection".to_string()),
            "sender-1",
            Some("Topic session".to_string()),
        )
        .await
        .expect("thread binding");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));

        let message = handle_permission_response(
            true,
            false,
            &db.conn,
            channel_id,
            "sender-1",
            &target,
            &ConnectionManager::new(),
            &bridge,
            Lang::En,
        )
        .await;
        let refreshed = thread_binding_service::get_by_target(&db.conn, &target)
            .await
            .expect("load binding")
            .expect("binding exists");

        assert_eq!(refreshed.id, binding.id);
        assert!(refreshed.connection_id.is_none());
        assert!(message.body.contains("No active session"));
    }

    #[tokio::test]
    async fn task_uses_agent_settings_before_spawning() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-disabled-agent").await;
        sender_context_service::update_folder(&db.conn, channel_id, "sender-1", Some(folder_id))
            .await
            .expect("folder context");
        sender_context_service::update_agent(
            &db.conn,
            channel_id,
            "sender-1",
            Some("codex".to_string()),
        )
        .await
        .expect("agent context");
        agent_setting_service::ensure_defaults(
            &db.conn,
            &[agent_setting_service::AgentDefaultInput {
                agent_type: AgentType::Codex,
                registry_id: "codex".to_string(),
                default_sort_order: 0,
            }],
        )
        .await
        .expect("agent defaults");
        agent_setting_service::update(
            &db.conn,
            AgentType::Codex,
            agent_setting_service::AgentSettingsUpdate {
                enabled: false,
                env_json: None,
                binding: crate::db::service::agent_setting_service::ProviderBindingColumns::none(),
            },
        )
        .await
        .expect("disable agent");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");

        let result = handle_task(
            &db.conn,
            "use saved model config",
            channel_id,
            "sender-1",
            &target,
            &ChatChannelManager::new(),
            &ConnectionManager::new(),
            &EventEmitter::Noop,
            &bridge,
            Lang::En,
            "/",
            std::path::Path::new("/tmp/codeg-topic-disabled-agent-data"),
            None,
        )
        .await;

        assert!(result.message.body.contains("disabled in settings"));
        assert_eq!(bridge.lock().await.all_sessions().count(), 0);
    }

    #[tokio::test]
    async fn linked_chat_prompt_enqueues_initial_task_prompt() {
        let db = fresh_in_memory_db().await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-linked-prompt").await;
        let conv_id = seed_conversation(&db, folder_id, AgentType::OpenCode).await;
        let conn_mgr = ConnectionManager::new();
        let mut rx = conn_mgr
            .insert_test_connection_live(
                "conn-linked",
                AgentType::OpenCode,
                Some(std::path::PathBuf::from("/tmp/codeg-topic-linked-prompt")),
                EventEmitter::Noop,
            )
            .await;

        send_chat_prompt_linked(
            &db.conn,
            &conn_mgr,
            "conn-linked",
            folder_id,
            conv_id,
            "first task prompt",
            false,
        )
        .await
        .expect("linked prompt send");

        let command = rx.recv().await.expect("prompt command");
        let ConnectionCommand::Prompt { blocks, .. } = command else {
            panic!("expected prompt command");
        };
        assert!(matches!(
            &blocks[0],
            PromptInputBlock::Text { text } if text == "first task prompt"
        ));
    }

    #[tokio::test]
    async fn linked_chat_prompt_prepends_chat_preamble_as_its_own_block_when_requested() {
        let db = fresh_in_memory_db().await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-linked-preamble").await;
        let conv_id = seed_conversation(&db, folder_id, AgentType::OpenCode).await;
        let conn_mgr = ConnectionManager::new();
        let mut rx = conn_mgr
            .insert_test_connection_live(
                "conn-linked-preamble",
                AgentType::OpenCode,
                Some(std::path::PathBuf::from("/tmp/codeg-topic-linked-preamble")),
                EventEmitter::Noop,
            )
            .await;

        send_chat_prompt_linked(
            &db.conn,
            &conn_mgr,
            "conn-linked-preamble",
            folder_id,
            conv_id,
            "haz esto",
            true,
        )
        .await
        .expect("linked prompt send");

        let command = rx.recv().await.expect("prompt command");
        let ConnectionCommand::Prompt { blocks, .. } = command else {
            panic!("expected prompt command");
        };
        assert_eq!(blocks.len(), 2, "preamble block + user text block");
        let PromptInputBlock::Text { text: preamble } = &blocks[0] else {
            panic!("expected text block");
        };
        assert!(crate::chat_channel::chat_preamble::contains_chat_preamble(
            preamble
        ));
        assert!(matches!(
            &blocks[1],
            PromptInputBlock::Text { text } if text == "haz esto"
        ));
    }

    #[tokio::test]
    async fn topic_followup_uses_active_bound_session() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-followup-active").await;
        let conv_id = seed_conversation(&db, folder_id, AgentType::OpenCode).await;
        let target = ChannelMessageTarget::telegram_forum_topic(channel_id, "-100123", "2");
        thread_binding_service::upsert_for_target(
            &db.conn,
            &target,
            "telegram",
            conv_id,
            Some("conn-followup".to_string()),
            "sender-1",
            Some("Topic session".to_string()),
        )
        .await
        .expect("thread binding");
        let conn_mgr = ConnectionManager::new();
        let mut rx = conn_mgr
            .insert_test_connection_live(
                "conn-followup",
                AgentType::OpenCode,
                Some(std::path::PathBuf::from("/tmp/codeg-topic-followup-active")),
                EventEmitter::Noop,
            )
            .await;
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        bridge.lock().await.register(
            "conn-followup".to_string(),
            ActiveSession {
                channel_id,
                sender_id: "sender-1".to_string(),
                target: target.clone(),
                conversation_id: conv_id,
                connection_id: "conn-followup".to_string(),
                agent_type: AgentType::OpenCode,
                content_buffer: String::new(),
                tool_calls: Vec::new(),
                tool_call_inputs: std::collections::HashMap::new(),
                delegation_rendered: std::collections::HashSet::new(),
                last_flushed: Instant::now(),
                pending_prompt: None,
                permission_pending: None,
                pending_voice_reply_lang: None,
            },
        );

        let message = handle_followup(FollowupRequest {
            db: &db.conn,
            text: "continue task",
            channel_id,
            sender_id: "sender-1",
            target: &target,
            conn_mgr: &conn_mgr,
            emitter: &EventEmitter::Noop,
            bridge: &bridge,
            data_dir: std::path::Path::new("/tmp/codeg-topic-followup-data"),
            lang: Lang::En,
            prefix: "/",
            voice_reply_lang: None,
        })
        .await;

        assert_eq!(message.body, i18n::message_sent(Lang::En));
        let command = rx.recv().await.expect("prompt command");
        let ConnectionCommand::Prompt { blocks, .. } = command else {
            panic!("expected prompt command");
        };
        assert!(matches!(
            &blocks[0],
            PromptInputBlock::Text { text } if text == "continue task"
        ));
    }

    #[test]
    fn parses_builtin_agent_names_in_the_spellings_users_type() {
        assert_eq!(parse_agent_type("claude_code"), Some(AgentType::ClaudeCode));
        assert_eq!(parse_agent_type("claude-code"), Some(AgentType::ClaudeCode));
        assert_eq!(parse_agent_type("Claude Code"), Some(AgentType::ClaudeCode));
        assert_eq!(parse_agent_type("  codex  "), Some(AgentType::Codex));
        assert_eq!(parse_agent_type("not-an-agent"), None);
    }

    #[test]
    fn parses_custom_agents_without_mangling_dashes_in_their_ids() {
        // `hydrate` publishes a process-global map; share the registry's own
        // lock so this can't race the custom-registry tests.
        let _guard = crate::acp::custom_registry::hydrate_test_guard();
        let def = crate::acp::custom_registry::CustomAgentDef {
            registry_id: "chat-cmd-qwen-code".into(),
            name: "Qwen Code".into(),
            description: String::new(),
            version: "0.21.0".into(),
            distribution_kind: crate::acp::custom_registry::CustomDistributionKind::Npx,
            spec: crate::acp::custom_registry::CustomAgentSpec {
                npx: Some(crate::acp::custom_registry::NpxSpec {
                    package: "@qwen-code/qwen-code@0.21.0".into(),
                    cmd: Some("qwen".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            icon_url: None,
            skills_shared_store: false,
            skills_dir: None,
            source: Default::default(),
            version_probe: None,
            supports_mcp: true,
        };
        crate::acp::custom_registry::hydrate(std::slice::from_ref(&def));

        let expected = AgentType::custom("chat-cmd-qwen-code").unwrap();
        // Full wire form, and the bare id as shown in the agent list. The old
        // `-` → `_` normalization would have produced an unregistered id.
        assert_eq!(
            parse_agent_type("custom:chat-cmd-qwen-code"),
            Some(expected)
        );
        assert_eq!(parse_agent_type("chat-cmd-qwen-code"), Some(expected));
        // Underscore spelling is NOT the registered id, and the built-in
        // normalization must not invent a phantom custom agent from it.
        assert_eq!(parse_agent_type("chat_cmd_qwen_code"), None);
        // An unregistered id is unknown, not a silently-accepted agent —
        // `AgentType::custom` validates a slug's shape, never its existence.
        assert_eq!(parse_agent_type("custom:never-registered"), None);
        assert_eq!(parse_agent_type("never-registered"), None);

        crate::acp::custom_registry::hydrate(&[]);
        assert_eq!(parse_agent_type("chat-cmd-qwen-code"), None);
    }

    // ── default lead agent (feature: per-channel default_agent_type) ──

    #[test]
    fn resolve_agent_type_prefers_the_senders_own_pick() {
        let resolved = resolve_agent_type(
            &Some("codex".to_string()),
            &Some(AgentType::OpenCode),
            AgentType::Cursor,
        );
        assert_eq!(resolved, AgentType::Codex);
    }

    #[test]
    fn resolve_agent_type_falls_back_to_folder_default_over_channel_default() {
        let resolved = resolve_agent_type(&None, &Some(AgentType::OpenCode), AgentType::Cursor);
        assert_eq!(resolved, AgentType::OpenCode);
    }

    #[test]
    fn resolve_agent_type_falls_back_to_channel_default_when_nothing_else_is_set() {
        // This is the "new sender, nothing configured" case: it always
        // resolves now instead of surfacing a "no agent selected" error.
        let resolved = resolve_agent_type(&None, &None, AgentType::ClaudeCode);
        assert_eq!(resolved, AgentType::ClaudeCode);
    }

    #[test]
    fn resolve_agent_type_ignores_an_unparsable_sender_agent_string() {
        let resolved = resolve_agent_type(
            &Some("not-a-real-agent".to_string()),
            &Some(AgentType::OpenCode),
            AgentType::Cursor,
        );
        assert_eq!(resolved, AgentType::OpenCode);
    }

    #[tokio::test]
    async fn general_chat_conversation_survives_until_endchat() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-general-chat-endchat").await;
        let conv_id = seed_conversation(&db, folder_id, AgentType::ClaudeCode).await;

        // A restart drops the connection but keeps the conversation.
        sender_context_service::update_session(&db.conn, channel_id, "u1", Some(conv_id), None)
            .await
            .unwrap();
        assert!(general_chat_has_conversation(&db.conn, channel_id, "u1").await);

        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        let conn_mgr = ConnectionManager::new();
        let target = ChannelMessageTarget::channel(channel_id);
        let msg = handle_endchat(
            &db.conn, channel_id, "u1", &target, &conn_mgr, &bridge, Lang::Es,
        )
        .await;
        assert!(msg.body.contains("Chat cerrado"));
        assert!(!general_chat_has_conversation(&db.conn, channel_id, "u1").await);

        let again = handle_endchat(
            &db.conn, channel_id, "u1", &target, &conn_mgr, &bridge, Lang::Es,
        )
        .await;
        assert!(again.body.contains("No hay un chat abierto"));
    }

    #[tokio::test]
    async fn failover_callback_waits_and_rejects_stale_offers() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let target = ChannelMessageTarget::channel(channel_id);
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        let conn_mgr = ConnectionManager::new();
        let manager = ChatChannelManager::new();
        let data_dir = std::env::temp_dir();

        let id = {
            let mut g = failover_offers().lock().unwrap();
            g.0 += 1;
            let id = g.0;
            g.1.insert(
                id,
                FailoverOffer {
                    channel_id,
                    sender_id: "u1".into(),
                    source_conversation_id: 1,
                    primary: (AgentType::OpenCode, "opencode/big-pickle".into()),
                    alternative: None,
                    rest: Vec::new(),
                    created_at: Instant::now(),
                },
            );
            id
        };

        let waited = handle_failover_callback(
            &format!("fo:{id}:wait"), &db.conn, channel_id, "u1", &target, &manager, &conn_mgr,
            &EventEmitter::Noop, &bridge, Lang::Es, "/", &data_dir,
        )
        .await;
        assert!(waited.message.body.contains("espero"));
        assert!(waited.post_action.is_none());

        // The offer was consumed: pressing again is reported as stale.
        let stale = handle_failover_callback(
            &format!("fo:{id}:go"), &db.conn, channel_id, "u1", &target, &manager, &conn_mgr,
            &EventEmitter::Noop, &bridge, Lang::Es, "/", &data_dir,
        )
        .await;
        assert!(stale.message.body.contains("ya no está vigente"));
    }

    #[test]
    fn general_chat_is_on_by_default_and_can_be_turned_off() {
        assert!(general_chat_enabled(r#"{"chat_id":"1"}"#));
        assert!(general_chat_enabled("not json"));
        assert!(!general_chat_enabled(r#"{"chat_id":"1","general_chat":false}"#));
    }

    #[test]
    fn channel_default_agent_type_defaults_to_claude_code_when_key_absent() {
        let config = serde_json::json!({ "chat_id": "-100123", "topic_mode": true }).to_string();
        assert_eq!(channel_default_agent_type(&config), AgentType::ClaudeCode);
    }

    #[test]
    fn channel_default_agent_type_respects_an_explicit_value() {
        let config = serde_json::json!({
            "chat_id": "-100123",
            "default_agent_type": "codex",
        })
        .to_string();
        assert_eq!(channel_default_agent_type(&config), AgentType::Codex);
    }

    #[test]
    fn channel_default_agent_type_falls_back_on_garbage_config() {
        assert_eq!(channel_default_agent_type("not json"), AgentType::ClaudeCode);
        let config = serde_json::json!({ "default_agent_type": "not-a-real-agent" }).to_string();
        assert_eq!(channel_default_agent_type(&config), AgentType::ClaudeCode);
    }

    // ── voice-originated turns are flagged for a voice reply ──

    #[tokio::test]
    async fn followup_from_a_voice_note_marks_the_session_for_a_voice_reply() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-topic-followup-voice").await;
        let conv_id = seed_conversation(&db, folder_id, AgentType::OpenCode).await;
        let target = ChannelMessageTarget::telegram_forum_topic(channel_id, "-100123", "3");
        thread_binding_service::upsert_for_target(
            &db.conn,
            &target,
            "telegram",
            conv_id,
            Some("conn-voice-followup".to_string()),
            "sender-1",
            Some("Topic session".to_string()),
        )
        .await
        .expect("thread binding");
        let conn_mgr = ConnectionManager::new();
        let _rx = conn_mgr
            .insert_test_connection_live(
                "conn-voice-followup",
                AgentType::OpenCode,
                Some(std::path::PathBuf::from("/tmp/codeg-topic-followup-voice")),
                EventEmitter::Noop,
            )
            .await;
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        bridge.lock().await.register(
            "conn-voice-followup".to_string(),
            ActiveSession {
                channel_id,
                sender_id: "sender-1".to_string(),
                target: target.clone(),
                conversation_id: conv_id,
                connection_id: "conn-voice-followup".to_string(),
                agent_type: AgentType::OpenCode,
                content_buffer: String::new(),
                tool_calls: Vec::new(),
                tool_call_inputs: std::collections::HashMap::new(),
                delegation_rendered: std::collections::HashSet::new(),
                last_flushed: Instant::now(),
                pending_prompt: None,
                permission_pending: None,
                pending_voice_reply_lang: None,
            },
        );

        let message = handle_followup(FollowupRequest {
            db: &db.conn,
            text: "transcribed from voice",
            channel_id,
            sender_id: "sender-1",
            target: &target,
            conn_mgr: &conn_mgr,
            emitter: &EventEmitter::Noop,
            bridge: &bridge,
            data_dir: std::path::Path::new("/tmp/codeg-topic-followup-voice-data"),
            lang: Lang::En,
            prefix: "/",
            voice_reply_lang: Some("es".to_string()),
        })
        .await;

        assert_eq!(message.body, i18n::message_sent(Lang::En));
        let guard = bridge.lock().await;
        let session = guard.get("conn-voice-followup").expect("session");
        assert_eq!(session.pending_voice_reply_lang.as_deref(), Some("es"));
    }

    #[test]
    fn queued_messages_are_joined_oldest_first() {
        assert_eq!(append_queued(None, "uno"), "uno");
        assert_eq!(append_queued(Some("  ".into()), "uno"), "uno");
        assert_eq!(append_queued(Some("uno".into()), "dos"), "uno\n\ndos");
    }

    // ── upstream: one-time permission answers from the chat ──

    /// One option of a permission request, as `connection.rs` passes it on:
    /// the agent's own id and name, the kind normalized.
    fn permission_option(option_id: &str, name: &str, kind: &str) -> PermissionOptionInfo {
        PermissionOptionInfo {
            option_id: option_id.into(),
            name: name.into(),
            kind: kind.into(),
            meta: None,
        }
    }

    /// claude-agent-acp 0.91.0's options for a call the Claude CLI marks
    /// `defaultToNo`: `declineFirstOptionOrder` puts the rejection first, so
    /// the first option turns the call away and the last allows it for good.
    fn decline_first_options() -> Vec<PermissionOptionInfo> {
        vec![
            permission_option("reject", "No", "reject_once"),
            permission_option("allow-once", "Yes", "allow_once"),
            permission_option(
                "allow-with-updates",
                "Yes, and don't ask again",
                "allow_always",
            ),
        ]
    }

    /// A sender whose live session has a permission request with `options`
    /// waiting on it. Returns the receiving end of the session's commands.
    async fn pending_permission_session(
        db: &crate::db::AppDatabase,
        options: Vec<PermissionOptionInfo>,
    ) -> (
        i32,
        ChannelMessageTarget,
        ConnectionManager,
        tokio::sync::mpsc::Receiver<ConnectionCommand>,
        Arc<Mutex<SessionBridge>>,
    ) {
        let channel_id = seed_chat_channel(db).await;
        let folder_id = seed_folder(db, "/tmp/codeg-chat-permission").await;
        let conv_id = seed_conversation(db, folder_id, AgentType::ClaudeCode).await;
        sender_context_service::update_session(
            &db.conn,
            channel_id,
            "sender-1",
            Some(conv_id),
            Some("conn-permission".to_string()),
        )
        .await
        .expect("sender session");
        let conn_mgr = ConnectionManager::new();
        let rx = conn_mgr
            .insert_test_connection_live(
                "conn-permission",
                AgentType::ClaudeCode,
                None,
                EventEmitter::Noop,
            )
            .await;
        let target = ChannelMessageTarget::channel(channel_id);
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        bridge.lock().await.register(
            "conn-permission".to_string(),
            ActiveSession {
                channel_id,
                sender_id: "sender-1".to_string(),
                target: target.clone(),
                conversation_id: conv_id,
                connection_id: "conn-permission".to_string(),
                agent_type: AgentType::ClaudeCode,
                content_buffer: String::new(),
                tool_calls: Vec::new(),
                tool_call_inputs: std::collections::HashMap::new(),
                delegation_rendered: std::collections::HashSet::new(),
                last_flushed: Instant::now(),
                pending_prompt: None,
                pending_voice_reply_lang: None,
                permission_pending: Some(PendingPermission {
                    request_id: "req-1".to_string(),
                    tool_description: "Bash: rm -rf build".to_string(),
                    options,
                    sent_message_id: None,
                }),
            },
        );
        (channel_id, target, conn_mgr, rx, bridge)
    }

    /// The option the session was answered with, if it was answered.
    fn answered_option(rx: &mut tokio::sync::mpsc::Receiver<ConnectionCommand>) -> Option<String> {
        match rx.try_recv() {
            Ok(ConnectionCommand::RespondPermission {
                request_id,
                option_id,
                origin,
                reply: _,
            }) => {
                assert_eq!(origin, PermissionAnswerOrigin::ChatChannel);
                assert_eq!(request_id, "req-1");
                Some(option_id)
            }
            Ok(_) => panic!("expected a permission response"),
            Err(_) => None,
        }
    }

    /// Plays the connection for the answer `/approve` or `/deny` sends: waits
    /// for it, settles it as `settlement`, and returns its option. The command
    /// waits for the settlement, so this runs beside it (`tokio::join!`).
    async fn settle_answer(
        rx: &mut tokio::sync::mpsc::Receiver<ConnectionCommand>,
        settlement: crate::acp::ext_permission::PermissionSettlement,
    ) -> Option<String> {
        match rx.recv().await {
            Some(ConnectionCommand::RespondPermission {
                request_id,
                option_id,
                origin,
                reply,
            }) => {
                assert_eq!(origin, PermissionAnswerOrigin::ChatChannel);
                assert_eq!(request_id, "req-1");
                let _ = reply.send(settlement);
                Some(option_id)
            }
            Some(_) => panic!("expected a permission response"),
            None => None,
        }
    }

    async fn pending_request_id(bridge: &Arc<Mutex<SessionBridge>>) -> Option<String> {
        bridge
            .lock()
            .await
            .get("conn-permission")
            .and_then(|s| s.permission_pending.as_ref())
            .map(|p| p.request_id.clone())
    }

    #[tokio::test]
    async fn deny_rejects_once_when_the_rejection_leads() {
        // Picked by position, `/deny` took the last option — here the one that
        // allows the call for good, so saying no wrote a standing yes.
        let db = fresh_in_memory_db().await;
        let (channel_id, target, conn_mgr, mut rx, bridge) =
            pending_permission_session(&db, decline_first_options()).await;

        let (_, answered) = tokio::join!(
            handle_permission_response(
                false,
                false,
                &db.conn,
                channel_id,
                "sender-1",
                &target,
                &conn_mgr,
                &bridge,
                Lang::En,
            ),
            settle_answer(
                &mut rx,
                crate::acp::ext_permission::PermissionSettlement::Settled
            ),
        );

        assert_eq!(answered.as_deref(), Some("reject"));
        assert_eq!(pending_request_id(&bridge).await, None);
    }

    #[tokio::test]
    async fn approve_allows_once_when_the_rejection_leads() {
        // Picked by position, `/approve` took the first option — here the
        // rejection.
        let db = fresh_in_memory_db().await;
        let (channel_id, target, conn_mgr, mut rx, bridge) =
            pending_permission_session(&db, decline_first_options()).await;

        let (_, answered) = tokio::join!(
            handle_permission_response(
                true,
                false,
                &db.conn,
                channel_id,
                "sender-1",
                &target,
                &conn_mgr,
                &bridge,
                Lang::En,
            ),
            settle_answer(
                &mut rx,
                crate::acp::ext_permission::PermissionSettlement::Settled
            ),
        );

        assert_eq!(answered.as_deref(), Some("allow-once"));
        assert_eq!(pending_request_id(&bridge).await, None);
    }

    #[tokio::test]
    async fn approve_always_that_did_not_settle_turns_nothing_on() {
        // The request was answered first in codeg (or withdrawn) before the
        // command reached it: `/approve always` took no effect, so neither
        // does the auto-approve it would have switched on.
        let db = fresh_in_memory_db().await;
        let (channel_id, target, conn_mgr, mut rx, bridge) =
            pending_permission_session(&db, decline_first_options()).await;

        let (reply, answered) = tokio::join!(
            handle_permission_response(
                true,
                true,
                &db.conn,
                channel_id,
                "sender-1",
                &target,
                &conn_mgr,
                &bridge,
                Lang::En,
            ),
            settle_answer(
                &mut rx,
                crate::acp::ext_permission::PermissionSettlement::NotFound
            ),
        );

        assert_eq!(answered.as_deref(), Some("allow-once"));
        assert_eq!(reply.body, i18n::no_pending_permission(Lang::En));
        let ctx = sender_context_service::get_or_create(&db.conn, channel_id, "sender-1")
            .await
            .unwrap();
        assert!(!ctx.auto_approve);
    }

    #[tokio::test]
    async fn approve_always_grants_nothing_standing() {
        // `/approve always` turns on codeg's own auto-approve for this sender;
        // it never asks the agent to remember the call. With no allow-once
        // option on offer, the request stays where it was — for the card in
        // codeg, or for `/deny` — and auto-approve stays off.
        let db = fresh_in_memory_db().await;
        let options = vec![
            permission_option(
                "allow-with-updates",
                "Yes, and don't ask again",
                "allow_always",
            ),
            permission_option("reject", "No", "reject_once"),
        ];
        let (channel_id, target, conn_mgr, mut rx, bridge) =
            pending_permission_session(&db, options).await;

        let reply = handle_permission_response(
            true,
            true,
            &db.conn,
            channel_id,
            "sender-1",
            &target,
            &conn_mgr,
            &bridge,
            Lang::En,
        )
        .await;

        assert_eq!(answered_option(&mut rx), None);
        assert_eq!(pending_request_id(&bridge).await.as_deref(), Some("req-1"));
        assert_eq!(reply.body, i18n::no_allow_once_option(Lang::En));
        let ctx = sender_context_service::get_or_create(&db.conn, channel_id, "sender-1")
            .await
            .unwrap();
        assert!(!ctx.auto_approve);
    }

    #[tokio::test]
    async fn deny_sets_no_standing_rejection() {
        // A `reject_always` writes a rule into the agent's settings as surely
        // as an `allow_always`; `/deny` asked for neither.
        let db = fresh_in_memory_db().await;
        let options = vec![
            permission_option("allow-once", "Yes", "allow_once"),
            permission_option("reject-always", "No, and don't ask again", "reject_always"),
        ];
        let (channel_id, target, conn_mgr, mut rx, bridge) =
            pending_permission_session(&db, options).await;

        let reply = handle_permission_response(
            false,
            false,
            &db.conn,
            channel_id,
            "sender-1",
            &target,
            &conn_mgr,
            &bridge,
            Lang::En,
        )
        .await;

        assert_eq!(answered_option(&mut rx), None);
        assert_eq!(pending_request_id(&bridge).await.as_deref(), Some("req-1"));
        assert_eq!(reply.body, i18n::no_reject_once_option(Lang::En));
    }

    fn stale_session(channel_id: i32, target: &ChannelMessageTarget, conn: &str) -> ActiveSession {
        ActiveSession {
            channel_id,
            sender_id: "sender-1".to_string(),
            target: target.clone(),
            conversation_id: 1,
            connection_id: conn.to_string(),
            agent_type: AgentType::OpenCode,
            content_buffer: String::new(),
            tool_calls: Vec::new(),
            tool_call_inputs: std::collections::HashMap::new(),
            delegation_rendered: std::collections::HashSet::new(),
            last_flushed: Instant::now(),
            pending_prompt: None,
            permission_pending: None,
            pending_voice_reply_lang: None,
        }
    }

    #[tokio::test]
    async fn stale_bridge_session_is_dropped_when_sender_context_was_cleared() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        bridge
            .lock()
            .await
            .register("conn-stale".to_string(), stale_session(channel_id, &target, "conn-stale"));
        let conn_mgr = ConnectionManager::new();

        let dropped = drop_stale_sender_session(
            &db.conn, &conn_mgr, &bridge, channel_id, "sender-1", &target,
        )
        .await;

        assert!(dropped);
        assert!(bridge.lock().await.find_by_sender(channel_id, "sender-1").is_none());
        let again = drop_stale_sender_session(
            &db.conn, &conn_mgr, &bridge, channel_id, "sender-1", &target,
        )
        .await;
        assert!(!again);
    }

    #[tokio::test]
    async fn live_sender_session_is_kept() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");
        sender_context_service::update_session(
            &db.conn,
            channel_id,
            "sender-1",
            None,
            Some("conn-live".to_string()),
        )
        .await
        .expect("sender context");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        bridge
            .lock()
            .await
            .register("conn-live".to_string(), stale_session(channel_id, &target, "conn-live"));

        let dropped = drop_stale_sender_session(
            &db.conn,
            &ConnectionManager::new(),
            &bridge,
            channel_id,
            "sender-1",
            &target,
        )
        .await;

        assert!(!dropped);
        assert!(bridge.lock().await.find_by_sender(channel_id, "sender-1").is_some());
    }

    #[tokio::test]
    async fn forum_topic_sessions_are_never_dropped_as_stale() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let target = ChannelMessageTarget::telegram_forum_topic(channel_id, "-100123", "2");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));
        bridge
            .lock()
            .await
            .register("conn-topic".to_string(), stale_session(channel_id, &target, "conn-topic"));

        let dropped = drop_stale_sender_session(
            &db.conn,
            &ConnectionManager::new(),
            &bridge,
            channel_id,
            "sender-1",
            &target,
        )
        .await;

        assert!(!dropped);
        assert!(bridge.lock().await.find_by_sender(channel_id, "sender-1").is_some());
    }

    #[test]
    fn the_fallback_successor_is_never_the_failed_agent_nor_a_spent_claude() {
        let claude = (AgentType::ClaudeCode, "opus".to_string());
        let codex = (AgentType::Codex, "gpt".to_string());
        let open = (AgentType::OpenCode, "free".to_string());
        let offered = |a: &(AgentType, String), b: &(AgentType, String)| FailoverOffer {
            channel_id: 1,
            sender_id: "s".to_string(),
            source_conversation_id: 1,
            primary: a.clone(),
            alternative: Some(b.clone()),
            rest: Vec::new(),
            created_at: Instant::now(),
        };
        let pick = |chosen: &(AgentType, String), offer, spent| {
            successor_candidates(&offer, chosen.clone(), Some(AgentType::OpenCode), spent)
        };

        assert_eq!(
            pick(&codex, offered(&codex, &open), false),
            vec![codex.clone()]
        );
        assert_eq!(
            pick(&codex, offered(&claude, &codex), false),
            vec![codex.clone(), claude.clone()]
        );
        assert_eq!(
            pick(&claude, offered(&claude, &codex), true),
            vec![codex.clone()]
        );
        // The button the user pressed is honoured, whatever the agent.
        assert_eq!(pick(&open, offered(&codex, &open), false)[0], open);
    }

    #[test]
    fn the_chain_continues_with_hermes_after_the_two_on_offer() {
        let gemini = (AgentType::Gemini, "gemini-3.5-flash-lite".to_string());
        let anti = (AgentType::Antigravity, "gemini-3.8-flash-high".to_string());
        let hermes = (AgentType::Hermes, "openrouter:nvidia/nemotron-3-ultra-550b-a55b:free".to_string());
        let open = (AgentType::OpenCode, "free".to_string());
        let offer = FailoverOffer {
            channel_id: 1,
            sender_id: "s".to_string(),
            source_conversation_id: 1,
            primary: gemini.clone(),
            alternative: Some(anti.clone()),
            rest: vec![hermes.clone(), open.clone(), gemini.clone()],
            created_at: Instant::now(),
        };
        // OpenCode just ran out: it is skipped; Hermes follows the two on offer.
        let chain = successor_candidates(&offer, gemini.clone(), Some(AgentType::OpenCode), false);
        assert_eq!(chain, vec![gemini, anti, hermes]);
    }

    #[test]
    fn only_a_connection_stuck_connecting_counts_as_stalled() {
        use crate::acp::types::ConnectionStatus as C;
        assert!(stalled_status(&C::Connecting));
        for ok in [C::Connected, C::Prompting, C::Disconnected, C::Error] {
            assert!(!stalled_status(&ok), "{ok:?}");
        }
    }

    #[tokio::test]
    async fn a_successor_that_cannot_start_leaves_the_chat_on_the_original() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-successor-fails").await;
        let origin = seed_conversation(&db, folder_id, AgentType::ClaudeCode).await;
        let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");
        sender_context_service::update_session(
            &db.conn,
            channel_id,
            "sender-1",
            Some(origin),
            Some("conn-exhausted".to_string()),
        )
        .await
        .expect("sender context");
        // Not registered anywhere, so its spawn fails right away.
        let broken = AgentType::custom("phantom-test-missing").expect("custom agent id");
        let offer = FailoverOffer {
            channel_id,
            sender_id: "sender-1".to_string(),
            source_conversation_id: origin,
            primary: (broken, "some-model".to_string()),
            alternative: None,
            rest: Vec::new(),
            created_at: Instant::now(),
        };

        let result = start_successor(
            offer.clone(),
            offer.primary.clone(),
            crate::commands::phantom_successor::ClaudeMeter::default(),
            &[],
            &db.conn,
            &target,
            &ChatChannelManager::new(),
            &ConnectionManager::new(),
            &EventEmitter::Noop,
            &Arc::new(Mutex::new(SessionBridge::new())),
            Lang::Es,
            "/",
            std::path::Path::new("/tmp/codeg-successor-fails-data"),
        )
        .await;

        assert!(result.post_action.is_none());
        let body = &result.message.body;
        assert!(body.contains("No hay relevo disponible"), "{body}");
        assert!(body.contains(&format!("#{origin}")), "{body}");
        let ctx = sender_context_service::get_or_create(&db.conn, channel_id, "sender-1")
            .await
            .expect("ctx");
        assert_eq!(ctx.current_conversation_id, Some(origin));
        assert_eq!(ctx.current_connection_id, None);
        let all = conversation_service::list_all(&db.conn, None, None, None, None, None, false)
            .await
            .expect("list");
        assert_eq!(all.len(), 1, "no empty relay conversation is left behind");
    }

    #[test]
    fn a_refused_message_is_an_info_reply_with_the_extensions_reason() {
        let reply = prompt_denied_message(Lang::En, "no tickets in prompts");
        assert_eq!(reply.level, MessageLevel::Info);
        assert_eq!(
            reply.body,
            format!(
                "{}no tickets in prompts",
                i18n::prompt_denied_label(Lang::En)
            )
        );
    }
}
