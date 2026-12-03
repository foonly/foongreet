//! foonlock: a Wayland screen locker with the foongreet CRT look, using
//! ext-session-lock-v1. Run it from hypridle's `lock_cmd`.
//!
//! If foonlock dies while locked, the compositor keeps the session locked
//! (it never falls back to unlocked), so a crash is safe but annoying.

mod auth;
mod keys;
mod logind;
mod ui;

use foongreet::{
    background, config, crt,
    crt::Crt,
    idle::Idle,
    suspend::SuspendWatch,
    font::Font,
    key::Key,
    tube::{Frame, Tube},
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, Mode, PostAction,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        calloop_wayland_source::WaylandSource,
        client::{
            Connection, QueueHandle,
            globals::registry_queue_init,
            protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
    },
    session_lock::{SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface, SessionLockSurfaceConfigure},
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use std::{
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
    time::{Duration, Instant},
};

const FRAME: Duration = Duration::from_millis(33);
/// Seconds of black before the power-on. Locking for a suspend (lid
/// closed) is followed by the suspend right away; the screen then keeps
/// its last frame until resume, and this makes that frame black rather
/// than the start of the animation.
const WARMUP: f32 = 1.0;
/// How long to hold up a suspend for the screens to show black.
const SLEEP_TIMEOUT: Duration = Duration::from_millis(500);
/// About a second of frames for the afterglow of a screen the lock box
/// left.
const FADE_FRAMES: u8 = 30;
/// Buffers per screen; with frame callbacks two are normally enough.
const MAX_BUFFERS: usize = 3;

const USAGE: &str = "\
usage: foonlock [options]

Locks the Wayland session (ext-session-lock-v1). Display settings come
from the foongreet config file; see config.example.toml.

  --config FILE       config file (default /etc/foongreet/config.toml)
  --mock              no PAM: the password is \"password\"
  --unlock-after SECS unlock by itself after SECS seconds (for testing)
  --demo              made-up hostname, kernel, memory and clock
";

struct Args {
    config: PathBuf,
    mock: bool,
    unlock_after: Option<f32>,
    demo: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args { config: config::DEFAULT_PATH.into(), mock: false, unlock_after: None, demo: false };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--config" => a.config = val()?.into(),
            "--mock" => a.mock = true,
            "--unlock-after" => {
                let secs: f32 = val()?.parse().map_err(|_| "--unlock-after: bad number")?;
                if !secs.is_finite() || secs < 0.0 {
                    return Err("--unlock-after: must be a non-negative finite number".into());
                }
                a.unlock_after = Some(secs);
            }
            "--demo" => a.demo = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown option {arg}\n\n{USAGE}")),
        }
    }
    Ok(a)
}

/// One lock surface per output.
struct Screen {
    output: wl_output::WlOutput,
    surface: SessionLockSurface,
    /// Logical size from the last configure; None until the first one.
    size: Option<(u32, u32)>,
    scale: i32,
    crt: Option<Crt>,
    lum: Vec<u8>,
    bg: Option<Vec<u8>>,
    buffers: Vec<Buffer>,
    /// A frame callback is outstanding: the compositor has not shown the
    /// last frame yet (or the screen is off), so don't draw another.
    waiting: bool,
    /// An empty tube that is fully on and already drawn; nothing changes.
    settled: bool,
    /// Shows the lock box; the others show an empty tube.
    prompt: bool,
    /// The last frame committed was black.
    black: bool,
    /// A black frame reached the screen since the last suspend signal.
    black_shown: bool,
    /// Frames left to draw after the prompt moved away, so its afterglow
    /// fades out instead of freezing.
    fading: u8,
}

struct App {
    conn: Connection,
    qh: QueueHandle<App>,
    loop_handle: LoopHandle<'static, App>,
    registry: RegistryState,
    outputs: OutputState,
    compositor: CompositorState,
    shm: Shm,
    seat: SeatState,
    lock_state: SessionLockState,
    pool: SlotPool,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,

    lock: Option<SessionLock>,
    locked: bool,
    screens: Vec<Screen>,
    display: config::Display,
    ui: ui::Ui,
    tube: Tube,
    /// After a suspend the tube powers on again.
    suspend: SuspendWatch,
    /// Blanks the screens before a suspend; None without logind.
    logind: Option<Rc<logind::Logind>>,
    /// When logind announced a suspend we are holding up until the
    /// screens show black.
    sleep_at: Option<Instant>,
    /// Collapse of the last frame, for redraws between ticks.
    collapse: f32,
    /// Keys and PAM messages keep the prompt awake.
    idle: Idle,
    auth: auth::Auth,
    unlock_after: Option<f32>,
    unlock_at: Option<Instant>,
    exit: Option<Result<(), String>>,
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if !args.mock && !auth::SERVICE_FILES.iter().any(|f| std::path::Path::new(f).exists()) {
        return Err(format!("{} is missing, so no password could unlock; not locking (see README)", auth::SERVICE_FILES[0]));
    }
    let user = user_name();
    if !args.mock && user.is_empty() {
        return Err("could not determine current user; not locking".into());
    }
    let (config, warning) = config::load(&args.config);
    if let Some(w) = warning {
        eprintln!("foonlock: {w}");
    }
    let font = Font::load(&config.display.font).or_else(|e| {
        eprintln!("foonlock: {e}");
        Font::load(config::DEFAULT_FONT.as_ref())
    })?;

    crt::init_threads();
    let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn).map_err(|e| format!("wayland: {e}"))?;
    let qh = queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().map_err(|e| e.to_string())?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm: {e}"))?;

    let mut app = App {
        conn: conn.clone(),
        qh: qh.clone(),
        loop_handle: event_loop.handle(),
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh).map_err(|e| format!("wl_compositor: {e}"))?,
        pool: SlotPool::new(1920 * 1080 * 4, &shm).map_err(|e| format!("shm pool: {e}"))?,
        shm,
        seat: SeatState::new(&globals, &qh),
        lock_state: SessionLockState::new(&globals, &qh),
        keyboard: None,
        pointer: None,
        lock: None,
        locked: false,
        screens: Vec::new(),
        display: config.display,
        ui: ui::Ui::new(font, user, "", args.demo),
        tube: Tube::new(WARMUP),
        suspend: SuspendWatch::default(),
        logind: None,
        sleep_at: None,
        collapse: 1.0,
        auth: if args.mock { auth::Auth::mock() } else { auth::Auth::pam() },
        unlock_after: args.unlock_after,
        unlock_at: None,
        idle: Idle::default(),
        exit: None,
    };
    // Output names arrive after the first roundtrip; they pick the prompt.
    queue.roundtrip(&mut app).map_err(|e| format!("wayland: {e}"))?;

    app.lock = Some(app.lock_state.lock(&qh).map_err(|_| "compositor does not support ext-session-lock-v1")?);
    for output in app.outputs.outputs().collect::<Vec<_>>() {
        app.add_screen(output);
    }
    app.pick_prompt();

    WaylandSource::new(conn, queue).insert(event_loop.handle()).map_err(|e| e.to_string())?;
    match logind::Logind::connect() {
        Ok(logind) => {
            let token = event_loop
                .handle()
                .insert_source(Generic::new(logind.source(), Interest::READ, Mode::Level), |_, _, app| {
                    if app.logind_events() {
                        Ok(PostAction::Continue)
                    } else {
                        Ok(PostAction::Remove)
                    }
                })
                .map_err(|e| e.to_string())?;
            app.logind = Some(logind);
            // Drain any signal already read into sd-bus during `connect`/`inhibit`.
            if !app.logind_events() {
                event_loop.handle().remove(token);
            }
        }
        Err(e) => eprintln!("foonlock: logind: {e}; the screen is not blanked before a suspend"),
    }
    event_loop
        .handle()
        .insert_source(Timer::from_duration(FRAME), |_, _, app| {
            app.tick();
            TimeoutAction::ToDuration(FRAME)
        })
        .map_err(|e| e.to_string())?;

    loop {
        event_loop.dispatch(None, &mut app).map_err(|e| e.to_string())?;
        if let Some(result) = app.exit.take() {
            return result;
        }
    }
}

impl App {
    fn add_screen(&mut self, output: wl_output::WlOutput) {
        let Some(lock) = &self.lock else { return };
        let surface = lock.create_lock_surface(self.compositor.create_surface(&self.qh), &output, &self.qh);
        self.screens.push(Screen {
            output,
            surface,
            size: None,
            scale: 1,
            crt: None,
            lum: Vec::new(),
            bg: None,
            buffers: Vec::new(),
            waiting: false,
            settled: false,
            prompt: false,
            black: false,
            black_shown: false,
            fading: 0,
        });
    }

    fn output_name(&self, output: &wl_output::WlOutput) -> String {
        self.outputs.info(output).and_then(|i| i.name).unwrap_or_default()
    }

    /// Until the pointer shows up on a screen, the configured output gets
    /// the lock box, else the first one.
    fn pick_prompt(&mut self) {
        let want = self.display.output.as_deref();
        let i = want.and_then(|w| self.screens.iter().position(|s| self.output_name(&s.output) == w)).unwrap_or(0);
        self.set_prompt(i);
    }

    /// Moves the lock box to screen `i`; the others show an empty tube.
    fn set_prompt(&mut self, i: usize) {
        if i >= self.screens.len() {
            return;
        }
        for (j, s) in self.screens.iter_mut().enumerate() {
            if s.prompt && j != i {
                s.prompt = false;
                s.settled = false;
                s.fading = FADE_FRAMES;
                s.bg = None;
            }
        }
        let name = self.output_name(&self.screens[i].output);
        let s = &mut self.screens[i];
        if !s.prompt {
            s.prompt = true;
            s.settled = false;
            load_background(s, &self.display);
        }
        self.ui.set_line(&name.to_uppercase());
    }

    fn screen_index(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.screens.iter().position(|s| s.surface.wl_surface() == surface)
    }

    /// Sets up the renderer for a screen's current size and scale.
    fn resize(&mut self, i: usize) {
        let s = &mut self.screens[i];
        let Some((w, h)) = s.size else { return };
        if w == 0 || h == 0 {
            s.crt = None;
            s.lum.clear();
            s.buffers.clear();
            s.bg = None;
            return;
        }
        let scale = s.scale.max(1) as usize;
        let (pw, ph) = (w as usize * scale, h as usize * scale);
        let crt = Crt::new(pw, ph, self.display.phosphor);
        s.lum = vec![0; crt.lw * crt.lh];
        s.crt = Some(crt);
        s.buffers.clear();
        s.bg = None;
        s.settled = false;
        if s.prompt {
            load_background(s, &self.display);
        }
    }

    fn tick(&mut self) {
        // Without logind (or if its signal came late), this still powers
        // on again after a resume.
        if self.suspend.resumed() {
            self.tube.restart();
            self.idle.input();
        }
        // Let the suspend go ahead once every screen shows black. Screens
        // that are off never confirm, hence the timeout; logind itself
        // gives up waiting after a few seconds.
        if let Some(at) = self.sleep_at
            && (self.screens.iter().all(|s| s.black_shown) || at.elapsed() >= SLEEP_TIMEOUT)
        {
            self.sleep_at = None;
            if let Some(logind) = &self.logind {
                logind.release();
            }
        }
        self.ui.poll_battery();
        while let Ok(ev) = self.auth.rx.try_recv() {
            self.ui.event(ev);
            self.idle.input();
        }
        if self.locked && (self.ui.done || self.unlock_at.is_some_and(|t| Instant::now() >= t)) {
            self.tube.power_off();
        }
        self.collapse = match self.tube.frame() {
            Frame::Collapse(c) => c,
            Frame::PoweredOn => {
                self.ui.restart_clock();
                self.idle.restart();
                0.0
            }
            Frame::Off => return self.unlock(),
        };
        let busy = !self.tube.is_on() || self.tube.powering_off() || self.ui.typing() || self.ui.busy();
        if let Some(dormant) = self.idle.update(self.ui.time(), busy) {
            self.ui.blink = !dormant;
        }
        for i in 0..self.screens.len() {
            self.draw(i, false);
        }
    }

    /// `force` draws even when nothing changed, for configures.
    fn draw(&mut self, i: usize, force: bool) {
        let collapse = self.collapse;
        let t = self.idle.crt_time(self.ui.time());
        let due = self.idle.due();
        let s = &mut self.screens[i];
        let (Some(crt), Some((w, h))) = (&mut s.crt, s.size) else { return };
        let unchanged = if s.prompt { due.is_none() } else { s.settled && collapse == 0.0 };
        if s.waiting || (unchanged && !force) {
            return;
        }
        crt.still = !s.prompt || self.idle.dormant();
        let (pw, ph) = (w as i32 * s.scale, h as i32 * s.scale);

        let idx = match s.buffers.iter().position(|b| b.canvas(&mut self.pool).is_some()) {
            Some(idx) => idx,
            None if s.buffers.len() < MAX_BUFFERS => {
                match self.pool.create_buffer(pw, ph, pw * 4, wl_shm::Format::Xrgb8888) {
                    Ok((buffer, _)) => s.buffers.push(buffer),
                    Err(e) => return eprintln!("foonlock: buffer: {e}"),
                }
                s.buffers.len() - 1
            }
            None => return,
        };

        if s.prompt && self.tube.is_on() {
            match &s.bg {
                Some(bg) => s.lum.copy_from_slice(bg),
                None => s.lum.fill(0),
            }
            self.ui.draw(&mut s.lum, crt.lw, crt.lh);
        } else {
            s.lum.fill(0);
        }

        let buffer = &s.buffers[idx];
        let Some(canvas) = buffer.canvas(&mut self.pool) else { return };
        // SAFETY: the pool is mmapped (page aligned) and slots are
        // allocated in whole pixels, so the bytes are aligned for u32.
        let (pre, px, _) = unsafe { canvas.align_to_mut::<u32>() };
        debug_assert!(pre.is_empty());
        crt.render(&s.lum, t, collapse, px, pw as usize);

        let surface = s.surface.wl_surface();
        surface.damage_buffer(0, 0, pw, ph);
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        if let Err(e) = buffer.attach_to(surface) {
            return eprintln!("foonlock: attach: {e}");
        }
        surface.commit();
        s.waiting = true;
        if s.prompt
            && let Some(second) = due
        {
            self.idle.drawn(second);
        }
        s.fading = s.fading.saturating_sub(1);
        s.settled = !s.prompt && collapse == 0.0 && s.fading == 0;
        s.black = collapse >= 1.0;
    }

    /// Processes pending logind signals; returns `false` if the bus
    /// disconnected and the event source should be removed.
    fn logind_events(&mut self) -> bool {
        let mut sleeping_now = false;
        loop {
            let Some(logind) = &self.logind else { return false };
            let events = match logind.events() {
                Ok(events) => events,
                Err(e) => {
                    eprintln!("foonlock: logind disconnected: {e}");
                    logind.release();
                    self.logind = None;
                    self.sleep_at = None;
                    return false;
                }
            };
            if events.is_empty() {
                break;
            }
            let mut re_inhibited = false;
            for sleeping in events {
                // Back to black: before a suspend so that is what the screen
                // keeps, and after it for a fresh power-on.
                self.tube.restart();
                self.idle.input();
                if sleeping {
                    self.sleep_at = Some(Instant::now());
                    sleeping_now = true;
                    for s in &mut self.screens {
                        s.black_shown = false;
                    }
                } else if let Some(logind) = &self.logind {
                    self.sleep_at = None;
                    logind.inhibit();
                    // `inhibit()` calls `sd_bus_call_method`, which may read a
                    // subsequent signal into sd-bus's queue; loop to drain it.
                    re_inhibited = true;
                }
            }
            if !re_inhibited {
                break;
            }
        }
        if sleeping_now || self.sleep_at.is_some() {
            self.tick();
        }
        true
    }

    fn key(&mut self, k: Key) {
        self.idle.input();
        // Typing ahead during the power-on is fine; the box shows it once
        // the header is done.
        if self.locked && !self.tube.powering_off() {
            self.ui.key(k, &self.auth);
        }
    }

    fn unlock(&mut self) {
        if let Some(lock) = self.lock.take() {
            lock.unlock();
        }
        // Make sure the compositor has the unlock before exiting.
        let _ = self.conn.roundtrip();
        self.exit = Some(Ok(()));
    }
}

fn load_background(s: &mut Screen, display: &config::Display) {
    let (Some(path), Some(crt)) = (&display.background, &s.crt) else { return };
    match background::load(path, crt.lw, crt.lh, display.background_dim) {
        Ok(bg) => s.bg = Some(bg),
        Err(e) => eprintln!("foonlock: {e}"),
    }
}

fn user_name() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_name.is_null() {
            return std::env::var("USER").unwrap_or_default();
        }
        std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
    }
}

impl SessionLockHandler for App {
    fn locked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        self.locked = true;
        self.unlock_at = self.unlock_after.map(|s| Instant::now() + Duration::from_secs_f32(s));
    }

    fn finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        let msg = if self.locked { "the compositor ended the lock" } else { "could not lock (another locker running?)" };
        self.exit = Some(Err(msg.into()));
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: SessionLockSurface,
        configure: SessionLockSurfaceConfigure,
        _: u32,
    ) {
        let Some(i) = self.screen_index(surface.wl_surface()) else { return };
        if self.screens[i].size != Some(configure.new_size) {
            self.screens[i].size = Some(configure.new_size);
            self.resize(i);
        }
        // Every configure needs a buffer committed in response.
        self.screens[i].waiting = false;
        self.screens[i].settled = false;
        self.draw(i, true);
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, factor: i32) {
        let Some(i) = self.screen_index(surface) else { return };
        let factor = factor.max(1);
        if self.screens[i].scale != factor {
            self.screens[i].scale = factor;
            surface.set_buffer_scale(factor);
            self.resize(i);
            self.screens[i].waiting = false;
            self.draw(i, true);
        }
    }

    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(i) = self.screen_index(surface) {
            let s = &mut self.screens[i];
            s.waiting = false;
            s.black_shown |= s.black;
            self.tube.shown();
        }
    }

    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}

    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        // Screens plugged in while locked get locked too.
        if self.lock.is_some() && !self.screens.iter().any(|s| s.output == output) {
            self.add_screen(output);
            if !self.screens.iter().any(|s| s.prompt) {
                self.pick_prompt();
            }
        }
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        let had_prompt = self.screens.iter().any(|s| s.output == output && s.prompt);
        self.screens.retain(|s| s.output != output);
        if had_prompt {
            self.pick_prompt();
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seat.get_pointer(qh, &seat) {
                Ok(p) => self.pointer = Some(p),
                Err(e) => eprintln!("foonlock: pointer: {e}"),
            }
        }
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            let repeat = Box::new(|app: &mut App, _: &wl_keyboard::WlKeyboard, ev: KeyEvent| {
                if let Some(k) = keys::map(&ev) {
                    app.key(k);
                }
            });
            match self.seat.get_keyboard_with_repeat(qh, &seat, None, self.loop_handle.clone(), repeat) {
                Ok(kb) => self.keyboard = Some(kb),
                Err(e) => eprintln!("foonlock: keyboard: {e}"),
            }
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard
            && let Some(kb) = self.keyboard.take()
        {
            kb.release();
        }
        if capability == Capability::Pointer
            && let Some(p) = self.pointer.take()
        {
            p.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {}

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, ev: KeyEvent) {
        if let Some(k) = keys::map(&ev) {
            self.key(k);
        }
    }

    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}

    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
    }
}

impl PointerHandler for App {
    /// The lock box follows the pointer to whichever screen it is on, and
    /// using the pointer wakes the screen like a key.
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for ev in events {
            if matches!(ev.kind, PointerEventKind::Leave { .. }) {
                continue;
            }
            self.idle.input();
            if let Some(i) = self.screen_index(&ev.surface)
                && !self.screens[i].prompt
            {
                self.set_prompt(i);
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("foonlock: {e}");
            ExitCode::FAILURE
        }
    }
}
