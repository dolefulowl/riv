//! Window and input.

use crate::gpu::Gpu;
use crate::loader::{self, Photo};
use crate::browser::{self, Browser, Pasted, Place};
use crate::text::Font;
use crate::tiles::Tiles;
use crate::viewer::Viewer;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{UserAttentionType, Window, WindowId};

/// The text from the clipboard. winit does not give access to it, the usual tools do.
fn clipboard() -> Option<String> {
    let run = |cmd: &str, args: &[&str]| {
        let out = std::process::Command::new(cmd).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    run("wl-paste", &["-n", "-t", "text"]).or_else(|| run("xclip", &["-o", "-selection", "clipboard"]))
}

/// Both tools stay in the background by themselves and keep the text for other programs.
fn copy(text: &[u8]) -> bool {
    use std::process::{Command, Stdio};
    let run = |cmd: &str, args: &[&str]| {
        let mut p = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().ok()?;
        // Closing the pipe tells the tool that this is all.
        p.stdin.take()?.write_all(text).ok()?;
        p.wait().ok()?.success().then_some(())
    };
    run("wl-copy", &["-t", "text/plain;charset=utf-8"]).or_else(|| run("xclip", &["-selection", "clipboard"])).is_some()
}

/// With the pauses between attempts this is about five seconds.
const MAX_FAILURES: u32 = 100;

enum Event {
    /// A loader thread has finished a picture.
    Wake,
    /// Another photo was opened from the file manager.
    Open(Vec<Photo>, Option<usize>),
    /// The folder chosen in the browser has been read.
    Folder(PathBuf, Vec<Photo>),
    /// The text from the clipboard.
    Pasted(String, Pasted),
}

struct Start {
    photos: Vec<Photo>,
    photo: Option<usize>,
    /// Start with the folders. There may be no photos then.
    browse: Option<Place>,
    cache: PathBuf,
    threads: usize,
    /// Own window class, so that window rules can tell a file manager click from a normal launch.
    class: &'static str,
}

fn title(n: usize) -> String {
    if n == 0 {
        return "riv".into();
    }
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
    browser: Option<(Browser, Tiles)>,
    /// The browser or the window has changed since the last frame.
    stale: bool,
}

struct App {
    start: Option<Start>,
    proxy: EventLoopProxy<Event>,
    view: Option<View>,
    last_frame: Option<Instant>,
    cursor: (f64, f64),
    pressed: bool,
    mods: ModifiersState,
    /// Right Shift is down and nothing else has been pressed with it.
    lone_shift: bool,
    /// Wheel movement in the folder browser that is less than a row.
    scrolled: f64,
    /// Loaded when the browser is first opened.
    font: Option<Font>,
    last_click: Option<(Instant, (f64, f64))>,
}

pub fn run(
    photos: Vec<Photo>,
    photo: Option<usize>,
    browse: Option<Place>,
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
        start: Some(Start { photos, photo, browse, cache, threads, class }),
        proxy: el.create_proxy(),
        view: None,
        last_frame: None,
        cursor: (0.0, 0.0),
        pressed: false,
        mods: ModifiersState::empty(),
        lone_shift: false,
        scrolled: 0.0,
        font: None,
        last_click: None,
    };
    el.run_app(&mut app).expect("window error");
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        let Some(Start { photos, photo, browse, cache, threads, class }) = self.start.take() else { return };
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
        let surface = Some(surface);
        self.view = Some(View { window, instance, surface, failures: 0, config, viewer, browser: None, stale: false });
        if let Some(place) = browse
            && !self.browse(place)
        {
            el.exit();
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, ev: Event) {
        if let Some(v) = &mut self.view {
            match ev {
                Event::Wake => v.stale |= v.browser.as_mut().is_some_and(|(p, _)| p.poll()),
                Event::Open(photos, start) => {
                    v.replace(photos, start);
                    // Someone has just clicked the photo, so the keys should work here.
                    // X11 has the first call, Wayland only the second: the compositor decides what to do.
                    v.window.focus_window();
                    v.window.request_user_attention(Some(UserAttentionType::Informational));
                }
                Event::Pasted(text, meaning) => {
                    let Some((p, _)) = &mut v.browser else { return };
                    p.paste(&text, meaning);
                    v.stale = true;
                }
                Event::Folder(dir, photos) => {
                    // The browser may have been closed or moved on meanwhile.
                    let Some((p, _)) = v.browser.as_mut().filter(|(p, _)| p.opening.as_ref() == Some(&dir)) else {
                        return;
                    };
                    if photos.is_empty() {
                        p.nothing_found();
                        v.stale = true;
                    } else {
                        v.replace(photos, None);
                    }
                }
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
                v.stale = true;
            }
            WindowEvent::CursorMoved { position: p, .. } => {
                let old = std::mem::replace(&mut self.cursor, (p.x, p.y));
                v.viewer.cursor(p.x, p.y);
                if !self.pressed || v.browser.is_some() {
                    return;
                }
                v.viewer.drag(p.x - old.0, p.y - old.1);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(p) => p.y / 60.0,
                };
                if let Some((p, t)) = &mut v.browser {
                    // A touchpad sends many small steps: they add up to rows.
                    self.scrolled += steps;
                    let rows = self.scrolled.trunc();
                    self.scrolled -= rows;
                    if rows == 0.0 {
                        return;
                    }
                    p.step(0, -rows as i32, t.cols());
                    v.stale = true;
                } else {
                    v.viewer.wheel(steps);
                }
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Back, .. } => {
                let Some((p, _)) = &mut v.browser else { return };
                p.parent();
                v.stale = true;
            }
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
                if let Some((p, t)) = &mut v.browser {
                    if let Some(dir) = t.link(c) {
                        // The next click there is a separate one, not a double click on what appears.
                        self.last_click = None;
                        p.climb(dir);
                        v.stale = true;
                        return v.window.request_redraw();
                    }
                    // The first click may have scrolled the tiles, so the second one opens what it has chosen.
                    if double {
                        v.open_folder(&self.proxy);
                    } else if let Some(k) = t.hit(c, p.len()) {
                        p.select(k);
                    } else {
                        self.last_click = None;
                        return;
                    }
                    v.stale = true;
                    return v.window.request_redraw();
                }
                if !double {
                    return;
                }
                v.viewer.double_click();
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods = m.state();
                return;
            }
            WindowEvent::Focused(false) => {
                self.lone_shift = false;
                return;
            }
            // On release: otherwise typing a colon with this Shift would also zoom out.
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Released
                    && event.physical_key == PhysicalKey::Code(KeyCode::ShiftRight) =>
            {
                if !std::mem::take(&mut self.lone_shift) {
                    return;
                }
                if let Some((p, _)) = &mut v.browser {
                    p.parent();
                    v.stale = true;
                } else {
                    v.viewer.back();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if !event.repeat {
                    self.lone_shift = event.physical_key == PhysicalKey::Code(KeyCode::ShiftRight)
                        && (self.mods - ModifiersState::SHIFT).is_empty();
                }
                if let Some((p, _)) = &mut v.browser {
                    let esc = event.logical_key == Key::Named(NamedKey::Escape);
                    // The first Esc only drops the typed path, and a long press does no more than that.
                    if esc && (event.repeat || p.cancel()) {
                        v.stale = true;
                        return v.window.request_redraw();
                    }
                    // Started with the folders: there are no photos to go back to.
                    if esc && v.viewer.photos.is_empty() {
                        return el.exit();
                    }
                    v.browser_key(&event, self.mods, &self.proxy);
                    return v.window.request_redraw();
                }
                // The position too: in the Russian layout this key gives a letter.
                let colon = self.mods.shift_key() && event.physical_key == PhysicalKey::Code(KeyCode::Semicolon);
                let up = event.logical_key == Key::Named(NamedKey::Backspace) && !event.repeat;
                if colon || up || event.logical_key.as_ref() == Key::Character(":") {
                    // Around the folder of the open photo, or of the first one.
                    let Some(i) = v.viewer.current() else { return };
                    let place = Place::above(v.viewer.photos[i].path.parent().unwrap_or(Path::new("")));
                    self.browse(place);
                    return;
                }
                // By key position, so that it works in any keyboard layout.
                if event.physical_key == PhysicalKey::Code(KeyCode::KeyQ) {
                    return el.exit();
                }
                match event.logical_key.as_ref() {
                    // Not on repeat: a long press that closes the browser must not quit as well.
                    Key::Named(NamedKey::Escape) if !event.repeat => return el.exit(),
                    // Not on repeat: Enter may still be down after opening a folder.
                    Key::Named(NamedKey::Enter) if !event.repeat => v.viewer.open(),
                    Key::Named(NamedKey::ArrowLeft) => v.viewer.step(-1, 0),
                    Key::Named(NamedKey::ArrowRight) => v.viewer.step(1, 0),
                    Key::Named(NamedKey::ArrowUp) => v.viewer.step(0, -1),
                    Key::Named(NamedKey::ArrowDown) => v.viewer.step(0, 1),
                    Key::Named(NamedKey::Delete) => v.viewer.zoom(true),
                    Key::Named(NamedKey::End) => v.viewer.zoom(false),
                    Key::Character("+" | "=") if v.viewer.opened() => v.viewer.zoom(true),
                    Key::Character("-" | "_") if v.viewer.opened() => v.viewer.zoom(false),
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
    fn replace(&mut self, photos: Vec<Photo>, start: Option<usize>) {
        self.window.set_title(&title(photos.len()));
        self.viewer.replace(photos, start);
        self.close_browser();
    }

    fn close_browser(&mut self) {
        self.browser = None;
    }

    fn size(&self) -> (f64, f64) {
        (self.config.width as f64, self.config.height as f64)
    }

    /// Reads the chosen folder in the background.
    fn open_folder(&mut self, proxy: &EventLoopProxy<Event>) {
        let Some(dir) = self.browser.as_mut().and_then(|(p, _)| p.open()) else { return };
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            let photos = loader::scan(std::slice::from_ref(&dir)).0;
            let _ = proxy.send_event(Event::Folder(dir, photos));
        });
    }

    fn browser_key(&mut self, event: &KeyEvent, mods: ModifiersState, proxy: &EventLoopProxy<Event>) {
        let Some((p, t)) = &mut self.browser else { return };
        self.stale = true;
        match event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.close_browser(),
            Key::Named(NamedKey::ArrowUp) => p.step(0, -1, t.cols()),
            Key::Named(NamedKey::ArrowDown) => p.step(0, 1, t.cols()),
            Key::Named(NamedKey::ArrowLeft) => p.step(-1, 0, t.cols()),
            Key::Named(NamedKey::ArrowRight) => p.step(1, 0, t.cols()),
            Key::Named(NamedKey::Tab) if mods.shift_key() => p.parent(),
            Key::Named(NamedKey::Tab) => p.inside(),
            // A long press erases the text or opens the folders, but does not run up the tree.
            Key::Named(NamedKey::Backspace) if event.repeat && p.filter.is_empty() && p.edit.is_none() => {}
            Key::Named(NamedKey::Backspace) => p.backspace(),
            Key::Named(NamedKey::Delete) => p.erase(),
            // Not on repeat: a long press must not run down the tree.
            Key::Named(NamedKey::Enter) if event.repeat => {}
            Key::Named(NamedKey::Enter) if p.edit.is_some() => p.go_typed(),
            Key::Named(NamedKey::Enter) => self.open_folder(proxy),
            _ if event.repeat && mods.control_key() => {}
            // By key position, so that they work in any keyboard layout.
            _ if mods.control_key() => match event.physical_key {
                PhysicalKey::Code(KeyCode::KeyA) => p.mark(),
                PhysicalKey::Code(KeyCode::KeyC) if p.marked => {
                    p.note = if copy(p.copied().as_os_str().as_bytes()) { "copied" } else { "cannot copy" };
                }
                PhysicalKey::Code(KeyCode::KeyV) => {
                    let proxy = proxy.clone();
                    std::thread::spawn(move || {
                        let text = clipboard().unwrap_or_default();
                        let meaning = browser::pasted(&text);
                        let _ = proxy.send_event(Event::Pasted(text, meaning));
                    });
                }
                _ => {}
            },
            // A long press on the colon that opened the browser.
            Key::Character(":" | "Ж") if event.repeat => {}
            _ => p.insert(event.text.as_deref().unwrap_or_default()),
        }
    }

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
    /// Shows the folders. false: it is not possible.
    fn browse(&mut self, place: Place) -> bool {
        let Some(v) = &mut self.view else { return false };
        if self.font.is_none() {
            match Font::system() {
                Ok(f) => self.font = Some(f),
                Err(e) => {
                    eprintln!("no font for the folder names: {e}");
                    return false;
                }
            }
        }
        let proxy = self.proxy.clone();
        let wake = Arc::new(move || {
            let _ = proxy.send_event(Event::Wake);
        });
        let tiles = Tiles::new(&v.viewer.cache, v.size(), v.window.scale_factor(), wake.clone());
        v.browser = Some((Browser::new(place, wake), tiles));
        v.stale = true;
        v.window.request_redraw();
        true
    }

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
        let (view, size) = (frame.texture.create_view(&Default::default()), v.size());
        let more = if let (Some((p, t)), Some(font)) = (&mut v.browser, &self.font) {
            // The photos wait behind the browser, so all the threads and the disk are for the covers.
            if std::mem::take(&mut v.stale) {
                t.update(size, v.window.scale_factor());
            }
            t.render(&mut v.viewer.gpu, &view, size, font, p)
        } else {
            let more = v.viewer.update(dt);
            v.viewer.render(&view);
            more
        };
        v.window.pre_present_notify();
        v.viewer.gpu.queue.present(frame);
        self.last_frame = more.then_some(now);
        if more {
            v.window.request_redraw();
        }
    }
}
