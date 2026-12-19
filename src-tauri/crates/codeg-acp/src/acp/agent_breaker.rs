//! Circuit breaker por agente (Phantom): un agente que falla sin ser cuota
//! (turno vacío, sesión sin iniciar, autenticación caída, prompt rechazado) sale
//! de la cadena de respaldo un tiempo, en vez de volver a ofrecerse.
//!
//! Por qué existe: `model_limits` solo reconoce cuota agotada por texto. Cuando el
//! respaldo (Antigravity, Gemini CLI) no daba cuota sino un turno vacío o una
//! conexión que nunca arrancaba, nada lo marcaba, así que seguía siendo el
//! sucesor mejor clasificado y el chat se quedaba girando sin llegar a Hermes
//! ni a los demás (15 dic: #491 Antigravity `in_progress` para siempre, #492 y
//! #493 Gemini con `stop_reason=empty` a los 50 ms).
//!
//! Un breaker abierto se guarda como un límite de cuenta en `model_limits`
//! (misma clave `phantom.model_limits`), así que todo lo que ya lee los límites
//! (sucesor, router, `exhausted_message`, panel) lo ve sin cambios: qué agente
//! está caído (`agent`), por qué (`message`) y hasta cuándo (`resets_at`).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Duration, Utc};

use crate::acp::model_limits::{self, LimitHit, LimitScope};
use crate::acp::AcpEvent;
use crate::models::AgentType;

/// Fallos seguidos (sin un turno bueno en medio) que abren el breaker cuando el
/// fallo no es grave por sí solo.
pub const TRIP_AFTER: u32 = 2;
/// Dos fallos separados por más que esto no cuentan como seguidos.
const STREAK_WINDOW_MINUTES: i64 = 30;
/// Cuánto espera una conexión nueva a llegar a `Connected` antes de darla por colgada.
pub const STALL_SECS: u64 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// El agente pide volver a iniciar sesión (ACP -32000): no se arregla solo.
    Auth,
    /// Turno terminado sin una sola respuesta.
    NoOutput,
    /// El agente rechazó el prompt sin ser cuota.
    Rejected,
    /// La conexión nunca llegó a `Connected` (se queda girando).
    Stalled,
    /// El proceso del agente no arrancó.
    SpawnFailed,
}

impl FailureKind {
    fn cooldown(self) -> Duration {
        match self {
            FailureKind::Auth => Duration::hours(6),
            FailureKind::Stalled => Duration::minutes(30),
            FailureKind::NoOutput | FailureKind::Rejected | FailureKind::SpawnFailed => {
                Duration::minutes(20)
            }
        }
    }

    /// Fallos seguidos que lo abren: la autenticación y el cuelgue son
    /// concluyentes con uno; el resto pide repetirse.
    fn threshold(self) -> u32 {
        match self {
            FailureKind::Auth | FailureKind::Stalled => 1,
            _ => TRIP_AFTER,
        }
    }

    pub fn reason_es(self) -> &'static str {
        match self {
            FailureKind::Auth => "necesita iniciar sesión de nuevo",
            FailureKind::NoOutput => "terminó turnos sin responder",
            FailureKind::Rejected => "rechazó el prompt",
            FailureKind::Stalled => "no arrancó la sesión (se quedó girando)",
            FailureKind::SpawnFailed => "no pudo iniciar el proceso",
        }
    }
}

/// Qué fallo (si alguno) representa el `code` de un `AcpEvent::Error`. Los turnos
/// vacíos por hook del usuario no cuentan: el agente no falló.
pub fn classify_error_code(code: Option<&str>) -> Option<FailureKind> {
    match code? {
        "turn_failed_auth_required" => Some(FailureKind::Auth),
        "turn_failed_empty" | "turn_failed_empty_metadata" | "turn_failed_empty_protocol" => {
            Some(FailureKind::NoOutput)
        }
        "turn_failed_rejected" => Some(FailureKind::Rejected),
        _ => None,
    }
}

/// Claude Code es el agente principal: un turno vacío (hooks, cancelaciones) no
/// debe sacarlo de la cadena; sí una sesión caducada o colgada.
fn is_exempt(agent: AgentType, kind: FailureKind) -> bool {
    agent == AgentType::ClaudeCode
        && matches!(
            kind,
            FailureKind::NoOutput | FailureKind::Rejected | FailureKind::SpawnFailed
        )
}

/// Un breaker que se acaba de abrir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trip {
    pub kind: FailureKind,
    pub failures: u32,
    pub until: DateTime<Utc>,
}

impl Trip {
    /// El límite de cuenta que lo representa en `model_limits`.
    pub fn to_hit(&self) -> LimitHit {
        LimitHit {
            scope: LimitScope::Account,
            message: format!(
                "Fuera de la cadena de respaldo: {} ({} fallo{} seguido{})",
                self.kind.reason_es(),
                self.failures,
                if self.failures == 1 { "" } else { "s" },
                if self.failures == 1 { "" } else { "s" },
            ),
            resets_hint: Some(format!(
                "reintenta a las {} (hora de Bogotá)",
                model_limits::hhmm_bogota(self.until)
            )),
            resets_at: Some(self.until),
        }
    }
}

#[derive(Debug, Default)]
struct Streak {
    count: u32,
    last_at: Option<DateTime<Utc>>,
}

/// Contadores de fallos seguidos por agente. Sin E/S: el estado global lo envuelve.
#[derive(Debug, Default)]
pub struct Breaker {
    streaks: HashMap<String, Streak>,
}

impl Breaker {
    /// Anota un fallo; devuelve el `Trip` cuando este fallo abre el breaker.
    pub fn failure(
        &mut self,
        agent: AgentType,
        kind: FailureKind,
        now: DateTime<Utc>,
    ) -> Option<Trip> {
        if is_exempt(agent, kind) {
            return None;
        }
        let streak = self.streaks.entry(agent.as_wire().into_owned()).or_default();
        let fresh = streak
            .last_at
            .is_some_and(|at| now - at <= Duration::minutes(STREAK_WINDOW_MINUTES));
        streak.count = if fresh { streak.count + 1 } else { 1 };
        streak.last_at = Some(now);
        if streak.count < kind.threshold() {
            return None;
        }
        let failures = streak.count;
        // Abierto: el siguiente intento, pasado el enfriamiento, empieza de cero.
        *streak = Streak::default();
        Some(Trip {
            kind,
            failures,
            until: now + kind.cooldown(),
        })
    }

    /// Un turno bueno: la racha de fallos se borra.
    pub fn success(&mut self, agent: AgentType) {
        self.streaks.remove(agent.as_wire().as_ref());
    }
}

fn global() -> &'static Mutex<Breaker> {
    static B: OnceLock<Mutex<Breaker>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(Breaker::default()))
}

/// Anota un fallo de `agent` y, si abre el breaker, lo guarda y lo deja en el log.
pub fn note_failure(agent: AgentType, kind: FailureKind) {
    let trip = match global().lock() {
        Ok(mut b) => b.failure(agent, kind, Utc::now()),
        Err(_) => None,
    };
    let Some(trip) = trip else {
        tracing::info!(
            target: "codeg_lib::acp::agent_breaker",
            agent = %agent.as_wire(),
            kind = ?kind,
            "[respaldo] fallo anotado; todavía no abre el breaker"
        );
        return;
    };
    tracing::warn!(
        target: "codeg_lib::acp::agent_breaker",
        agent = %agent.as_wire(),
        kind = ?trip.kind,
        failures = trip.failures,
        until = %model_limits::hhmm_bogota(trip.until),
        "[respaldo] {} fuera de la cadena hasta las {} (Bogotá): {}",
        agent.as_wire(),
        model_limits::hhmm_bogota(trip.until),
        trip.kind.reason_es()
    );
    model_limits::record_hit_unless_longer(agent, trip.to_hit());
}

/// Un turno bueno de `agent`.
pub fn note_success(agent: AgentType) {
    if let Ok(mut b) = global().lock() {
        b.success(agent);
    }
}

/// Punto de entrada desde `emit`: mira cada evento por un fallo de agente o un
/// turno bueno. Barato y síncrono, como `detect_limit`.
pub fn observe_event(agent: AgentType, event: &AcpEvent) {
    match event {
        AcpEvent::Error { code, .. } => {
            if let Some(kind) = classify_error_code(code.as_deref()) {
                note_failure(agent, kind);
            }
        }
        AcpEvent::TurnComplete { stop_reason, .. } if stop_reason == "end_turn" => {
            note_success(agent);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(min: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::minutes(min)
    }

    /// Reproduce el 15 dic: Gemini termina el turno vacío una y otra vez y nada lo saca.
    #[test]
    fn repeated_empty_turns_open_the_breaker_for_the_agent() {
        let mut b = Breaker::default();
        assert_eq!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(0)), None);
        let trip = b
            .failure(AgentType::Gemini, FailureKind::NoOutput, t(1))
            .expect("el segundo fallo seguido abre el breaker");
        assert_eq!(trip.failures, 2);
        assert_eq!(trip.until, t(1) + Duration::minutes(20));
    }

    #[test]
    fn auth_and_stall_open_at_once_with_their_own_cooldown() {
        let mut b = Breaker::default();
        let auth = b.failure(AgentType::Gemini, FailureKind::Auth, t(0)).unwrap();
        assert_eq!(auth.until, t(0) + Duration::hours(6));
        let stall = b
            .failure(AgentType::Antigravity, FailureKind::Stalled, t(0))
            .unwrap();
        assert_eq!(stall.until, t(0) + Duration::minutes(30));
    }

    #[test]
    fn a_good_turn_resets_the_streak() {
        let mut b = Breaker::default();
        assert!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(0)).is_none());
        b.success(AgentType::Gemini);
        assert!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(1)).is_none());
    }

    #[test]
    fn failures_far_apart_are_not_a_streak() {
        let mut b = Breaker::default();
        assert!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(0)).is_none());
        assert!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(31)).is_none());
    }

    #[test]
    fn streaks_are_per_agent() {
        let mut b = Breaker::default();
        assert!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(0)).is_none());
        assert!(b.failure(AgentType::Antigravity, FailureKind::NoOutput, t(1)).is_none());
    }

    #[test]
    fn claude_is_not_pulled_out_for_empty_turns_but_is_for_auth() {
        let mut b = Breaker::default();
        for i in 0..5 {
            assert!(b.failure(AgentType::ClaudeCode, FailureKind::NoOutput, t(i)).is_none());
        }
        assert!(b.failure(AgentType::ClaudeCode, FailureKind::Auth, t(6)).is_some());
    }

    #[test]
    fn after_opening_the_count_starts_over() {
        let mut b = Breaker::default();
        b.failure(AgentType::Gemini, FailureKind::NoOutput, t(0));
        assert!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(1)).is_some());
        assert!(b.failure(AgentType::Gemini, FailureKind::NoOutput, t(2)).is_none());
    }

    #[test]
    fn error_codes_map_to_failures_and_hook_stops_do_not_count() {
        assert_eq!(classify_error_code(Some("turn_failed_auth_required")), Some(FailureKind::Auth));
        assert_eq!(classify_error_code(Some("turn_failed_empty")), Some(FailureKind::NoOutput));
        assert_eq!(classify_error_code(Some("turn_failed_empty_hook")), None);
        assert_eq!(classify_error_code(Some("turn_failed_refusal")), None);
        assert_eq!(classify_error_code(None), None);
    }

    /// El breaker abierto se ve como un límite de cuenta con el motivo y la hora.
    #[test]
    fn an_open_breaker_is_an_account_limit_with_reason_and_deadline() {
        let mut b = Breaker::default();
        let trip = b.failure(AgentType::Antigravity, FailureKind::Stalled, t(0)).unwrap();
        let hit = trip.to_hit();
        assert_eq!(hit.scope, LimitScope::Account);
        assert!(hit.message.contains("se quedó girando"), "{}", hit.message);
        assert!(hit.message.contains("1 fallo seguido"), "{}", hit.message);
        assert_eq!(hit.resets_at, Some(t(30)));
        assert!(hit.resets_hint.unwrap().contains("hora de Bogotá"));
    }
}
