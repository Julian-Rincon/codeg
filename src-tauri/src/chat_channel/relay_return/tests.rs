use std::sync::Arc;
use std::time::Instant;

use chrono::{TimeZone, Utc};
use tokio::sync::{mpsc::Receiver, Mutex};

use super::*;
use crate::acp::connection::ConnectionCommand;
use crate::acp::types::PromptInputBlock;
use crate::chat_channel::session_bridge::ActiveSession;
use crate::db::service::{chat_channel_service, conversation_service, folder_service};
use crate::db::test_helpers::{fresh_in_memory_db, seed_conversation, seed_folder};
use crate::db::AppDatabase;
use crate::models::message::{ContentBlock, MessageTurn, TurnRole};

const SENDER: &str = "sender-1";

fn turn(role: TurnRole, blocks: Vec<ContentBlock>) -> MessageTurn {
    MessageTurn {
        id: "t".into(),
        role,
        blocks,
        timestamp: Utc.timestamp_opt(0, 0).unwrap(),
        usage: None,
        duration_ms: None,
        model: None,
        completed_at: None,
        agent_message_id: None,
        send_id: None,
        extension_appended: Vec::new(),
    }
}

fn text(role: TurnRole, s: &str) -> MessageTurn {
    turn(role, vec![ContentBlock::Text { text: s.into() }])
}

fn edit(path: &str) -> MessageTurn {
    turn(
        TurnRole::Assistant,
        vec![ContentBlock::ToolUse {
            tool_use_id: Some("u1".into()),
            tool_name: "Edit".into(),
            input_preview: Some(format!(r#"{{"file_path": "{path}"}}"#)),
            status: None,
            meta: None,
        }],
    )
}

fn link(from: i32, to: i32) -> RelayLink {
    RelayLink {
        from,
        to: Some(to),
        channel_id: None,
        sender_id: None,
    }
}

#[test]
fn links_follow_the_chain_back_to_the_first_conversation() {
    let links = parse_links(concat!(
        "basura\n",
        r#"{"conversacion":440,"nueva":441,"canal":1,"remitente":"s"}"#,
        "\n",
        r#"{"conversacion":441,"nueva":442}"#,
        "\n",
        r#"{"conversacion":500,"nueva":null}"#,
        "\n",
    ));
    assert_eq!(links.len(), 3);
    assert_eq!(links[0].channel_id, Some(1));
    assert_eq!(links[0].sender_id.as_deref(), Some("s"));
    assert_eq!(origin_of(&links, 442), 440);
    assert_eq!(origin_of(&links, 441), 440);
    assert_eq!(origin_of(&links, 440), 440);
    assert_eq!(origin_of(&links, 500), 500);
}

#[test]
fn a_looping_chain_does_not_hang() {
    let links = vec![link(1, 2), link(2, 1)];
    assert_eq!(origin_of(&links, 2), 1);
}

#[test]
fn a_relay_that_only_received_the_handoff_did_no_work() {
    let turns = vec![text(TurnRole::User, "Relevo de Phantom: ...")];
    assert_eq!(relay_work(&turns), None);
}

#[test]
fn relay_work_says_what_the_relay_answered_and_edited() {
    let turns = vec![
        text(TurnRole::User, "Relevo de Phantom: transcripción larga"),
        edit("src/app.py"),
        text(TurnRole::Assistant, "Corregí el arranque."),
    ];
    let work = relay_work(&turns).expect("work");
    assert!(work.contains("Corregí el arranque."), "{work}");
    assert!(work.contains("src/app.py"), "{work}");
    assert!(!work.contains("transcripción larga"), "{work}");
}

#[test]
fn the_return_prompt_carries_the_relay_work_the_verdict_and_the_message() {
    let work = vec![(441, "Corregí el arranque.".to_string())];
    let prompt = return_prompt(440, &work, Some("Quedó bien."), Some("¿en qué quedamos?"));
    for needle in [
        "#440",
        "#441",
        "Corregí el arranque.",
        "Quedó bien.",
        "¿en qué quedamos?",
    ] {
        assert!(prompt.contains(needle), "falta {needle}: {prompt}");
    }
    assert!(prompt.ends_with("¿en qué quedamos?"), "{prompt}");
}

// ─── With a database ──────────────────────────────────────────────────

struct World {
    db: AppDatabase,
    channel_id: i32,
    origin: i32,
    relay: i32,
    conn_mgr: ConnectionManager,
    bridge: Arc<Mutex<SessionBridge>>,
    origin_rx: Receiver<ConnectionCommand>,
    _relay_rx: Receiver<ConnectionCommand>,
    target: ChannelMessageTarget,
}

/// A chat sitting on a relay (#relay, open_code) of a Claude conversation
/// whose session is still alive, so resuming it reuses `conn-origin`.
async fn world() -> World {
    let db = fresh_in_memory_db().await;
    let channel_id = chat_channel_service::create(
        &db.conn,
        "Telegram test".to_string(),
        "telegram".to_string(),
        serde_json::json!({ "chat_id": "-100123" }).to_string(),
        true,
        false,
        None,
    )
    .await
    .expect("channel")
    .id;
    let folder_id = seed_folder(&db, "/tmp/codeg-relay-return").await;
    let path = folder_service::get_folder_by_id(&db.conn, folder_id)
        .await
        .unwrap()
        .unwrap()
        .path;
    let origin = seed_conversation(&db, folder_id, AgentType::ClaudeCode).await;
    conversation_service::bind_external_id(&db.conn, origin, "ses-origin", &[])
        .await
        .expect("external id");
    let relay = seed_conversation(&db, folder_id, AgentType::OpenCode).await;

    let conn_mgr = ConnectionManager::new();
    let origin_rx = conn_mgr
        .insert_test_connection_live(
            "conn-origin",
            AgentType::ClaudeCode,
            Some(path.clone().into()),
            EventEmitter::Noop,
        )
        .await;
    conn_mgr
        .get_state("conn-origin")
        .await
        .unwrap()
        .write()
        .await
        .external_id = Some("ses-origin".into());
    let relay_rx = conn_mgr
        .insert_test_connection_live(
            "conn-relay",
            AgentType::OpenCode,
            Some(path.into()),
            EventEmitter::Noop,
        )
        .await;

    let target = ChannelMessageTarget::telegram_general(channel_id, "-100123");
    let bridge = Arc::new(Mutex::new(SessionBridge::new()));
    bridge.lock().await.register(
        "conn-relay".to_string(),
        ActiveSession {
            channel_id,
            sender_id: SENDER.to_string(),
            target: target.clone(),
            conversation_id: relay,
            connection_id: "conn-relay".to_string(),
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
    sender_context_service::update_session(
        &db.conn,
        channel_id,
        SENDER,
        Some(relay),
        Some("conn-relay".to_string()),
    )
    .await
    .expect("sender context");

    World {
        db,
        channel_id,
        origin,
        relay,
        conn_mgr,
        bridge,
        origin_rx,
        _relay_rx: relay_rx,
        target,
    }
}

impl World {
    fn request<'a>(&'a self, text: &'a str) -> FollowupRequest<'a> {
        FollowupRequest {
            db: &self.db.conn,
            text,
            channel_id: self.channel_id,
            sender_id: SENDER,
            target: &self.target,
            conn_mgr: &self.conn_mgr,
            emitter: &EventEmitter::Noop,
            bridge: &self.bridge,
            data_dir: std::path::Path::new("/tmp/codeg-relay-return-data"),
            lang: Lang::Es,
            prefix: "/",
            voice_reply_lang: None,
        }
    }

    fn chat(&self) -> RelayChat<'_> {
        RelayChat {
            db: &self.db.conn,
            conn_mgr: &self.conn_mgr,
            emitter: &EventEmitter::Noop,
            bridge: &self.bridge,
            data_dir: std::path::Path::new("/tmp/codeg-relay-return-data"),
        }
    }

    async fn current(&self) -> (Option<i32>, Option<String>) {
        let ctx = sender_context_service::get_or_create(&self.db.conn, self.channel_id, SENDER)
            .await
            .expect("ctx");
        (ctx.current_conversation_id, ctx.current_connection_id)
    }

    fn origin_prompt(&mut self) -> Option<String> {
        match self.origin_rx.try_recv() {
            Ok(ConnectionCommand::Prompt { blocks, .. }) => match &blocks[0] {
                PromptInputBlock::Text { text } => Some(text.clone()),
                _ => None,
            },
            _ => None,
        }
    }
}

#[tokio::test]
async fn claude_is_not_back_while_its_meter_is_spent_or_a_limit_is_live() {
    let db = fresh_in_memory_db().await;
    let free = ClaudeMeter::default();
    let spent = ClaudeMeter {
        exhausted: true,
        resets_at: None,
    };
    assert!(agent_is_back(&db.conn, AgentType::ClaudeCode, None, free).await);
    assert!(!agent_is_back(&db.conn, AgentType::ClaudeCode, None, spent).await);
    // Claude's meter says nothing about another agent.
    assert!(agent_is_back(&db.conn, AgentType::OpenCode, None, spent).await);

    let limit = serde_json::json!({
        "claude_code": {
            "scope": "account",
            "model": null,
            "message": "You've hit your session limit",
            "hit_at": Utc::now().to_rfc3339(),
            "resets_hint": null,
            "resets_at": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339(),
        }
    });
    crate::db::service::app_metadata_service::upsert_value(
        &db.conn,
        crate::acp::model_limits::KEY,
        &limit.to_string(),
    )
    .await
    .expect("limit");
    assert!(!agent_is_back(&db.conn, AgentType::ClaudeCode, None, free).await);
}

#[tokio::test]
async fn an_unknown_model_waits_out_any_live_limit_of_its_agent() {
    let db = fresh_in_memory_db().await;
    let limit = serde_json::json!({
        "claude_code|opus": {
            "scope": "model",
            "model": "opus",
            "message": "You've hit your Opus limit",
            "hit_at": Utc::now().to_rfc3339(),
            "resets_hint": null,
            "resets_at": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339(),
        }
    });
    crate::db::service::app_metadata_service::upsert_value(
        &db.conn,
        crate::acp::model_limits::KEY,
        &limit.to_string(),
    )
    .await
    .expect("limit");
    let free = ClaudeMeter::default();
    assert!(!agent_is_back(&db.conn, AgentType::ClaudeCode, None, free).await);
    assert!(!agent_is_back(&db.conn, AgentType::ClaudeCode, Some(""), free).await);
    assert!(
        agent_is_back(
            &db.conn,
            AgentType::ClaudeCode,
            Some("claude-sonnet-5-5"),
            free
        )
        .await
    );
}

#[tokio::test]
async fn only_the_connection_the_chat_points_at_is_the_current_route() {
    let w = world().await;
    let (db, ch) = (&w.db.conn, w.channel_id);
    assert!(is_current_route(db, ch, SENDER, "conn-relay", w.relay).await);
    assert!(!is_current_route(db, ch, SENDER, "conn-old", w.origin).await);

    // After a restart the connection is gone but the conversation stays.
    sender_context_service::update_session(db, ch, SENDER, Some(w.origin), None)
        .await
        .unwrap();
    assert!(is_current_route(db, ch, SENDER, "conn-old", w.origin).await);
    assert!(!is_current_route(db, ch, SENDER, "conn-relay", w.relay).await);
}

#[tokio::test]
async fn writing_on_a_relay_with_claude_back_continues_the_original() {
    let mut w = world().await;
    let links = vec![link(w.origin, w.relay)];

    let reply = return_if_agent_is_back(&w.request("sigamos"), &links, ClaudeMeter::default())
        .await
        .expect("it went back");

    assert!(
        reply.body.contains(&format!("#{}", w.origin)),
        "{}",
        reply.body
    );
    assert_eq!(
        w.current().await,
        (Some(w.origin), Some("conn-origin".to_string()))
    );
    let prompt = w.origin_prompt().expect("prompt into the original");
    assert!(prompt.ends_with("sigamos"), "{prompt}");
    // The menu and the app list the newest first: the original, not the relay.
    let origin = conversation_service::get_by_id(&w.db.conn, w.origin)
        .await
        .unwrap();
    let relay = conversation_service::get_by_id(&w.db.conn, w.relay)
        .await
        .unwrap();
    assert!(origin.updated_at > relay.updated_at);
    let bridge = w.bridge.lock().await;
    assert!(bridge.get("conn-relay").is_none(), "the relay is retired");
    assert_eq!(
        bridge.get("conn-origin").map(|s| s.conversation_id),
        Some(w.origin)
    );
}

#[tokio::test]
async fn writing_on_a_relay_with_claude_still_out_stays_on_the_relay() {
    let mut w = world().await;
    let links = vec![link(w.origin, w.relay)];
    let spent = ClaudeMeter {
        exhausted: true,
        resets_at: None,
    };

    assert!(
        return_if_agent_is_back(&w.request("sigamos"), &links, spent)
            .await
            .is_none()
    );
    assert_eq!(w.current().await.0, Some(w.relay));
    assert_eq!(w.origin_prompt(), None);
}

#[tokio::test]
async fn a_relay_the_user_picked_by_hand_is_not_left() {
    let w = world().await;
    let links = vec![link(w.origin, w.relay)];
    note_explicit_pick(&w.db.conn, w.channel_id, SENDER, w.relay).await;

    let went = return_if_agent_is_back(&w.request("sigamos"), &links, ClaudeMeter::default()).await;

    assert!(went.is_none());
    assert_eq!(w.current().await.0, Some(w.relay));
}

#[tokio::test]
async fn a_conversation_that_is_not_a_relay_is_left_alone() {
    let w = world().await;
    assert!(
        return_if_agent_is_back(&w.request("hola"), &[], ClaudeMeter::default())
            .await
            .is_none()
    );
}

#[tokio::test]
async fn the_verdict_becomes_a_turn_in_the_original_and_the_chat_moves_there() {
    let mut w = world().await;
    let links = vec![link(w.origin, w.relay)];
    let manager = ChatChannelManager::new();

    let outcome = deliver_verdict(
        &w.chat(),
        &manager,
        &links,
        w.origin,
        &[w.relay],
        "Revisé: quedó bien.",
    )
    .await
    .expect("delivered");

    assert!(outcome.delivered && outcome.switched, "{outcome:?}");
    // No Telegram backend here: the judge must send it itself.
    assert!(!outcome.notified);
    assert_eq!(
        w.current().await,
        (Some(w.origin), Some("conn-origin".to_string()))
    );
    let prompt = w.origin_prompt().expect("a turn in the original");
    assert!(prompt.contains("Revisé: quedó bien."), "{prompt}");
}

#[tokio::test]
async fn the_verdict_does_not_drag_a_chat_that_moved_somewhere_else() {
    let mut w = world().await;
    let folder_id = seed_folder(&w.db, "/tmp/codeg-relay-return-other").await;
    let other = seed_conversation(&w.db, folder_id, AgentType::Codex).await;
    sender_context_service::update_session(&w.db.conn, w.channel_id, SENDER, Some(other), None)
        .await
        .unwrap();
    let links = vec![RelayLink {
        from: w.origin,
        to: Some(w.relay),
        channel_id: Some(w.channel_id),
        sender_id: Some(SENDER.to_string()),
    }];

    let outcome = deliver_verdict(
        &w.chat(),
        &ChatChannelManager::new(),
        &links,
        w.origin,
        &[w.relay],
        "Veredicto.",
    )
    .await
    .expect("delivered");

    assert!(outcome.delivered && !outcome.switched, "{outcome:?}");
    assert_eq!(w.current().await.0, Some(other));
    assert!(
        w.origin_prompt().is_some(),
        "the original still gets the turn"
    );
    assert!(w.bridge.lock().await.get("conn-origin").is_none());
}

#[tokio::test]
async fn a_dead_relay_sends_the_chat_back_to_the_original() {
    let w = world().await;
    let links = vec![link(w.origin, w.relay)];

    let back = retreat_to_origin(
        &w.db.conn,
        &w.conn_mgr,
        &w.bridge,
        &links,
        w.channel_id,
        SENDER,
        w.relay,
    )
    .await;

    assert_eq!(back, Some(w.origin));
    assert_eq!(w.current().await, (Some(w.origin), None));
    assert!(w.bridge.lock().await.get("conn-relay").is_none());
}

#[tokio::test]
async fn a_failed_original_has_nowhere_to_retreat_to() {
    let w = world().await;
    let back = retreat_to_origin(
        &w.db.conn,
        &w.conn_mgr,
        &w.bridge,
        &[],
        w.channel_id,
        SENDER,
        w.relay,
    )
    .await;
    assert_eq!(back, None);
    assert_eq!(w.current().await.0, Some(w.relay));
}
