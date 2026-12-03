# Pantalla completa (d1) en Linux KDE Wayland + CLI `phantom-compu`

## Por qué
Julian (dueño del PC y de este fork, Phantom) quiere que su agente vea y maneje todo el escritorio
(menú de inicio, panel, cualquier ventana) sin compartir ventana por ventana. codeg ya tiene
"compartir la pantalla entera" (`d1`) pero solo en macOS/Windows; en Linux está apagado
(`commands/computer.rs` `share_screen_unless_stopped`, `helper/mod.rs` `screen_offered`,
`helper/screen.rs` stubs). Máquina: Fedora 45, KDE Plasma 6.8, Wayland + XWayland, dos monitores
(eDP-1 0,0 1920x1080; HDMI-A-1 1920,0 1280x1024; escala 1).

## Metas
1. `d1` funciona en Linux cuando la sesión es KDE Plasma en Wayland (`XDG_CURRENT_DESKTOP` contiene KDE
   y `WAYLAND_DISPLAY` existe). Otros escritorios Linux siguen como hoy (no ofrecido).
2. Se conservan TODAS las reglas existentes de d1: codeg propio y la lista de nunca-compartir (gestores de
   contraseñas, KWallet…) se tapan en la imagen y los clics sobre ellas se rechazan; teclas de
   bloquear/cerrar sesión/vista general siguen fuera de alcance; Stop (Ctrl+Alt+Esc) y "revocar todo" igual.
   Fallar cerrado: si la lista de ventanas falla o expira, no hay captura ni acción.
3. El menú de inicio y el panel de Plasma (plasmashell, tipos dock / appletPopup / popupMenu) SÍ son
   visibles y clicables. Las notificaciones de plasmashell (notification/criticalNotification/onScreenDisplay)
   y lo que muestre contenido de otras ventanas (previews de tareas, switcher) se tapan (`shows_others`).
4. CLI `phantom-compu` (lo corre Julian):
   - `phantom-compu on [--leer]` → comparte d1 en `control` (o `read`).
   - `phantom-compu off` → termina el share de d1. `phantom-compu stop` → Stop global.
   - `phantom-compu estado` → qué está compartido.
   - `phantom-compu auto on|off` → preferencia persistente: al arrancar codeg (y al reactivar computer use)
     se comparte d1 en control automáticamente. Requiere además que "uso del ordenador" y el interruptor de
     pantalla completa estén activos.
   - Si hace falta, también enciende el interruptor `screen_enabled` de la política (que Julian ve en
     Configuración → Uso del ordenador).

## Hallazgos (investigación previa, verificados)
- cua-driver 0.36.0 (`~/.local/share/codeg/acp-binaries/@cua-driver/0.36.0/linux-x86_64/cua-driver`):
  `get_desktop_state` captura el display "en el marco de acción de escritorio" (target `display_id:"primary"`;
  NO verificado si abarca ambos monitores — verificarlo y, si no, documentar que d1 = monitor primario o
  componer). Backends: wlr-screencopy → ext-image-copy-capture → portal Screenshot.
  `click/drag/scroll` aceptan `scope:"desktop"` con x,y sin pid. Input en Wayland: libei vía portal
  RemoteDesktop (KDE pide consentimiento una vez, con restore token). Solo botón izquierdo y sin modificadores
  por virtual-pointer; con libei probar. Riesgo principal: el binario menciona que en KDE el input foreground
  requiere un "KWin activation adapter"; comprobar que los clics de escritorio no se rechacen.
- Lista de ventanas: `kdotool` 0.2.3 está en `/usr/bin/kdotool`; KWin expone `org.kde.kwin.Scripting`
  (loadScript/start/unloadScript) por D-Bus; no hay zbus en Cargo.toml (se puede añadir si es la mejor vía).
  Recomendado: script KWin que recorre `workspace.stackingOrder` y devuelve internalId, pid, resourceClass,
  windowType/flags (dock, notification, popup…), frameGeometry, minimized, desktops, output. Listar antes y
  después de capturar (como macOS/Windows) y exigir que las ventanas nunca-compartidas no se movieran.
  Mapear internalId (UUID) a u64 estable.
- La API web de la app de escritorio (127.0.0.1:3080, Bearer token en `app_metadata.web_service_token` de la
  base de codeg) NO tiene `computer_service` (`web/mod.rs:1021-1023`): las rutas `/api/computer_*` responden
  "not available". La CLI necesita una vía: p. ej. cablear el servicio de computer use al web service de la
  app de escritorio SOLO para peticiones desde loopback (nunca por Tailscale/remoto), o un subcomando de
  `codeg-cli`/deep link. Elegir la más simple y segura y documentarla.
- Qué debe proveer Linux en `helper/screen.rs`: `windows(rules)` (stub Linux :183-190) con
  `ScreenWindow{id,bounds,allowed,takes_clicks}`, `shows_others`, `in_a_corner` (esquinas de KWin),
  `take_picture` (PNG + tamaño), `same_screen` (hoy siempre true fuera de macOS), `act` (desktop scope;
  `at_the_front` probablemente foreground en Linux). Reutilizables: `capture`, `paint_over`,
  `lands_allowed`, `landing`. Revisar `keys::classify_for_screen` para atajos de KDE (Meta, Meta+W overview,
  Alt+Tab switcher, Ctrl+Alt+Del / Meta+L bloqueo, cerrar sesión).

## Restricciones
- Trabajar SOLO en el worktree `/home/JulianRincon/Documentos/Proyectos/agent-control-center/wt-pantalla-linux`
  (rama `phantom/pantalla-linux`). No tocar el checkout `codeg/` ni instalar ni reiniciar Phantom
  (`phantom-desktop.service`): reiniciar mata las sesiones.
- No hacer clics ni escribir en el escritorio real durante el desarrollo; pruebas = tests unitarios con datos
  de ventanas falsos + llamadas de solo lectura (captura) si hace falta.
- `export PATH="$HOME/.cargo/bin:$PATH"`. Verificar con `cargo check` y `cargo test` del crate en
  `src-tauri` (features de la app y `test-utils`), y `pnpm tsc --noEmit`/lint si se toca el frontend.
- Commits pequeños, en inglés, estilo del repo, SIN líneas Co-Authored-By ni atribución a IA (el CI lo rechaza).
- Correr `scripts/phantom-verificar-fork.sh` al final.
