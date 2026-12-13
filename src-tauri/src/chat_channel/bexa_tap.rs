//! Bexa tap (Phantom only, behind `PHANTOM_BEXA_TAP=1`).
//!
//! Mientras el espacio cifrado de la práctica está abierto, `nexus bexa tap` recibe cada mensaje
//! de texto de Telegram: si el mensaje habla de Bexa contesta una línea fija con código 0 y la
//! respuesta sale por stdout; un 3 significa «no es mío» y lo deja pasar como sin el tap. Con el
//! espacio cerrado Nexus siempre contesta 3 y Telegram funciona como siempre.
//!
//! Con el espacio ABIERTO (gocryptfs montado según `/proc/self/mounts`) el tap falla CERRADO: si
//! `nexus` no arranca, tarda o sale con un código que no es 0 ni 3, el mensaje no se reenvía al
//! agente; se contesta una línea fija de reintento. Sin el espacio montado, un fallo se reenvía
//! como antes — no hay nada de Bexa que proteger.
//!
//! El tap nunca guarda nada: es una llamada corta al CLI local, sin red y sin base de datos. Los
//! adjuntos se deciden por su `caption` ANTES de descargarlos o guardarlos; si el tap los toma, el
//! archivo no llega a `~/.local/share/nexus/telegram`.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::agenda_tap::nexus_bin;
use super::types::IncomingCommand;

pub const FLAG: &str = "PHANTOM_BEXA_TAP";
const TEXT_TIMEOUT: Duration = Duration::from_secs(5);

/// Se responde esto, en vez de reenviar al agente, cuando el espacio está
/// abierto y el tap no pudo decidir (fallo, arranque imposible, tiempo agotado
/// o ningún texto con el que decidir).
pub const RETRY_LINE: &str =
    "No pude comprobar si esto es del espacio Bexa; reinténtalo en un momento.";

/// Marca en `metadata` de un mensaje cuyo tap ya se decidió antes de guardar
/// el adjunto, para que el despachador no lo repita sobre el texto generado.
const DECIDED_KEY: &str = "phantom_bexa_tap_decided";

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

/// Already decided for this message (see [`mark_decided`]).
pub fn already_decided(metadata: &serde_json::Value) -> bool {
    metadata.get(DECIDED_KEY).is_some()
}

/// Records that the tap was consulted before the attachment was saved, so the
/// dispatcher forwards the generated text without tapping it again.
pub fn mark_decided(metadata: &mut serde_json::Value) {
    if !metadata.is_object() {
        *metadata = serde_json::json!({});
    }
    metadata[DECIDED_KEY] = serde_json::Value::Bool(true);
}

/// El hook de texto: `Forward` significa «esto no es de Bexa, que siga su curso».
pub async fn intercept_text(cmd: &IncomingCommand) -> Outcome {
    intercept_text_with(cmd, space_mounted()).await
}

async fn intercept_text_with(cmd: &IncomingCommand, mounted: bool) -> Outcome {
    if !enabled() {
        return Outcome::Forward;
    }
    decide_with(
        &nexus_bin(),
        cmd.channel_id,
        &cmd.command_text,
        TEXT_TIMEOUT,
        mounted,
    )
    .await
}

/// Decide an attachment by its caption, before the file is downloaded or
/// saved. An empty caption cannot be judged: with the space open it fails
/// closed, because the file itself could be Bexa's.
pub async fn intercept_attachment(channel_id: i32, caption: &str) -> Outcome {
    if !enabled() {
        return Outcome::Forward;
    }
    decide_with(
        &nexus_bin(),
        channel_id,
        caption,
        TEXT_TIMEOUT,
        space_mounted(),
    )
    .await
}

/// `$HOME/Bexa` mounted by gocryptfs, per `/proc/self/mounts`.
pub fn space_mounted() -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else {
        return false;
    };
    mounts_report_gocryptfs(&mounts, &home.join("Bexa"))
}

fn mounts_report_gocryptfs(mounts: &str, mount_point: &Path) -> bool {
    mounts.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let (Some(_device), Some(point), Some(fstype)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        fstype == "fuse.gocryptfs" && Path::new(&unescape_mount_field(point)) == mount_point
    })
}

/// `/proc/self/mounts` escapes space, tab, newline and backslash as `\ooo`.
fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let code = (bytes[i + 1] - b'0') as u16 * 64
                + (bytes[i + 2] - b'0') as u16 * 8
                + (bytes[i + 3] - b'0') as u16;
            decoded.push(code as u8);
            i += 4;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// `nexus bexa tap`'s answer: taken with a reply, explicitly not mine (exit
/// 3), or a failure that must be judged against whether the space is open.
#[derive(Debug, PartialEq, Eq)]
enum Tap {
    Taken(String),
    NotMine,
    Failed(String),
}

async fn decide_with(
    bin: &Path,
    channel_id: i32,
    text: &str,
    timeout: Duration,
    mounted: bool,
) -> Outcome {
    let text = text.trim();
    if text.is_empty() {
        return failed(channel_id, "no text to decide", mounted);
    }
    match run_tap(bin, text, timeout).await {
        Tap::Taken(reply) => {
            tracing::info!("[BexaTap] channel={channel_id}: handled");
            Outcome::Reply(reply)
        }
        Tap::NotMine => {
            tracing::info!("[BexaTap] channel={channel_id}: not Bexa, forwarded");
            Outcome::Forward
        }
        Tap::Failed(why) => failed(channel_id, &why, mounted),
    }
}

fn failed(channel_id: i32, why: &str, mounted: bool) -> Outcome {
    if mounted {
        tracing::info!("[BexaTap] channel={channel_id}: {why}, space open: failing closed");
        Outcome::Reply(RETRY_LINE.to_string())
    } else {
        tracing::info!("[BexaTap] channel={channel_id}: {why}, forwarded");
        Outcome::Forward
    }
}

async fn run_tap(bin: &Path, texto: &str, timeout: Duration) -> Tap {
    if texto.is_empty() {
        return Tap::Failed("empty text".to_string());
    }
    let mut child = match tokio::process::Command::new(bin)
        .arg("bexa")
        .arg("tap")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Tap::Failed(format!("spawn error ({})", e.kind())),
    };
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
                    Tap::Failed("empty stdout".to_string())
                } else {
                    Tap::Taken(reply)
                }
            }
            Some(3) => Tap::NotMine,
            Some(code) => Tap::Failed(format!("exit {code}")),
            None => Tap::Failed("killed by signal".to_string()),
        },
        Ok(Err(e)) => Tap::Failed(format!("wait error ({})", e.kind())),
        Err(_) => Tap::Failed("timeout".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_channel::forge_tap::tests::{fake_nexus, recorded_args};
    use crate::chat_channel::forge_tap::TEST_ENV_LOCK;
    use crate::chat_channel::types::{ChannelMessageTarget, IncomingCommand};
    use std::path::PathBuf;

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

    /// A fake `nexus` that never answers before `run_tap` gives up.
    fn fake_slow_nexus(dir: &Path) -> PathBuf {
        let bin = dir.join("nexus");
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg("printf '%s' \"$1\" > \"$2\" && chmod +x \"$2\"")
            .arg("sh")
            .arg("#!/bin/sh\nsleep 5\nexit 3\n")
            .arg(&bin)
            .status()
            .expect("write fake nexus")
            .success();
        assert!(ok);
        bin
    }

    #[test]
    fn flag_is_on_only_for_exactly_one() {
        assert!(flag_on(Some(OsStr::new("1"))));
        for off in [None, Some(""), Some("0"), Some("true"), Some(" 1")] {
            assert!(!flag_on(off.map(OsStr::new)), "{off:?}");
        }
    }

    #[test]
    fn mount_detection_matches_the_bexa_mountpoint_only() {
        let mounts = "\
/dev/sda1 / ext4 rw,relatime 0 0
/home/ana/Bexa /home/ana/Bexa fuse.gocryptfs rw,nosuid,nodev 0 0
/home/ana/Bexa2 /home/ana/Bexa2 fuse.gocryptfs rw 0 0
/home/ana/otro /home/ana/otro fuse.sshfs rw 0 0
";
        assert!(mounts_report_gocryptfs(
            mounts,
            Path::new("/home/ana/Bexa")
        ));
        assert!(mounts_report_gocryptfs(
            mounts,
            Path::new("/home/ana/Bexa2")
        ));
        assert!(!mounts_report_gocryptfs(
            mounts,
            Path::new("/home/ana/otro")
        ));
        assert!(!mounts_report_gocryptfs(mounts, Path::new("/home/ana")));
        assert!(!mounts_report_gocryptfs(
            mounts,
            Path::new("/home/ana/Bexa3")
        ));
    }

    #[test]
    fn mount_fields_unescape_octal_escapes() {
        let mounts = "/dev/sda1 /home/ana/Bexa\\040priv fuse.gocryptfs rw 0 0\n";
        assert!(mounts_report_gocryptfs(
            mounts,
            Path::new("/home/ana/Bexa priv")
        ));
    }

    #[test]
    fn mark_decided_survives_a_non_object_metadata() {
        let mut metadata = serde_json::json!("not an object");
        assert!(!already_decided(&metadata));
        mark_decided(&mut metadata);
        assert!(already_decided(&metadata));
    }

    /// Toca `PHANTOM_BEXA_TAP` / `NEXUS_BIN`; usa el candado de entorno de los otros taps.
    #[tokio::test]
    async fn bexa_tap_off_leaves_plain_text_alone() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_nexus(dir.path(), "no debería correr", 0);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::remove_var(FLAG);

        let out = intercept_text_with(&text_cmd("¿qué pasó con el convenio de Bexa?"), true).await;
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

        let out = intercept_text_with(&text_cmd("   "), false).await;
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
    async fn bexa_tap_missing_binary_forwards_when_the_space_is_closed() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("NEXUS_BIN", dir.path().join("no-such-nexus"));
        std::env::set_var(FLAG, "1");

        let out = intercept_text_with(&text_cmd("reunión con Bexa"), false).await;
        std::env::remove_var(FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out, Outcome::Forward);
    }

    #[tokio::test]
    async fn bexa_tap_missing_binary_fails_closed_when_the_space_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-nexus");
        assert_eq!(
            decide_with(&missing, 7, "reunión con Bexa", TEXT_TIMEOUT, true).await,
            Outcome::Reply(RETRY_LINE.to_string())
        );
    }

    /// `run_tap` neither touches the environment nor the database: safe to run unlocked.
    #[tokio::test]
    async fn run_tap_trims_stdout_and_distinguishes_not_mine_from_failure() {
        let ok_dir = tempfile::tempdir().unwrap();
        let ok = fake_nexus(ok_dir.path(), "  Espacio Bexa abierto  ", 0);
        assert_eq!(
            run_tap(&ok, "hola", Duration::from_secs(5)).await,
            Tap::Taken("Espacio Bexa abierto".to_string())
        );
        assert_eq!(
            run_tap(&ok, "", Duration::from_secs(5)).await,
            Tap::Failed("empty text".to_string())
        );

        let off_dir = tempfile::tempdir().unwrap();
        let off = fake_nexus(off_dir.path(), "", 3);
        assert_eq!(
            run_tap(&off, "hola", Duration::from_secs(5)).await,
            Tap::NotMine
        );

        let broken_dir = tempfile::tempdir().unwrap();
        let broken = fake_nexus(broken_dir.path(), "", 4);
        assert_eq!(
            run_tap(&broken, "hola", Duration::from_secs(5)).await,
            Tap::Failed("exit 4".to_string())
        );
    }

    #[tokio::test]
    async fn a_timeout_fails_closed_only_while_the_space_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let slow = fake_slow_nexus(dir.path());
        let short = Duration::from_millis(200);

        assert_eq!(
            decide_with(&slow, 7, "convenio de Bexa", short, true).await,
            Outcome::Reply(RETRY_LINE.to_string())
        );
        assert_eq!(
            decide_with(&slow, 7, "convenio de Bexa", short, false).await,
            Outcome::Forward
        );
    }

    #[tokio::test]
    async fn bexa_tap_open_space_replies_without_forwarding() {
        let _env = TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_nexus(dir.path(), "Eso lo vemos en el espacio Bexa, en el PC.", 0);
        std::env::set_var("NEXUS_BIN", &bin);
        std::env::set_var(FLAG, "1");

        let out = intercept_text_with(&text_cmd("reunión con Bexa el lunes"), false).await;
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

        let out = intercept_text_with(&text_cmd("ponme la alarma"), true).await;
        std::env::remove_var(FLAG);
        std::env::remove_var("NEXUS_BIN");
        assert_eq!(out, Outcome::Forward);
    }

    #[tokio::test]
    async fn an_attachment_without_a_caption_fails_closed_while_the_space_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_nexus(dir.path(), "no debería correr", 0);
        assert_eq!(
            decide_with(&bin, 7, "   ", Duration::from_secs(5), true).await,
            Outcome::Reply(RETRY_LINE.to_string())
        );
        assert_eq!(
            recorded_args(dir.path()),
            None,
            "nothing to decide means nexus must not run"
        );
    }
}
