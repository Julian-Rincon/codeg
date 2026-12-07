//! `phantom-compu` — local CLI to grant/end the computer-use entire-screen
//! share (d1) on KDE Plasma Wayland, and to persist auto-share-at-startup.
//!
//!   phantom-compu on [--leer]   share d1 in control (or read with --leer)
//!   phantom-compu off           end the d1 share
//!   phantom-compu stop          Stop: end everything, cut what is under way
//!   phantom-compu estado        what is shared right now
//!   phantom-compu auto on|off   share d1 at startup / re-activation
//!
//! `on` also turns on `screen_enabled` in the policy (Configuration →
//! Computer use), as the design allows; `auto on` persists the auto share and
//! turns on `screen_enabled`. Computer use itself ("uso del ordenador") must
//! be on for anything to share; `auto` needs it too.
//!
//! # Reaching the app, and why it is not reachable remotely
//!
//! The CLI talks to the *running* desktop app over its embedded web service
//! (`web`, `do_start_web_server_tauri`), always at **loopback**
//! `http://127.0.0.1:<port>` (port `web_service_port`, default 3080; never
//! `0.0.0.0` or Tailscale — `CODEG_HOST` wins for bind, but the CLI only
//! dials `127.0.0.1`). Auth is `Authorization: Bearer <web_service_token>`
//! read from the app's SQLite database `app_metadata.web_service_token`
//! (`$CODEG_DATA_DIR/codeg.db`, else `$XDG_DATA_HOME/app.codeg/codeg.db`,
//! else `~/.local/share/app.codeg/codeg.db`; `codeg-dev.db` for a debug
//! build). No secret is ever printed. On the app side `/api/computer_*` is
//! restricted to loopback callers (`computer_loopback_only`, checking the
//! peer address, failing closed) *and* requires the Bearer token, so it is
//! not reachable from another machine, a proxy, or Tailscale even though the
//! web service may bind a wider address; `phantom-compu` only ever dials
//! `127.0.0.1`. There is no remote route for granting computer use.
//!
//! If the app is not running, or its web service is off, or computer use /
//! the entire-screen switch is off, this reports exactly that and exits
//! non-zero; nothing is shared.

use std::path::PathBuf;
use std::process::ExitCode;

// ----------------------------------------------------------------------------
// Argument handling (pure; unit-tested).
// ----------------------------------------------------------------------------

/// What `phantom-compu` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Share d1. `read_only` (`--leer`) shares at `read`, not `control`.
    On { read_only: bool },
    /// End the d1 share.
    Off,
    /// Stop: everything revoked, anything under way cut off.
    Stop,
    /// What is shared right now.
    Estado,
    /// Persist auto-share-at-startup, and (on) turn on `screen_enabled`.
    Auto { on: bool },
}

/// A bad command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError(pub String);

/// Parse argv (without the program name).
pub fn parse_args(args: &[String]) -> Result<Command, CliError> {
    let mut it = args.iter().map(String::as_str);
    let Some(first) = it.next() else {
        return Err(CliError(usage()));
    };
    let rest: Vec<&str> = it.collect();
    match first {
        "on" => {
            let mut read_only = false;
            for arg in &rest {
                match *arg {
                    "--leer" => read_only = true,
                    other => {
                        return Err(CliError(format!(
                            "unknown option {other:?} for `on`\n{}",
                            usage()
                        )))
                    }
                }
            }
            Ok(Command::On { read_only })
        }
        "off" => no_args("off", &rest).map(|_| Command::Off),
        "stop" => no_args("stop", &rest).map(|_| Command::Stop),
        "estado" | "status" => no_args(first, &rest).map(|_| Command::Estado),
        "auto" => match rest.as_slice() {
            ["on"] => Ok(Command::Auto { on: true }),
            ["off"] => Ok(Command::Auto { on: false }),
            _ => Err(CliError(format!(
                "`auto` takes exactly one of `on` or `off`\n{}",
                usage()
            ))),
        },
        "--help" | "-h" | "help" => Err(CliError(usage())),
        other => Err(CliError(format!("unknown command {other:?}\n{}", usage()))),
    }
}

fn no_args(cmd: &str, rest: &[&str]) -> Result<(), CliError> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(CliError(format!(
            "`{cmd}` takes no arguments, got {:?}\n{}",
            rest,
            usage()
        )))
    }
}

fn usage() -> String {
    "usage:\n  phantom-compu on [--leer]   share the entire screen (d1)\n  phantom-compu off           end the d1 share\n  phantom-compu stop          Stop: end everything\n  phantom-compu estado        what is shared\n  phantom-compu auto on|off   share d1 at startup\n"
        .to_string()
}

// ----------------------------------------------------------------------------
// Reaching the running app.
// ----------------------------------------------------------------------------

const DEFAULT_PORT: u16 = 3080;

/// Where the app's database is.
fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CODEG_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    // Phantom's service sets CODEG_DATA_DIR in its EnvironmentFile, which a
    // terminal never sees: read it from there, as the service does.
    let env_file = home.join(".config").join("codeg").join("server.env");
    if let Some(dir) = std::fs::read_to_string(&env_file)
        .ok()
        .and_then(|text| data_dir_from_env_file(&text))
    {
        return dir;
    }
    let xdg = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));
    xdg.join("app.codeg")
}

/// `CODEG_DATA_DIR` from a systemd EnvironmentFile's text, if it sets one.
fn data_dir_from_env_file(text: &str) -> Option<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("CODEG_DATA_DIR="))
        .map(|v| v.trim().trim_matches('"').trim_matches('\''))
        .filter(|v| !v.is_empty())
        .next_back()
        .map(PathBuf::from)
}

/// The app's web-service token, from `app_metadata.web_service_token`.
async fn web_service_token(data_dir: &std::path::Path) -> Option<String> {
    if let Some(tok) = std::env::var("PHANTOM_COMPU_TOKEN").ok().filter(|t| !t.is_empty()) {
        return Some(tok);
    }
    // codeg.db (release), codeg-dev.db (debug build).
    let candidates = [data_dir.join("codeg.db"), data_dir.join("codeg-dev.db")];
    for db in candidates {
        if !db.exists() {
            continue;
        }
        if let Some(tok) = read_meta(&db, "web_service_token").await {
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    None
}

/// The port the app's web service is on, or 3080.
async fn web_service_port(data_dir: &std::path::Path) -> u16 {
    if let Ok(p) = std::env::var("PHANTOM_COMPU_PORT") {
        if let Ok(p) = p.parse() {
            return p;
        }
    }
    for db in [data_dir.join("codeg.db"), data_dir.join("codeg-dev.db")] {
        if let Some(v) = read_meta(&db, "web_service_port").await {
            if let Ok(p) = v.parse() {
                return p;
            }
        }
    }
    DEFAULT_PORT
}

/// Read one `app_metadata` value from a SQLite database, read-only.
async fn read_meta(db: &std::path::Path, key: &str) -> Option<String> {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
    let url = format!("sqlite:{}?mode=ro", db.to_string_lossy());
    let conn = Database::connect(url).await.ok()?;
    let row = conn
        .query_one(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT value FROM app_metadata WHERE key = ? AND deleted_at IS NULL LIMIT 1",
            [key.into()],
        ))
        .await
        .ok()?;
    row.and_then(|r| r.try_get::<String>("", "value").ok())
}

struct App {
    /// `http://127.0.0.1:<port>` — loopback only.
    base: String,
    token: String,
    http: reqwest::Client,
}

impl App {
    async fn connect() -> Result<App, String> {
        let data_dir = data_dir();
        // Explicit override (still loopback-only: host part is replaced).
        let base = match std::env::var("PHANTOM_COMPU_URL").ok().filter(|s| !s.is_empty()) {
            Some(url) => {
                // Only ever dial loopback; strip any host the caller put.
                let port = url
                    .rsplit(':')
                    .next()
                    .and_then(|p| p.parse::<u16>().ok())
                    .unwrap_or(DEFAULT_PORT);
                format!("http://127.0.0.1:{port}")
            }
            None => {
                let port = web_service_port(&data_dir).await;
                format!("http://127.0.0.1:{port}")
            }
        };
        let token = web_service_token(&data_dir)
            .await
            .ok_or_else(|| {
                format!(
                    "no web-service token found (app_metadata.web_service_token in {}); is Phantom \
                     running with its web service on?",
                    data_dir.display()
                )
            })?;
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(App { base, token, http })
    }

    /// POST a `/api/computer_*` route with JSON; returns body text.
    async fn post(&self, route: &str, body: serde_json::Value) -> Result<String, String> {
        let url = format!("{}/api/computer{}", self.base, route);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("could not reach the app at {}: {e}", self.base))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            Ok(text)
        } else {
            // No secrets in messages; the app's own error is not sensitive.
            Err(format!("{url} → {status}: {}", text.trim()))
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_args(&argv) {
        Ok(c) => c,
        Err(CliError(msg)) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let app = match App::connect().await {
        Ok(app) => app,
        Err(e) => {
            eprintln!("phantom-compu: {e}");
            return ExitCode::FAILURE;
        }
    };
    match run(&app, command).await {
        Ok(out) => {
            if !out.is_empty() {
                println!("{out}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("phantom-compu: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(app: &App, command: Command) -> Result<String, String> {
    match command {
        Command::On { read_only } => {
            // Enable sharing-the-entire-screen policy if needed (as allowed);
            // computer use itself must already be on.
            app.post("_set_screen_enabled", serde_json::json!({ "enabled": true })).await?;
            let level = if read_only { "read" } else { "control" };
            let shared = app.post("_share_screen", serde_json::json!({ "level": level })).await?;
            Ok(summarize(&shared))
        }
        Command::Off => {
            // End d1 (not every window): share the screen at none.
            let shared = app.post("_share_screen", serde_json::json!({ "level": "none" })).await?;
            Ok(summarize(&shared))
        }
        Command::Stop => {
            app.post("_stop", serde_json::json!({})).await?;
            Ok("Stop: everything revoked".to_string())
        }
        Command::Estado => {
            let shared = app.post("_shared_state", serde_json::json!({})).await?;
            Ok(summarize(&shared))
        }
        Command::Auto { on } => {
            app.post("_set_auto_screen", serde_json::json!({ "enabled": on })).await?;
            if on {
                app.post("_set_screen_enabled", serde_json::json!({ "enabled": true })).await?;
            }
            Ok(if on {
                "auto on: d1 shares at startup (needs computer use + entire-screen on)".to_string()
            } else {
                "auto off".to_string()
            })
        }
    }
}

/// A short line from a SharedState / SharedScreen JSON answer.
fn summarize(json: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return json.to_string();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(screen) = v.get("screen").and_then(|s| s.as_object()) {
        let level = screen.get("level").and_then(|l| l.as_str()).unwrap_or("?");
        parts.push(format!("d1 (entire screen): {level}"));
    } else if v.get("screen").is_some() {
        parts.push("d1 (entire screen)".to_string());
    }
    let windows = v.get("shared").and_then(|s| s.as_array()).map(|a| a.len()).unwrap_or(0);
    let apps = v.get("apps").and_then(|s| s.as_array()).map(|a| a.len()).unwrap_or(0);
    parts.push(format!("{windows} window(s), {apps} app(s) shared"));
    parts.join("; ")
}

// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_service_env_file_names_the_data_dir() {
        let text = "# comment\nCODEG_HOST=127.0.0.1\nCODEG_DATA_DIR=/home/x/.local/share/codeg\n";
        assert_eq!(
            data_dir_from_env_file(text),
            Some(PathBuf::from("/home/x/.local/share/codeg"))
        );
        assert_eq!(data_dir_from_env_file("#CODEG_DATA_DIR=/a\nOTHER=1\n"), None);
        assert_eq!(
            data_dir_from_env_file("CODEG_DATA_DIR=\"/q\"\n"),
            Some(PathBuf::from("/q"))
        );
    }

    #[test]
    fn on_defaults_to_control_and_leer_makes_read_only() {
        assert_eq!(parse_args(&args(&["on"])).unwrap(), Command::On { read_only: false });
        assert_eq!(
            parse_args(&args(&["on", "--leer"])).unwrap(),
            Command::On { read_only: true }
        );
    }

    #[test]
    fn on_rejects_unknown_options() {
        assert!(parse_args(&args(&["on", "--read"])).is_err());
        assert!(parse_args(&args(&["on", "extra"])).is_err());
        assert!(parse_args(&args(&["on", "--leer", "--leer"])).unwrap() == Command::On { read_only: true });
    }

    #[test]
    fn off_stop_estado_take_no_arguments() {
        assert_eq!(parse_args(&args(&["off"])).unwrap(), Command::Off);
        assert_eq!(parse_args(&args(&["stop"])).unwrap(), Command::Stop);
        assert_eq!(parse_args(&args(&["estado"])).unwrap(), Command::Estado);
        assert!(parse_args(&args(&["off", "x"])).is_err());
        assert!(parse_args(&args(&["stop", "x"])).is_err());
        assert!(parse_args(&args(&["estado", "x"])).is_err());
    }

    #[test]
    fn auto_needs_exactly_on_or_off() {
        assert_eq!(parse_args(&args(&["auto", "on"])).unwrap(), Command::Auto { on: true });
        assert_eq!(parse_args(&args(&["auto", "off"])).unwrap(), Command::Auto { on: false });
        assert!(parse_args(&args(&["auto"])).is_err());
        assert!(parse_args(&args(&["auto", "on", "off"])).is_err());
        assert!(parse_args(&args(&["auto", "yes"])).is_err());
    }

    #[test]
    fn no_args_and_unknown_commands_are_usage_errors() {
        assert!(parse_args(&[]).is_err());
        assert!(parse_args(&args(&["bogus"])).is_err());
        assert!(parse_args(&args(&["--help"])).is_err());
    }
}
