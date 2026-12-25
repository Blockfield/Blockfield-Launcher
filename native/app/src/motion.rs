//! Follows the desktop "reduce motion" preference.
use slint::ComponentHandle;

use crate::{AppWindow, MainMotion, window_activity::Activity};

/// Reads the preference now and again whenever the window regains focus.
pub fn follow_system(app: &AppWindow, activity: &Activity) {
    refresh(app.as_weak());
    let weak = app.as_weak();
    activity.add_on_focus(move || refresh(weak.clone()));
}

fn refresh(weak: slint::Weak<AppWindow>) {
    std::thread::spawn(move || {
        let Some(enabled) = animations_enabled() else {
            return;
        };
        let _ =
            weak.upgrade_in_event_loop(move |app| app.global::<MainMotion>().set_enabled(enabled));
    });
}

#[cfg(target_os = "linux")]
fn animations_enabled() -> Option<bool> {
    let connection = zbus::blocking::Connection::session().ok()?;
    let read = |namespace: &str, key: &str| {
        connection
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Settings"),
                "ReadOne",
                &(namespace, key),
            )
            .ok()?
            .body()
            .deserialize::<zbus::zvariant::OwnedValue>()
            .ok()
    };
    read("org.freedesktop.appearance", "reduced-motion")
        .and_then(|value| u32::try_from(value).ok())
        .map(|reduced| reduced == 0)
        .or_else(|| {
            read("org.gnome.desktop.interface", "enable-animations")
                .and_then(|value| bool::try_from(value).ok())
        })
}

#[cfg(windows)]
fn animations_enabled() -> Option<bool> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut enabled = 1_i32;
    // SAFETY: this action writes one BOOL into the valid pointer passed here.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            std::ptr::from_mut(&mut enabled).cast(),
            0,
        )
    };
    (read != 0).then_some(enabled != 0)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn animations_enabled() -> Option<bool> {
    None
}
