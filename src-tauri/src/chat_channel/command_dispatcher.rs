use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sea_orm::DatabaseConnection;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

use super::agenda_tap;
use super::bexa_tap;
use super::command_handlers;
use super::forge_tap;
use super::i18n::{self, Lang};
use super::manager::ChatChannelManager;
use super::menu;
use super::permission_buttons;
use super::question_buttons;
use super::session_bridge::SessionBridge;
use super::session_commands;
use super::types::{
    ChannelMessageTarget, IncomingCommand, InteractiveMessage, RichMessage, SentMessageId,
};
use crate::acp::manager::ConnectionManager;
use crate::db::service::{app_metadata_service, chat_channel_message_log_service};
use crate::web::event_bridge::EventEmitter;

const COMMAND_PREFIX_KEY: &str = "chat_command_prefix";
const DEFAULT_COMMAND_PREFIX: &str = "/";
const MESSAGE_LANGUAGE_KEY: &str = "chat_message_language";
/// How often to refresh cached config from DB.
const CONFIG_CACHE_TTL_SECS: u64 = 30;

struct CommandConfigCache {
    prefix: String,
    lang: Lang,
    /// `None` until the first refresh, which is what forces one.
    ///
    /// This used to be a plain `Instant` seeded with
    /// `Instant::now() - Duration::from_secs(TTL + 1)`, which is a panic, not a
    /// saturating subtraction: `Sub<Duration> for Instant` is a `checked_sub`
    /// plus `expect`. On Windows an `Instant` is the QPC reading, i.e. time
    /// since boot, so starting codeg inside the first 31 seconds of a boot
    /// aborted the process here. codeg ships an autostart plugin, so launching
    /// at login is an ordinary case, and this runs inside a long-lived spawned
    /// task with nobody at the keyboard.
    last_refresh: Option<Instant>,
}

impl CommandConfigCache {
    fn new() -> Self {
        Self {
            prefix: DEFAULT_COMMAND_PREFIX.to_string(),
            lang: Lang::default(),
            // Force refresh on first use
            last_refresh: None,
        }
    }

    async fn refresh_if_needed(&mut self, db: &DatabaseConnection) {
        if self
            .last_refresh
            .is_some_and(|at| at.elapsed() < Duration::from_secs(CONFIG_CACHE_TTL_SECS))
        {
            return;
        }

        if let Ok(Some(val)) = app_metadata_service::get_value(db, COMMAND_PREFIX_KEY).await {
            self.prefix = val;
        }
        if let Ok(Some(val)) = app_metadata_service::get_value(db, MESSAGE_LANGUAGE_KEY).await {
            self.lang = Lang::from_str_lossy(&val);
        }

        self.last_refresh = Some(Instant::now());
    }
}

pub fn spawn_command_dispatcher(
    mut command_rx: mpsc::Receiver<IncomingCommand>,
    manager: ChatChannelManager,
    db_conn: DatabaseConnection,
    data_dir: PathBuf,
    conn_mgr: ConnectionManager,
    emitter: EventEmitter,
    bridge: Arc<Mutex<SessionBridge>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut config = CommandConfigCache::new();
        // `/approve` and `/deny` replies waiting for their connection to
        // settle the answer (see `DispatchResponse::settlement`). Each ends
        // when its connection settles or goes away; whatever is still
        // running when the dispatcher stops is aborted with it.
        let mut settling = tokio::task::JoinSet::new();

        while let Some(cmd) = command_rx.recv().await {
            while settling.try_join_next().is_some() {}
            let text = cmd.command_text.trim();

            // Bexa tap, off unless PHANTOM_BEXA_TAP=1 (see bexa_tap.rs). It runs before the
            // inbound log and the tracing of the text so that, when it takes the message, no
            // Bexa content reaches the database or the logs: only the fixed line NEXUS prints
            // is recorded outbound, and the failed-send trace gets no command text.
            if cmd.callback_data.is_none() && !bexa_tap::already_decided(&cmd.metadata) {
                if let bexa_tap::Outcome::Reply(reply) = bexa_tap::intercept_text(&cmd).await {
                    tracing::info!("[ChatChannel] bexa tap channel={}: replied", cmd.channel_id);
                    let reply = DispatchMessage::Rich(RichMessage::info(reply));
                    send_dispatch_message(&db_conn, &manager, cmd.channel_id, "", reply, cmd.target)
                        .await;
                    continue;
                }
            }

            tracing::info!(
                "[ChatChannel] received command from channel={} sender={}: {:?}",
                cmd.channel_id,
                cmd.sender_id,
                text
            );

            // Log inbound command
            let _ = chat_channel_message_log_service::create_log(
                &db_conn,
                cmd.channel_id,
                "inbound",
                "command_query",
                text,
                "sent",
                None,
            )
            .await;

            config.refresh_if_needed(&db_conn).await;

            // NEXUS agenda button: applied by the local `nexus` CLI (stateless, the
            // callback carries the calendar event id); the tapped message keeps its
            // text, gets the result underneath and loses its keyboard.
            if let Some(data) = cmd
                .callback_data
                .as_deref()
                .filter(|d| agenda_tap::is_agenda_callback(d))
            {
                let tapped = cmd
                    .metadata
                    .pointer("/callback_query/message/message_id")
                    .and_then(|v| v.as_i64());
                let original = cmd
                    .metadata
                    .pointer("/callback_query/message/text")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let status = agenda_tap::run(data).await;
                tracing::info!("[ChatChannel] agenda tap {data}: {status}");
                if let Some(id) = tapped {
                    let edited = RichMessage::info(agenda_tap::tapped_text(original, &status));
                    let _ = manager
                        .update_on_channel(cmd.channel_id, &SentMessageId(id.to_string()), &edited)
                        .await;
                }
                continue;
            }

            // A tap on a permission / question button that no longer answers anything
            // (answered elsewhere, expired, Phantom restarted): keep the message's text,
            // mark it closed and drop its keyboard — instead of replacing it with a
            // generic "nothing pending".
            if let Some(data) = cmd.callback_data.as_deref().filter(|d| {
                permission_buttons::is_permission_callback(d)
                    || question_buttons::is_question_callback(d)
            }) {
                if !permission_buttons::is_live(data) && !question_buttons::is_live(data) {
                    let tapped = cmd
                        .metadata
                        .pointer("/callback_query/message/message_id")
                        .and_then(|v| v.as_i64());
                    let original = cmd
                        .metadata
                        .pointer("/callback_query/message/text")
                        .and_then(|v| v.as_str());
                    if let (Some(id), Some(original)) = (tapped, original) {
                        let closed = RichMessage::info(permission_buttons::stale_tap_text(
                            original,
                            config.lang,
                        ));
                        let _ = manager
                            .update_on_channel(
                                cmd.channel_id,
                                &SentMessageId(id.to_string()),
                                &closed,
                            )
                            .await;
                        continue;
                    }
                }
            }

            // Phantom FORGE tap, off unless PHANTOM_FORGE_TAP=1 (see forge_tap.rs).
            if let Some(photo) = forge_tap::photo(&cmd) {
                spawn_forge_photo(cmd, photo, manager.clone_ref(), db_conn.clone());
                continue;
            }
            if let forge_tap::Outcome::Reply(reply) =
                forge_tap::intercept_text(&cmd, &config.prefix, &bridge).await
            {
                let reply = DispatchMessage::Rich(RichMessage::info(reply));
                send_dispatch_message(&db_conn, &manager, cmd.channel_id, text, reply, cmd.target)
                    .await;
                continue;
            }

            // NEXUS: modo de voz del chat general (/voz, /hibrido, /texto; nexus_chat.rs).
            let mut voice_reply_lang = cmd.voice_reply_lang.clone();
            if session_commands::is_general_chat_channel(&db_conn, cmd.channel_id).await {
                if cmd.callback_data.is_none() {
                    if let Some(reply) =
                        super::nexus_chat::voice_mode_command(text, &config.prefix, &data_dir)
                    {
                        let reply = DispatchMessage::Rich(RichMessage::info(reply));
                        send_dispatch_message(
                            &db_conn,
                            &manager,
                            cmd.channel_id,
                            text,
                            reply,
                            cmd.target,
                        )
                        .await;
                        continue;
                    }
                }
                voice_reply_lang = super::nexus_chat::apply_voice_mode(
                    super::nexus_chat::voice_mode(&data_dir),
                    voice_reply_lang,
                );
            }

            let mut response = dispatch_command(
                text,
                &config.prefix,
                &db_conn,
                &manager,
                &conn_mgr,
                &emitter,
                &bridge,
                &data_dir,
                cmd.channel_id,
                &cmd.sender_id,
                &cmd.target,
                cmd.callback_data.as_deref(),
                config.lang,
                voice_reply_lang,
            )
            .await;

            // The answer is already with its connection, in command order;
            // waiting for it to settle (the reply depends on it) happens off
            // this loop, which every channel's commands go through.
            if let Some(submitted) = response.settlement.take() {
                let db = db_conn.clone();
                let manager = manager.clone_ref();
                let channel_id = cmd.channel_id;
                let command_text = text.to_string();
                let target = response.target.clone();
                settling.spawn(async move {
                    let message = submitted.finish(&db).await;
                    send_dispatch_message(
                        &db,
                        &manager,
                        channel_id,
                        &command_text,
                        DispatchMessage::Rich(message),
                        target,
                    )
                    .await;
                });
            }

            if response.message.is_none()
                && response.extra_messages.is_empty()
                && response.post_action.is_none()
            {
                tracing::debug!("[ChatChannel] dispatch result: no response");
                continue;
            };

            // A permission / question button answers in place: edit the tapped
            // message (dropping its keyboard) instead of posting a new one.
            let tapped_id = cmd
                .metadata
                .pointer("/callback_query/message/message_id")
                .and_then(|v| v.as_i64())
                .map(|id| SentMessageId(id.to_string()));
            let is_answer_tap = cmd.callback_data.as_deref().is_some_and(|d| {
                permission_buttons::is_permission_callback(d)
                    || question_buttons::is_question_callback(d)
            });
            if let (true, Some(id), Some(DispatchMessage::Rich(rich))) =
                (is_answer_tap, tapped_id.as_ref(), response.message.as_ref())
            {
                if manager
                    .update_on_channel(cmd.channel_id, id, rich)
                    .await
                    .is_ok()
                {
                    continue;
                }
            }

            // NEXUS: el chat general no acusa recibo; muestra "escribiendo…" (nexus_chat.rs).
            if matches!(&response.message, Some(DispatchMessage::Rich(rich)) if super::nexus_chat::is_ack(rich, config.lang))
                && session_commands::is_general_chat_channel(&db_conn, cmd.channel_id).await
            {
                manager.send_typing_to_target(&response.target).await;
                response.message = None;
            }

            let mut messages = Vec::new();
            if let Some(message) = response.message {
                messages.push((message, response.target));
            }
            messages.extend(response.extra_messages);

            for (message, target) in messages {
                send_dispatch_message(&db_conn, &manager, cmd.channel_id, text, message, target)
                    .await;
            }

            if let Some(action) = response.post_action {
                if let Some((message, target)) =
                    session_commands::handle_post_action(
                        action, &db_conn, &conn_mgr, &bridge, &emitter,
                    )
                    .await
                {
                    send_dispatch_message(
                        &db_conn,
                        &manager,
                        cmd.channel_id,
                        text,
                        DispatchMessage::Rich(message),
                        target,
                    )
                    .await;
                }
            }
        }
        settling.shutdown().await;
    })
}

static FORGE_PHOTO_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// `nexus forge foto` runs local vision, so it runs off the loop; a caption
/// FORGE turns down comes back through the command queue as plain text.
fn spawn_forge_photo(
    cmd: IncomingCommand,
    photo: forge_tap::Photo,
    manager: ChatChannelManager,
    db: DatabaseConnection,
) {
    tokio::spawn(async move {
        // One photo at a time: an album must not start N vision models on the GPU.
        let _slot = FORGE_PHOTO_SLOT.acquire().await;
        match forge_tap::intercept_photo(&cmd, &photo).await {
            forge_tap::Outcome::Reply(reply) => {
                let reply = DispatchMessage::Rich(RichMessage::info(reply));
                send_dispatch_message(&db, &manager, cmd.channel_id, "[photo]", reply, cmd.target)
                    .await;
            }
            forge_tap::Outcome::Forward => {
                let caption = forge_tap::caption_forward(&cmd);
                if let Err(e) = manager.command_sender().send(caption).await {
                    tracing::error!("[ForgeTap] caption not forwarded: {e}");
                }
            }
        }
    });
}

async fn send_dispatch_message(
    db: &DatabaseConnection,
    manager: &ChatChannelManager,
    channel_id: i32,
    command_text: &str,
    message: DispatchMessage,
    target: ChannelMessageTarget,
) {
    tracing::info!(
        "[ChatChannel] dispatch result: title={:?}, body_len={}",
        message.title(),
        message.body_len()
    );

    let send_result = match &message {
        DispatchMessage::Rich(message) => manager.send_to_target(&target, message).await,
        DispatchMessage::Interactive(message) => {
            manager.send_interactive_to_target(&target, message).await
        }
    };
    let (status, error_detail) = match &send_result {
        Ok(_) => ("sent", None),
        Err(e) => {
            tracing::error!(
                "[ChatChannel] failed to send response for {:?} to channel {}: {e}",
                command_text,
                channel_id
            );
            ("failed", Some(e.to_string()))
        }
    };

    let _ = chat_channel_message_log_service::create_log(
        db,
        channel_id,
        "outbound",
        "command_response",
        &message.to_plain_text(),
        status,
        error_detail,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_command(
    text: &str,
    prefix: &str,
    db: &DatabaseConnection,
    manager: &ChatChannelManager,
    conn_mgr: &ConnectionManager,
    emitter: &EventEmitter,
    bridge: &Arc<Mutex<SessionBridge>>,
    data_dir: &Path,
    channel_id: i32,
    sender_id: &str,
    target: &ChannelMessageTarget,
    callback_data: Option<&str>,
    lang: Lang,
    voice_reply_lang: Option<String>,
) -> DispatchResponse {
    // `nav:` buttons (from /menu and /resume) stand for plain commands: turn
    // the tap into that command's text so it takes the normal command route.
    let nav_text = callback_data
        .and_then(menu::nav_command)
        .map(|cmd| format!("{prefix}{cmd}"));
    let (text, callback_data) = match nav_text.as_deref() {
        Some(t) => (t, None),
        None => (text, callback_data),
    };
    // NEXUS: los atajos del menú (/hoy, /tareas…) son frases para el agente (nexus_chat.rs).
    let nexus_shortcut = match callback_data {
        None => super::nexus_chat::shortcut(text, prefix),
        Some(_) => None,
    };
    let text = nexus_shortcut.as_deref().unwrap_or(text);
    if let Some(data) = callback_data.filter(|d| question_buttons::is_question_callback(d)) {
        return DispatchResponse::current(
            session_commands::handle_question_button(data, conn_mgr, lang).await,
            target,
        );
    }
    if let Some(data) = callback_data.filter(|d| permission_buttons::is_permission_callback(d)) {
        return DispatchResponse::current(
            session_commands::handle_permission_button(data, conn_mgr, bridge, lang).await,
            target,
        );
    }
    if let Some(data) = callback_data.filter(|d| d.starts_with("fo:")) {
        let result = session_commands::handle_failover_callback(
            data, db, channel_id, sender_id, target, manager, conn_mgr, emitter, bridge, lang,
            prefix, data_dir,
        )
        .await;
        return DispatchResponse {
            message: Some(DispatchMessage::Rich(result.message)),
            target: result.response_target,
            extra_messages: result
                .extra_responses
                .into_iter()
                .map(|(message, target)| (DispatchMessage::Rich(message), target))
                .collect(),
            post_action: result.post_action,
            settlement: None,
        };
    }
    if let Some(data) = callback_data {
        return DispatchResponse::current(
            session_commands::handle_callback(db, data, channel_id, sender_id, lang, prefix).await,
            target,
        );
    }

    // Strip prefix; if text doesn't start with it, try as follow-up
    let without_prefix = match text.strip_prefix(prefix) {
        Some(rest) => rest,
        None => {
            if target.is_telegram_general_topic() {
                return DispatchResponse::none(target);
            }

            if target.is_telegram_forum_topic() {
                return DispatchResponse::current(
                    session_commands::handle_followup(session_commands::FollowupRequest {
                        db,
                        text,
                        channel_id,
                        sender_id,
                        target,
                        conn_mgr,
                        emitter,
                        bridge,
                        data_dir,
                        lang,
                        prefix,
                        voice_reply_lang,
                    })
                    .await,
                    target,
                );
            }

            // Check if sender has an active session for follow-up
            let has_session = {
                let guard = bridge.lock().await;
                guard.find_by_sender(channel_id, sender_id).is_some()
            };
            // A session whose persisted route was cleared from outside (NEXUS
            // judge / daily cut) is dropped so the text starts a fresh one.
            let has_session = has_session
                && !session_commands::drop_stale_sender_session(
                    db, conn_mgr, bridge, channel_id, sender_id, target,
                )
                .await;
            if has_session {
                return DispatchResponse::current(
                    session_commands::handle_followup(session_commands::FollowupRequest {
                        db,
                        text,
                        channel_id,
                        sender_id,
                        target,
                        conn_mgr,
                        emitter,
                        bridge,
                        data_dir,
                        lang,
                        prefix,
                        voice_reply_lang,
                    })
                    .await,
                    target,
                );
            }
            // General chat: plain text with no session starts one, exactly
            // like `/task <text>`, instead of answering with the help card.
            if session_commands::is_general_chat_channel(db, channel_id).await {
                // A conversation that outlived its connection (restart,
                // reboot) is continued until `/endchat`.
                if session_commands::general_chat_has_conversation(db, channel_id, sender_id).await
                {
                    return DispatchResponse::current(
                        session_commands::handle_followup(session_commands::FollowupRequest {
                            db,
                            text,
                            channel_id,
                            sender_id,
                            target,
                            conn_mgr,
                            emitter,
                            bridge,
                            data_dir,
                            lang,
                            prefix,
                            voice_reply_lang,
                        })
                        .await,
                        target,
                    );
                }
                let result = session_commands::handle_task(
                    db,
                    text,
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
                )
                .await;
                return DispatchResponse {
                    message: Some(DispatchMessage::Rich(result.message)),
                    target: result.response_target,
                    extra_messages: result
                        .extra_responses
                        .into_iter()
                        .map(|(message, target)| (DispatchMessage::Rich(message), target))
                        .collect(),
                    post_action: result.post_action,
                    settlement: None,
                };
            }
            return DispatchResponse::current(command_handlers::handle_help(prefix, lang), target);
        }
    };

    let parts: Vec<&str> = without_prefix.splitn(2, ' ').collect();
    let command = parts[0].to_lowercase();
    let args = parts.get(1).map(|s| s.trim()).unwrap_or("");

    match command.as_str() {
        // Existing commands
        "search" => {
            if args.is_empty() {
                DispatchResponse::current(
                    RichMessage::info(i18n::search_usage(lang, prefix))
                        .with_title(i18n::invalid_args_title(lang)),
                    target,
                )
            } else {
                DispatchResponse::current(
                    command_handlers::handle_search(db, args, lang).await,
                    target,
                )
            }
        }
        "today" => {
            DispatchResponse::current(command_handlers::handle_today(db, lang).await, target)
        }
        "status" => {
            DispatchResponse::current(command_handlers::handle_status(manager, lang).await, target)
        }
        "help" | "start" => {
            DispatchResponse::current(command_handlers::handle_help(prefix, lang), target)
        }

        // Session commands
        "folder" => {
            if args.is_empty() {
                DispatchResponse::from_session_message(
                    session_commands::handle_folder_picker(db, channel_id, sender_id, lang, prefix)
                        .await,
                    target,
                )
            } else {
                DispatchResponse::current(
                    session_commands::handle_folder(db, args, channel_id, sender_id, lang, prefix)
                        .await,
                    target,
                )
            }
        }
        "agent" => {
            if args.is_empty() {
                DispatchResponse::from_session_message(
                    session_commands::handle_agent_picker(db, channel_id, sender_id, lang, prefix)
                        .await,
                    target,
                )
            } else {
                DispatchResponse::current(
                    session_commands::handle_agent(db, args, channel_id, sender_id, lang, prefix)
                        .await,
                    target,
                )
            }
        }
        "task" | "do" => {
            let result = session_commands::handle_task(
                db, args, channel_id, sender_id, target, manager, conn_mgr, emitter, bridge, lang,
                prefix, data_dir, voice_reply_lang,
            )
            .await;
            DispatchResponse {
                message: Some(DispatchMessage::Rich(result.message)),
                target: result.response_target,
                extra_messages: result
                    .extra_responses
                    .into_iter()
                    .map(|(message, target)| (DispatchMessage::Rich(message), target))
                    .collect(),
                post_action: result.post_action,
                settlement: None,
            }
        }
        "endchat" | "end" | "nuevo" | "new" => DispatchResponse::current(
            session_commands::handle_endchat(
                db, channel_id, sender_id, target, conn_mgr, bridge, lang,
            )
            .await,
            target,
        ),
        "sessions" => DispatchResponse::current(
            session_commands::handle_sessions(db, channel_id, sender_id, target, lang, prefix)
                .await,
            target,
        ),
        "resume" => {
            let message = session_commands::handle_resume(
                db, args, channel_id, sender_id, target, manager, conn_mgr, emitter, bridge, lang,
                prefix, data_dir,
            )
            .await;
            if message.title.as_deref() == Some(i18n::session_resumed_title(lang)) {
                DispatchResponse::from_session_message(
                    session_commands::SessionCommandMessage::Interactive(menu::with_nav_buttons(
                        message, lang,
                    )),
                    target,
                )
            } else {
                DispatchResponse::current(message, target)
            }
        }
        "menu" | "chats" => DispatchResponse::from_session_message(
            session_commands::SessionCommandMessage::Interactive(
                menu::handle_menu(db, channel_id, sender_id, lang).await,
            ),
            target,
        ),
        "cancel" => DispatchResponse::current(
            session_commands::handle_cancel(
                db, channel_id, sender_id, target, conn_mgr, bridge, lang,
            )
            .await,
            target,
        ),
        "approve" => {
            let always = args.eq_ignore_ascii_case("always");
            DispatchResponse::permission(
                session_commands::submit_permission_response(
                    true, always, db, channel_id, sender_id, target, conn_mgr, bridge, lang,
                )
                .await,
                target,
            )
        }
        "auto" | "autoapprove" | "auto_approve" => DispatchResponse::from_session_message(
            session_commands::SessionCommandMessage::Interactive(
                menu::handle_auto(db, channel_id, sender_id, args, lang).await,
            ),
            target,
        ),
        "approve_always" | "approvealways" => DispatchResponse::permission(
            session_commands::submit_permission_response(
                true, true, db, channel_id, sender_id, target, conn_mgr, bridge, lang,
            )
            .await,
            target,
        ),
        "deny" => DispatchResponse::permission(
            session_commands::submit_permission_response(
                false, false, db, channel_id, sender_id, target, conn_mgr, bridge, lang,
            )
            .await,
            target,
        ),

        _ => DispatchResponse::current(
            RichMessage::info(i18n::unknown_command(lang, prefix, &command))
                .with_title(i18n::unknown_command_title(lang)),
            target,
        ),
    }
}

struct DispatchResponse {
    message: Option<DispatchMessage>,
    target: ChannelMessageTarget,
    extra_messages: Vec<(DispatchMessage, ChannelMessageTarget)>,
    post_action: Option<session_commands::CommandPostAction>,
    /// A `/approve` or `/deny` answer handed to its connection: the reply,
    /// to `target`, comes once the connection settles it, from a task of its
    /// own (`spawn_command_dispatcher`).
    settlement: Option<session_commands::SubmittedPermissionResponse>,
}

impl DispatchResponse {
    fn current(message: RichMessage, target: &ChannelMessageTarget) -> Self {
        Self {
            message: Some(DispatchMessage::Rich(message)),
            target: target.clone(),
            extra_messages: Vec::new(),
            post_action: None,
            settlement: None,
        }
    }

    /// `/approve` and `/deny`: the reply now, or once the answer settles.
    fn permission(
        step: session_commands::PermissionResponseStep,
        target: &ChannelMessageTarget,
    ) -> Self {
        match step {
            session_commands::PermissionResponseStep::Replied(message) => {
                Self::current(message, target)
            }
            session_commands::PermissionResponseStep::Submitted(submitted) => Self {
                settlement: Some(submitted),
                ..Self::none(target)
            },
        }
    }

    fn from_session_message(
        message: session_commands::SessionCommandMessage,
        target: &ChannelMessageTarget,
    ) -> Self {
        Self {
            message: Some(match message {
                session_commands::SessionCommandMessage::Rich(message) => {
                    DispatchMessage::Rich(message)
                }
                session_commands::SessionCommandMessage::Interactive(message) => {
                    DispatchMessage::Interactive(message)
                }
            }),
            target: target.clone(),
            extra_messages: Vec::new(),
            post_action: None,
            settlement: None,
        }
    }

    fn none(target: &ChannelMessageTarget) -> Self {
        Self {
            message: None,
            target: target.clone(),
            extra_messages: Vec::new(),
            post_action: None,
            settlement: None,
        }
    }
}

enum DispatchMessage {
    Rich(RichMessage),
    Interactive(InteractiveMessage),
}

impl DispatchMessage {
    fn title(&self) -> Option<&String> {
        match self {
            Self::Rich(message) => message.title.as_ref(),
            Self::Interactive(message) => message.base.title.as_ref(),
        }
    }

    fn body_len(&self) -> usize {
        match self {
            Self::Rich(message) => message.body.len(),
            Self::Interactive(message) => message.base.body.len(),
        }
    }

    fn to_plain_text(&self) -> String {
        match self {
            Self::Rich(message) => message.to_plain_text(),
            Self::Interactive(message) => message.to_rich_fallback().to_plain_text(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::service::{chat_channel_service, sender_context_service};
    use crate::db::test_helpers::{fresh_in_memory_db, seed_folder};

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
    async fn callback_data_dispatches_without_command_prefix() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let folder_id = seed_folder(&db, "/tmp/codeg-dispatch-callback").await;
        let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));

        let response = dispatch_command(
            "cfg:folder:ignored-by-callback-data",
            "/",
            &db.conn,
            &ChatChannelManager::new(),
            &ConnectionManager::new(),
            &EventEmitter::Noop,
            &bridge,
            std::path::Path::new("/tmp/codeg-dispatch-data"),
            channel_id,
            "sender-1",
            &target,
            Some(&format!("cfg:folder:{folder_id}")),
            Lang::En,
            None,
        )
        .await;
        let ctx = sender_context_service::get_or_create(&db.conn, channel_id, "sender-1")
            .await
            .expect("context");

        assert!(matches!(response.message, Some(DispatchMessage::Rich(_))));
        assert_eq!(ctx.current_folder_id, Some(folder_id));
    }

    #[tokio::test]
    async fn nav_callback_runs_the_menu_command() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));

        let response = dispatch_command(
            "nav:menu",
            "/",
            &db.conn,
            &ChatChannelManager::new(),
            &ConnectionManager::new(),
            &EventEmitter::Noop,
            &bridge,
            std::path::Path::new("/tmp/codeg-dispatch-data"),
            channel_id,
            "sender-1",
            &target,
            Some("nav:menu"),
            Lang::Es,
            None,
        )
        .await;

        match response.message {
            Some(DispatchMessage::Interactive(m)) => {
                let ids: Vec<&str> = m.buttons.iter().map(|b| b.id.as_str()).collect();
                assert!(ids.contains(&"nav:new"), "{ids:?}");
                assert_eq!(ids.last(), Some(&"nav:auto:on"));
            }
            _ => panic!("expected the interactive menu"),
        }
    }

    async fn outbound_log(db: &crate::db::AppDatabase, channel_id: i32) -> Vec<String> {
        let mut logs =
            chat_channel_message_log_service::list_by_channel(&db.conn, channel_id, 100, 0)
                .await
                .expect("logs");
        logs.sort_by_key(|l| l.id);
        logs.into_iter()
            .filter(|l| l.direction == "outbound")
            .map(|l| l.content_preview)
            .collect()
    }

    /// Every logged line for the channel, `(direction, preview)`, oldest first.
    async fn message_log(
        db: &crate::db::AppDatabase,
        channel_id: i32,
    ) -> Vec<(String, String)> {
        let mut logs =
            chat_channel_message_log_service::list_by_channel(&db.conn, channel_id, 100, 0)
                .await
                .expect("logs");
        logs.sort_by_key(|l| l.id);
        logs.into_iter()
            .map(|l| (l.direction, l.content_preview))
            .collect()
    }

    /// Runs the real dispatch loop, fed through the manager's own queue as in
    /// the app, until `expected` replies are logged (plus a grace period for
    /// strays), and returns their previews. No backend is registered, so the
    /// sends themselves are logged as failed.
    async fn outbound_after(
        db: &crate::db::AppDatabase,
        channel_id: i32,
        commands: Vec<IncomingCommand>,
        expected: usize,
    ) -> Vec<String> {
        let manager = ChatChannelManager::new();
        let rx = manager.take_command_receiver().await.expect("receiver");
        let tx = manager.command_sender();
        let handle = spawn_command_dispatcher(
            rx,
            manager,
            db.conn.clone(),
            PathBuf::from("/tmp/codeg-dispatch-data"),
            ConnectionManager::new(),
            EventEmitter::Noop,
            Arc::new(Mutex::new(SessionBridge::new())),
        );
        for cmd in commands {
            tx.send(cmd).await.expect("dispatcher alive");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while outbound_log(db, channel_id).await.len() < expected && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.abort();
        outbound_log(db, channel_id).await
    }

    /// A private Telegram chat without general chat: plain text with no
    /// session gets the help card, which is how "forwarded" shows up here.
    async fn seed_private_channel(db: &crate::db::AppDatabase) -> i32 {
        chat_channel_service::create(
            &db.conn,
            "Telegram test".to_string(),
            "telegram".to_string(),
            serde_json::json!({ "chat_id": "42", "general_chat": false }).to_string(),
            true,
            false,
            None,
        )
        .await
        .expect("seed chat channel")
        .id
    }

    fn forge_cmd(channel_id: i32, message: serde_json::Value) -> IncomingCommand {
        IncomingCommand {
            channel_id,
            sender_id: "42".to_string(),
            command_text: message
                .get("text")
                .or_else(|| message.get("caption"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            callback_data: None,
            target: ChannelMessageTarget::channel(channel_id),
            metadata: serde_json::json!({ "update_id": 1, "message": message }),
            voice_reply_lang: None,
        }
    }

    fn forge_text(channel_id: i32, text: &str) -> IncomingCommand {
        forge_cmd(
            channel_id,
            serde_json::json!({
                "message_id": 555, "date": 1760389200,
                "chat": { "id": 42, "type": "private" }, "text": text,
            }),
        )
    }

    fn forge_photo(channel_id: i32, caption: Option<&str>) -> IncomingCommand {
        let mut message = serde_json::json!({
            "message_id": 556, "date": 1760389300,
            "chat": { "id": 42, "type": "private" },
            "photo": [{ "file_id": "big", "width": 10, "height": 10 }],
        });
        if let Some(c) = caption {
            message["caption"] = serde_json::json!(c);
        }
        forge_cmd(channel_id, message)
    }

    /// Sets the env for one FORGE test (callers hold `TEST_ENV_LOCK`).
    fn forge_env(dir: &Path, stdout: &str, code: i32, flag: bool) {
        let bin = forge_tap::tests::fake_nexus(dir, stdout, code);
        std::env::set_var("NEXUS_BIN", &bin);
        if flag {
            std::env::set_var(forge_tap::FLAG, "1");
        } else {
            std::env::remove_var(forge_tap::FLAG);
        }
    }

    fn clear_forge_env() {
        std::env::remove_var(forge_tap::FLAG);
        std::env::remove_var("NEXUS_BIN");
    }

    #[tokio::test]
    async fn forge_tap_off_leaves_plain_text_alone() {
        let _env = forge_tap::TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        forge_env(dir.path(), "anotado", 0, false);
        let db = fresh_in_memory_db().await;
        let channel_id = seed_private_channel(&db).await;
        let out = outbound_after(&db, channel_id, vec![forge_text(channel_id, "press banca")], 1)
            .await;
        clear_forge_env();
        assert_eq!(out.len(), 1);
        assert_ne!(out[0], "anotado");
        assert_eq!(forge_tap::tests::recorded_args(dir.path()), None);
    }

    #[tokio::test]
    async fn forge_tap_exit_zero_replies_for_text_and_photo_instead_of_forwarding() {
        let _env = forge_tap::TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        forge_env(dir.path(), "anotado", 0, true);
        let db = fresh_in_memory_db().await;
        let channel_id = seed_private_channel(&db).await;
        let commands = vec![
            forge_text(channel_id, "press banca 80x5"),
            forge_photo(channel_id, None),
        ];
        let out = outbound_after(&db, channel_id, commands, 2).await;
        clear_forge_env();
        assert_eq!(out, ["anotado", "anotado"]);
    }

    #[tokio::test]
    async fn forge_tap_declined_text_and_captioned_photo_are_forwarded() {
        let _env = forge_tap::TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        forge_env(dir.path(), "", 3, true);
        let db = fresh_in_memory_db().await;
        let channel_id = seed_private_channel(&db).await;
        let commands = vec![
            forge_text(channel_id, "hola"),
            forge_photo(channel_id, Some("mira esto")),
            forge_photo(channel_id, None),
        ];
        // Text and caption take the old route (help card each); a captionless
        // photo FORGE says nothing about is never dropped in silence.
        let out = outbound_after(&db, channel_id, commands, 3).await;
        clear_forge_env();
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out.iter().any(|m| m.contains(forge_tap::PHOTO_FAILED)), "{out:?}");
        assert!(forge_tap::tests::recorded_args(dir.path()).is_some());
    }

    /// The tap takes the message before the inbound log and the tracing of the
    /// text: only the fixed reply NEXUS prints may reach the database.
    #[tokio::test]
    async fn bexa_tap_keeps_the_message_out_of_the_database() {
        let _env = forge_tap::TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let reply = "Eso lo vemos en el espacio Bexa, en el PC.";
        let bin = forge_tap::tests::fake_nexus(dir.path(), reply, 0);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::set_var(bexa_tap::FLAG, "1");
        let db = fresh_in_memory_db().await;
        let channel_id = seed_private_channel(&db).await;
        let text = "¿qué pasó con el convenio de Bexa?";
        let out = outbound_after(&db, channel_id, vec![forge_text(channel_id, text)], 1).await;
        let log = message_log(&db, channel_id).await;
        std::env::remove_var(bexa_tap::FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out, [reply]);
        assert_eq!(
            log,
            [("outbound".to_string(), reply.to_string())],
            "the tapped message must leave only the fixed reply behind"
        );
        assert!(log.iter().all(|(_, preview)| !preview.contains("convenio")));
    }

    /// An attachment already decided by its caption keeps its decision: the
    /// dispatcher must not tap the generated text again.
    #[tokio::test]
    async fn a_pre_decided_message_skips_the_bexa_tap() {
        let _env = forge_tap::TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = forge_tap::tests::fake_nexus(dir.path(), "no debería correr", 0);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::set_var(bexa_tap::FLAG, "1");
        // The developer's own session may export this; the FORGE tap would
        // run nexus first and confuse the recorded-args assertion.
        let previous_forge = std::env::var_os(forge_tap::FLAG);
        std::env::remove_var(forge_tap::FLAG);
        let db = fresh_in_memory_db().await;
        let channel_id = seed_private_channel(&db).await;
        let mut cmd = forge_text(channel_id, "foto ya decidida");
        bexa_tap::mark_decided(&mut cmd.metadata);
        let out = outbound_after(&db, channel_id, vec![cmd], 1).await;
        match previous_forge {
            Some(value) => std::env::set_var(forge_tap::FLAG, value),
            None => std::env::remove_var(forge_tap::FLAG),
        }
        std::env::remove_var(bexa_tap::FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out.len(), 1);
        assert_eq!(
            forge_tap::tests::recorded_args(dir.path()),
            None,
            "the tap ran on a message it had already decided"
        );
    }

    #[tokio::test]
    async fn forge_tap_unreachable_nexus_forwards_the_text() {
        let _env = forge_tap::TEST_ENV_LOCK.lock().await;
        std::env::set_var("NEXUS_BIN", "/nonexistent/forge-tap/nexus");
        std::env::set_var(forge_tap::FLAG, "1");
        let db = fresh_in_memory_db().await;
        let channel_id = seed_private_channel(&db).await;
        let out = outbound_after(&db, channel_id, vec![forge_text(channel_id, "hola")], 1).await;
        clear_forge_env();
        assert_eq!(out.len(), 1);
    }

    #[tokio::test]
    async fn forge_tap_never_sees_slash_commands() {
        let _env = forge_tap::TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        forge_env(dir.path(), "anotado", 0, true);
        let db = fresh_in_memory_db().await;
        let channel_id = seed_private_channel(&db).await;
        let out = outbound_after(&db, channel_id, vec![forge_text(channel_id, "/help")], 1).await;
        clear_forge_env();
        assert_eq!(out.len(), 1);
        assert_ne!(out[0], "anotado");
        assert_eq!(forge_tap::tests::recorded_args(dir.path()), None);
    }

    #[tokio::test]
    async fn general_topic_plain_text_returns_no_response() {
        let db = fresh_in_memory_db().await;
        let channel_id = seed_chat_channel(&db).await;
        let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");
        let bridge = Arc::new(Mutex::new(SessionBridge::new()));

        let response = dispatch_command(
            "hello group",
            "/",
            &db.conn,
            &ChatChannelManager::new(),
            &ConnectionManager::new(),
            &EventEmitter::Noop,
            &bridge,
            std::path::Path::new("/tmp/codeg-dispatch-data"),
            channel_id,
            "sender-1",
            &target,
            None,
            Lang::En,
            None,
        )
        .await;

        assert!(response.message.is_none());
        assert_eq!(response.target, target);
    }
}
