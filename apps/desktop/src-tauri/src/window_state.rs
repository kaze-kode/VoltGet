// SPDX-License-Identifier: AGPL-3.0-only
//! The main window's position, size and maximised state across launches.
//!
//! Stored in `window-state.json` beside the other shell preferences. A saved
//! position is only used when enough of the window's title area would land on
//! a monitor that exists now: an unplugged second screen must not reopen
//! VoltGet somewhere the user cannot reach it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Physical pixels, as Windows reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

/// A monitor's work area: x, y, width, height.
pub type Area = (i32, i32, u32, u32);

/// What is stored: the bounds, and the display scale they were measured at,
/// so a size saved at 100 % is the same size on screen at 150 % (GUI-117).
/// A file from before the scale was kept reads with scale 0: unknown, used
/// as it is.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Stored {
    #[serde(flatten)]
    bounds: Bounds,
    #[serde(default)]
    scale: f64,
}

/// The saved size at today's scale: physical pixels scaled by how much the
/// display's scale changed since it was saved. Position is kept (the monitor
/// it is on decides it); an unknown or unchanged scale changes nothing.
pub fn rescaled(b: Bounds, saved_scale: f64, now_scale: f64) -> Bounds {
    if !(saved_scale > 0.0 && now_scale > 0.0) || (now_scale / saved_scale - 1.0).abs() < 0.01 {
        return b;
    }
    let f = now_scale / saved_scale;
    Bounds { width: (b.width as f64 * f).round() as u32, height: (b.height as f64 * f).round() as u32, ..b }
}

/// Whether a window at `b` can be grabbed: at least 160 × 40 pixels of its
/// top edge (where the title bar is) inside one monitor, and a sane size.
pub fn reachable(b: &Bounds, monitors: &[Area]) -> bool {
    if b.width < 400 || b.height < 300 || b.width > 16384 || b.height > 16384 {
        return false;
    }
    monitors.iter().any(|&(mx, my, mw, mh)| {
        let left = b.x.max(mx);
        let right = (b.x + b.width as i32).min(mx + mw as i32);
        let top = b.y.max(my);
        let bottom = (b.y + 40).min(my + mh as i32);
        right - left >= 160 && bottom - top >= 40
    })
}

/// The client size that gives a window the outer size `fitted`: `set_size`
/// takes the client area, while a whole window (title bar and borders
/// included) is what must fit the work area. `outer` and `inner` are the
/// window's sizes now, whose difference is its frame.
pub fn client_for(fitted: &Bounds, outer: (u32, u32), inner: (u32, u32)) -> (u32, u32) {
    let frame = (outer.0.saturating_sub(inner.0), outer.1.saturating_sub(inner.1));
    (fitted.width.saturating_sub(frame.0), fitted.height.saturating_sub(frame.1))
}

/// `b` moved and, if need be, shrunk so all of it is on the monitor that
/// holds most of its title bar: a window saved on a larger screen, or at a
/// lower display scale, comes back whole rather than hanging off the edge.
pub fn fit(b: Bounds, monitors: &[Area]) -> Bounds {
    let overlap = |&(mx, my, mw, mh): &Area| {
        let w = (b.x + b.width as i32).min(mx + mw as i32) - b.x.max(mx);
        let h = (b.y + 40).min(my + mh as i32) - b.y.max(my);
        w.max(0) as i64 * h.max(0) as i64
    };
    let Some(&(mx, my, mw, mh)) = monitors.iter().max_by_key(|m| overlap(m)) else { return b };
    let width = b.width.min(mw);
    let height = b.height.min(mh);
    let x = b.x.clamp(mx, mx + (mw - width) as i32);
    let y = b.y.clamp(my, my + (mh - height) as i32);
    Bounds { x, y, width, height, ..b }
}

/// Whether `b` is a maximised window's geometry: as wide as a monitor's work
/// area and starting at (or, with the hidden borders, just outside) its left
/// edge. Windows reports the move of a maximise before the window says it is
/// maximised; such bounds must not become the size to restore to.
pub fn looks_maximized(b: &Bounds, monitors: &[Area]) -> bool {
    monitors.iter().any(|&(mx, my, mw, _)| b.width >= mw && b.x <= mx && b.y <= my)
}

pub struct WindowState {
    path: PathBuf,
    /// The last bounds while the window was neither maximised nor minimised,
    /// so a maximised window still restores to the size the user gave it.
    normal: Mutex<Option<Bounds>>,
    /// The display scale `normal` was measured at; 0 when unknown.
    scale: Mutex<f64>,
    /// Whether the window is maximised now, kept current so the state can
    /// be written at exit, when the window may already be gone.
    maximized: std::sync::atomic::AtomicBool,
    /// What the window's frame adds to its client (outer minus inner), when
    /// last seen; not stored.
    frame: Mutex<Option<(u32, u32)>>,
}

/// The saved bounds as the window's outer rectangle. They hold its outer
/// position and its client's size (what `set_size` takes on restore), so a
/// window centred on them, with main minimised, landed half a frame up and to
/// the left (GUI-063, real-app check L-6).
pub fn outer_rect(b: Bounds, frame: Option<(u32, u32)>) -> Area {
    let (fw, fh) = frame.unwrap_or((0, 0));
    (b.x, b.y, b.width + fw, b.height + fh)
}

impl WindowState {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("window-state.json");
        let stored = std::fs::read(&path)
            .ok()
            .filter(|b| b.len() < 4096)
            .and_then(|b| serde_json::from_slice::<Stored>(&b).ok());
        let normal = stored.map(|s| s.bounds);
        let maximized = normal.map(|b| b.maximized).unwrap_or(false).into();
        Self { path, normal: Mutex::new(normal), scale: Mutex::new(stored.map(|s| s.scale).unwrap_or(0.0)), maximized, frame: Mutex::new(None) }
    }

    pub fn saved(&self) -> Option<Bounds> {
        *self.normal.lock().unwrap()
    }

    /// The display scale the saved bounds were measured at, when known.
    pub fn saved_scale(&self) -> f64 {
        *self.scale.lock().unwrap()
    }

    /// As [`track`](Self::track), measured at `scale`.
    pub fn track_at(&self, b: Bounds, scale: f64) {
        self.track(b);
        *self.scale.lock().unwrap() = scale;
    }

    pub fn track(&self, b: Bounds) {
        let mut n = self.normal.lock().unwrap();
        let maximized = n.map(|p| p.maximized).unwrap_or(false);
        *n = Some(Bounds { maximized, ..b });
    }

    /// The frame's size around the client, once the window has been seen.
    pub fn frame(&self) -> Option<(u32, u32)> {
        *self.frame.lock().unwrap()
    }

    pub fn track_frame(&self, outer: (u32, u32), inner: (u32, u32)) {
        *self.frame.lock().unwrap() = Some((outer.0.saturating_sub(inner.0), outer.1.saturating_sub(inner.1)));
    }

    pub fn set_maximized(&self, maximized: bool) {
        self.maximized.store(maximized, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the window was maximised when last seen not minimised: what a
    /// minimised window comes back as.
    pub fn restores_maximized(&self) -> bool {
        self.maximized.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Write what was last seen: however the app ends (Exit, the tray, a
    /// Windows sign-out), the next launch opens where this one was.
    pub fn save_last(&self) {
        self.save(self.maximized.load(std::sync::atomic::Ordering::Relaxed));
    }

    pub fn save(&self, maximized: bool) {
        let Some(mut b) = self.saved() else { return };
        b.maximized = maximized;
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec(&Stored { bounds: b, scale: self.saved_scale() }) {
            let _ = std::fs::write(&self.path, json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Area = (0, 0, 1920, 1040);

    fn at(x: i32, y: i32) -> Bounds {
        Bounds { x, y, width: 1100, height: 660, maximized: false }
    }

    #[test]
    fn a_size_saved_at_one_scale_is_the_same_size_on_screen_at_another() {
        let b = at(100, 100);
        // 100 % -> 150 %: half as many physical pixels again.
        assert_eq!(rescaled(b, 1.0, 1.5), Bounds { width: 1650, height: 990, ..b });
        assert_eq!(rescaled(b, 1.5, 1.0), Bounds { width: 733, height: 440, ..b });
        // Unknown (an older file) or unchanged: as it was.
        assert_eq!(rescaled(b, 0.0, 1.5), b);
        assert_eq!(rescaled(b, 1.25, 1.25), b);
    }

    #[test]
    fn the_scale_is_stored_with_the_bounds_and_an_older_file_still_reads() {
        let dir = std::env::temp_dir().join(format!("voltget-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = WindowState::load(&dir);
        s.track_at(at(10, 20), 1.5);
        s.save(false);
        let again = WindowState::load(&dir);
        assert_eq!(again.saved(), Some(at(10, 20)));
        assert_eq!(again.saved_scale(), 1.5);
        std::fs::write(dir.join("window-state.json"), br#"{"x":5,"y":6,"width":1100,"height":660}"#).unwrap();
        let old = WindowState::load(&dir);
        assert_eq!(old.saved(), Some(at(5, 6)));
        assert_eq!(old.saved_scale(), 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_maximised_geometry_is_not_taken_for_the_normal_size() {
        let max = Bounds { x: -8, y: -8, width: 1920, height: 1009, maximized: false };
        assert!(looks_maximized(&max, &[SCREEN]));
        assert!(!looks_maximized(&at(100, 100), &[SCREEN]));
        // Maximised on the second monitor.
        assert!(looks_maximized(&Bounds { x: 1912, y: -8, width: 1280, height: 980, maximized: false }, &[SCREEN, (1920, 0, 1280, 1000)]));
    }

    #[test]
    fn a_restored_window_is_kept_whole_on_its_monitor() {
        // Fits already: unchanged.
        assert_eq!(fit(at(100, 100), &[SCREEN]), at(100, 100));
        // Hanging off the right and bottom: moved back.
        assert_eq!(fit(at(1700, 900), &[SCREEN]), at(820, 380));
        // Saved on a bigger screen: shrunk to this one.
        let big = Bounds { width: 2400, height: 1400, ..at(0, 0) };
        assert_eq!(fit(big, &[(0, 0, 1366, 728)]), Bounds { width: 1366, height: 728, ..at(0, 0) });
        // Most of it on the second monitor: fitted there, not on the first.
        let second = (1920, 0, 1280, 1000);
        assert_eq!(fit(at(2800, 100), &[SCREEN, second]), at(2100, 100));
    }

    #[test]
    fn a_first_window_larger_than_the_screen_is_fitted_frame_and_all() {
        // 1920×1080 at 150 %: work area 1008 tall; the default window is
        // 1852×1008 of client in a 1874×1064 frame (measured).
        let work: Area = (0, 0, 1920, 1008);
        let whole = Bounds { x: 23, y: -23, width: 1874, height: 1064, maximized: false };
        let f = fit(whole, &[work]);
        assert_eq!((f.width, f.height), (1874, 1008));
        // The client is what `set_size` takes: the fitted height less the frame.
        assert_eq!(client_for(&f, (1874, 1064), (1852, 1008)), (1852, 952));
        // A window that fits keeps its client size.
        assert_eq!(client_for(&at(100, 100), (1100, 660), (1084, 621)), (1084, 621));
    }

    #[test]
    fn a_window_on_screen_is_restored_and_one_off_screen_is_not() {
        assert!(reachable(&at(100, 100), &[SCREEN]));
        // Saved on a monitor that is no longer attached.
        assert!(!reachable(&at(2500, 100), &[SCREEN]));
        assert!(!reachable(&at(-1500, 100), &[SCREEN]));
        // Title bar above the top of the screen: not grabbable.
        assert!(!reachable(&at(100, -200), &[SCREEN]));
        // The same position is fine while the second monitor is present.
        assert!(reachable(&at(-1500, 100), &[SCREEN, (-1920, 0, 1920, 1040)]));
        // Mostly off the right edge, but enough title bar left to drag.
        assert!(reachable(&at(1700, 100), &[SCREEN]));
        assert!(!reachable(&Bounds { width: 50, ..at(0, 0) }, &[SCREEN]));
    }

    #[test]
    fn bounds_survive_a_round_trip_and_a_maximised_window_keeps_its_normal_size() {
        let dir = std::env::temp_dir().join(format!("voltget-winstate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = WindowState::load(&dir);
        assert_eq!(s.saved(), None);
        s.track(at(10, 20));
        s.save(true);
        let again = WindowState::load(&dir);
        assert_eq!(again.saved(), Some(Bounds { maximized: true, ..at(10, 20) }));
        // Written at exit from what was last seen, without the window.
        again.track(at(30, 40));
        again.set_maximized(false);
        again.save_last();
        assert_eq!(WindowState::load(&dir).saved(), Some(at(30, 40)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_saved_bounds_as_an_outer_rectangle_include_the_frame() {
        let b = at(10, 20);
        // Unknown frame: as saved.
        assert_eq!(outer_rect(b, None), (10, 20, 1100, 660));
        assert_eq!(outer_rect(b, Some((16, 8))), (10, 20, 1116, 668));
        let dir = std::env::temp_dir().join(format!("voltget-winframe-{}", std::process::id()));
        let s = WindowState::load(&dir);
        assert_eq!(s.frame(), None);
        s.track_frame((1180, 690), (1164, 682));
        assert_eq!(s.frame(), Some((16, 8)));
        // A frame never comes out negative.
        s.track_frame((10, 10), (20, 20));
        assert_eq!(s.frame(), Some((0, 0)));
    }
}
