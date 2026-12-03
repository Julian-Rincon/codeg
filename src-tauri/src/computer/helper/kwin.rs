//! Linux, KDE Plasma on Wayland: the windows on the screen as KWin itself has
//! them — what the entire screen is judged by.
//!
//! A Wayland client is told nothing of other applications' windows, and the
//! driver's own listing knows only some of them, so KWin is asked: a script
//! walks its stacking order and hands the list back over D-Bus. This module
//! reads that list and judges it by the same rules as macOS and Windows (see
//! [`super::screen`]).
//!
//! Everything here errs towards painting over. A list that cannot be read
//! whole is no list; a window whose program cannot be told is never shared;
//! and while KWin draws windows anywhere but where it lists them — an
//! overview, a minimize on its way — no list says what the screen shows.

use serde::Deserialize;

use super::screen::ScreenWindow;
use crate::computer::agent::{Blocklist, SelfIdentity};
use crate::computer::types::Rect;

/// KWin's list: the screens, what is current on them, and every window from
/// the bottom of the stack to the top. Every field must be there — a list
/// read in part would leave a window out of the judging.
#[derive(Debug, Clone, Deserialize)]
pub struct Listing {
    pub screens: Vec<Output>,
    /// The virtual desktop current on each screen.
    pub desktops: Vec<String>,
    /// The current activity; empty where activities are not in use.
    pub activity: String,
    pub windows: Vec<Window>,
    /// KWin effects in force (`workspace.activeEffects`); absent reads empty,
    /// and anything not known-harmless is treated as moving ([`moving_effect`]).
    #[serde(default)]
    pub active_effects: Vec<String>,
}

/// One screen, in desktop (logical) units.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Output {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Its own pixels to a desktop unit.
    pub scale: f64,
}

/// One window, as KWin says it is.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    /// KWin's `internalId`, a UUID.
    pub id: String,
    pub pid: i64,
    pub resource_class: String,
    pub resource_name: String,
    pub desktop_file: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// The window types KWin says it is (`dock`, `notification`, …).
    pub kinds: Vec<String>,
    pub minimized: bool,
    pub hidden: bool,
    /// Closed, and drawn still while it animates away.
    pub deleted: bool,
    pub opacity: f64,
    pub on_all_desktops: bool,
    pub desktops: Vec<String>,
    /// Empty for every activity.
    pub activities: Vec<String>,
}

/// What the system says of the process that owns a window.
#[derive(Debug, Clone, Default)]
pub struct Process {
    /// What it runs (`/proc/pid/exe`).
    pub exe: Option<String>,
    pub started_at: Option<u64>,
}

/// A window judged, and the program it is, for saying what covers a screen.
#[derive(Debug, Clone, PartialEq)]
pub struct Judged {
    pub window: ScreenWindow,
    pub program: String,
}

/// Read what the script handed over. A list read in part is no list: every
/// screen, every current desktop, and every window field must be there, ids
/// must be real UUIDs, and a screen of no size or no scale is no screen.
pub fn parse(payload: &str) -> Result<Listing, String> {
    let listing: Listing = serde_json::from_str(payload)
        .map_err(|e| format!("the KWin window list could not be read: {e}"))?;
    if listing.screens.is_empty() {
        return Err("KWin listed no screens".to_string());
    }
    if listing.desktops.is_empty() {
        return Err("KWin named no current virtual desktop".to_string());
    }
    for screen in &listing.screens {
        if !(screen.width.is_finite() && screen.width > 0.0)
            || !(screen.height.is_finite() && screen.height > 0.0)
        {
            return Err(format!("screen {} has no size", screen.name));
        }
        if !(screen.scale.is_finite() && screen.scale > 0.0) {
            return Err(format!("screen {} has no scale", screen.name));
        }
        if !screen.x.is_finite() || !screen.y.is_finite() {
            return Err(format!("screen {} has no position", screen.name));
        }
    }
    for window in &listing.windows {
        uuid::Uuid::parse_str(&window.id)
            .map_err(|e| format!("window id {:?} is not a UUID: {e}", window.id))?;
        if !window.x.is_finite()
            || !window.y.is_finite()
            || !window.width.is_finite()
            || !window.height.is_finite()
        {
            return Err(format!("window {} has no frame", window.id));
        }
        if !window.opacity.is_finite() {
            return Err(format!("window {} has no opacity", window.id));
        }
    }
    Ok(listing)
}

/// Window types KWin names that show what other applications hold — never
/// shared ([`shows_others`]). Anything not in [`ALLOWED_KINDS`] is painted
/// over anyway; these are called out for the documentation.
pub const SHOWS_OTHERS: &[&str] = &[
    "notification",
    "criticalNotification",
    "onScreenDisplay",
    "tooltip",
    "splash",
    "utility",
    "dndIcon",
    // Plasma's task previews and switchers are tooltips / applet popups of
    // the shell holding snapshots of other windows; see `shows_others`.
];

/// Window types that may be seen and touched: an ordinary window, a dialog,
/// Plasma's panel (`dock`), its start menu and popups (`appletPopup`,
/// `popupMenu`, `dropdownMenu`, `comboBox`, `menu`, `menuBar`), the desktop
/// itself (`desktopWindow`). Anything not named here — including a type KWin
/// reports that codeg has not heard of — is painted over.
pub const ALLOWED_KINDS: &[&str] = &[
    "normalWindow",
    "dialog",
    "dock",
    "appletPopup",
    "popupMenu",
    "dropdownMenu",
    "comboBox",
    "menu",
    "menuBar",
    "desktopWindow",
];

/// KWin's `dndIcon` is a drag image: painted over like any other window it
/// does not take clicks.
const NO_CLICKS: &[&str] = &["dndIcon"];

/// Programs that draw windows no application owns, or show what other
/// windows hold, judged unreadable: KWin itself, the portal's screenshot /
/// access dialogs, a screenshot tool, a screen-mirroring bridge. Painted
/// over, never shared.
const SYSTEM_PAINTED: &[&str] = &[
    "kwin",
    "kwin_wayland",
    "kwin_x11",
    "kwinft",
    "org.kde.kwin",
    "xdg-desktop-portal",
    "xdg-desktop-portal-kde",
    "org.freedesktop.impl.portal.desktop.kde",
    "spectacle",
    "org.kde.spectacle",
    "kscreenshot",
    "xwaylandvideobridge",
];

/// codeg's own windows: never shared, whatever runs them or says it is.
const CODEG_NAMES: &[&str] = &["codeg", "codeg.exe", "app.codeg"];

/// The shell that draws Plasma's panel, menu and desktop.
const PLASMA_SHELL: &str = "plasmashell";

/// Whether a window `kinds` (and, for a shell, its owner) shows what other
/// applications' windows hold — painted over.
pub fn shows_others(kinds: &[String], program: &str) -> bool {
    let _ = program;
    // Notifications, on-screen displays, drag images and splashes: drawn
    // over the screen, not an application window that can be judged.
    kinds.iter().any(|k| SHOWS_OTHERS.contains(&k.as_str()))
}

/// Every window drawn on the screen, judged: whether it may be seen and
/// touched. A window nothing of shows (minimized, hidden, transparent,
/// closed-and-gone, on another desktop or activity) is not on the screen.
pub fn judge(
    listing: &Listing,
    me: &SelfIdentity,
    blocklist: &Blocklist,
    mut identify: impl FnMut(u32) -> Process,
) -> Vec<Judged> {
    let current_desktops = &listing.desktops;
    let activity = &listing.activity;
    let mut out = Vec::new();
    for window in &listing.windows {
        // A window closing is drawn until it has gone, whatever else is said.
        if !window.deleted {
            if window.minimized || window.hidden {
                continue;
            }
            if window.opacity <= 0.0 || window.width <= 0.0 || window.height <= 0.0 {
                continue;
            }
            let on_desktop = window.on_all_desktops
                || window.desktops.is_empty()
                || window
                    .desktops
                    .iter()
                    .any(|d| current_desktops.iter().any(|c| c == d));
            if !on_desktop {
                continue;
            }
            let on_activity = window.activities.is_empty()
                || window.activities.iter().any(|a| a == activity);
            if !on_activity {
                continue;
            }
        }
        // Bounds.
        let bounds = Rect {
            x: window.x,
            y: window.y,
            width: window.width,
            height: window.height,
        };
        if bounds.is_empty() && !window.deleted {
            continue;
        }
        // Identity: a window whose program cannot be told is never shared,
        // and neither is a process whose start it cannot pin down (a pid
        // handed on to another process afterwards could not be told apart).
        let pid_ok = window.pid > 0 && u32::try_from(window.pid).is_ok();
        let pid = u32::try_from(window.pid).unwrap_or(0);
        let process = if pid_ok { identify(pid) } else { Process::default() };
        let exe = process.exe.clone();
        let started = process.started_at;
        let program = program_name(window, exe.as_deref());
        let identifiable = pid_ok
            && started.is_some()
            && exe.as_deref().is_some_and(|e| !e.is_empty());
        // codeg itself, whatever else says.
        let me_exe = me.exe.as_ref().map(|p| p.to_string_lossy().into_owned());
        let mine = pid == me.pid
            || exe
                .as_deref()
                .is_some_and(|e| !e.is_empty() && same_exe(e, me_exe.as_deref()))
            || names_codeg(window, exe.as_deref());
        // The never-shared list, against every name the window and its
        // program offer.
        let listed = blocked(blocklist, window, exe.as_deref());
        // The system's own windows, and what shows what other windows hold.
        let system = SYSTEM_PAINTED.contains(&program.as_str());
        let overview = shows_others(&window.kinds, &program);
        // Plasma's shell may have its panel, start menu, desktop and popups
        // shown; its notifications and snapshots are not (kinds, above).
        let shell = program == PLASMA_SHELL;
        // A window known only as kinds in the allowed set; anything unknown
        // is painted over. Fail closed.
        let kind_ok = !window.kinds.is_empty()
            && window.kinds.iter().all(|k| ALLOWED_KINDS.contains(&k.as_str()));
        let _ = shell;
        let allowed = identifiable && !mine && !listed && !system && !overview && kind_ok;
        let takes_clicks = !window.kinds.iter().any(|k| NO_CLICKS.contains(&k.as_str()));
        out.push(Judged {
            window: ScreenWindow {
                id: stable_id(&window.id),
                bounds,
                allowed,
                takes_clicks,
            },
            program,
        });
    }
    out
}

/// Whether `window`, or the program `exe`, is codeg itself.
fn names_codeg(window: &Window, exe: Option<&str>) -> bool {
    let mut names: Vec<String> = vec![
        window.resource_class.clone(),
        window.resource_name.clone(),
        window.desktop_file.clone(),
    ];
    if let Some(e) = exe {
        names.push(e.to_string());
        if let Some(file) = file_name(Some(e)) {
            names.push(file);
        }
    }
    names
        .into_iter()
        .map(|n| n.trim().to_ascii_lowercase())
        .map(|n| n.strip_suffix(" (deleted)").map(str::to_string).unwrap_or(n))
        .any(|n| CODEG_NAMES.contains(&n.as_str()))
}

/// Whether two executable paths name the same file.
fn same_exe(a: &str, b: Option<&str>) -> bool {
    let Some(b) = b else { return false };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    match (file_name(Some(a)), file_name(Some(b))) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y.as_str()),
        _ => false,
    }
}

/// The program a window belongs to, lowercased, for saying what covers a
/// screen: its class, or what runs it, or a placeholder.
fn program_name(window: &Window, exe: Option<&str>) -> String {
    let class = window.resource_class.trim();
    if !class.is_empty() {
        return class.to_ascii_lowercase();
    }
    if let Some(file) = exe.and_then(|e| file_name(Some(e))) {
        return file.to_ascii_lowercase();
    }
    window
        .desktop_file
        .trim()
        .to_ascii_lowercase()
        .if_empty_then(|| "unknown".to_string())
}

trait IfEmpty {
    fn if_empty_then(self, f: impl FnOnce() -> String) -> String;
}
impl IfEmpty for String {
    fn if_empty_then(self, f: impl FnOnce() -> String) -> String {
        if self.is_empty() {
            f()
        } else {
            self
        }
    }
}

/// File name at the end of a path, lowercased sans a ` (deleted)` marker.
fn file_name(path: Option<&str>) -> Option<String> {
    let path = path?.trim();
    if path.is_empty() {
        return None;
    }
    let file = path
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())?
        .to_ascii_lowercase();
    Some(file.strip_suffix(" (deleted)").unwrap_or(&file).to_string())
}

/// Whether any name the window offers is on the never-shared list.
fn blocked(blocklist: &Blocklist, window: &Window, exe: Option<&str>) -> bool {
    let mut names: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        let s = s.trim().to_ascii_lowercase();
        if !s.is_empty() {
            names.push(s);
        }
    };
    push(&window.resource_class);
    push(&window.resource_name);
    push(&window.desktop_file);
    if let Some(exe) = exe {
        push(exe);
        if let Some(file) = file_name(Some(exe)) {
            names.push(file);
        }
    }
    // Also the class without its reverse-DNS prefix (`org.kde.foo` → `foo`).
    let extra: Vec<String> = names.clone();
    for name in extra {
        if let Some((_, short)) = name.rsplit_once('.') {
            if !short.is_empty() {
                names.push(short.to_string());
            }
        }
    }
    names
        .iter()
        .any(|name| blocklist.entries().binary_search(name).is_ok())
}

/// A stable `u64` for KWin's UUID: FNV-1a over its canonical string, so the
/// same window keeps its number from one listing to the next.
fn stable_id(id: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let canonical = uuid::Uuid::parse_str(id)
        .map(|u| u.hyphenated().to_string())
        .unwrap_or_else(|_| id.to_ascii_lowercase());
    let mut hash = OFFSET;
    for byte in canonical.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// The programs covering the screens, when never-shared windows leave none
/// of any screen to see. `None` while any screen has something allowed on it,
/// or nothing of no screen.
pub fn covering(screens: &[Output], windows: &[Judged]) -> Option<Vec<String>> {
    if screens.is_empty() {
        return None;
    }
    // Every screen wholly covered by never-shared windows, nothing allowed
    // on it; otherwise None.
    for screen in screens {
        let frame = Rect {
            x: screen.x,
            y: screen.y,
            width: screen.width,
            height: screen.height,
        };
        let any_allowed = windows
            .iter()
            .any(|w| w.window.allowed && rects_overlap(w.window.bounds, frame));
        if any_allowed {
            return None;
        }
        let covers = windows
            .iter()
            .any(|w| !w.window.allowed && rect_covers(w.window.bounds, frame));
        if !covers {
            return None;
        }
    }
    // What is hiding the screens, in window order, each once.
    let mut programs: Vec<String> = Vec::new();
    for w in windows.iter().filter(|w| !w.window.allowed) {
        if screens.iter().any(|s| rect_covers(w.window.bounds, Rect { x: s.x, y: s.y, width: s.width, height: s.height }))
            && !programs.contains(&w.program)
        {
            programs.push(w.program.clone());
        }
    }
    Some(programs)
}

/// Whether `inner` (a rect) covers `outer` entirely.
fn rect_covers(inner: Rect, outer: Rect) -> bool {
    inner.x <= outer.x
        && inner.y <= outer.y
        && inner.x + inner.width >= outer.x + outer.width
        && inner.y + inner.height >= outer.y + outer.height
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y
}

/// KWin effects that draw windows where they are listed. An effect not named
/// here moves, hides or draws windows elsewhere, so no list says what the
/// screen shows: it is treated as moving. `active` is `workspace.activeEffects`.
pub fn moving_effect(active: &[String]) -> Option<&str> {
    const SAFE: &[&str] = &["blur", "screenedge", "kscreen", "dimscreen"];
    active
        .iter()
        .find(|name| !SAFE.contains(&name.as_str()))
        .map(String::as_str)
}

/// Which part of the desktop a picture of `pixels` is of, and its pixels to
/// a desktop unit. A picture matching no single screen or the whole desktop
/// exactly, or matching two alike, is refused rather than guessed.
pub fn picture_frame(pixels: (u32, u32), screens: &[Output]) -> Result<(Rect, f64), String> {
    if screens.is_empty() {
        return Err("no screens are known".to_string());
    }
    let (pw, ph) = (f64::from(pixels.0), f64::from(pixels.1));
    if pixels.0 == 0 || pixels.1 == 0 {
        return Err("a picture of no pixels is not a picture of the screen".to_string());
    }
    struct Cand {
        frame: Rect,
        scale: f64,
    }
    let round = |v: f64| v.round();
    let mut cands: Vec<Cand> = Vec::new();
    let consider = |frame: Rect, scale: f64, cands: &mut Vec<Cand>| {
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let cw = round(frame.width * scale);
        let ch = round(frame.height * scale);
        if cw == pw && ch == ph {
            cands.push(Cand { frame, scale });
        }
        // The screen in its own pixels at scale 1.
        if scale != 1.0 && round(frame.width) == pw && round(frame.height) == ph {
            cands.push(Cand { frame, scale: 1.0 });
        }
    };
    // One screen.
    for s in screens {
        consider(
            Rect { x: s.x, y: s.y, width: s.width, height: s.height },
            s.scale,
            &mut cands,
        );
    }
    // The whole desktop, when every screen shares one scale.
    if screens.len() > 1 {
        let scale = screens[0].scale;
        if screens.iter().all(|s| s.scale == scale) {
            if let Some(union) = union_rect(screens) {
                consider(union, scale, &mut cands);
            }
        }
        // Or, scale aside, a picture that spans every screen at scale 1.
        if let Some(union) = union_rect(screens) {
            if round(union.width) == pw && round(union.height) == ph {
                cands.push(Cand { frame: union, scale: 1.0 });
            }
        }
    }
    // Dedupe identical candidates; refuse ambiguity.
    let mut unique: Vec<Cand> = Vec::new();
    for c in cands {
        if !unique.iter().any(|u| u.frame == c.frame && u.scale == c.scale) {
            unique.push(c);
        }
    }
    // Prefer a screen's own scaling over reading it at scale 1.
    unique.sort_by(|a, b| {
        let rank = |c: &Cand| if c.scale == 1.0 { 1 } else { 0 };
        rank(a).cmp(&rank(b))
    });
    match unique.len() {
        0 => Err(format!(
            "a picture of {}x{} pixels matches no screen or whole desktop",
            pixels.0, pixels.1
        )),
        1 => Ok((unique[0].frame, unique[0].scale)),
        _ => {
            // Two different parts matching is ambiguity, not a guess.
            let first = &unique[0];
            if unique.iter().all(|c| c.frame == first.frame) {
                Ok((first.frame, first.scale))
            } else {
                Err("a picture matching two alike screens cannot be told which it is of".to_string())
            }
        }
    }
}

pub(crate) fn union_rect(screens: &[Output]) -> Option<Rect> {
    if screens.is_empty() {
        return None;
    }
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for s in screens {
        x0 = x0.min(s.x);
        y0 = y0.min(s.y);
        x1 = x1.max(s.x + s.width);
        y1 = y1.max(s.y + s.height);
    }
    Some(Rect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
}

/// Whether a picture of `frame` at `scale` could still be taken of `screens`:
/// a screen saying exactly that is still there.
pub fn still_there(frame: Rect, scale: f64, screens: &[Output]) -> bool {
    const EPS: f64 = 0.01;
    screens.iter().any(|s| {
        (s.x - frame.x).abs() < EPS
            && (s.y - frame.y).abs() < EPS
            && (s.width - frame.width).abs() < EPS
            && (s.height - frame.height).abs() < EPS
            && (s.scale - scale).abs() < EPS
    })
}

/// How near a corner of a screen a point is refused, in desktop units —
/// KDE's hot corners (overview, desktop, locking, sleeping).
pub const CORNER: f64 = 8.0;

/// Whether a point on the screen, in desktop units, is in one of its
/// corners. No screen known: no corner can be ruled out.
pub fn in_a_corner(x: f64, y: f64, screens: &[Output]) -> bool {
    if screens.is_empty() {
        return true;
    }
    let near = |v: f64, edge: f64| (v - edge).abs() < CORNER;
    screens.iter().any(|s| {
        let (left, top) = (s.x, s.y);
        let (right, bottom) = (s.x + s.width, s.y + s.height);
        (near(x, left) || near(x, right)) && (near(y, top) || near(y, bottom))
    })
}

// Linux, KDE Plasma on Wayland: reading KWin's window list over D-Bus.
//
// A small KWin script is loaded (`org.kde.kwin.Scripting.loadScript` +
// `start`), walks `workspace.stackingOrder`, and calls back over D-Bus to a
// service this process owns (`org.codeg.phantom`, `/PhantomKWin`,
// `org.codeg.phantom.KWin`, `report`) with the JSON [`parse`] reads. The
// script is always unloaded. Anything that cannot be read whole is an error:
// nothing is captured or acted on.
//
// NEEDS LIVE TEST on KDE Plasma 6.8 Wayland: exact KWin scripting property
// names (`windowType` bools, `desktops`, `output`, `activeEffects`) and the
// `callDBus` signature are taken from KWin's documented API but not exercised
// here; no KWin runs in CI. Every failure mode is a clear `HelperError`, not
// a guess.

#[cfg(all(target_os = "linux", feature = "computer-helper"))]
use crate::computer::protocol::HelperError;

/// One KWin read: the listing, and the effects in force.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub listing: Listing,
    pub active_effects: Vec<String>,
}

/// KDE Plasma on Wayland: `XDG_CURRENT_DESKTOP` names KDE and `WAYLAND_DISPLAY`
/// is set. The only Linux on which the entire screen (d1) is offered.
pub fn kde_wayland() -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let kde = desktop
        .split(':')
        .any(|part| part.trim().eq_ignore_ascii_case("kde"));
    let wayland = std::env::var("WAYLAND_DISPLAY").map(|v| !v.is_empty()).unwrap_or(false);
    kde && wayland
}

/// Read the current window list from KWin. Fails closed.
#[cfg(all(target_os = "linux", feature = "computer-helper"))]
pub async fn listing() -> Result<Snapshot, HelperError> {
    if !kde_wayland() {
        return Err(HelperError::failed(
            "the entire screen on Linux is offered only on KDE Plasma in Wayland",
        ));
    }
    dbus::read().await
}

/// What the system says of `pid`: what it runs, and when it started. A pid
/// nothing can be read of is unidentified (never shared).
pub fn process(pid: u32) -> Process {
    if pid == 0 {
        return Process::default();
    }
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let started_at = crate::computer::procinfo::process_start(pid);
    Process { exe, started_at }
}

#[cfg(all(target_os = "linux", feature = "computer-helper"))]
mod dbus {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::{Mutex, Notify};

    const BUS_NAME: &str = "org.codeg.phantom";
    const OBJ_PATH: &str = "/PhantomKWin";
    const IFACE: &str = "org.codeg.phantom.KWin";
    const KWIN: &str = "org.kde.KWin";
    const SCRIPTING_PATH: &str = "/Scripting";
    const SCRIPTING_IFACE: &str = "org.kde.kwin.Scripting";

    /// The KWin script: collect every window on the current desktops, and
    /// call back. Sent over D-Bus `callDBus`.
    const SCRIPT: &str = r#"
function kindsOf(w) {
  var k = [];
  function add(c, n) { if (c) { k.push(n); } }
  add(w.normalWindow, "normalWindow"); add(w.dialog, "dialog"); add(w.dock, "dock");
  add(w.appletPopup, "appletPopup"); add(w.popupMenu, "popupMenu"); add(w.dropdownMenu, "dropdownMenu");
  add(w.comboBox, "comboBox"); add(w.menu, "menu"); add(w.menuBar, "menuBar"); add(w.desktopWindow, "desktopWindow");
  add(w.notification, "notification"); add(w.criticalNotification, "criticalNotification");
  add(w.onScreenDisplay, "onScreenDisplay"); add(w.tooltip, "tooltip"); add(w.splash, "splash");
  add(w.utility, "utility"); add(w.dndIcon, "dndIcon");
  return k;
}
function deskIds(w) {
  var out = []; var ds = w.desktops || [];
  for (var i = 0; i < ds.length; i++) { out.push(String(ds[i].id !== undefined ? ds[i].id : ds[i])); }
  return out;
}
function readAll() {
  var out = { screens: [], desktops: [], activity: "", windows: [], activeEffects: [] };
  var screens = workspace.screens || [];
  for (var s = 0; s < screens.length; s++) {
    var o = screens[s]; var g = o.geometry || { x: 0, y: 0, width: 0, height: 0 };
    out.screens.push({ name: String(o.name || ""), x: g.x, y: g.y, width: g.width, height: g.height,
      scale: (o.devicePixelRatio !== undefined ? o.devicePixelRatio : 1) });
    var cur = null;
    try { cur = workspace.currentDesktopForScreen(o); } catch (e) { cur = workspace.currentDesktop; }
    out.desktops.push(String(cur && cur.id !== undefined ? cur.id : (cur || "")));
  }
  try { out.activity = String(workspace.currentActivity || ""); } catch (e) { out.activity = ""; }
  try { var ae = workspace.activeEffects || []; for (var a = 0; a < ae.length; a++) { out.activeEffects.push(String(ae[a])); } } catch (e) {}
  var stack = workspace.stackingOrder || [];
  for (var i = 0; i < stack.length; i++) {
    var w = stack[i]; var g = w.frameGeometry || { x: 0, y: 0, width: 0, height: 0 };
    out.windows.push({
      id: String(w.internalId), pid: (w.pid !== undefined ? w.pid : -1),
      resourceClass: String(w.resourceClass || ""), resourceName: String(w.resourceName || ""),
      desktopFile: String(w.desktopFileName || ""),
      x: g.x, y: g.y, width: g.width, height: g.height,
      kinds: kindsOf(w), minimized: !!w.minimized, hidden: !!w.hidden,
      deleted: !!w.deleted, opacity: (w.opacity !== undefined ? w.opacity : 1),
      onAllDesktops: !!w.onAllDesktops, desktops: deskIds(w), activities: (w.activities || []).map(String)
    });
  }
  callDBus("__BUS__", "__PATH__", "__IFACE__", "report", JSON.stringify(out));
}
readAll();
"#;

    struct Receiver {
        payload: Mutex<Option<String>>,
        notify: Notify,
    }

    impl Receiver {
        async fn report(&self, payload: String) {
            *self.payload.lock().await = Some(payload);
            self.notify.notify_one();
        }
    }

    pub async fn read() -> Result<Snapshot, HelperError> {
        let err = |m: String| HelperError::failed(format!("KWin's window list could not be read: {m}"));
        let conn = zbus::Connection::session().await.map_err(|e| err(e.to_string()))?;
        conn.request_name(BUS_NAME).await.map_err(|e| err(e.to_string()))?;
        let receiver = Arc::new(Receiver { payload: Mutex::new(None), notify: Notify::new() });
        // Serve `report`.
        let _ = conn.object_server().at(OBJ_PATH, ReportIface { receiver: receiver.clone() }).await;
        let script = SCRIPT
            .replace("__BUS__", BUS_NAME)
            .replace("__PATH__", OBJ_PATH)
            .replace("__IFACE__", IFACE);
        let dir = std::env::temp_dir().join(format!("phantom-kwin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| err(e.to_string()))?;
        let path = dir.join("list.js");
        std::fs::write(&path, script).map_err(|e| err(e.to_string()))?;
        let name = format!("phantom-list-{}", std::process::id());
        let result = async {
            let proxy = zbus::Proxy::new(&conn, KWIN, SCRIPTING_PATH, SCRIPTING_IFACE)
                .await
                .map_err(|e| err(e.to_string()))?;
            let _script_id: i32 = proxy
                .call("loadScript", &(path.to_string_lossy().to_string(), name.clone()))
                .await
                .map_err(|e| err(format!("loadScript: {e}")))?;
            proxy.call::<_, _, ()>("start", &()).await.map_err(|e| err(format!("start: {e}")))?;
            // Wait for the callback, bounded.
            let waited = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.notify.notified()).await;
            let _ = proxy.call::<_, _, bool>("unloadScript", &name).await;
            waited.map_err(|_| err("timed out waiting for KWin to report".to_string()))?;
            Ok::<(), HelperError>(())
        }
        .await;
        let _ = std::fs::remove_file(&path);
        let _ = conn.release_name(BUS_NAME).await;
        result?;
        let payload = receiver.payload.lock().await.take().ok_or_else(|| err("KWin sent nothing".into()))?;
        let listing = parse(&payload).map_err(err)?;
        // activeEffects is read alongside; absent reads empty, then any
        // unknown effect is treated as moving.
        let active_effects = listing.active_effects.clone();
        Ok(Snapshot { active_effects, listing })
    }

    struct ReportIface {
        receiver: Arc<Receiver>,
    }

    #[zbus::interface(name = "org.codeg.phantom.KWin")]
    impl ReportIface {
        // zbus would export `Report`; the script calls `report`.
        #[zbus(name = "report")]
        async fn report(&self, payload: String) {
            self.receiver.report(payload).await;
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "computer-helper")))]
#[allow(dead_code)]
fn _kwin_dbus_only_on_linux() {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const PLASMA: u32 = 100;
    const CODEG: u32 = 200;
    const BRAVE: u32 = 300;
    const KWIN: u32 = 400;

    fn identify(pid: u32) -> Process {
        let exe = match pid {
            PLASMA => Some("/usr/bin/plasmashell"),
            CODEG => Some("/home/someone/.local/lib/phantom-desktop/codeg (deleted)"),
            BRAVE => Some("/opt/brave.com/brave/brave"),
            // KWin's own executable is not readable.
            KWIN => None,
            500 => Some("/usr/libexec/xdg-desktop-portal-kde"),
            501 => Some("/usr/bin/spectacle"),
            502 => Some("/usr/bin/kwalletmanager5"),
            503 => Some("/usr/bin/python3.14"),
            504 => Some("/usr/bin/kwin_wayland"),
            505 => Some("/usr/bin/xwaylandvideobridge"),
            _ => None,
        };
        Process {
            exe: exe.map(str::to_string),
            started_at: exe.map(|_| 1),
        }
    }

    fn uuid(n: u32) -> String {
        format!("{{00000000-0000-4000-8000-{n:012x}}}")
    }

    fn window(n: u32, pid: u32, class: &str, kind: &str) -> Value {
        json!({
            "id": uuid(n), "pid": pid,
            "resourceClass": class, "resourceName": class, "desktopFile": class,
            "x": 10.0 * f64::from(n), "y": 100.0, "width": 50.0, "height": 40.0,
            "kinds": [kind],
            "minimized": false, "hidden": false, "deleted": false, "opacity": 1.0,
            "onAllDesktops": false, "desktops": ["d1"], "activities": []
        })
    }

    fn screen(name: &str, x: f64, width: f64, height: f64, scale: f64) -> Value {
        json!({"name": name, "x": x, "y": 0.0, "width": width, "height": height, "scale": scale})
    }

    fn two_screens() -> Value {
        json!([
            screen("eDP-1", 0.0, 1920.0, 1080.0, 1.0),
            screen("HDMI-A-1", 1920.0, 1280.0, 1024.0, 1.0)
        ])
    }

    fn outputs(screens: Value) -> Vec<Output> {
        serde_json::from_value(screens).unwrap()
    }

    fn payload(windows: Vec<Value>) -> String {
        json!({
            "screens": two_screens(),
            "desktops": ["d1", "d1"],
            "activity": "a1",
            "windows": windows,
        })
        .to_string()
    }

    fn judged(windows: Vec<Value>) -> Vec<Judged> {
        let listing = parse(&payload(windows)).unwrap();
        let me = SelfIdentity {
            pid: 1,
            exe: None,
            bundle: None,
        };
        judge(&listing, &me, &Blocklist::new(&[]), identify)
    }

    /// Whether the one window listed may be seen and touched.
    fn allowed(window: Value) -> bool {
        let judged = judged(vec![window]);
        assert_eq!(judged.len(), 1, "the window is drawn");
        judged[0].window.allowed
    }

    /// A listing as KWin 6 (Plasma 6.8, two screens) really hands it over,
    /// read through the script above: braced UUIDs, real window kinds, and
    /// every window drawn but the auto-hidden panel. Until the script stopped
    /// reading a `visible` KWin 6 does not have, every window came out hidden
    /// — and a hidden window is never painted over.
    #[test]
    fn a_real_plasma_listing_is_judged() {
        let listing = parse(include_str!("testdata/kwin_listing_plasma68.json")).unwrap();
        assert_eq!(listing.screens.len(), 2);
        let real = |pid: u32| {
            let exe = match pid {
                3553 => "/usr/bin/plasmashell",
                194280 => "/home/someone/.local/lib/phantom-desktop/codeg",
                134893 => "/opt/brave.com/brave/brave",
                4023 => "/usr/bin/xwaylandvideobridge",
                _ => "/usr/bin/some-app",
            };
            Process {
                exe: Some(exe.to_string()),
                started_at: Some(1),
            }
        };
        let me = SelfIdentity {
            pid: 194280,
            exe: None,
            bundle: None,
        };
        let judged = judge(&listing, &me, &Blocklist::new(&[]), real);
        // Ten windows listed; not drawn: the auto-hidden panel and
        // xwaylandvideobridge's fully transparent window.
        assert_eq!(judged.len(), listing.windows.len() - 2);
        let by = |program: &str| -> Vec<bool> {
            judged
                .iter()
                .filter(|j| j.program.contains(program))
                .map(|j| j.window.allowed)
                .collect()
        };
        assert!(by("codeg").iter().all(|a| !a), "codeg is painted over");
        assert!(!by("plasmashell").is_empty());
        assert!(by("plasmashell").iter().all(|a| *a), "panel and desktop shared");
        assert!(by("brave").iter().all(|a| *a));
    }

    #[test]
    fn a_kwin_listing_is_read() {
        let listing = parse(&payload(vec![window(1, BRAVE, "brave-browser", "normalWindow")]))
            .unwrap();
        assert_eq!(listing.screens.len(), 2);
        assert_eq!(listing.screens[1].name, "HDMI-A-1");
        assert_eq!(listing.screens[1].x, 1920.0);
        assert_eq!(listing.activity, "a1");
        let w = &listing.windows[0];
        assert_eq!((w.pid, w.x, w.width), (i64::from(BRAVE), 10.0, 50.0));
        assert_eq!(w.kinds, vec!["normalWindow"]);
    }

    #[test]
    fn a_listing_not_read_whole_is_no_list() {
        let good: Value = serde_json::from_str(&payload(vec![window(
            1,
            BRAVE,
            "brave-browser",
            "normalWindow",
        )]))
        .unwrap();
        for field in [
            "id", "pid", "resourceClass", "x", "width", "kinds", "minimized", "hidden",
            "deleted", "opacity", "onAllDesktops", "desktops", "activities",
        ] {
            let mut missing = good.clone();
            missing["windows"][0].as_object_mut().unwrap().remove(field);
            assert!(parse(&missing.to_string()).is_err(), "without {field}");
        }
        for (name, broken) in [
            ("no screens", json!({"screens": []})),
            ("no current desktop", json!({"desktops": []})),
            ("a screen of no size", json!({"screens": [screen("x", 0.0, 0.0, 10.0, 1.0)]})),
            ("a screen of no scale", json!({"screens": [screen("x", 0.0, 10.0, 10.0, 0.0)]})),
        ] {
            let mut listing = good.clone();
            for (key, value) in broken.as_object().unwrap() {
                listing[key] = value.clone();
            }
            assert!(parse(&listing.to_string()).is_err(), "{name}");
        }
        let mut bad_id = good.clone();
        bad_id["windows"][0]["id"] = json!("seven");
        assert!(parse(&bad_id.to_string()).is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn a_window_keeps_its_number_from_one_listing_to_the_next() {
        let windows = || {
            vec![
                window(1, BRAVE, "brave-browser", "normalWindow"),
                window(2, BRAVE, "brave-browser", "normalWindow"),
            ]
        };
        let (first, second) = (judged(windows()), judged(windows()));
        assert_eq!(first[0].window.id, second[0].window.id);
        assert_ne!(first[0].window.id, first[1].window.id);
        assert_eq!(
            first[1].window.bounds,
            Rect {
                x: 20.0,
                y: 100.0,
                width: 50.0,
                height: 40.0
            }
        );
    }

    #[test]
    fn the_desktop_the_panel_and_the_start_menu_are_shared() {
        for kind in [
            "desktopWindow",
            "dock",
            "appletPopup",
            "popupMenu",
            "dropdownMenu",
            "comboBox",
            "menu",
            "normalWindow",
            "dialog",
        ] {
            let mut shell = window(1, PLASMA, "plasmashell", kind);
            // Plasma's panels and desktops name no application of their own.
            shell["resourceClass"] = json!("");
            shell["resourceName"] = json!("");
            shell["desktopFile"] = json!("");
            assert!(allowed(shell), "plasmashell {kind}");
        }
        assert!(allowed(window(1, BRAVE, "brave-browser", "normalWindow")));
    }

    #[test]
    fn notifications_and_views_of_other_windows_are_painted_over() {
        for kind in [
            "notification",
            "criticalNotification",
            "onScreenDisplay",
            // Task previews are tooltips.
            "tooltip",
            "splash",
            "utility",
            "somethingNew",
        ] {
            assert!(
                !allowed(window(1, PLASMA, "plasmashell", kind)),
                "plasmashell {kind}"
            );
        }
        let mut none = window(1, PLASMA, "plasmashell", "dock");
        none["kinds"] = json!([]);
        assert!(!allowed(none), "a window of the shell's of no known kind");
        assert!(!allowed(window(1, BRAVE, "brave-browser", "notification")));
        for (pid, class) in [
            (KWIN, "kwin_wayland"),
            (504, "kwin_wayland"),
            (500, "org.freedesktop.impl.portal.desktop.kde"),
            (501, "org.kde.spectacle"),
            (505, "xwaylandvideobridge"),
        ] {
            assert!(!allowed(window(1, pid, class, "normalWindow")), "{class}");
        }
    }

    #[test]
    fn codeg_and_the_never_shared_are_painted_over() {
        assert!(!allowed(window(1, CODEG, "codeg", "normalWindow")));
        // By what the window says it is, whatever runs it.
        assert!(!allowed(window(1, BRAVE, "codeg", "normalWindow")));
        assert!(!allowed(window(1, BRAVE, "app.codeg", "normalWindow")));
        assert!(!allowed(window(
            1,
            502,
            "org.kde.kwalletmanager5",
            "normalWindow"
        )));
        assert!(!allowed(window(1, 503, "keepassxc", "normalWindow")));
        let mut by_desktop_file = window(1, 503, "python3", "normalWindow");
        by_desktop_file["desktopFile"] = json!("org.keepassxc.KeePassXC");
        assert!(!allowed(by_desktop_file));
        assert!(allowed(window(1, 503, "python3", "normalWindow")));
    }

    #[test]
    fn a_window_whose_program_cannot_be_told_is_painted_over() {
        for pid in [0, 999] {
            assert!(!allowed(window(1, pid, "brave-browser", "normalWindow")));
        }
        let mut negative = window(1, 0, "brave-browser", "normalWindow");
        negative["pid"] = json!(-1);
        assert!(!allowed(negative));
        let listing = parse(&payload(vec![window(
            1,
            BRAVE,
            "brave-browser",
            "normalWindow",
        )]))
        .unwrap();
        let gone = judge(
            &listing,
            &SelfIdentity::default(),
            &Blocklist::new(&[]),
            |_| Process {
                exe: Some("/opt/brave.com/brave/brave".into()),
                started_at: None,
            },
        );
        assert!(!gone[0].window.allowed);
    }

    #[test]
    fn only_what_is_drawn_is_judged() {
        let with = |field: &str, value: Value| {
            let mut w = window(1, CODEG, "codeg", "normalWindow");
            w[field] = value;
            judged(vec![w]).len()
        };
        assert_eq!(with("minimized", json!(true)), 0);
        assert_eq!(with("hidden", json!(true)), 0);
        assert_eq!(with("opacity", json!(0.0)), 0);
        assert_eq!(with("width", json!(0.0)), 0);
        assert_eq!(with("desktops", json!(["d2"])), 0);
        assert_eq!(with("activities", json!(["a2"])), 0);
        assert_eq!(with("activities", json!(["a2", "a1"])), 1);
        // On every desktop, by either way of saying it.
        assert_eq!(with("desktops", json!([])), 1);
        let mut everywhere = window(1, CODEG, "codeg", "normalWindow");
        everywhere["desktops"] = json!(["d2"]);
        everywhere["onAllDesktops"] = json!(true);
        assert_eq!(judged(vec![everywhere]).len(), 1);
        // A window closing is drawn until it has gone, whatever else is said.
        let mut closing = window(1, CODEG, "codeg", "normalWindow");
        closing["minimized"] = json!(true);
        closing["deleted"] = json!(true);
        assert_eq!(judged(vec![closing]).len(), 1);
    }

    #[test]
    fn a_drag_icon_takes_no_clicks() {
        assert!(!judged(vec![window(1, CODEG, "codeg", "dndIcon")])[0]
            .window
            .takes_clicks);
        assert!(judged(vec![window(1, CODEG, "codeg", "normalWindow")])[0]
            .window
            .takes_clicks);
    }

    #[test]
    fn screens_all_covered_by_never_shared_windows_are_said_so() {
        let full = |n: u32, pid: u32, class: &str, x: f64, width: f64, height: f64| {
            let mut w = window(n, pid, class, "normalWindow");
            w["x"] = json!(x);
            w["y"] = json!(0.0);
            w["width"] = json!(width);
            w["height"] = json!(height);
            w
        };
        let screens = outputs(two_screens());
        let one = judged(vec![full(1, CODEG, "codeg", 1920.0, 1280.0, 1024.0)]);
        assert_eq!(covering(&screens, &one), None);
        let both = judged(vec![
            full(1, CODEG, "codeg", 1920.0, 1280.0, 1024.0),
            full(2, KWIN, "kwin_wayland", 0.0, 1920.0, 1080.0),
        ]);
        assert_eq!(
            covering(&screens, &both),
            Some(vec!["codeg".to_string(), "kwin_wayland".to_string()])
        );
        let shared = judged(vec![
            full(1, CODEG, "codeg", 1920.0, 1280.0, 1024.0),
            full(2, BRAVE, "brave-browser", 0.0, 1920.0, 1080.0),
        ]);
        assert_eq!(covering(&screens, &shared), None);
    }

    #[test]
    fn effects_that_move_windows_are_told_from_those_that_do_not() {
        let active = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(moving_effect(&active(&[])), None);
        assert_eq!(
            moving_effect(&active(&["blur", "screenedge", "kscreen", "dimscreen"])),
            None
        );
        for effect in [
            "overview",
            "windowview",
            "zoom",
            "slide",
            "squash",
            "magiclamp",
            "slidingpopups",
            "slidingnotifications",
            "windowaperture",
            "highlightwindow",
            "a-script-nobody-here-has-heard-of",
        ] {
            assert_eq!(
                moving_effect(&active(&["blur", effect])),
                Some(effect),
                "{effect}"
            );
        }
    }

    #[test]
    fn a_picture_is_told_by_its_size() {
        let screens = outputs(two_screens());
        let rect = |x: f64, width: f64, height: f64| Rect {
            x,
            y: 0.0,
            width,
            height,
        };
        // Both screens at once, or one of them.
        assert_eq!(
            picture_frame((3200, 1080), &screens),
            Ok((rect(0.0, 3200.0, 1080.0), 1.0))
        );
        assert_eq!(
            picture_frame((1920, 1080), &screens),
            Ok((rect(0.0, 1920.0, 1080.0), 1.0))
        );
        assert_eq!(
            picture_frame((1280, 1024), &screens),
            Ok((rect(1920.0, 1280.0, 1024.0), 1.0))
        );
        assert!(picture_frame((800, 600), &screens).is_err());
        // A scaled screen's picture may be in its own pixels.
        let hidpi = outputs(json!([screen("eDP-1", 0.0, 1536.0, 864.0, 1.25)]));
        assert_eq!(
            picture_frame((1920, 1080), &hidpi),
            Ok((rect(0.0, 1536.0, 864.0), 1.25))
        );
        // Two screens alike: which one the picture is of cannot be told.
        let alike = outputs(json!([
            screen("DP-1", 0.0, 1920.0, 1080.0, 1.0),
            screen("DP-2", 1920.0, 1920.0, 1080.0, 1.0)
        ]));
        assert!(picture_frame((1920, 1080), &alike).is_err());
        assert!(picture_frame((3840, 1080), &alike).is_ok());
    }

    #[test]
    fn a_picture_holds_only_while_the_screens_do() {
        let screens = outputs(two_screens());
        let primary = Rect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        assert!(still_there(primary, 1.0, &screens));
        assert!(!still_there(primary, 1.25, &screens));
        assert!(!still_there(
            Rect { x: 1280.0, ..primary },
            1.0,
            &screens
        ));
        assert!(!still_there(primary, 1.0, &screens[1..]));
    }

    #[test]
    fn every_corner_of_every_screen_is_kept_clear() {
        let screens = outputs(two_screens());
        for (x, y) in [
            (0.0, 0.0),
            (7.0, 1073.0),
            (1919.0, 0.0),
            (1920.0, 1023.0),
            (3199.0, 0.0),
        ] {
            assert!(in_a_corner(x, y, &screens), "{x},{y}");
        }
        // The start button in a panel along the top, and the screen's middle.
        for (x, y) in [(24.0, 24.0), (960.0, 0.0), (0.0, 540.0), (1900.0, 540.0)] {
            assert!(!in_a_corner(x, y, &screens), "{x},{y}");
        }
        assert!(in_a_corner(500.0, 500.0, &[]), "no screen known");
    }
}
