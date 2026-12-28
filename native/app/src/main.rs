#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(feature = "harness")]
use blockfield_native::harness;
use blockfield_native::{AppWindow, backend, deep_link, runtime, single_instance, skin};
use slint::ComponentHandle;

#[cfg(not(feature = "harness"))]
mod harness {
    use blockfield_native::{AppWindow, PreviewHost, window_activity::Activity};
    use std::rc::Rc;

    pub struct Options;
    pub struct Timers;

    impl Options {
        pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
            match args.into_iter().next() {
                Some(arg) => Err(format!("Unknown argument: {arg}")),
                None => Ok(Self),
            }
        }

        pub fn uses_fixtures(&self) -> bool {
            false
        }

        pub fn start(
            self,
            _: &AppWindow,
            _: &Rc<PreviewHost>,
            _: &Rc<Activity>,
            _: bool,
        ) -> Result<Timers, Box<dyn std::error::Error>> {
            Ok(Timers)
        }
    }
}

// Resident set size in KiB (Linux only; None elsewhere) for the RENDERER_PROBE cost line.
#[cfg(target_os = "linux")]
fn rss_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.split_whitespace().next()?.parse().ok())
}
#[cfg(not(target_os = "linux"))]
fn rss_kb() -> Option<u64> {
    None
}

fn probe_renderer() -> Result<bool, Box<dyn std::error::Error>> {
    use std::{
        process::Stdio,
        time::{Duration, Instant},
    };
    let mut child = launcher_core::host_env::command(std::env::current_exe()?)
        .arg("--renderer-probe")
        .stdout(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err("Renderer probe timed out".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err("Renderer probe failed".into());
    }
    match std::str::from_utf8(&output.stdout)?.trim() {
        "software" => Ok(true),
        "hardware" => Ok(false),
        _ => Err("Invalid renderer probe response".into()),
    }
}

/// True when the OpenGL stack Slint renders through is forced onto a CPU
/// rasterizer (headless llvmpipe benchmarks, GPU-less CI). The
/// Vulkan-adapter probe cannot see this — a real GPU stays visible to
/// Vulkan while GL is software — but Skia GL would still raster on the CPU
/// behind a per-frame texture upload, so prefer Skia's CPU raster directly.
/// Env only; the GL-context probe below covers the same case without env.
fn gl_forced_software() -> bool {
    matches!(
        std::env::var("LIBGL_ALWAYS_SOFTWARE").as_deref(),
        Ok("1") | Ok("true")
    ) || matches!(
        std::env::var("GALLIUM_DRIVER").as_deref(),
        Ok("llvmpipe") | Ok("swrast") | Ok("softpipe")
    )
}

fn run_uninstall_cleanup() -> Result<(), String> {
    let base = dirs::data_dir().ok_or("Cannot resolve app data")?;
    launcher_net::installed_files::uninstall_from(&base)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--uninstall-cleanup") {
        match run_uninstall_cleanup() {
            Ok(()) => std::process::exit(0),
            Err(error) => {
                eprintln!("Uninstall cleanup failed: {error}");
                std::process::exit(1);
            }
        }
    }
    if std::env::args().nth(1).as_deref() == Some("--renderer-probe") {
        println!(
            "{}",
            // Cheapest signals first; the GL-context probe only runs when
            // neither env nor the Vulkan adapters already said software.
            if skin3d::software_adapter_only()
                || gl_forced_software()
                || skin3d::gl_software_rasterizer()
            {
                "software"
            } else {
                "hardware"
            }
        );
        return Ok(());
    }
    // An explicit SLINT_BACKEND wins (Layer-2 e2e pins winit-software for
    // bit-stable goldens). Otherwise probe once: on software-only GL
    // (llvmpipe, WARP) Skia GL rasters on the CPU behind a per-frame texture
    // upload (u33: settings-skin +30% vs plain software), so ask for Skia CPU
    // raster directly; real GPUs keep Skia GL/Metal/D3D. Probe objects are
    // confined to a child process; cost is logged as RENDERER_PROBE.
    let mut selector = slint::BackendSelector::new().backend_name("winit".into());
    // Empty counts as unset: CI's `VAR=${VAR-}` prefix delivers SLINT_BACKEND=""
    // for default-renderer runs, and skipping the probe there left GPU-less
    // runners on the flaky Skia-GL fallback (exit 127, coordination#43).
    if std::env::var("SLINT_BACKEND")
        .map(|value| value.is_empty())
        .unwrap_or(true)
    {
        let probe_start = std::time::Instant::now();
        let rss_before = rss_kb();
        let software = probe_renderer().unwrap_or_else(|error| {
            eprintln!("{error}; using software renderer");
            true
        });
        let rss_after = rss_kb();
        eprintln!(
            "RENDERER_PROBE software_only={software} elapsed_ms={} rss_delta_kb={}",
            probe_start.elapsed().as_millis(),
            rss_before
                .and_then(|b| rss_after.map(|a| a as i64 - b as i64))
                .map_or("-".into(), |d| d.to_string()),
        );
        // Partial rendering keeps GPU-less software setups from repainting the
        // whole window every animation frame, while hardware GPUs do full-frame
        // redraws to avoid partial-damage seam/thin-line artifacts on Wayland.
        if software && std::env::var_os("SLINT_SKIA_PARTIAL_RENDERING").is_none() {
            // SAFETY: single-threaded before any thread spawn.
            unsafe { std::env::set_var("SLINT_SKIA_PARTIAL_RENDERING", "1") };
        }
        selector = selector.renderer_name(if software { "skia-software" } else { "skia" }.into());
    }
    #[cfg(windows)]
    {
        // Slint's winit adapter caches the icon key before the HWND exists, so
        // `set_taskbar_icon` (ICON_BIG) never runs; populate it from tauri-winres's default ID 32512.
        use slint::winit_030::winit::{
            platform::windows::{IconExtWindows, WindowAttributesExtWindows},
            window::Icon,
        };
        selector = selector.with_winit_window_attributes_hook(|attrs| {
            match Icon::from_resource(32512, None) {
                Ok(icon) => attrs.with_taskbar_icon(Some(icon)),
                Err(error) => {
                    eprintln!("Cannot load taskbar icon resource: {error}");
                    attrs
                }
            }
        });
    }
    selector.select()?;
    // Set Wayland app_id / X11 WM_CLASS before creating the window so taskbars
    // and docks match the `.desktop` entry (icon + display name).
    if let Err(error) = slint::set_xdg_app_id(blockfield_native::xdg_app_id(
        launcher_core::dev::is_dev_build(),
    )) {
        eprintln!("Cannot set XDG app id: {error}");
    }
    // Single instance (Tauri plugin parity): the owner keeps the window, a
    // second launch forwards its invite links and exits. Probe children exit
    // above, fixture/capture/e2e runs bypass the lock like parallel harnesses.
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    let cli_links = single_instance::collect_links(&cli_args);
    let dev = cli_args.iter().any(|arg| arg == "--dev");
    let harness = harness::Options::parse(
        cli_args
            .into_iter()
            .filter(|arg| arg != "--dev" && !single_instance::is_link(arg)),
    )?;
    let harness_run = harness.uses_fixtures();
    let primary_listener = if harness_run {
        None
    } else {
        match single_instance::claim() {
            Ok(single_instance::Claim::Secondary) => {
                match single_instance::forward(&cli_links) {
                    Ok(()) => return Ok(()),
                    // The owner died between election and forward, or the
                    // endpoint is not ours: elect once more instead of
                    // dropping the invite, and never exit on a stranger.
                    Err(error) => {
                        eprintln!(
                            "Cannot forward to the running launcher ({error}); retrying election"
                        );
                        match single_instance::claim() {
                            Ok(single_instance::Claim::Primary(listener)) => Some(listener),
                            Ok(single_instance::Claim::Secondary) => {
                                eprintln!(
                                    "Another launcher owns this session; continuing alone: {error}"
                                );
                                None
                            }
                            Err(error) => {
                                eprintln!("Single-instance lock failed, continuing alone: {error}");
                                None
                            }
                        }
                    }
                }
            }
            Ok(single_instance::Claim::Primary(listener)) => Some(listener),
            Err(error) => {
                eprintln!("Single-instance lock failed, continuing alone: {error}");
                None
            }
        }
    };
    let app = AppWindow::new()?;
    blockfield_native::lang::apply(&app, blockfield_native::lang::startup(harness_run));
    let runtime = (!harness_run).then(runtime::new).transpose()?;
    let backend = match &runtime {
        Some(runtime) => backend::Backend::Core(runtime.handle().clone()),
        None => backend::Backend::Fixtures,
    };
    let (skin_host, activity) = blockfield_native::wire_app(&app, backend)?;
    if let Some(listener) = primary_listener {
        single_instance::spawn_listener(listener, app.as_weak());
    }
    if !harness_run {
        for link in &cli_links {
            single_instance::handle_link(&app, link);
        }
        std::thread::spawn(|| {
            if let Err(error) = deep_link::register() {
                eprintln!("Cannot register deep links: {error}");
            }
        });
    }
    if dev {
        app.set_dev_build(true);
    }
    let _timers = harness.start(&app, &skin_host, &activity, dev)?;
    if harness_run {
        app.show()?;
    } else {
        if app.global::<blockfield_native::MainMotion>().get_enabled() {
            blockfield_native::motion::follow_system(&app, &activity);
        }
        blockfield_native::window_fit::show(&app)?;
    }
    skin::sync_visibility(&app, &skin_host);
    println!("READY pid={}", std::process::id());
    // Keep the event loop alive while `hide_while_playing` or in-game close
    // hides the only window so `restore` can re-show it on game exit; idle
    // closes and harnesses call `slint::quit_event_loop()` explicitly.
    let result = slint::run_event_loop_until_quit();
    let _ = app.hide();
    if let Some(runtime) = runtime {
        runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod probe_env_tests {
    use super::gl_forced_software;

    // SAFETY: single-threaded body — no other test reads these two vars, so
    // save/set/restore around each assertion is race-free.
    fn with_vars(libgl: Option<&str>, gallium: Option<&str>, check: impl FnOnce()) {
        let old_libgl = std::env::var("LIBGL_ALWAYS_SOFTWARE").ok();
        let old_gallium = std::env::var("GALLIUM_DRIVER").ok();
        unsafe {
            match libgl {
                Some(value) => std::env::set_var("LIBGL_ALWAYS_SOFTWARE", value),
                None => std::env::remove_var("LIBGL_ALWAYS_SOFTWARE"),
            }
            match gallium {
                Some(value) => std::env::set_var("GALLIUM_DRIVER", value),
                None => std::env::remove_var("GALLIUM_DRIVER"),
            }
        }
        check();
        unsafe {
            match old_libgl {
                Some(value) => std::env::set_var("LIBGL_ALWAYS_SOFTWARE", value),
                None => std::env::remove_var("LIBGL_ALWAYS_SOFTWARE"),
            }
            match old_gallium {
                Some(value) => std::env::set_var("GALLIUM_DRIVER", value),
                None => std::env::remove_var("GALLIUM_DRIVER"),
            }
        }
    }

    #[test]
    fn forced_software_gl_env_detected() {
        // launcher#59 u-bench env: probe must see software despite a real GPU.
        with_vars(
            Some("1"),
            Some("llvmpipe"),
            || assert!(gl_forced_software()),
        );
        with_vars(None, Some("swrast"), || assert!(gl_forced_software()));
        with_vars(Some("true"), None, || assert!(gl_forced_software()));
        with_vars(None, Some("radeonsi"), || assert!(!gl_forced_software()));
        with_vars(None, None, || assert!(!gl_forced_software()));
    }
}
