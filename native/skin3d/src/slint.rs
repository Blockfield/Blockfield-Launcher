//! Slint skin preview host: worker-thread wgpu rendering with strict pacing.
//! See SLINT.md for the ownership and pacing contract. The UI thread owns all
//! Slint objects, the frame deadline timer and the active animation clock; the
//! worker owns wgpu, texture decoding, scene rendering and synchronous GPU
//! readback. `SharedPixelBuffer` crosses back through `invoke_from_event_loop`.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    time::{Duration, Instant},
};

use super::renderer::{is_warp, request_adapter};
use super::slint_pacing::{ActiveClock, next_deadline, timer_delay};
use super::{Cape, Frame, Model, RenderSize, Renderer, Skin, flat_frame};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode};

pub const PREVIEW_WIDTH: u32 = 220;
pub const PREVIEW_HEIGHT: u32 = 300;
const PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 60);

/// Pose clock: live wall time, a frozen pose, or deterministic delivered-index time.
#[derive(Clone, Copy)]
pub enum ClockMode {
    Live(f64),
    Fixed(f64),
    Indexed(f64),
}

/// UI-thread callbacks into the concrete Slint window. `notify_frame` and
/// `poll_window` must only touch Slint objects on the event-loop thread; the
/// worker only invokes `notify_frame` through `invoke_from_event_loop`.
pub struct FrameSink {
    pub set_frame: Box<dyn Fn(Image)>,
    /// True when the machine gets the flat picture, which cannot be rotated.
    pub set_flat: Box<dyn Fn(bool)>,
    pub set_error: Box<dyn Fn(SharedString)>,
    pub notify_frame: Arc<dyn Fn() + Send + Sync>,
    pub poll_window: Box<dyn Fn() -> (bool, f32)>,
}

/// Staged preview textures. `slim` selects the Alex arm model exactly like the
/// Tauri `loadSkin({model})` call; unstaged hosts render bundled fixtures.
#[derive(Clone, Debug)]
pub struct SkinSource {
    pub skin: Vec<u8>,
    pub cape: Option<Vec<u8>>,
    pub slim: bool,
}

/// Bundled fallback textures (the files the worker used before staging).
#[must_use]
pub fn default_source(slim: bool) -> SkinSource {
    SkinSource {
        skin: include_bytes!("../fixtures/skin.png").to_vec(),
        cape: Some(include_bytes!("../fixtures/cape.png").to_vec()),
        slim,
    }
}

/// Decode staged textures, or the bundled fallback when nothing was staged.
/// Pure decode: no GPU, safe to unit test.
fn decode_source(staged: Option<&SkinSource>) -> super::Result<(Skin, Option<Cape>)> {
    let fallback;
    let source = match staged {
        Some(source) => source,
        None => {
            fallback = default_source(false);
            &fallback
        }
    };
    let model = if source.slim {
        Model::Slim
    } else {
        Model::Classic
    };
    Ok((
        Skin::from_png(&source.skin, model)?,
        source.cape.as_deref().map(Cape::from_png).transpose()?,
    ))
}

/// Called on the event-loop thread after each delivered frame as (index, time).
pub type FrameHook = Box<dyn Fn(u64, f64)>;

pub struct HostOptions {
    pub clock: ClockMode,
    /// Replacable after spawn for binaries that need the host handle inside hooks.
    pub frame_hook: Option<FrameHook>,
    pub sink: FrameSink,
}

enum Request {
    Render {
        time: f64,
        scale: f32,
        generation: u64,
        tex_gen: u64,
    },
    Textures {
        source: SkinSource,
    },
    DragState(f64, bool),
    DragBy(f32, f32),
    Stop,
}

pub struct PreviewHost {
    sender: Sender<Request>,
    frames: mpsc::Receiver<Delivery>,
    worker: RefCell<Option<std::thread::JoinHandle<()>>>,
    timer: Timer,
    deadline: Cell<Instant>,
    clock: RefCell<ActiveClock>,
    clock_mode: ClockMode,
    frame_hook: RefCell<Option<FrameHook>>,
    on_ready: RefCell<Option<Box<dyn Fn()>>>,
    sink: FrameSink,
    enabled: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    tab_visible: Cell<bool>,
    window_live: Cell<bool>,
    animated: Cell<bool>,
    scale: Cell<f32>,
    generation: Cell<u64>,
    source_key: RefCell<Option<(String, String, bool)>>,
    tex_gen: Cell<u64>,
    failed: Cell<bool>,
    delivered: Cell<u64>,
    drag_moves: Cell<u32>,
    shown_flat: Cell<Option<u64>>,
}

enum Picture {
    Animated(SharedPixelBuffer<Rgba8Pixel>),
    Flat {
        revision: u64,
        pixels: SharedPixelBuffer<Rgba8Pixel>,
    },
}

type Delivery = (u64, f64, Result<Picture, String>);

impl PreviewHost {
    pub fn spawn(options: HostOptions) -> std::io::Result<Rc<Self>> {
        let (sender, receiver) = mpsc::channel();
        let (output, frames) = mpsc::channel();
        let host = Rc::new(Self {
            sender,
            frames,
            worker: RefCell::new(None),
            timer: Timer::default(),
            deadline: Cell::new(Instant::now()),
            clock: RefCell::default(),
            clock_mode: options.clock,
            frame_hook: RefCell::new(options.frame_hook),
            on_ready: RefCell::new(None),
            sink: options.sink,
            enabled: Arc::new(AtomicBool::new(false)),
            busy: Arc::new(AtomicBool::new(false)),
            tab_visible: Cell::new(false),
            window_live: Cell::new(false),
            animated: Cell::new(true),
            scale: Cell::new(1.0),
            generation: Cell::new(0),
            source_key: RefCell::new(None),
            tex_gen: Cell::new(0),
            failed: Cell::new(false),
            delivered: Cell::new(0),
            drag_moves: Cell::new(0),
            shown_flat: Cell::new(None),
        });
        let enabled = host.enabled.clone();
        let busy = host.busy.clone();
        let notify = host.sink.notify_frame.clone();
        let worker = std::thread::Builder::new()
            .name("skin3d-render".into())
            .spawn(move || render_worker(receiver, output, enabled, busy, notify))?;
        host.worker.replace(Some(worker));
        Ok(host)
    }

    pub fn shutdown(&self) {
        self.enabled.store(false, Ordering::SeqCst);
        self.timer.stop();
        let _ = self.sender.send(Request::Stop);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("Skin worker panicked");
        }
    }

    fn time(&self) -> f64 {
        match self.clock_mode {
            ClockMode::Live(start) => start + self.clock.borrow().seconds(Instant::now()),
            ClockMode::Fixed(time) => time,
            ClockMode::Indexed(start) => start + self.delivered.get() as f64 / 60.0,
        }
    }

    /// Recompute visibility from the latest tab and window state. The binary
    /// calls this after any visibility change and before each frame request so
    /// a minimized window stops even when the OS sends no occlusion event.
    pub fn refresh(self: &Rc<Self>) {
        let (live, scale) = (self.sink.poll_window)();
        self.window_live.set(live);
        self.scale.set(scale);
        let running = self.tab_visible.get() && self.window_live.get() && !self.failed.get();
        if self.enabled.swap(running, Ordering::SeqCst) == running {
            return;
        }
        self.generation.set(self.generation.get() + 1);
        self.sync_clock();
        if running {
            self.deadline.set(Instant::now() + PERIOD);
            self.request_frame();
            self.schedule_frame();
        } else {
            self.timer.stop();
            let _ = self.sender.send(Request::DragState(self.time(), false));
        }
        println!(
            "PACING running={running} delivered={} time={:.6}",
            self.delivered.get(),
            self.time()
        );
    }

    fn sync_clock(&self) {
        let ticking = self.enabled.load(Ordering::SeqCst) && self.animated.get();
        self.clock.borrow_mut().set_running(ticking, Instant::now());
    }

    /// Freezes the idle pose for reduced motion; dragging keeps working.
    pub fn set_animated(&self, animated: bool) {
        if self.animated.replace(animated) != animated {
            self.sync_clock();
        }
    }

    pub fn set_tab_visible(self: &Rc<Self>, visible: bool) {
        self.tab_visible.set(visible);
        self.refresh();
    }

    /// Staged-source identity for change detection; `None` until the first sync.
    pub fn source_matches(&self, key: &(String, String, bool)) -> bool {
        self.source_key.borrow().as_ref() == Some(key)
    }

    /// Stage new textures; decoded lazily on the next visible frame, never
    /// hidden. Clears a previous failure so a corrected path restarts.
    pub fn set_source(self: &Rc<Self>, key: (String, String, bool), source: SkinSource) {
        self.source_key.replace(Some(key));
        self.tex_gen.set(self.tex_gen.get() + 1);
        let _ = self.sender.send(Request::Textures { source });
        self.failed.set(false);
        self.refresh();
    }

    fn schedule_frame(self: &Rc<Self>) {
        if !self.enabled.load(Ordering::SeqCst) {
            return;
        }
        let weak = Rc::downgrade(self);
        self.timer.start(
            TimerMode::SingleShot,
            timer_delay(self.deadline.get(), Instant::now()),
            move || {
                if let Some(host) = weak.upgrade() {
                    let now = Instant::now();
                    if now >= host.deadline.get() {
                        host.deadline
                            .set(next_deadline(host.deadline.get(), now, PERIOD));
                        host.poll_frame();
                        host.request_frame();
                    }
                    host.schedule_frame();
                }
            },
        );
    }

    fn request_frame(self: &Rc<Self>) {
        self.refresh();
        if !self.enabled.load(Ordering::SeqCst) || self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        if self
            .sender
            .send(Request::Render {
                time: self.time(),
                scale: self.scale.get(),
                generation: self.generation.get(),
                tex_gen: self.tex_gen.get(),
            })
            .is_err()
        {
            self.busy.store(false, Ordering::SeqCst);
            self.failed.set(true);
            self.timer.stop();
            (self.sink.set_error)("Skin renderer stopped".into());
        }
    }

    /// Deliver one worker result. Called from the binary's frame-ready handler.
    pub fn poll_frame(self: &Rc<Self>) {
        let Ok((generation, time, result)) = self.frames.try_recv() else {
            return;
        };
        self.busy.store(false, Ordering::SeqCst);
        if generation != self.generation.get() || !self.enabled.load(Ordering::SeqCst) {
            return;
        }
        match result {
            Ok(picture) => {
                self.show(picture);
                let index = self.delivered.get();
                self.delivered.set(index + 1);
                if index == 0 {
                    println!("READY pid={} time={time:.6}", std::process::id());
                    if let Some(ready) = self.on_ready.borrow().as_ref() {
                        ready();
                    }
                }
                if let Some(hook) = self.frame_hook.borrow().as_ref() {
                    hook(index, time);
                }
            }
            Err(error) => {
                eprintln!("Skin renderer: {error}");
                (self.sink.set_error)(error.into());
                self.failed.set(true);
                self.refresh();
            }
        }
    }

    fn show(&self, picture: Picture) {
        let (flat, pixels) = match picture {
            Picture::Animated(pixels) => (None, pixels),
            Picture::Flat { revision, .. } if self.shown_flat.get() == Some(revision) => return,
            Picture::Flat { revision, pixels } => (Some(revision), pixels),
        };
        self.shown_flat.set(flat);
        (self.sink.set_flat)(flat.is_some());
        (self.sink.set_frame)(Image::from_rgba8(pixels));
    }

    pub fn on_drag_state(&self, active: bool) {
        let _ = self.sender.send(Request::DragState(self.time(), active));
    }

    pub fn on_drag_by(&self, dx: f32, dy: f32) {
        self.drag_moves.set(self.drag_moves.get() + 1);
        let _ = self.sender.send(Request::DragBy(dx, dy));
    }

    pub fn set_on_ready(&self, ready: impl Fn() + 'static) {
        self.on_ready.replace(Some(Box::new(ready)));
    }

    pub fn delivered(&self) -> u64 {
        self.delivered.get()
    }

    pub fn active_time(&self) -> f64 {
        self.time()
    }

    pub fn timer_running(&self) -> bool {
        self.timer.running()
    }

    pub fn drag_moves(&self) -> u32 {
        self.drag_moves.get()
    }

    pub fn failed(&self) -> bool {
        self.failed.get()
    }
}

fn pixel_buffer(frame: &Frame) -> SharedPixelBuffer<Rgba8Pixel> {
    SharedPixelBuffer::clone_from_slice(&frame.rgba, frame.width, frame.height)
}

enum View {
    Spatial(Box<Renderer>),
    Flat(SharedPixelBuffer<Rgba8Pixel>),
}

impl View {
    fn build(size: RenderSize, skin: &Skin, cape: Option<&Cape>) -> super::Result<Self> {
        let adapter = pollster::block_on(request_adapter(false))
            .inspect_err(|error| eprintln!("Skin renderer: {error}; showing the flat view"))
            .ok()
            .filter(|adapter| !is_warp(&adapter.get_info()));
        let Some(adapter) = adapter else {
            println!("ADAPTER none, flat view");
            return Ok(Self::Flat(pixel_buffer(&flat_frame(size, skin, cape)?)));
        };
        let renderer = pollster::block_on(Renderer::with_adapter(&adapter, size, skin, cape))?;
        println!("ADAPTER {:?}", renderer.adapter_info());
        Ok(Self::Spatial(Box::new(renderer)))
    }

    fn renderer(&mut self) -> Option<&mut Renderer> {
        match self {
            Self::Spatial(renderer) => Some(renderer),
            Self::Flat(_) => None,
        }
    }
}

fn render_worker(
    receiver: mpsc::Receiver<Request>,
    output: Sender<Delivery>,
    enabled: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    notify: Arc<dyn Fn() + Send + Sync>,
) {
    let mut view: Option<View> = None;
    let mut view_scale = 0.0;
    let mut revision = 0;
    let mut current: Option<SkinSource> = None;
    let mut applied_tex = 0;
    let mut previous_time = None;
    while let Ok(request) = receiver.recv() {
        match request {
            Request::Stop => break,
            Request::Textures { source } => {
                current = Some(source);
            }
            Request::DragState(time, active) => {
                if let Some(renderer) = view.as_mut().and_then(View::renderer)
                    && let Err(error) = renderer.controls.set_dragging(time, active)
                {
                    eprintln!("Drag: {error}");
                }
            }
            Request::DragBy(dx, dy) => {
                if let Some(renderer) = view.as_mut().and_then(View::renderer)
                    && let Err(error) = renderer.controls.drag_by(dx, dy, 300.0)
                {
                    eprintln!("Drag: {error}");
                }
            }
            Request::Render {
                time,
                scale,
                generation,
                tex_gen,
            } => {
                if !enabled.load(Ordering::SeqCst) {
                    busy.store(false, Ordering::SeqCst);
                    continue;
                }
                let result = (|| -> super::Result<_> {
                    if view.is_none() || view_scale != scale || tex_gen != applied_tex {
                        let (skin, cape) = decode_source(current.as_ref())?;
                        let size = RenderSize {
                            width: PREVIEW_WIDTH,
                            height: PREVIEW_HEIGHT,
                            scale_factor: scale,
                        };
                        let mut replacement = View::build(size, &skin, cape.as_ref())?;
                        if let Some(old) = view.as_mut().and_then(View::renderer)
                            && let Some(new) = replacement.renderer()
                        {
                            new.controls = old.controls.clone();
                        }
                        view = Some(replacement);
                        view_scale = scale;
                        applied_tex = tex_gen;
                        revision += 1;
                    }
                    match view.as_mut().unwrap() {
                        View::Flat(pixels) => Ok(Picture::Flat {
                            revision,
                            pixels: pixels.clone(),
                        }),
                        View::Spatial(renderer) => {
                            // skinview3d animates before incrementing progress; rotation uses this frame's dt.
                            let frame = renderer.render_frame_with_pose_time(
                                time,
                                previous_time.unwrap_or(time),
                                0.0,
                            )?;
                            previous_time = Some(time);
                            Ok(Picture::Animated(pixel_buffer(&frame)))
                        }
                    }
                })()
                .map_err(|error| error.to_string());
                if !enabled.load(Ordering::SeqCst) {
                    busy.store(false, Ordering::SeqCst);
                    continue;
                }
                if output.send((generation, time, result)).is_err() {
                    break;
                }
                let pending = notify.clone();
                if slint::invoke_from_event_loop(move || pending()).is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_sources_decode_with_explicit_model() {
        let (skin, cape) = decode_source(None).unwrap();
        assert_eq!(skin.model(), Model::Classic);
        assert!(cape.is_some());
        let slim = SkinSource {
            skin: include_bytes!("../fixtures/uv-slim.png").to_vec(),
            cape: None,
            slim: true,
        };
        let (skin, _) = decode_source(Some(&slim)).unwrap();
        assert_eq!(skin.model(), Model::Slim);
        let classic = SkinSource {
            skin: include_bytes!("../fixtures/uv-skin.png").to_vec(),
            cape: None,
            slim: false,
        };
        let (skin, _) = decode_source(Some(&classic)).unwrap();
        assert_eq!(skin.model(), Model::Classic);
        let bad = SkinSource {
            skin: b"not a png".to_vec(),
            cape: None,
            slim: false,
        };
        assert!(decode_source(Some(&bad)).is_err());
    }
}
