//! Phantom: what this platform offers, readable without the executor (the app
//! asks too, and depends on this package without `exec`).

/// KDE Plasma on Wayland: `XDG_CURRENT_DESKTOP` names KDE and `WAYLAND_DISPLAY`
/// is set. The only Linux on which the entire screen (d1) is offered.
pub fn kde_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let kde = desktop
            .split(':')
            .any(|part| part.trim().eq_ignore_ascii_case("kde"));
        let wayland = std::env::var("WAYLAND_DISPLAY").map(|v| !v.is_empty()).unwrap_or(false);
        kde && wayland
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether this platform offers the entire screen (d1) at all; the policy
/// switch still has to be on.
pub fn screen_offered_platform() -> bool {
    #[cfg(any(target_os = "macos", windows))]
    {
        true
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        kde_wayland()
    }
}
