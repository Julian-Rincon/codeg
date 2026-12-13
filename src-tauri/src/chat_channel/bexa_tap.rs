//! Bexa tap (Phantom only, behind `PHANTOM_BEXA_TAP=1`).
//!
//! Mientras el espacio cifrado de la práctica está abierto, `nexus bexa tap` recibe cada mensaje
//! de texto de Telegram: si el mensaje habla de Bexa contesta una línea fija con código 0 y la
//! respuesta sale por stdout; cualquier otro caso (3, error, tiempo agotado) lo deja pasar igual
//! que sin el tap. Con el espacio cerrado Nexus siempre contesta 3 y Telegram funciona como siempre.
//!
//! El tap nunca guarda nada: es una llamada corta al CLI local, sin red y sin base de datos. El
//! despachador lo llama antes de registrar el mensaje, solo para mensajes de texto (sin
//! `callback_data`), de modo que lo que atiende no queda en el historial ni en los logs.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::agenda_tap::nexus_bin;
use super::types::IncomingCommand;

pub const FLAG: &str = "PHANTOM_BEXA_TAP";
const TEXT_TIMEOUT: Duration = Duration::from_secs(5);

/// Lo que el despachador hace con el mensaje después del tap.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Bexa lo tomó: hay que responder esto en el mismo chat y no reenviarlo al agente.
    Reply(String),
    /// Seguir exactamente como sin el tap.
    Forward,
}

pub fn enabled() -> bool {
    flag_on(std::env::var_os(FLAG).as_deref())
}

fn flag_on(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

/// El hook de texto: `Forward` significa «esto no es de Bexa, que siga su curso».
pub async fn intercept_text(cmd: &IncomingCommand) -> Outcome {
    if !enabled() {
        return Outcome::Forward;
    }
    match run_tap(&nexus_bin(), cmd.command_text.trim(), TEXT_TIMEOUT).await {
        Ok(reply) => {
            tracing::info!("[BexaTap] channel={}: handled", cmd.channel_id);
            Outcome::Reply(reply)
        }
        Err(why) => {
            tracing::info!("[BexaTap] channel={}: {why}, forwarded", cmd.channel_id);
            Outcome::Forward
        }
    }
}

async fn run_tap(bin: &Path, texto: &str, timeout: Duration) -> Result<String, String> {
    if texto.is_empty() {
        return Err("empty text".to_string());
    }
    let mut child = tokio::process::Command::new(bin)
        .arg("bexa")
        .arg("tap")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("spawn error ({})", e.kind()))?;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = serde_json::json!({ "texto": texto }).to_string();
        // Un CLI que sale antes de leer (espacio cerrado) rompe la tubería: da igual, manda su código.
        let _ = stdin.write_all(payload.as_bytes()).await;
    }
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => match out.status.code() {
            Some(0) => {
                let reply = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if reply.is_empty() {
                    Err("empty stdout".to_string())
                } else {
                    Ok(reply)
                }
            }
            Some(code) => Err(format!("exit {code}")),
            None => Err("killed by signal".to_string()),
        },
        Ok(Err(e)) => Err(format!("wait error ({})", e.kind())),
        Err(_) => Err("timeout".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_channel::forge_tap::tests::{fake_nexus, recorded_args};
    use crate::chat_channel::forge_tap::TEST_ENV_LOCK;
    use crate::chat_channel::types::{ChannelMessageTarget, IncomingCommand};

    fn text_cmd(text: &str) -> IncomingCommand {
        IncomingCommand {
            channel_id: 7,
            sender_id: "42".to_string(),
            command_text: text.to_string(),
            callback_data: None,
            target: ChannelMessageTarget::channel(7),
            metadata: serde_json::json!({}),
            voice_reply_lang: None,
        }
    }

    #[test]
    fn flag_is_on_only_for_exactly_one() {
        assert!(flag_on(Some(OsStr::new("1"))));
        for off in [None, Some(""), Some("0"), Some("true"), Some(" 1")] {
            assert!(!flag_on(off.map(OsStr::new)), "{off:?}");
        }
    }

    /// Toca `PHANTOM_BEXA_TAP` / `NEXUS_BIN`; usa el candado de entorno de los otros taps.
    #[tokio::test]
    async fn bexa_tap_off_leaves_plain_text_alone() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_nexus(dir.path(), "no debería correr", 0);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::remove_var(FLAG);

        let out = intercept_text(&text_cmd("¿qué pasó con el convenio de Bexa?")).await;
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out, Outcome::Forward);
        assert_eq!(
            recorded_args(dir.path()),
            None,
            "nexus ran with the flag off"
        );
    }

    #[tokio::test]
    async fn bexa_tap_blank_text_forwards_without_running_nexus() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_nexus(dir.path(), "no debería correr", 0);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::set_var(FLAG, "1");

        let out = intercept_text(&text_cmd("   ")).await;
        std::env::remove_var(FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out, Outcome::Forward);
        assert_eq!(
            recorded_args(dir.path()),
            None,
            "nexus ran for blank text"
        );
    }

    #[tokio::test]
    async fn bexa_tap_missing_binary_forwards() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("NEXUS_BIN", dir.path().join("no-such-nexus"));
        std::env::set_var(FLAG, "1");

        let out = intercept_text(&text_cmd("reunión con Bexa")).await;
        std::env::remove_var(FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out, Outcome::Forward);
    }

    /// `run_tap` neither touches the environment nor the database: safe to run unlocked.
    #[tokio::test]
    async fn run_tap_trims_stdout_and_reports_nonzero_exit() {
        let ok_dir = tempfile::tempdir().unwrap();
        let ok = fake_nexus(ok_dir.path(), "  Espacio Bexa abierto  ", 0);
        assert_eq!(
            run_tap(&ok, "hola", Duration::from_secs(5)).await,
            Ok("Espacio Bexa abierto".to_string())
        );
        assert_eq!(
            run_tap(&ok, "", Duration::from_secs(5)).await,
            Err("empty text".to_string())
        );

        let off_dir = tempfile::tempdir().unwrap();
        let off = fake_nexus(off_dir.path(), "", 3);
        assert_eq!(
            run_tap(&off, "hola", Duration::from_secs(5)).await,
            Err("exit 3".to_string())
        );
    }

    #[tokio::test]
    async fn bexa_tap_open_space_replies_without_forwarding() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_nexus(dir.path(), "Eso lo vemos en el espacio Bexa, en el PC.", 0);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::set_var(FLAG, "1");

        let out = intercept_text(&text_cmd("reunión con Bexa el lunes")).await;
        std::env::remove_var(FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(
            out,
            Outcome::Reply("Eso lo vemos en el espacio Bexa, en el PC.".to_string())
        );
    }

    #[tokio::test]
    async fn bexa_tap_not_mine_forwards() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_nexus(dir.path(), "", 3);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::set_var(FLAG, "1");

        let out = intercept_text(&text_cmd("ponme la alarma")).await;
        std::env::remove_var(FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out, Outcome::Forward);
    }
}
