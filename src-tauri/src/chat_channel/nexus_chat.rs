//! NEXUS: el chat general de Telegram se comporta como un asistente, no como un bot.
//!
//! Dos cosas, las dos solo para el canal de chat general:
//! - los acuses de recibo ("Tarea iniciada [Claude Code] #302 @ espacio", "Mensaje
//!   enviado.") no se mandan: en su lugar aparece el "escribiendo…" nativo;
//! - los atajos del menú del bot (`/hoy`, `/tareas`, …) no son comandos de Phantom:
//!   se convierten en la frase que Julian le diría al agente.
//!
//! - `/vozauto`, `/voz`, `/hibrido` y `/texto` eligen si responde con audio; en
//!   automático lo decide la agenda (`voz_franjas` del panel de NEXUS).
//!
//! Vive en un archivo propio para que las fusiones de upstream solo tengan que
//! conservar tres llamadas en `command_dispatcher.rs`.

use std::path::Path;

use super::i18n::{self, Lang};
use super::types::RichMessage;

/// ¿Es un acuse de recibo que en el chat general sobra?
pub fn is_ack(message: &RichMessage, lang: Lang) -> bool {
    match message.title.as_deref() {
        Some(title) => title == i18n::task_started_title(lang),
        None => message.fields.is_empty() && message.body == i18n::message_sent(lang),
    }
}

/// Frase para el agente si `text` es un atajo de NEXUS; `None` si no lo es.
pub fn shortcut(text: &str, prefix: &str) -> Option<String> {
    let rest = text.trim().strip_prefix(prefix)?;
    let (command, args) = match rest.split_once(char::is_whitespace) {
        Some((c, a)) => (c, a.trim()),
        None => (rest, ""),
    };
    // En grupos Telegram manda `/hoy@nombre_del_bot`.
    let command = command.split('@').next().unwrap_or(command).to_lowercase();
    let phrase = match command.as_str() {
        "hoy" => "¿Qué tengo hoy? Agenda, lo que vence y lo que no debería dejar pasar.",
        "tareas" => "Muéstrame mis tareas abiertas, primero las vencidas.",
        "gym" => "¿Qué me toca entrenar hoy y con qué pesos?",
        "correo" => "¿Qué correos tengo esperando respuesta?",
        "briefing" => "Dame el briefing de este momento: agenda, tareas, correo y lo que viene.",
        "recuerda" if !args.is_empty() => return Some(format!("Guarda esto en tu memoria: {args}")),
        "recuerda" => "¿Qué es lo último que has aprendido de mí?",
        _ => return None,
    };
    Some(phrase.to_string())
}

/// Cómo responde NEXUS en el chat general: con audio siempre, solo cuando Julian
/// mandó audio (lo que Phantom hace de fábrica), o nunca.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceMode {
    Voice,
    Hybrid,
    Text,
}

fn voice_mode_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("nexus-voice-mode")
}

fn nexus_panel_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| home.join(".local/share/nexus/panel.json"))
}

fn mode_from_word(word: &str) -> Option<VoiceMode> {
    match word {
        "voz" => Some(VoiceMode::Voice),
        "hibrido" => Some(VoiceMode::Hybrid),
        "texto" => Some(VoiceMode::Text),
        _ => None,
    }
}

/// Modo automático: la franja de `voz_franjas` del panel de NEXUS en la que cae
/// `now` (texto durante un evento, voz en el trayecto entre dos). Fuera de toda
/// franja, o sin panel, híbrido. Las reglas viven en `nexus/voz_modo.py`.
fn auto_mode(panel: &Path, now: chrono::DateTime<chrono::Utc>) -> VoiceMode {
    let Ok(bytes) = std::fs::read(panel) else {
        return VoiceMode::Hybrid;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return VoiceMode::Hybrid;
    };
    let parse = |v: &serde_json::Value| {
        chrono::DateTime::parse_from_rfc3339(v.as_str()?)
            .ok()
            .map(|d| d.with_timezone(&chrono::Utc))
    };
    value["voz_franjas"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|slot| {
            let (from, to) = (parse(&slot["desde"])?, parse(&slot["hasta"])?);
            if from <= now && now < to {
                mode_from_word(slot["modo"].as_str()?)
            } else {
                None
            }
        })
        .unwrap_or(VoiceMode::Hybrid)
}

/// El modo que aplica ahora: el que Julian fijó con `/voz`, `/hibrido` o `/texto`,
/// y si no fijó ninguno (o pidió `/vozauto`), el que dicta su agenda.
pub fn voice_mode(data_dir: &Path) -> VoiceMode {
    let stored = std::fs::read_to_string(voice_mode_path(data_dir)).unwrap_or_default();
    mode_from_word(stored.trim()).unwrap_or_else(|| match nexus_panel_path() {
        Some(panel) => auto_mode(&panel, chrono::Utc::now()),
        None => VoiceMode::Hybrid,
    })
}

/// `/vozauto`, `/voz`, `/hibrido`, `/texto`: guarda el modo y devuelve la confirmación.
/// `None` si `text` no es uno de esos comandos.
pub fn voice_mode_command(text: &str, prefix: &str, data_dir: &Path) -> Option<String> {
    let command = text.trim().strip_prefix(prefix)?;
    let command = command.split('@').next().unwrap_or(command).to_lowercase();
    let (stored, reply) = match command.as_str() {
        // `/auto` a secas ya es de Phantom (aprobar permisos solo).
        "vozauto" | "voz_auto" => (
            "auto",
            "Modo automático: texto mientras estás en una reunión o clase, voz cuando vas de una a otra, híbrido el resto del tiempo.",
        ),
        "voz" => ("voz", "Modo voz: te respondo siempre con audio."),
        "hibrido" | "híbrido" => (
            "hibrido",
            "Modo híbrido: te respondo con audio cuando me hablas y con texto cuando me escribes.",
        ),
        "texto" => ("texto", "Modo texto: solo te escribo, aunque me mandes audio."),
        _ => return None,
    };
    match std::fs::write(voice_mode_path(data_dir), stored) {
        Ok(()) => Some(reply.to_string()),
        Err(e) => Some(format!("No pude guardar el modo de voz: {e}")),
    }
}

/// El idioma de la respuesta hablada que corresponde al modo (`None` = solo texto).
pub fn apply_voice_mode(mode: VoiceMode, incoming: Option<String>) -> Option<String> {
    match mode {
        VoiceMode::Voice => incoming.or_else(|| Some("es".to_string())),
        VoiceMode::Hybrid => incoming,
        VoiceMode::Text => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_acks_are_recognised_and_real_answers_are_not() {
        let started = RichMessage::info("[Claude Code] #302 @ espacio")
            .with_title(i18n::task_started_title(Lang::Es));
        assert!(is_ack(&started, Lang::Es));
        assert!(is_ack(&RichMessage::info(i18n::message_sent(Lang::Es)), Lang::Es));
        assert!(!is_ack(&RichMessage::info("Mañana tienes parcial a las 7."), Lang::Es));
        assert!(!is_ack(
            &RichMessage::info("x").with_title(i18n::unknown_command_title(Lang::Es)),
            Lang::Es
        ));
    }

    #[test]
    fn menu_shortcuts_become_sentences_and_real_commands_are_left_alone() {
        assert!(shortcut("/hoy", "/").unwrap().contains("hoy"));
        assert!(shortcut("/HOY@nexus_bot", "/").is_some());
        assert_eq!(
            shortcut("/recuerda el parcial es el 20", "/").unwrap(),
            "Guarda esto en tu memoria: el parcial es el 20"
        );
        assert!(shortcut("/new", "/").is_none());
        assert!(shortcut("/sessions", "/").is_none());
        assert!(shortcut("hoy", "/").is_none());
        assert!(shortcut("qué tengo /hoy", "/").is_none());
    }

    #[test]
    fn voice_mode_is_stored_and_decides_the_spoken_reply() {
        let dir = tempfile::tempdir().unwrap();
        assert!(voice_mode_command("/hoy", "/", dir.path()).is_none());
        assert!(voice_mode_command("/voz", "/", dir.path()).unwrap().contains("audio"));
        assert_eq!(voice_mode(dir.path()), VoiceMode::Voice);
        voice_mode_command("/TEXTO@nexus_bot", "/", dir.path()).unwrap();
        assert_eq!(voice_mode(dir.path()), VoiceMode::Text);
        voice_mode_command("/híbrido", "/", dir.path()).unwrap();
        assert_eq!(voice_mode(dir.path()), VoiceMode::Hybrid);

        let spoke = Some("es".to_string());
        assert_eq!(apply_voice_mode(VoiceMode::Voice, None), Some("es".to_string()));
        assert_eq!(apply_voice_mode(VoiceMode::Hybrid, None), None);
        assert_eq!(apply_voice_mode(VoiceMode::Hybrid, spoke.clone()), spoke);
        assert_eq!(apply_voice_mode(VoiceMode::Text, spoke), None);
    }

    #[test]
    fn auto_mode_follows_the_agenda_slots_and_falls_back_to_hybrid() {
        let dir = tempfile::tempdir().unwrap();
        let panel = dir.path().join("panel.json");
        let at = |t: &str| {
            chrono::DateTime::parse_from_rfc3339(t)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        assert_eq!(auto_mode(&panel, at("2026-11-17T08:00:00-05:00")), VoiceMode::Hybrid);
        std::fs::write(
            &panel,
            r#"{"voz_franjas":[
                {"desde":"2026-11-17T07:00:00-05:00","hasta":"2026-11-17T09:00:00-05:00","modo":"texto"},
                {"desde":"2026-11-17T09:00:00-05:00","hasta":"2026-11-17T09:30:00-05:00","modo":"voz"},
                {"desde":"mal","hasta":"2026-11-17T23:00:00-05:00","modo":"voz"}]}"#,
        )
        .unwrap();
        assert_eq!(auto_mode(&panel, at("2026-11-17T08:00:00-05:00")), VoiceMode::Text);
        assert_eq!(auto_mode(&panel, at("2026-11-17T09:00:00-05:00")), VoiceMode::Voice);
        assert_eq!(auto_mode(&panel, at("2026-11-17T09:30:00-05:00")), VoiceMode::Hybrid);
        assert_eq!(auto_mode(&panel, at("2026-11-18T08:00:00-05:00")), VoiceMode::Hybrid);
        std::fs::write(&panel, "{roto").unwrap();
        assert_eq!(auto_mode(&panel, at("2026-11-17T08:00:00-05:00")), VoiceMode::Hybrid);

        // Un modo fijado a mano manda sobre la agenda; `/vozauto` lo suelta.
        voice_mode_command("/texto", "/", dir.path()).unwrap();
        assert_eq!(voice_mode(dir.path()), VoiceMode::Text);
        assert!(voice_mode_command("/auto", "/", dir.path()).is_none());
        assert!(voice_mode_command("/vozauto", "/", dir.path()).unwrap().contains("automático"));
        assert_eq!(std::fs::read_to_string(voice_mode_path(dir.path())).unwrap(), "auto");
    }
}

// ── Relevo automático por cuota ──────────────────────────────────────────────

/// Dónde queda escrito cada relevo, para que el juez de NEXUS (`nexus juez`)
/// revise con Claude lo que se hizo en su ausencia.
pub(crate) fn nexus_data() -> std::path::PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    Path::new(&home).join(".local/share/nexus")
}

/// El agente que nombra la etiqueta de un botón de relevo
/// (`"Continuar con claude_code · sonnet"` → `claude_code`, `"codex · gpt-5.5"` → `codex`).
fn agent_of_label(label: &str) -> &str {
    label
        .trim_start_matches("Continuar con ")
        .trim_start_matches("Continue with ")
        .split(" · ")
        .next()
        .unwrap_or(label)
        .trim()
}

/// El botón del relevo: nunca el agente que acaba de fallar, y de los demás la
/// primera opción salvo que sea Claude y la segunda no (la cuota de Claude es
/// de toda la cuenta). `None` si lo único que se ofrece es el mismo agente.
pub fn pick_failover_button<'a>(
    buttons: &'a [(String, String)],
    failed_agent: &str,
) -> Option<&'a (String, String)> {
    let offers: Vec<&(String, String)> = buttons
        .iter()
        .filter(|(id, _)| id.ends_with(":go") || id.ends_with(":alt"))
        .filter(|(_, label)| agent_of_label(label) != failed_agent)
        .collect();
    offers
        .iter()
        .find(|(_, label)| !label.contains("claude"))
        .or(offers.first())
        .copied()
}

/// Tope de relevos automáticos por remitente (ver [`RelayLedger`]).
pub const MAX_RELAYS: usize = 3;
/// Ventana a la que se aplica el tope.
pub const RELAY_WINDOW: chrono::Duration = chrono::Duration::minutes(10);
/// Sin hora de reinicio conocida, se reanuda tras esto.
const FALLBACK_WAIT: chrono::Duration = chrono::Duration::hours(5);

/// Relevos automáticos recientes y avisos de «todos sin cuota», por remitente.
/// Rompe la cadena del 6 dic (20 relevos de Claude en 7 minutos): cada relevo
/// abre una conversación nueva, cuya conexión puede fallar igual y relevar de
/// nuevo; el tope lo corta aunque la elección del sucesor se equivoque.
#[derive(Debug, Default)]
pub struct RelayLedger {
    relays: std::collections::HashMap<String, Vec<chrono::DateTime<chrono::Utc>>>,
    notified_until: std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>,
}

impl RelayLedger {
    /// Anota un relevo de `sender` en `now`, salvo que el tope ya esté gastado.
    /// Un rechazo no se anota.
    pub fn try_relay(&mut self, sender: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
        let recent = self.relays.entry(sender.to_string()).or_default();
        recent.retain(|at| now - *at < RELAY_WINDOW);
        if recent.len() >= MAX_RELAYS {
            return false;
        }
        recent.push(now);
        true
    }

    /// `true` solo la primera vez que `sender` debe enterarse de que no queda
    /// cuota; mientras no llegue `until` (la hora de reinicio) calla.
    fn first_notice(
        &mut self,
        sender: &str,
        now: chrono::DateTime<chrono::Utc>,
        until: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        if self.notified_until.get(sender).is_some_and(|t| *t > now) {
            return false;
        }
        self.notified_until.insert(sender.to_string(), until);
        true
    }
}

fn relay_ledger() -> &'static tokio::sync::Mutex<RelayLedger> {
    static LEDGER: std::sync::OnceLock<tokio::sync::Mutex<RelayLedger>> =
        std::sync::OnceLock::new();
    LEDGER.get_or_init(Default::default)
}

/// La única línea que sale por Telegram cuando ningún agente tiene cuota.
pub fn all_exhausted_notice(resume_at: chrono::DateTime<chrono::Utc>) -> String {
    format!(
        "Todos los agentes están sin cuota; reanudo a las {}.",
        crate::acp::model_limits::hhmm_bogota(resume_at)
    )
}

/// Nadie puede tomar el trabajo: programa la reanudación de la conversación
/// para el reinicio más cercano de cualquier agente y, solo la primera vez,
/// devuelve el aviso que hay que mandar. No abre ninguna conexión.
#[allow(clippy::too_many_arguments)]
pub async fn register_exhaustion(
    db: &sea_orm::DatabaseConnection,
    ledger: &mut RelayLedger,
    sender_id: &str,
    connection_id: &str,
    conversation_id: i32,
    agent_type: crate::models::AgentType,
    earliest_reset: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let resume_at = earliest_reset.unwrap_or(now + FALLBACK_WAIT);
    if !ledger.first_notice(sender_id, now, resume_at) {
        return None;
    }
    if let Err(e) = crate::commands::quota_resume::schedule_at_core(
        db,
        connection_id.to_string(),
        conversation_id,
        agent_type,
        resume_at,
    )
    .await
    {
        tracing::warn!(error = ?e, conversation_id, "nexus: could not schedule the quota resume");
    }
    Some(all_exhausted_notice(resume_at))
}

/// Sin sucesor (o con el tope de relevos gastado): un solo aviso a Telegram y
/// la reanudación programada. `earliest_reset` viene de `phantom_successor`.
#[allow(clippy::too_many_arguments)]
pub async fn handle_all_exhausted(
    db: &sea_orm::DatabaseConnection,
    sender_id: &str,
    connection_id: &str,
    conversation_id: i32,
    agent_type: crate::models::AgentType,
    earliest_reset: Option<chrono::DateTime<chrono::Utc>>,
    target: &super::types::ChannelMessageTarget,
    manager: &super::manager::ChatChannelManager,
) {
    let notice = {
        let mut ledger = relay_ledger().lock().await;
        register_exhaustion(
            db,
            &mut ledger,
            sender_id,
            connection_id,
            conversation_id,
            agent_type,
            earliest_reset,
            chrono::Utc::now(),
        )
        .await
    };
    if let Some(text) = notice {
        let _ = manager.send_to_target(target, &RichMessage::info(text)).await;
    }
}

/// NEXUS: cuando el agente del chat se queda sin cuota no pregunta, sigue solo
/// con el mejor sucesor fuera de Claude y lo dice. `false` = no se hizo (modo
/// manual con `~/.local/share/nexus/relevo-manual`, o sin sucesor): el llamador
/// manda entonces la propuesta con botones de siempre.
#[allow(clippy::too_many_arguments)]
pub async fn auto_failover(
    offer: &super::types::InteractiveMessage,
    db: &sea_orm::DatabaseConnection,
    channel_id: i32,
    sender_id: &str,
    source_conversation_id: i32,
    connection_id: &str,
    failed_agent: crate::models::AgentType,
    earliest_reset: Option<chrono::DateTime<chrono::Utc>>,
    target: &super::types::ChannelMessageTarget,
    manager: &super::manager::ChatChannelManager,
    conn_mgr: &crate::acp::manager::ConnectionManager,
    emitter: &crate::web::event_bridge::EventEmitter,
    bridge: &std::sync::Arc<tokio::sync::Mutex<super::session_bridge::SessionBridge>>,
    lang: Lang,
    prefix: &str,
) -> bool {
    let nexus = nexus_data();
    if nexus.join("relevo-manual").exists() {
        return false;
    }
    let buttons: Vec<(String, String)> =
        offer.buttons.iter().map(|b| (b.id.clone(), b.label.clone())).collect();
    // Nunca el agente que falló: si solo se ofrece ese, decide Julian con los botones.
    let Some((id, label)) = pick_failover_button(&buttons, &failed_agent.as_wire()).cloned() else {
        return false;
    };
    // De qué conversación original salió la que falló (ella misma si no es un relevo).
    let origin = super::relay_return::origin_of(
        &super::relay_return::read_links(),
        source_conversation_id,
    );
    // Tope de relevos: la cadena se corta con un solo aviso y una reanudación.
    let allowed = relay_ledger().lock().await.try_relay(sender_id, chrono::Utc::now());
    if !allowed {
        let (conversation, agent) = super::relay_return::retreat_dead_relay(
            db,
            conn_mgr,
            bridge,
            channel_id,
            sender_id,
            source_conversation_id,
            failed_agent,
            target,
            manager,
        )
        .await;
        handle_all_exhausted(
            db,
            sender_id,
            connection_id,
            conversation,
            agent,
            earliest_reset,
            target,
            manager,
        )
        .await;
        return true;
    }
    let quien = label.trim_start_matches("Continuar con ").trim_start_matches("Continue with ");
    let failed = super::relay_return::agent_name(failed_agent);
    let _ = manager
        .send_to_target(
            target,
            &RichMessage::info(format!(
                "{failed} se quedó sin cuota. Sigo con {quien}, con todo el contexto de esta \
                 conversación. Cuando {failed} vuelva revisa lo que haga y corrige si hace falta."
            )),
        )
        .await;
    let data_dir = std::env::var_os("CODEG_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| nexus.with_file_name("codeg"));
    let result = super::session_commands::handle_failover_callback(
        &id, db, channel_id, sender_id, target, manager, conn_mgr, emitter, bridge, lang, prefix,
        &data_dir,
    )
    .await;
    if !is_ack(&result.message, lang) {
        let _ = manager.send_to_target(&result.response_target, &result.message).await;
    }
    for (message, to) in &result.extra_responses {
        let _ = manager.send_to_target(to, message).await;
    }
    let nueva = match &result.post_action {
        Some(super::session_commands::CommandPostAction::SendLinkedPrompt {
            conversation_id, ..
        }) => Some(*conversation_id),
        _ => None,
    };
    if let Some(action) = result.post_action {
        if let Some((message, to)) =
            super::session_commands::handle_post_action(action, db, conn_mgr, bridge, emitter).await
        {
            let _ = manager.send_to_target(&to, &message).await;
            // El relevo no recibió nada: el chat no se queda sin conversación.
            let _ = crate::db::service::sender_context_service::update_session(
                db,
                channel_id,
                sender_id,
                Some(origin),
                None,
            )
            .await;
        }
    }
    // Una línea por relevo; el juez la lee y borra el archivo al terminar.
    let linea = serde_json::json!({
        "at": chrono::Utc::now().to_rfc3339(),
        "conversacion": source_conversation_id,
        "relevo": quien,
        "nueva": nueva,
        "canal": channel_id,
        "remitente": sender_id,
    });
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(nexus.join("ausencia.jsonl"))
    {
        let _ = writeln!(f, "{linea}");
    }
    true
}

#[cfg(test)]
mod relevo_tests {
    use super::{all_exhausted_notice, pick_failover_button, register_exhaustion, RelayLedger};

    fn b(id: &str, label: &str) -> (String, String) {
        (id.to_string(), label.to_string())
    }

    #[test]
    fn the_relay_skips_claude_when_another_agent_is_offered() {
        let both = [
            b("fo:3:go", "Continuar con claude_code · claude-sonnet-5-5"),
            b("fo:3:alt", "codex · gpt-5.5"),
            b("fo:3:wait", "Esperar"),
        ];
        assert_eq!(pick_failover_button(&both, "open_code").unwrap().0, "fo:3:alt");
        let first = [b("fo:4:go", "Continuar con open_code · mimo"), b("fo:4:wait", "Esperar")];
        assert_eq!(pick_failover_button(&first, "claude_code").unwrap().0, "fo:4:go");
        // Solo Claude disponible: mejor eso que quedarse callado.
        let only = [b("fo:5:go", "Continuar con claude_code · haiku"), b("fo:5:wait", "Esperar")];
        assert_eq!(pick_failover_button(&only, "open_code").unwrap().0, "fo:5:go");
        assert!(pick_failover_button(&[b("fo:6:wait", "Esperar")], "open_code").is_none());
    }

    #[test]
    fn the_relay_never_goes_back_to_the_agent_that_failed() {
        let both = [
            b("fo:3:go", "Continuar con claude_code · claude-sonnet-5-5"),
            b("fo:3:alt", "codex · gpt-5.5"),
        ];
        // Codex failed: Claude is the only other offer.
        assert_eq!(pick_failover_button(&both, "codex").unwrap().0, "fo:3:go");
        // Claude failed: never Claude again.
        assert_eq!(pick_failover_button(&both, "claude_code").unwrap().0, "fo:3:alt");
        // Only the failing agent on offer: no relay at all.
        let same = [b("fo:7:go", "Continuar con claude_code · haiku"), b("fo:7:wait", "Esperar")];
        assert!(pick_failover_button(&same, "claude_code").is_none());
    }

    #[test]
    fn the_ledger_allows_three_relays_per_sender_in_ten_minutes() {
        let t0 = chrono::Utc::now();
        let min = chrono::Duration::minutes;
        let mut ledger = RelayLedger::default();
        for i in 0..3 {
            assert!(ledger.try_relay("s", t0 + min(i)), "relay {i}");
        }
        assert!(!ledger.try_relay("s", t0 + min(4)), "fourth in the window");
        assert!(!ledger.try_relay("s", t0 + min(5)), "a refusal is not recorded but still refuses");
        assert!(ledger.try_relay("other", t0 + min(4)), "another sender is unaffected");
        assert!(ledger.try_relay("s", t0 + min(13)), "the window has passed");
    }

    fn at(rfc: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(rfc).unwrap().with_timezone(&chrono::Utc)
    }

    #[test]
    fn the_exhausted_notice_gives_the_bogota_hour() {
        assert_eq!(
            all_exhausted_notice(at("2026-12-07T00:30:00Z")),
            "Todos los agentes están sin cuota; reanudo a las 19:30."
        );
    }

    #[tokio::test]
    async fn registering_exhaustion_notifies_once_and_schedules_one_resume() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        let mut ledger = RelayLedger::default();
        let now = chrono::Utc::now();
        let reset = now + chrono::Duration::hours(2);
        let first = register_exhaustion(
            &db.conn, &mut ledger, "s", "conn-1", 9, crate::models::AgentType::OpenCode,
            Some(reset), now,
        )
        .await;
        assert!(first.expect("first notice").starts_with("Todos los agentes están sin cuota"));
        let second = register_exhaustion(
            &db.conn, &mut ledger, "s", "conn-1", 9, crate::models::AgentType::OpenCode,
            Some(reset), now + chrono::Duration::seconds(30),
        )
        .await;
        assert!(second.is_none(), "one notice per exhaustion");
        let rows = crate::commands::quota_resume::list_core(&db.conn).await.unwrap();
        assert_eq!(rows.len(), 1);
    }

    /// 6 Dec 2026, 21:22–21:29 UTC: OpenCode ran out of free quota (429) and
    /// auto_failover moved to Claude, which was already at its 5-hour limit and
    /// stored as `model: "opus"`; 20 Claude relays followed in 7 minutes.
    #[tokio::test]
    async fn the_6_dec_incident_opens_no_conversation_notifies_once_and_schedules_one_resume() {
        use crate::acp::model_limits::{persist_hit, LimitScope, StoredLimit};
        use crate::commands::phantom_successor::{phantom_successor_with, ClaudeMeter};
        use crate::db::entities::conversation;
        use sea_orm::{EntityTrait, PaginatorTrait};

        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        let folder = crate::db::test_helpers::seed_folder(&db, "/tmp/incident").await;
        let conv = crate::db::test_helpers::seed_conversation(
            &db, folder, crate::models::AgentType::OpenCode,
        )
        .await;
        for (agent, model) in [
            ("claude_code", "claude-opus-5-5"),
            ("open_code", "deepseek-v4.1-flash-free"),
        ] {
            let stored = crate::acp::model_catalog::StoredCatalog {
                models: vec![crate::acp::model_catalog::ModelCatalogEntry {
                    id: model.to_string(),
                    label: None,
                }],
                seen_at: chrono::Utc::now(),
            };
            crate::db::service::app_metadata_service::upsert_value(
                &db.conn,
                &format!("{}{agent}", crate::acp::model_catalog::KEY_PREFIX),
                &serde_json::to_string(&stored).unwrap(),
            )
            .await
            .unwrap();
        }
        let now = chrono::Utc::now();
        let claude_reset = now + chrono::Duration::hours(3);
        let opencode_reset = now + chrono::Duration::hours(1);
        let limit = |scope, model: Option<&str>, resets| StoredLimit {
            scope,
            model: model.map(str::to_string),
            message: "hit".to_string(),
            hit_at: now,
            resets_hint: None,
            resets_at: Some(resets),
        };
        persist_hit(&db.conn, "claude_code", limit(LimitScope::Model, Some("opus"), claude_reset))
            .await
            .unwrap();
        persist_hit(&db.conn, "open_code", limit(LimitScope::Account, None, opencode_reset))
            .await
            .unwrap();
        let before = conversation::Entity::find().count(&db.conn).await.unwrap();

        let meter = ClaudeMeter { exhausted: true, resets_at: Some(claude_reset) };
        let resp = phantom_successor_with(
            &db.conn, crate::models::AgentType::OpenCode, None, Some(conv), meter,
        )
        .await
        .unwrap();
        assert!(resp.successor.is_none(), "nobody can take the conversation");

        let mut ledger = RelayLedger::default();
        let mut notices = 0;
        for i in 0..5 {
            let notice = register_exhaustion(
                &db.conn, &mut ledger, "julian", "conn-1", conv,
                crate::models::AgentType::OpenCode, resp.earliest_reset,
                now + chrono::Duration::seconds(i * 20),
            )
            .await;
            notices += usize::from(notice.is_some());
        }
        assert_eq!(notices, 1, "one notice");
        let rows = crate::commands::quota_resume::list_core(&db.conn).await.unwrap();
        assert_eq!(rows.len(), 1, "one scheduled resume");
        assert_eq!(rows[0].conversation_id, conv);
        let expected = opencode_reset + chrono::Duration::seconds(60);
        assert!((rows[0].resume_at - expected).num_seconds().abs() < 10, "{}", rows[0].resume_at);
        assert_eq!(
            conversation::Entity::find().count(&db.conn).await.unwrap(),
            before,
            "no new conversation"
        );
    }
}
