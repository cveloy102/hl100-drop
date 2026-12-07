//! The tray panel: a borderless window that drops down from the tray icon,
//! like the menu bar panel on Mac. GTK 4 cannot place windows itself:
//! - X11: the few calls it needs go through a separate x11rb connection;
//! - Wayland: a layer-shell surface (KDE, sway, Hyprland, labwc, Wayfire, Xfce
//!   on Wayland, COSMIC) through gtk4-layer-shell, when it is installed.
//!
//! GNOME on Wayland has no layer shell and keeps the ordinary window.

use gtk::{gdk, glib::translate::ToGlibPtr, prelude::*};
use std::{ffi::c_void, os::raw::c_int, sync::OnceLock};
use x11rb::{
    connection::Connection,
    protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, PropMode,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// Gap between the panel and the edges of the work area, logical px.
pub const GAP: i32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl From<gdk::Rectangle> for Rect {
    fn from(r: gdk::Rectangle) -> Self {
        Self {
            x: r.x(),
            y: r.y(),
            w: r.width(),
            h: r.height(),
        }
    }
}

impl Rect {
    fn contains(&self, (x, y): (i32, i32)) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Where the panel goes for a click at `anchor` (all in logical px): under a
/// top panel, above a bottom one, centred on the icon and kept on screen.
pub fn placement(anchor: (i32, i32), monitor: Rect, work: Rect, size: (i32, i32)) -> (i32, i32) {
    let (w, h) = size;
    let (ax, ay) = anchor;
    let top = ay < monitor.y + monitor.h / 2;
    let y = if top {
        // A panel that reserves space ends where the work area starts; one that
        // does not (autohide) is left to the click itself.
        if work.y > monitor.y {
            work.y + GAP
        } else {
            ay + 2 * GAP
        }
    } else if work.y + work.h < monitor.y + monitor.h {
        work.y + work.h - h - GAP
    } else {
        ay - h - 2 * GAP
    };
    let x = (ax - w / 2).clamp(work.x + GAP, (work.x + work.w - w - GAP).max(work.x + GAP));
    let y = y.clamp(work.y, (work.y + work.h - h).max(work.y));
    (x, y)
}

/// The monitor under `point`, its geometry and work area (without panels),
/// logical px. Wayland does not tell clients the work area: it is the geometry.
pub fn monitor_at(point: (i32, i32)) -> Option<(gdk::Monitor, Rect, Rect)> {
    let display = gdk::Display::default()?;
    let monitors = display.monitors();
    let all: Vec<gdk::Monitor> = (0..monitors.n_items())
        .filter_map(|i| monitors.item(i).and_downcast::<gdk::Monitor>())
        .collect();
    let monitor = all
        .iter()
        .find(|m| Rect::from(m.geometry()).contains(point))
        .or(all.first())?;
    let geometry = Rect::from(monitor.geometry());
    let work = monitor
        .downcast_ref::<gdk_x11::X11Monitor>()
        .map(|m| Rect::from(m.workarea()))
        .filter(|w| w.w > 0 && w.h > 0)
        .unwrap_or(geometry);
    Some((monitor.clone(), geometry, work))
}

/// Before the first click: the top right corner of the primary monitor, where
/// the notification area usually is.
pub fn default_anchor() -> (i32, i32) {
    monitor_at((0, 0))
        .map(|(_, _, work)| (work.x + work.w - 80, work.y))
        .unwrap_or((0, 0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    X11,
    LayerShell,
}

/// How this session can place the panel, if at all.
pub fn backend() -> Option<Backend> {
    let display = gdk::Display::default()?;
    if display.is::<gdk_x11::X11Display>() {
        return x11().map(|_| Backend::X11);
    }
    let layer = layer()?;
    // SAFETY: plain C call; GTK is initialised (we are past startup).
    (unsafe { (layer.is_supported)() } != 0).then_some(Backend::LayerShell)
}

fn is_x11() -> bool {
    gdk::Display::default().is_some_and(|d| d.is::<gdk_x11::X11Display>())
}

// ---- Wayland: gtk4-layer-shell ----

const LAYER_LIB: &str = "libgtk4-layer-shell.so.0";
const LAYER_MARK: &str = "HL100_LAYER_SHELL";
const PRELOAD_BEFORE: &str = "HL100_PRELOAD_BEFORE";

/// gtk4-layer-shell only works when it is loaded before libwayland-client,
/// which GTK brings in at process start. So on Wayland DROP restarts itself once
/// with the library in LD_PRELOAD, if it is installed; otherwise nothing changes
/// and the full window is used. The variable is dropped right after, so that
/// programs we start (file manager, a new DROP after an update) do not inherit it.
pub fn preload_layer_shell() {
    use std::os::unix::process::CommandExt;
    if std::env::var_os(LAYER_MARK).is_some() {
        std::env::remove_var(LAYER_MARK);
        match std::env::var_os(PRELOAD_BEFORE) {
            Some(before) => std::env::set_var("LD_PRELOAD", before),
            None => std::env::remove_var("LD_PRELOAD"),
        }
        std::env::remove_var(PRELOAD_BEFORE);
        return;
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("GDK_BACKEND").map_or(true, |b| b.starts_with("wayland"));
    if !wayland {
        return;
    }
    // SAFETY: probing for the file only; it is unloaded right away.
    if unsafe { libloading::Library::new(LAYER_LIB) }.is_err() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let before = std::env::var_os("LD_PRELOAD").filter(|v| !v.is_empty());
    let mut preload = std::ffi::OsString::from(LAYER_LIB);
    if let Some(b) = &before {
        preload.push(" ");
        preload.push(b);
        std::env::set_var(PRELOAD_BEFORE, b);
    }
    std::env::set_var("LD_PRELOAD", preload);
    std::env::set_var(LAYER_MARK, "1");
    let error = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .exec();
    // Could not restart: carry on without the panel.
    eprintln!("DROP: перезапуск с gtk4-layer-shell не удался: {error}");
    std::env::remove_var(LAYER_MARK);
    std::env::remove_var(PRELOAD_BEFORE);
    match before {
        Some(b) => std::env::set_var("LD_PRELOAD", b),
        None => std::env::remove_var("LD_PRELOAD"),
    }
}

type WindowFn = unsafe extern "C" fn(*mut c_void);
type WindowIntFn = unsafe extern "C" fn(*mut c_void, c_int);
type WindowEdgeIntFn = unsafe extern "C" fn(*mut c_void, c_int, c_int);

struct Layer {
    _lib: libloading::Library,
    is_supported: unsafe extern "C" fn() -> c_int,
    init_for_window: WindowFn,
    set_namespace: unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char),
    set_layer: WindowIntFn,
    set_keyboard_mode: WindowIntFn,
    set_anchor: WindowEdgeIntFn,
    set_margin: WindowEdgeIntFn,
    set_monitor: unsafe extern "C" fn(*mut c_void, *mut c_void),
}

// GtkLayerShellEdge, GtkLayerShellLayer, GtkLayerShellKeyboardMode.
const EDGE_LEFT: c_int = 0;
const EDGE_RIGHT: c_int = 1;
const EDGE_TOP: c_int = 2;
const EDGE_BOTTOM: c_int = 3;
const LAYER_TOP: c_int = 2;
const KEYBOARD_ON_DEMAND: c_int = 2;

/// The library, only if the restart above preloaded it (RTLD_NOLOAD): loading
/// it any later would not work.
fn layer() -> Option<&'static Layer> {
    static L: OnceLock<Option<Layer>> = OnceLock::new();
    L.get_or_init(|| {
        const RTLD_NOLOAD: c_int = 0x4;
        // SAFETY: the symbols are the documented gtk4-layer-shell C API with
        // these exact signatures; the library stays loaded for the process.
        unsafe {
            let lib: libloading::Library = libloading::os::unix::Library::open(
                Some(LAYER_LIB),
                libloading::os::unix::RTLD_NOW | RTLD_NOLOAD,
            )
            .ok()?
            .into();
            Some(Layer {
                is_supported: *lib.get(b"gtk_layer_is_supported\0").ok()?,
                init_for_window: *lib.get(b"gtk_layer_init_for_window\0").ok()?,
                set_namespace: *lib.get(b"gtk_layer_set_namespace\0").ok()?,
                set_layer: *lib.get(b"gtk_layer_set_layer\0").ok()?,
                set_keyboard_mode: *lib.get(b"gtk_layer_set_keyboard_mode\0").ok()?,
                set_anchor: *lib.get(b"gtk_layer_set_anchor\0").ok()?,
                set_margin: *lib.get(b"gtk_layer_set_margin\0").ok()?,
                set_monitor: *lib.get(b"gtk_layer_set_monitor\0").ok()?,
                _lib: lib,
            })
        }
    })
    .as_ref()
}

fn window_ptr(window: &impl IsA<gtk::Window>) -> *mut c_void {
    let ptr: *mut gtk::ffi::GtkWindow = window.as_ref().to_glib_none().0;
    ptr.cast()
}

/// Make the (not yet realized) window a layer surface: above normal windows,
/// keyboard focus when it is clicked or opened.
pub fn init_layer(window: &impl IsA<gtk::Window>) {
    let Some(l) = layer() else { return };
    let w = window_ptr(window);
    // SAFETY: valid GtkWindow, called before its first realize.
    unsafe {
        (l.init_for_window)(w);
        (l.set_namespace)(w, c"hl100-drop".as_ptr());
        (l.set_layer)(w, LAYER_TOP);
        (l.set_keyboard_mode)(w, KEYBOARD_ON_DEMAND);
    }
}

/// Put the layer surface under (or above) the icon on `monitor`. The compositor
/// keeps it clear of panels that reserve space, so only the side and the
/// horizontal offset are ours to choose.
pub fn place_layer(
    window: &impl IsA<gtk::Window>,
    anchor: (i32, i32),
    monitor: &gdk::Monitor,
    geometry: Rect,
    width: i32,
) {
    let Some(l) = layer() else { return };
    let w = window_ptr(window);
    let top = anchor.1 < geometry.y + geometry.h / 2;
    let x = (anchor.0 - width / 2).clamp(
        geometry.x + GAP,
        (geometry.x + geometry.w - width - GAP).max(geometry.x + GAP),
    );
    let m: *mut gdk::ffi::GdkMonitor = monitor.to_glib_none().0;
    // SAFETY: valid GtkWindow already set up by `init_layer`, valid GdkMonitor.
    unsafe {
        (l.set_monitor)(w, m.cast());
        (l.set_anchor)(w, EDGE_TOP, top as c_int);
        (l.set_anchor)(w, EDGE_BOTTOM, !top as c_int);
        (l.set_anchor)(w, EDGE_LEFT, 1);
        (l.set_anchor)(w, EDGE_RIGHT, 0);
        (l.set_margin)(w, if top { EDGE_TOP } else { EDGE_BOTTOM }, GAP);
        (l.set_margin)(w, EDGE_LEFT, x - geometry.x);
    }
}

// ---- X11 ----

struct X11 {
    conn: RustConnection,
    root: u32,
    window_type: u32,
    utility: u32,
    active: u32,
    state: u32,
    above: u32,
    sticky: u32,
}

fn x11() -> Option<&'static X11> {
    static X: OnceLock<Option<X11>> = OnceLock::new();
    X.get_or_init(|| {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        let atom = |name: &str| -> Option<u32> {
            Some(
                conn.intern_atom(false, name.as_bytes())
                    .ok()?
                    .reply()
                    .ok()?
                    .atom,
            )
        };
        Some(X11 {
            window_type: atom("_NET_WM_WINDOW_TYPE")?,
            utility: atom("_NET_WM_WINDOW_TYPE_UTILITY")?,
            active: atom("_NET_ACTIVE_WINDOW")?,
            state: atom("_NET_WM_STATE")?,
            above: atom("_NET_WM_STATE_ABOVE")?,
            sticky: atom("_NET_WM_STATE_STICKY")?,
            root,
            conn,
        })
    })
    .as_ref()
}

fn xid(window: &impl IsA<gtk::Window>) -> Option<u32> {
    let surface = window.as_ref().surface()?;
    let surface = surface.downcast_ref::<gdk_x11::X11Surface>()?;
    Some(surface.xid() as u32)
}

/// Device pixels per logical pixel of the window (GDK_SCALE).
fn scale(window: &impl IsA<gtk::Window>) -> i32 {
    window.as_ref().scale_factor().max(1)
}

/// Pointer position in logical px: on X11 the click that opened us is still
/// there. Wayland does not tell clients where the pointer is.
pub fn pointer(window: &impl IsA<gtk::Window>) -> Option<(i32, i32)> {
    if !is_x11() {
        return None;
    }
    let x = x11()?;
    let reply = x.conn.query_pointer(x.root).ok()?.reply().ok()?;
    let s = scale(window);
    Some((reply.root_x as i32 / s, reply.root_y as i32 / s))
}

/// Called on realize, before the first map: a utility window, kept off the
/// taskbar and the pager.
pub fn prepare(window: &impl IsA<gtk::Window>) {
    if !is_x11() {
        return;
    }
    let Some(surface) = window.as_ref().surface() else {
        return;
    };
    if let Some(s) = surface.downcast_ref::<gdk_x11::X11Surface>() {
        s.set_skip_taskbar_hint(true);
        s.set_skip_pager_hint(true);
    }
    if let (Some(x), Some(id)) = (x11(), xid(window)) {
        let _ = x.conn.change_property32(
            PropMode::REPLACE,
            id,
            x.window_type,
            AtomEnum::ATOM,
            &[x.utility],
        );
        let _ = x.conn.flush();
    }
}

/// Move the mapped window to `pos` (logical px), keep it above others on every
/// workspace and ask the window manager for focus, so that a click elsewhere
/// deactivates it and the panel can close.
pub fn place_and_focus(window: &impl IsA<gtk::Window>, pos: (i32, i32)) {
    let (Some(x), Some(id)) = (x11(), xid(window)) else {
        return;
    };
    let s = scale(window);
    let _ = x
        .conn
        .configure_window(id, &ConfigureWindowAux::new().x(pos.0 * s).y(pos.1 * s));
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    // _NET_WM_STATE: action 1 = add. _NET_ACTIVE_WINDOW: source 2 = pager-like
    // request, which focus-stealing prevention lets through.
    for (kind, data) in [
        (x.state, [1, x.above, x.sticky, 2, 0]),
        (x.active, [2, 0, 0, 0, 0]),
    ] {
        let event = ClientMessageEvent::new(32, id, kind, data);
        let _ = x.conn.send_event(false, x.root, mask, event);
    }
    let _ = x.conn.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: Rect = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    };

    #[test]
    fn under_top_panel() {
        let work = Rect {
            y: 32,
            h: 1048,
            ..MONITOR
        };
        assert_eq!(
            placement((1700, 16), MONITOR, work, (400, 600)),
            (1500, 32 + GAP)
        );
    }

    #[test]
    fn kept_inside_right_edge() {
        let work = Rect {
            y: 32,
            h: 1048,
            ..MONITOR
        };
        let (x, _) = placement((1910, 16), MONITOR, work, (400, 600));
        assert_eq!(x, 1920 - 400 - GAP);
    }

    #[test]
    fn above_bottom_panel() {
        let work = Rect { h: 1040, ..MONITOR };
        assert_eq!(
            placement((300, 1060), MONITOR, work, (400, 600)),
            (100, 1040 - 600 - GAP)
        );
    }

    #[test]
    fn autohide_panel_uses_click() {
        assert_eq!(
            placement((960, 10), MONITOR, MONITOR, (400, 600)),
            (760, 10 + 2 * GAP)
        );
    }

    #[test]
    fn second_monitor_offset() {
        let monitor = Rect { x: 1920, ..MONITOR };
        let work = Rect {
            y: 40,
            h: 1040,
            ..monitor
        };
        let (x, y) = placement((1930, 20), monitor, work, (400, 600));
        assert_eq!((x, y), (1920 + GAP, 40 + GAP));
    }
}
