//! Keeps the whole window inside the monitor it opens on.
use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{
    ComponentHandle, Timer, TimerMode,
    platform::WindowEvent,
    winit_030::{
        WinitWindowAccessor,
        winit::{
            dpi::{PhysicalPosition, PhysicalSize},
            event::WindowEvent as WinitEvent,
            monitor::MonitorHandle,
            window::Window as WinitWindow,
        },
    },
};

use crate::AppWindow;

const MIN_WIDTH: f64 = 1280.0;
const MIN_HEIGHT: f64 = 720.0;
const WHOLE_PIXEL_STEPS: f64 = 80.0;
const SCALE_TOLERANCE: f64 = 0.001;
const MOVE_SETTLED: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq)]
struct WorkArea {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// A reduced scale is a multiple of 1/80, so the minimum window covers whole pixels.
/// Slint otherwise re-requests its size in logical units, which winit converts with
/// the operating system scale and grows the window past the screen again.
fn fitted_scale(os_scale: f64, area: WorkArea) -> f64 {
    let available = (f64::from(area.width) / MIN_WIDTH).min(f64::from(area.height) / MIN_HEIGHT);
    let reduced = (available * WHOLE_PIXEL_STEPS).floor() / WHOLE_PIXEL_STEPS;
    if os_scale <= available || reduced <= 0.0 {
        return os_scale;
    }
    let nearest = reduced as f32;
    f64::from(if f64::from(nearest) > reduced {
        nearest.next_down()
    } else {
        nearest
    })
}

fn minimum_size(scale: f64) -> PhysicalSize<u32> {
    PhysicalSize::new(
        (MIN_WIDTH * scale).round() as u32,
        (MIN_HEIGHT * scale).round() as u32,
    )
}

fn centered(area: WorkArea, size: PhysicalSize<u32>) -> PhysicalPosition<i32> {
    let offset = |outer: u32, inner: u32| (outer.saturating_sub(inner) / 2) as i32;
    PhysicalPosition::new(
        area.x + offset(area.width, size.width),
        area.y + offset(area.height, size.height),
    )
}

thread_local! {
    static FOLLOWING: Cell<bool> = const { Cell::new(false) };
}

/// `SLINT_SCALE_FACTOR` pins the scale, so fitting stays off with it.
fn scale_is_pinned() -> bool {
    std::env::var_os("SLINT_SCALE_FACTOR").is_some()
}

/// Shows the window once it is scaled to the monitor and centered on it.
pub fn show(app: &AppWindow) -> Result<(), slint::PlatformError> {
    if scale_is_pinned() {
        return app.show();
    }
    FOLLOWING.set(true);
    let weak = app.as_weak();
    slint::spawn_local(async move {
        let Some(app) = weak.upgrade() else { return };
        match app.window().winit_window().await {
            Ok(window) => {
                if let Some(area) = fit(&app, &window, window.scale_factor()) {
                    let scale = f64::from(app.window().scale_factor());
                    let size = minimum_size(scale);
                    app.window().set_size(slint_size(size));
                    window.set_outer_position(centered(area, size));
                }
            }
            Err(error) => eprintln!("Cannot fit the window to the screen: {error}"),
        }
        if let Err(error) = app.show() {
            eprintln!("Cannot show the window: {error}");
            let _ = slint::quit_event_loop();
        }
    })
    .map_err(|error| slint::PlatformError::OtherError(Box::new(error)))?;
    Ok(())
}

fn fit(app: &AppWindow, window: &WinitWindow, os_scale: f64) -> Option<WorkArea> {
    let monitor = window
        .current_monitor()
        .or_else(|| window.primary_monitor())
        .or_else(|| window.available_monitors().next())?;
    let area = work_area(&monitor, os_scale)?;
    let scale = fitted_scale(os_scale, area);
    if (f64::from(app.window().scale_factor()) - scale).abs() > SCALE_TOLERANCE {
        app.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale as f32,
            });
        window.set_min_inner_size(Some(minimum_size(scale)));
        app.set_constraints_nudge(!app.get_constraints_nudge());
    }
    Some(area)
}

fn refit(app: &AppWindow) {
    let app_window = app.window();
    let resized = app_window
        .with_winit_window(|window| {
            let before = app_window.scale_factor();
            let os_scale = window.scale_factor();
            let area = fit(app, window, os_scale)?;
            let after = app_window.scale_factor();
            let current = window.inner_size();
            let reduced = f64::from(after) < os_scale - SCALE_TOLERANCE;
            let overflows = current.width > area.width || current.height > area.height;
            let settled = before == after && !(reduced && overflows);
            (!settled && !window.is_maximized()).then(|| rescaled(current, before, after, area))
        })
        .flatten();
    if let Some(size) = resized {
        app_window.set_size(slint_size(size));
    }
}

fn slint_size(size: PhysicalSize<u32>) -> slint::PhysicalSize {
    slint::PhysicalSize::new(size.width, size.height)
}

fn rescaled(
    current: PhysicalSize<u32>,
    before: f32,
    after: f32,
    area: WorkArea,
) -> PhysicalSize<u32> {
    let ratio = f64::from(after) / f64::from(before);
    let resize = |value: u32, minimum: f64, limit: u32| {
        let scaled = (f64::from(value) * ratio).round() as u32;
        let minimum = (minimum * f64::from(after)).round() as u32;
        scaled.min(limit).max(minimum)
    };
    PhysicalSize::new(
        resize(current.width, MIN_WIDTH, area.width),
        resize(current.height, MIN_HEIGHT, area.height),
    )
}

/// Re-fits the window after it lands on a monitor with another size or scale.
#[derive(Clone, Default)]
pub struct Follower {
    settle: Rc<Timer>,
}

impl Follower {
    /// Returns `true` when Slint must not apply the operating system scale itself.
    pub fn event(&self, app: &AppWindow, event: &WinitEvent) -> bool {
        if !FOLLOWING.get() {
            return false;
        }
        match event {
            WinitEvent::ScaleFactorChanged {
                scale_factor,
                inner_size_writer,
            } => {
                let app_window = app.window();
                let before = app_window.scale_factor();
                app_window
                    .with_winit_window(|window| {
                        let area = fit(app, window, *scale_factor)?;
                        if !window.is_maximized() {
                            let size = rescaled(
                                window.inner_size(),
                                before,
                                app_window.scale_factor(),
                                area,
                            );
                            let _ = inner_size_writer.clone().request_inner_size(size);
                        }
                        Some(())
                    })
                    .flatten()
                    .is_some()
            }
            WinitEvent::Moved(_) => {
                let weak = app.as_weak();
                self.settle
                    .start(TimerMode::SingleShot, MOVE_SETTLED, move || {
                        if let Some(app) = weak.upgrade() {
                            refit(&app);
                        }
                    });
                false
            }
            _ => false,
        }
    }
}

#[cfg(windows)]
fn work_area(monitor: &MonitorHandle, _os_scale: f64) -> Option<WorkArea> {
    use slint::winit_030::winit::platform::windows::MonitorHandleExtWindows;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the handle comes from winit and `info` is a sized, writable MONITORINFO.
    let read = unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &mut info) };
    (read != 0).then(|| WorkArea {
        x: info.rcWork.left,
        y: info.rcWork.top,
        width: (info.rcWork.right - info.rcWork.left).max(0) as u32,
        height: (info.rcWork.bottom - info.rcWork.top).max(0) as u32,
    })
}

#[cfg(not(windows))]
fn work_area(monitor: &MonitorHandle, os_scale: f64) -> Option<WorkArea> {
    let (position, size) = (monitor.position(), monitor.size());
    (size.width > 0 && size.height > 0)
        .then(|| without_panel(position.x, position.y, size.width, size.height, os_scale))
}

/// Desktops outside Windows expose no work area here, so a panel is assumed.
#[cfg(not(windows))]
fn without_panel(x: i32, y: i32, width: u32, height: u32, os_scale: f64) -> WorkArea {
    const PANEL_HEIGHT: f64 = 48.0;
    WorkArea {
        x,
        y,
        width,
        height: height.saturating_sub((PANEL_HEIGHT * os_scale).round() as u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(width: u32, height: u32) -> WorkArea {
        WorkArea {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    #[test]
    fn the_minimum_window_always_fits_the_work_area() {
        for (os_scale, screen) in [
            (1.0, area(1024, 720)),
            (1.25, area(1366, 720)),
            (1.25, area(1280, 752)),
            (1.75, area(1920, 1032)),
        ] {
            let scale = fitted_scale(os_scale, screen);
            assert!(scale < os_scale);
            assert!(MIN_WIDTH * scale <= f64::from(screen.width) + 0.5);
            assert!(MIN_HEIGHT * scale <= f64::from(screen.height) + 0.5);
            let window = minimum_size(scale);
            assert!(f64::from(window.width) >= MIN_WIDTH * scale);
            assert!(f64::from(window.height) >= MIN_HEIGHT * scale);
            assert_eq!(window.width * 9, window.height * 16);
        }
    }

    #[test]
    fn a_large_screen_keeps_the_system_scale() {
        assert_eq!(fitted_scale(1.0, area(1920, 1032)), 1.0);
        assert_eq!(fitted_scale(1.5, area(3840, 2112)), 1.5);
        assert_eq!(fitted_scale(1.25, area(0, 0)), 1.25);
    }

    #[test]
    fn the_window_is_centered_on_its_own_monitor() {
        let screen = WorkArea {
            x: 1920,
            y: 40,
            width: 1920,
            height: 1040,
        };
        assert_eq!(
            centered(screen, PhysicalSize::new(1280, 720)),
            PhysicalPosition::new(2240, 200)
        );
        assert_eq!(
            centered(area(1024, 720), PhysicalSize::new(1280, 720)),
            PhysicalPosition::new(0, 0)
        );
    }

    #[test]
    fn a_monitor_change_keeps_the_logical_size_within_the_screen() {
        assert_eq!(
            rescaled(PhysicalSize::new(1280, 720), 1.0, 1.5, area(3840, 2112)),
            PhysicalSize::new(1920, 1080)
        );
        assert_eq!(
            rescaled(PhysicalSize::new(2560, 1400), 1.0, 0.8, area(1024, 720)),
            PhysicalSize::new(1024, 720)
        );
    }
}
