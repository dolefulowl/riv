//! Window and input.

use crate::gpu::Gpu;
use crate::loader::{self, Photo};
use crate::viewer::Viewer;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Window, WindowId};

/// With the pauses between attempts this is about five seconds.
const MAX_FAILURES: u32 = 100;

enum Event {
    /// A loader thread has finished a picture.
    Wake,
    /// Another photo was opened from the file manager.
    Open(Vec<Photo>, Option<usize>),
}

struct Start {
    photos: Vec<Photo>,
    photo: Option<usize>,
    cache: PathBuf,
    threads: usize,
    /// Own window class, so that Hyprland rules can tell a file manager click from a normal launch.
    class: &'static str,
}

fn title(n: usize) -> String {
    format!("riv - {n} photo{}", if n == 1 { "" } else { "s" })
}

struct View {
    window: Arc<Window>,
    instance: wgpu::Instance,
    /// None only while it is being recreated.
    surface: Option<wgpu::Surface<'static>>,
    /// Failed attempts to get a frame in a row.
    failures: u32,
    config: wgpu::SurfaceConfiguration,
    viewer: Viewer,
}

struct App {
    start: Option<Start>,
    proxy: EventLoopProxy<Event>,
    view: Option<View>,
    last_frame: Option<Instant>,
    cursor: (f64, f64),
    pressed: bool,
    last_click: Option<(Instant, (f64, f64))>,
}

pub fn run(
    photos: Vec<Photo>,
    photo: Option<usize>,
    cache: PathBuf,
    threads: usize,
    single: Option<(Receiver<Vec<PathBuf>>, &'static str)>,
) {
    let el = EventLoop::<Event>::with_user_event().build().expect("no graphical session");
    let class = single.as_ref().map_or("riv", |s| s.1);
    if let Some((clicks, _)) = single {
        let proxy = el.create_proxy();
        std::thread::spawn(move || {
            for paths in clicks {
                let (photos, start) = loader::scan_open(&paths);
                if photos.is_empty() {
                    crate::cannot_open(&paths);
                } else {
                    let _ = proxy.send_event(Event::Open(photos, start));
                }
            }
        });
    }
    let mut app = App {
        start: Some(Start { photos, photo, cache, threads, class }),
        proxy: el.create_proxy(),
        view: None,
        last_frame: None,
        cursor: (0.0, 0.0),
        pressed: false,
        last_click: None,
    };
    el.run_app(&mut app).expect("window error");
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        let Some(Start { photos, photo, cache, threads, class }) = self.start.take() else { return };
        let attrs = Window::default_attributes()
            .with_title(title(photos.len()))
            .with_name(class, class);
        let window = Arc::new(el.create_window(attrs).expect("cannot create a window"));
        let size = window.inner_size();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
            el.owned_display_handle(),
        )));
        let surface = instance.create_surface(window.clone()).expect("no surface for the window");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .expect("no GPU found");
        let (w, h) = (size.width.max(1), size.height.max(1));
        let mut config = surface.get_default_config(&adapter, w, h).expect("the window is not supported");
        let formats = surface.get_capabilities(&adapter).formats;
        if let Some(f) = formats.iter().find(|f| f.has_srgb_suffix()) {
            config.format = *f;
        }
        config.present_mode = wgpu::PresentMode::AutoVsync;
        let gpu = Gpu::new(&adapter, config.format);
        surface.configure(&gpu.device, &config);
        let proxy = self.proxy.clone();
        let wake = Arc::new(move || {
            let _ = proxy.send_event(Event::Wake);
        });
        let mut viewer = Viewer::new(photos, gpu, cache, threads, (w as f64, h as f64), wake);
        if let Some(i) = photo {
            viewer.show(i);
        }
        window.request_redraw();
        self.view = Some(View { window, instance, surface: Some(surface), failures: 0, config, viewer });
    }

    fn user_event(&mut self, _: &ActiveEventLoop, ev: Event) {
        if let Some(v) = &mut self.view {
            if let Event::Open(photos, start) = ev {
                v.window.set_title(&title(photos.len()));
                v.viewer.replace(photos, start);
            }
            v.window.request_redraw();
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, ev: WindowEvent) {
        let Some(v) = &mut self.view else { return };
        match ev {
            WindowEvent::CloseRequested => return el.exit(),
            WindowEvent::Resized(s) => {
                (v.config.width, v.config.height) = (s.width.max(1), s.height.max(1));
                v.configure();
                v.viewer.resize(s.width, s.height);
            }
            WindowEvent::CursorMoved { position: p, .. } => {
                let old = std::mem::replace(&mut self.cursor, (p.x, p.y));
                v.viewer.cursor(p.x, p.y);
                if !self.pressed {
                    return;
                }
                v.viewer.drag(p.x - old.0, p.y - old.1);
            }
            WindowEvent::MouseWheel { delta, .. } => v.viewer.wheel(match delta {
                MouseScrollDelta::LineDelta(_, y) => y as f64,
                MouseScrollDelta::PixelDelta(p) => p.y / 60.0,
            }),
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.pressed = state == ElementState::Pressed;
                if !self.pressed {
                    return;
                }
                let (now, c) = (Instant::now(), self.cursor);
                let double = self.last_click.is_some_and(|(t, p)| {
                    now - t < Duration::from_millis(350) && (p.0 - c.0).hypot(p.1 - c.1) < 8.0
                });
                self.last_click = if double { None } else { Some((now, c)) };
                if !double {
                    return;
                }
                v.viewer.double_click();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                // By key position, so that it works in any keyboard layout.
                if event.physical_key == PhysicalKey::Code(KeyCode::KeyQ) {
                    return el.exit();
                }
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::Escape) => return el.exit(),
                    Key::Named(NamedKey::ArrowLeft) => v.viewer.step(-1, 0),
                    Key::Named(NamedKey::ArrowRight) => v.viewer.step(1, 0),
                    Key::Named(NamedKey::ArrowUp) => v.viewer.step(0, -1),
                    Key::Named(NamedKey::ArrowDown) => v.viewer.step(0, 1),
                    Key::Character("+" | "=") => v.viewer.columns(1),
                    Key::Character("-" | "_") => v.viewer.columns(-1),
                    _ => return,
                }
            }
            WindowEvent::RedrawRequested => return self.redraw(el),
            _ => return,
        }
        v.window.request_redraw();
    }
}

impl View {
    fn configure(&self) {
        if let Some(s) = &self.surface {
            s.configure(&self.viewer.gpu.device, &self.config);
        }
    }

    /// Restores drawing after a failure. false: it does not come back.
    fn recover(&mut self, lost: bool) -> bool {
        self.failures += 1;
        if self.failures > MAX_FAILURES {
            return false;
        }
        if self.failures > 1 {
            // Without a pause a persistent failure would take a whole CPU core.
            std::thread::sleep(Duration::from_millis(50));
        }
        if lost {
            // A window can have only one surface, so the old one goes first.
            self.surface = None;
            match self.instance.create_surface(self.window.clone()) {
                Ok(s) => self.surface = Some(s),
                Err(e) => eprintln!("cannot recreate the surface: {e}"),
            }
        }
        self.configure();
        self.window.request_redraw();
        true
    }
}

impl App {
    fn redraw(&mut self, el: &ActiveEventLoop) {
        use wgpu::CurrentSurfaceTexture as T;
        let Some(v) = &mut self.view else { return };
        let frame = match v.surface.as_ref().map_or(T::Lost, |s| s.get_current_texture()) {
            T::Success(f) | T::Suboptimal(f) => f,
            // The window is hidden: nothing to draw, the next event will wake us up.
            T::Occluded => return,
            // Not an error: the wait itself has already taken its time.
            T::Timeout => return v.window.request_redraw(),
            other => {
                if !v.recover(matches!(other, T::Lost)) {
                    eprintln!("the GPU does not give frames any more");
                    el.exit();
                }
                return;
            }
        };
        v.failures = 0;
        let now = Instant::now();
        // After idling, the first animation step is a normal one, not a jump.
        let dt = self.last_frame.map_or(1.0 / 60.0, |t| (now - t).as_secs_f64().min(0.05));
        let more = v.viewer.update(dt);
        v.viewer.render(&frame.texture.create_view(&Default::default()));
        v.window.pre_present_notify();
        v.viewer.gpu.queue.present(frame);
        self.last_frame = more.then_some(now);
        if more {
            v.window.request_redraw();
        }
    }
}
