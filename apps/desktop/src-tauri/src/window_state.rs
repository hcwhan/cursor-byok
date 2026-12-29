//! Persists the main window size and maximized state across launches and
//! keeps its position for reopens within one process.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, LogicalSize, Manager, Monitor, PhysicalPosition, PhysicalSize, WebviewWindow,
    WindowEvent,
};
use tracing::warn;

pub(crate) const MIN_WIDTH: u32 = 820;
pub(crate) const MIN_HEIGHT: u32 = 558;
const STATE_FILE: &str = "window-state.json";

/// What survives a process restart. Sizes are logical pixels so a DPI change
/// does not change how large the window looks.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
struct PersistedWindowState {
    width: u32,
    height: u32,
    maximized: bool,
}

/// A normal (unmaximized) window in physical pixels. `x` and `y` are the outer
/// top-left; `width` and `height` are the content size passed to `set_size`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowBounds {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// The position does not survive a process restart, so it lives only here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SessionWindow {
    normal: WindowBounds,
    maximized: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Rect {
    fn of_monitor(monitor: &Monitor) -> Self {
        let position = monitor.position();
        let size = monitor.size();
        Self {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
        }
    }

    fn of_work_area(monitor: &Monitor) -> Self {
        let work = monitor.work_area();
        Self {
            x: work.position.x,
            y: work.position.y,
            width: work.size.width,
            height: work.size.height,
        }
    }

    fn intersects(self, bounds: WindowBounds) -> bool {
        let right = self.x.saturating_add(self.width as i32);
        let bottom = self.y.saturating_add(self.height as i32);
        let bounds_right = bounds.x.saturating_add(bounds.width as i32);
        let bounds_bottom = bounds.y.saturating_add(bounds.height as i32);
        bounds.x < right && bounds_right > self.x && bounds.y < bottom && bounds_bottom > self.y
    }
}

/// The geometry chosen for the next window. A monitor is absent only when the
/// platform reports none, in which case the window is centered unclamped.
#[derive(Clone, Copy)]
struct Placement {
    inner_size: Option<PhysicalSize<u32>>,
    logical_size: Option<(u32, u32)>,
    position: Option<PhysicalPosition<i32>>,
    maximized: bool,
    work_area: Option<Rect>,
    scale_factor: f64,
}

/// Which saved geometry the next window starts from. A session reopen returns
/// to the same position; a new process centers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitialChoice {
    Session(WindowBounds, bool),
    Center {
        width: u32,
        height: u32,
        maximized: bool,
    },
}

fn choose_initial(
    session: Option<SessionWindow>,
    session_on_screen: bool,
    persisted: Option<PersistedWindowState>,
) -> InitialChoice {
    if let Some(session) = session.filter(|_| session_on_screen) {
        return InitialChoice::Session(session.normal, session.maximized);
    }
    let (width, height, maximized) = persisted.map_or((MIN_WIDTH, MIN_HEIGHT, false), |state| {
        (
            state.width.max(MIN_WIDTH),
            state.height.max(MIN_HEIGHT),
            state.maximized,
        )
    });
    InitialChoice::Center {
        width,
        height,
        maximized,
    }
}

#[derive(Debug, Default)]
pub(crate) struct WindowState {
    path: Option<PathBuf>,
    persisted: Option<PersistedWindowState>,
    session: Option<SessionWindow>,
}

impl WindowState {
    pub(crate) fn load() -> Self {
        let path = state_path();
        let persisted = path.as_deref().and_then(load_persisted);
        Self {
            path,
            persisted,
            session: None,
        }
    }

    /// Places a newly created, still hidden window and records its normal
    /// bounds so a later reopen in this process can return to the same spot.
    pub(crate) fn apply_initial(&mut self, app: &AppHandle, window: &WebviewWindow) {
        let placement = self.placement(app);
        self.apply_placement(window, placement);
    }

    /// Writes the size and maximized state after a window was closed or the
    /// app is exiting; the session position stays in memory either way.
    pub(crate) fn save_for_window(&mut self, window: &WebviewWindow) {
        self.record(window);
        self.persist(window);
    }

    fn placement(&self, app: &AppHandle) -> Placement {
        let monitors = app.available_monitors().unwrap_or_default();
        let primary = app
            .primary_monitor()
            .ok()
            .flatten()
            .or_else(|| monitors.first().cloned());
        let session_monitor = self.session.and_then(|session| {
            monitors
                .iter()
                .find(|monitor| Rect::of_monitor(monitor).intersects(session.normal))
        });

        match choose_initial(self.session, session_monitor.is_some(), self.persisted) {
            InitialChoice::Session(bounds, maximized) => {
                let monitor = session_monitor.expect("a chosen session monitor");
                Placement {
                    inner_size: Some(PhysicalSize::new(bounds.width, bounds.height)),
                    logical_size: None,
                    position: Some(PhysicalPosition::new(bounds.x, bounds.y)),
                    maximized,
                    work_area: Some(Rect::of_work_area(monitor)),
                    scale_factor: monitor.scale_factor(),
                }
            }
            InitialChoice::Center {
                width,
                height,
                maximized,
            } => match primary {
                Some(monitor) => {
                    let scale_factor = monitor.scale_factor();
                    Placement {
                        inner_size: Some(PhysicalSize::new(
                            logical_to_physical(width, scale_factor),
                            logical_to_physical(height, scale_factor),
                        )),
                        logical_size: None,
                        position: None,
                        maximized,
                        work_area: Some(Rect::of_work_area(&monitor)),
                        scale_factor,
                    }
                }
                None => Placement {
                    inner_size: None,
                    logical_size: Some((width, height)),
                    position: None,
                    maximized,
                    work_area: None,
                    scale_factor: 1.0,
                },
            },
        }
    }

    fn apply_placement(&mut self, window: &WebviewWindow, placement: Placement) {
        if let Some(size) = placement.inner_size {
            let min = min_inner_size(placement.scale_factor);
            let mut size =
                PhysicalSize::new(size.width.max(min.width), size.height.max(min.height));
            if let Some(work) = placement.work_area {
                size.width = size.width.min(work.width.max(min.width));
                size.height = size.height.min(work.height.max(min.height));
            }
            if let Err(error) = window.set_size(size) {
                warn!(%error, "failed to restore the window size");
            }
            if let Some(work) = placement.work_area {
                fit_outer_to_work_area(window, work, min);
            }

            let outer = window.outer_size().unwrap_or(size);
            let (x, y) = match (placement.position, placement.work_area) {
                (Some(position), _) => (position.x, position.y),
                (None, Some(work)) => (
                    work.x + (work.width as i32 - outer.width as i32) / 2,
                    work.y + (work.height as i32 - outer.height as i32) / 2,
                ),
                (None, None) => (0, 0),
            };
            let (x, y) = match placement.work_area {
                Some(work) => (
                    x.clamp(
                        work.x,
                        (work.x + work.width as i32 - outer.width as i32).max(work.x),
                    ),
                    y.clamp(
                        work.y,
                        (work.y + work.height as i32 - outer.height as i32).max(work.y),
                    ),
                ),
                None => (x, y),
            };
            if let Err(error) = window.set_position(PhysicalPosition::new(x, y)) {
                warn!(%error, "failed to restore the window position");
            }
        } else if let Some((width, height)) = placement.logical_size {
            if let Err(error) =
                window.set_size(LogicalSize::new(f64::from(width), f64::from(height)))
            {
                warn!(%error, "failed to restore the window size");
            }
            if let Err(error) = window.center() {
                warn!(%error, "failed to center the window");
            }
        }

        if let Some(bounds) = capture_bounds(window) {
            self.session = Some(SessionWindow {
                normal: bounds,
                maximized: placement.maximized,
            });
        }
        if placement.maximized {
            if let Err(error) = window.maximize() {
                warn!(%error, "failed to restore the maximized window");
            }
        }
    }

    fn record(&mut self, window: &WebviewWindow) {
        if window.is_minimized().unwrap_or(false) {
            return;
        }
        if window.is_maximized().unwrap_or(false) {
            if let Some(session) = &mut self.session {
                session.maximized = true;
            } else if let Some(bounds) = capture_bounds(window) {
                self.session = Some(SessionWindow {
                    normal: bounds,
                    maximized: true,
                });
            }
            return;
        }
        if let Some(bounds) = capture_bounds(window) {
            self.session = Some(SessionWindow {
                normal: bounds,
                maximized: false,
            });
        }
    }

    fn persist(&mut self, window: &WebviewWindow) {
        let Some(session) = self.session else {
            return;
        };
        let scale_factor = window.scale_factor().unwrap_or(1.0).max(0.1);
        let state = PersistedWindowState {
            width: (f64::from(session.normal.width) / scale_factor)
                .round()
                .max(1.0) as u32,
            height: (f64::from(session.normal.height) / scale_factor)
                .round()
                .max(1.0) as u32,
            maximized: session.maximized,
        };
        self.persisted = Some(state);
        let Some(path) = &self.path else {
            return;
        };
        if let Err(error) = save(path, state) {
            warn!(%error, path = %path.display(), "failed to save the window state");
        }
    }
}

/// Updates the in-memory side of the state and writes the file when the
/// window closes. Runs on the window's event thread.
pub(crate) fn track_events(app: &AppHandle, window: &WebviewWindow) {
    let app = app.clone();
    let tracked = window.clone();
    window.on_window_event(move |event| {
        let state = app.state::<std::sync::Mutex<WindowState>>();
        let mut state = state.lock().expect("window state lock poisoned");
        match event {
            WindowEvent::Moved(_) | WindowEvent::Resized(_) => state.record(&tracked),
            WindowEvent::CloseRequested { .. } => {
                state.record(&tracked);
                state.persist(&tracked);
            }
            _ => {}
        }
    });
}

fn state_path() -> Option<PathBuf> {
    match cursor_server::config::managed_data_dir() {
        Ok(directory) => Some(directory.join(STATE_FILE)),
        Err(error) => {
            warn!(%error, "cannot locate the data directory for the window state");
            None
        }
    }
}

fn load_persisted(path: &Path) -> Option<PersistedWindowState> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(%error, path = %path.display(), "failed to read the window state");
            return None;
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(state) => Some(state),
        Err(error) => {
            warn!(%error, path = %path.display(), "ignoring unreadable window state");
            None
        }
    }
}

fn save(path: &Path, state: PersistedWindowState) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(&state)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    fs::write(path, bytes)
}

fn capture_bounds(window: &WebviewWindow) -> Option<WindowBounds> {
    let position = window.outer_position().ok()?;
    let size = restorable_inner_size(window).ok()?;
    if size.width == 0 || size.height == 0 {
        return None;
    }
    Some(WindowBounds {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    })
}

/// The content size to pass to `set_size`. On macOS an overlay title bar is
/// drawn over the webview, so `inner_size` includes it and would grow the
/// window on every restore; subtract it like the window-state plugin does.
#[cfg(target_os = "macos")]
fn restorable_inner_size(window: &WebviewWindow) -> tauri::Result<PhysicalSize<u32>> {
    let outer = window.outer_size()?;
    let title_bar = window
        .inner_position()?
        .y
        .saturating_sub(window.outer_position()?.y)
        .max(0) as u32;
    Ok(PhysicalSize::new(
        outer.width,
        outer.height.saturating_sub(title_bar),
    ))
}

#[cfg(not(target_os = "macos"))]
fn restorable_inner_size(window: &WebviewWindow) -> tauri::Result<PhysicalSize<u32>> {
    window.inner_size()
}

fn fit_outer_to_work_area(window: &WebviewWindow, work: Rect, min: PhysicalSize<u32>) {
    let Ok(outer) = window.outer_size() else {
        return;
    };
    let Ok(content) = restorable_inner_size(window) else {
        return;
    };
    let fitted = fit_content_to_work_area(
        content,
        outer,
        PhysicalSize::new(work.width, work.height),
        min,
    );
    if fitted != content {
        if let Err(error) = window.set_size(fitted) {
            warn!(%error, "failed to fit the window to the work area");
        }
    }
}

fn fit_content_to_work_area(
    content: PhysicalSize<u32>,
    outer: PhysicalSize<u32>,
    work: PhysicalSize<u32>,
    min: PhysicalSize<u32>,
) -> PhysicalSize<u32> {
    let frame_width = outer.width.saturating_sub(content.width);
    let frame_height = outer.height.saturating_sub(content.height);
    let max_width = work.width.saturating_sub(frame_width).max(min.width);
    let max_height = work.height.saturating_sub(frame_height).max(min.height);
    PhysicalSize::new(
        content.width.min(max_width).max(min.width),
        content.height.min(max_height).max(min.height),
    )
}

fn logical_to_physical(value: u32, scale_factor: f64) -> u32 {
    (f64::from(value) * scale_factor.max(0.1)).round().max(1.0) as u32
}

fn min_inner_size(scale_factor: f64) -> PhysicalSize<u32> {
    PhysicalSize::new(
        logical_to_physical(MIN_WIDTH, scale_factor),
        logical_to_physical(MIN_HEIGHT, scale_factor),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_reopen_returns_to_the_position_while_a_restart_centers() {
        let session = SessionWindow {
            normal: WindowBounds {
                x: 120,
                y: 80,
                width: 900,
                height: 700,
            },
            maximized: false,
        };
        assert_eq!(
            choose_initial(Some(session), true, None),
            InitialChoice::Session(session.normal, false)
        );

        let persisted = PersistedWindowState {
            width: 1000,
            height: 760,
            maximized: true,
        };
        assert_eq!(
            choose_initial(None, false, Some(persisted)),
            InitialChoice::Center {
                width: 1000,
                height: 760,
                maximized: true
            }
        );
        assert_eq!(
            choose_initial(Some(session), false, Some(persisted)),
            InitialChoice::Center {
                width: 1000,
                height: 760,
                maximized: true
            }
        );
        assert_eq!(
            choose_initial(None, false, None),
            InitialChoice::Center {
                width: MIN_WIDTH,
                height: MIN_HEIGHT,
                maximized: false
            }
        );
    }

    #[test]
    fn persisted_state_round_trips_through_json() {
        let directory = test_support::TestTempDir::new("window-state");
        let path = directory.path().join("window-state.json");
        let state = PersistedWindowState {
            width: 1200,
            height: 800,
            maximized: true,
        };
        save(&path, state).unwrap();
        assert_eq!(load_persisted(&path), Some(state));
    }

    #[test]
    fn missing_and_unreadable_state_files_read_as_none() {
        let directory = test_support::TestTempDir::new("window-state");
        let missing = directory.path().join("missing.json");
        assert_eq!(load_persisted(&missing), None);

        let broken = directory.path().join("broken.json");
        fs::write(&broken, b"{").unwrap();
        assert_eq!(load_persisted(&broken), None);
    }

    #[test]
    fn empty_state_uses_defaults_and_clamps_to_the_minimum() {
        let state: PersistedWindowState = serde_json::from_str("{}").unwrap();
        assert_eq!(state, PersistedWindowState::default());
        assert_eq!(
            (state.width.max(MIN_WIDTH), state.height.max(MIN_HEIGHT)),
            (MIN_WIDTH, MIN_HEIGHT)
        );
    }

    #[test]
    fn logical_sizes_scale_with_the_monitor() {
        assert_eq!(logical_to_physical(0, 1.0), 1);
        assert_eq!(logical_to_physical(1200, 1.5), 1800);
        assert_eq!(logical_to_physical(1200, 2.0), 2400);
    }

    #[test]
    fn window_intersects_a_monitor_only_when_it_overlaps() {
        let monitor = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert!(monitor.intersects(WindowBounds {
            x: 100,
            y: 100,
            width: 800,
            height: 600,
        }));
        assert!(monitor.intersects(WindowBounds {
            x: -400,
            y: 100,
            width: 800,
            height: 600,
        }));
        assert!(!monitor.intersects(WindowBounds {
            x: 3000,
            y: 3000,
            width: 800,
            height: 600,
        }));
    }

    #[test]
    fn fitting_keeps_the_title_bar_inside_the_work_area() {
        let fitted = fit_content_to_work_area(
            PhysicalSize::new(2000, 1200),
            PhysicalSize::new(2000, 1300),
            PhysicalSize::new(1920, 1040),
            PhysicalSize::new(820, 558),
        );
        assert_eq!(fitted, PhysicalSize::new(1920, 940));
    }

    #[test]
    fn fitting_never_shrinks_below_the_minimum() {
        let fitted = fit_content_to_work_area(
            PhysicalSize::new(400, 300),
            PhysicalSize::new(400, 300),
            PhysicalSize::new(300, 200),
            PhysicalSize::new(820, 558),
        );
        assert_eq!(fitted, PhysicalSize::new(820, 558));
    }
}
