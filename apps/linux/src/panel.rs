//! The tray panel on X11: a borderless window that drops down from the tray
//! icon, like the menu bar panel on Mac. GTK 4 cannot place windows itself, so
//! the few X11 calls it needs go through a separate x11rb connection.
//! Wayland sessions keep the ordinary window (see `supported`).

use gtk::{gdk, prelude::*};
use std::sync::OnceLock;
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

/// The monitor under `point` and its work area (without panels), logical px.
pub fn monitor_at(point: (i32, i32)) -> Option<(Rect, Rect)> {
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
    Some((geometry, work))
}

/// Before the first click: the top right corner of the primary monitor, where
/// the notification area usually is.
pub fn default_anchor() -> (i32, i32) {
    monitor_at((0, 0))
        .map(|(_, work)| (work.x + work.w - 80, work.y))
        .unwrap_or((0, 0))
}

/// The panel needs X11 (positioning) and a tray icon to hang from.
pub fn supported() -> bool {
    gdk::Display::default().is_some_and(|d| d.is::<gdk_x11::X11Display>()) && x11().is_some()
}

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

/// Pointer position in logical px: on X11 the click that opened us is still there.
pub fn pointer(window: &impl IsA<gtk::Window>) -> Option<(i32, i32)> {
    let x = x11()?;
    let reply = x.conn.query_pointer(x.root).ok()?.reply().ok()?;
    let s = scale(window);
    Some((reply.root_x as i32 / s, reply.root_y as i32 / s))
}

/// Called on realize, before the first map: a utility window, kept off the
/// taskbar and the pager.
pub fn prepare(window: &impl IsA<gtk::Window>) {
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
