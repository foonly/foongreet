//! Login screen: state, key handling, the greetd conversation, and drawing
//! into the low-res luminance buffer.

use crate::{
    auth::Auth,
    power::{Action, Power},
    sessions,
    sessions::Session,
    state::State,
    tty,
};
use foongreet::{
    battery::Gauge,
    canvas,
    canvas::{BRIGHT, Canvas, DIM, NORMAL},
    font::Font,
    key::Key,
};
use greetd_ipc::{AuthMessageType, ErrorType, Request, Response};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq)]
enum Field {
    User,
    Secret,
    Session,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Editing the form.
    Idle,
    /// Waiting on greetd.
    Auth,
    /// greetd asked a question we could not answer from the form (2FA etc).
    Prompt,
    Starting,
    Cancelling,
}

enum Status {
    Ready,
    Info(String),
    Error(String),
}

const BOX_COLS: usize = 52;
const BOX_ROWS: usize = 9;
const LABEL_COLS: usize = 12;
const MAX_FIELD_CHARS: usize = 256;
/// Preallocated capacity so typing up to `MAX_FIELD_CHARS` UTF-8 chars never
/// reallocates and leaves an unwiped heap copy behind.
const SECRET_CAPACITY: usize = MAX_FIELD_CHARS * 4;

pub struct Ui {
    font: Font,
    bg: Option<Vec<u8>>,
    w: usize,
    h: usize,
    start: Instant,
    header: Vec<String>,
    demo: bool,

    user: String,
    secret: String,
    focus: Field,
    sessions: Vec<Session>,
    session: usize,
    state: State,

    phase: Phase,
    /// Number of greetd requests sent whose responses have not arrived yet.
    in_flight: usize,
    pending_secret: Option<String>,
    prompt: Option<(String, bool)>,
    status: Status,
    status_at: f32,

    power: Power,
    /// Waiting for Y/N before running a power action.
    confirm: Option<Action>,
    /// Power command running; the system should be going down.
    halting: Option<Action>,
    battery: Gauge,

    /// Whether F3 can move the login to another screen (shown in the footer).
    pub can_switch: bool,
    /// Whether the cursor blinks; off, it is hidden and the box static.
    pub blink: bool,
    /// Session started; the greeter should exit.
    pub done: bool,
    /// Ctrl-C pressed (only honored in mock mode by the caller).
    pub interrupted: bool,
}

impl Ui {
    /// `user` overrides the remembered user when non-empty.
    /// `demo` replaces machine details and the remembered user with made-up
    /// values, for screenshots.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        font: Font,
        bg: Option<Vec<u8>>,
        w: usize,
        h: usize,
        sessions: Vec<Session>,
        user: String,
        state: State,
        power: Power,
        demo: bool,
    ) -> Ui {
        let user = if user.is_empty() && !demo { state.user.clone() } else { user };
        let focus = if user.is_empty() { Field::User } else { Field::Secret };
        let session = sessions.iter().position(|s| s.name == state.session).unwrap_or(0);
        Ui {
            font,
            bg,
            w,
            h,
            start: Instant::now(),
            header: canvas::header_lines(demo, &tty::name()),
            demo,
            user,
            secret: String::with_capacity(SECRET_CAPACITY),
            focus,
            sessions,
            session,
            state,
            phase: Phase::Idle,
            in_flight: 0,
            pending_secret: None,
            prompt: None,
            status: Status::Ready,
            status_at: 0.0,
            power,
            confirm: None,
            halting: None,
            battery: Gauge::default(),
            can_switch: false,
            blink: true,
            done: false,
            interrupted: false,
        }
    }

    /// For another screen or rotation: the new low-res size and the
    /// background scaled to it.
    pub fn resize(&mut self, w: usize, h: usize, bg: Option<Vec<u8>>) {
        (self.w, self.h, self.bg) = (w, h, bg);
    }

    pub fn state_mut(&mut self) -> &mut State {
        &mut self.state
    }

    /// Shows a startup problem (bad config, missing image) in the status line.
    pub fn warn(&mut self, msg: &str) {
        self.set_status(Status::Error(msg.into()));
    }

    /// Restarts animations (the boot header typing out) from the beginning.
    pub fn restart_clock(&mut self) {
        self.start = Instant::now();
        self.status_at = 0.0;
    }

    pub fn time(&self) -> f32 {
        self.start.elapsed().as_secs_f32()
    }

    /// Whether the boot header is still typing out.
    pub fn typing(&self) -> bool {
        canvas::typing(&self.header, self.time())
    }

    /// Whether something on screen is animating: the dots while greetd or
    /// a power command works, or a fresh error flashing.
    pub fn busy(&self) -> bool {
        let flashing = matches!(self.status, Status::Error(_)) && self.time() - self.status_at < 1.5;
        !matches!(self.phase, Phase::Idle | Phase::Prompt) || self.halting.is_some() || flashing
    }

    fn set_status(&mut self, s: Status) {
        self.status = s;
        self.status_at = self.time();
    }

    /// Per-frame housekeeping: checks on a running power command and
    /// rereads the battery now and then.
    pub fn tick(&mut self) {
        self.battery.poll(self.demo);
        if let Some(Err(e)) = self.power.poll() {
            self.halting = None;
            self.set_status(Status::Error(e.to_uppercase()));
        }
    }

    fn send(&mut self, auth: &Auth, req: Request) {
        self.in_flight += 1;
        auth.send(req);
    }

    fn take_secret(&mut self) -> String {
        std::mem::replace(&mut self.secret, String::with_capacity(SECRET_CAPACITY))
    }

    fn wipe_pending_secret(&mut self) {
        if let Some(s) = &mut self.pending_secret {
            foongreet::wipe(s);
        }
        self.pending_secret = None;
    }

    pub fn key(&mut self, k: Key, auth: &Auth) {
        if k == Key::Interrupt {
            self.interrupted = true;
            return;
        }
        if self.halting.is_some() {
            return;
        }
        if let Some(action) = self.confirm.take() {
            if matches!(k, Key::Char('y' | 'Y')) {
                self.power_action(action);
            } else {
                self.set_status(Status::Info("CANCELLED".into()));
            }
            return;
        }
        if matches!(k, Key::F1 | Key::F2) && matches!(self.phase, Phase::Idle | Phase::Prompt) {
            self.confirm = Some(if k == Key::F1 { Action::PowerOff } else { Action::Reboot });
            return;
        }
        match self.phase {
            Phase::Auth if k == Key::Esc => return self.cancel(auth, Status::Info("CANCELLED".into())),
            Phase::Auth | Phase::Starting | Phase::Cancelling => return,
            Phase::Prompt => {
                return match k {
                    Key::Enter => {
                        let answer = self.take_secret();
                        self.send(auth, Request::PostAuthMessageResponse { response: Some(answer) });
                        self.phase = Phase::Auth;
                    }
                    Key::Esc => self.cancel(auth, Status::Info("CANCELLED".into())),
                    _ => self.edit(k),
                };
            }
            Phase::Idle => {}
        }

        match k {
            Key::Tab | Key::Down => {
                self.focus = match self.focus {
                    Field::User => Field::Secret,
                    Field::Secret => Field::Session,
                    Field::Session => Field::User,
                }
            }
            Key::BackTab | Key::Up => {
                self.focus = match self.focus {
                    Field::User => Field::Session,
                    Field::Secret => Field::User,
                    Field::Session => Field::Secret,
                }
            }
            Key::Left if self.focus == Field::Session => {
                self.session = (self.session + self.sessions.len() - 1) % self.sessions.len()
            }
            Key::Right if self.focus == Field::Session => self.session = (self.session + 1) % self.sessions.len(),
            Key::Enter if self.focus == Field::User && !self.user.is_empty() => self.focus = Field::Secret,
            Key::Enter => self.submit(auth),
            Key::Esc => foongreet::wipe(&mut self.secret),
            _ => self.edit(k),
        }
    }

    fn power_action(&mut self, action: Action) {
        if self.power.dry_run {
            let cmd = self.power.command(action).join(" ").to_uppercase();
            return self.set_status(Status::Info(format!("DRY RUN: {cmd}")));
        }
        match self.power.run(action) {
            Ok(()) => self.halting = Some(action),
            Err(e) => self.set_status(Status::Error(e.to_uppercase())),
        }
    }

    fn edit(&mut self, k: Key) {
        let is_secret = match self.focus {
            Field::User if self.phase == Phase::Idle => false,
            Field::Secret => true,
            _ => return,
        };
        let field = if is_secret { &mut self.secret } else { &mut self.user };
        match k {
            Key::Char(c) if field.chars().count() < MAX_FIELD_CHARS => field.push(c),
            Key::Backspace => {
                field.pop();
            }
            Key::ClearLine => {
                if is_secret {
                    foongreet::wipe(field);
                } else {
                    field.clear();
                }
            }
            _ => {}
        }
    }

    fn submit(&mut self, auth: &Auth) {
        if self.user.is_empty() {
            self.focus = Field::User;
            return self.set_status(Status::Error("USER REQUIRED".into()));
        }
        self.wipe_pending_secret();
        self.pending_secret = Some(self.take_secret());
        self.phase = Phase::Auth;
        self.set_status(Status::Info("AUTHENTICATING".into()));
        self.send(auth, Request::CreateSession { username: self.user.clone() });
    }

    fn cancel(&mut self, auth: &Auth, status: Status) {
        self.wipe_pending_secret();
        self.prompt = None;
        foongreet::wipe(&mut self.secret);
        self.focus = Field::Secret;
        self.phase = Phase::Cancelling;
        self.set_status(status);
        self.send(auth, Request::CancelSession);
    }

    pub fn response(&mut self, resp: Response, auth: &Auth) {
        self.in_flight = self.in_flight.saturating_sub(1);
        if self.phase == Phase::Cancelling {
            if self.in_flight == 0 {
                self.phase = Phase::Idle;
            }
            return;
        }
        match resp {
            Response::AuthMessage { auth_message_type: kind, auth_message: msg } => match kind {
                AuthMessageType::Secret if self.pending_secret.is_some() => {
                    let response = self.pending_secret.take();
                    self.send(auth, Request::PostAuthMessageResponse { response });
                }
                AuthMessageType::Secret | AuthMessageType::Visible => {
                    let label = msg.trim().trim_end_matches(':').to_uppercase();
                    self.prompt = Some((label, matches!(kind, AuthMessageType::Secret)));
                    foongreet::wipe(&mut self.secret);
                    self.focus = Field::Secret;
                    self.phase = Phase::Prompt;
                    self.set_status(Status::Info("ADDITIONAL INPUT REQUIRED".into()));
                }
                AuthMessageType::Info => {
                    self.set_status(Status::Info(msg.trim().to_uppercase()));
                    self.send(auth, Request::PostAuthMessageResponse { response: None });
                }
                AuthMessageType::Error => {
                    self.set_status(Status::Error(msg.trim().to_uppercase()));
                    self.send(auth, Request::PostAuthMessageResponse { response: None });
                }
            },
            Response::Success if self.phase == Phase::Starting => self.done = true,
            Response::Success if self.phase == Phase::Auth => {
                self.wipe_pending_secret();
                let s = &self.sessions[self.session];
                let cmd = if s.cmd.is_empty() { vec![sessions::login_shell(&self.user)] } else { s.cmd.clone() };
                let name = s.name.to_uppercase();
                self.state.user = self.user.clone();
                self.state.session = s.name.clone();
                if let Err(e) = self.state.save() {
                    eprintln!("foongreet: saving state: {e}");
                }
                self.send(auth, Request::StartSession { cmd, env: s.env.clone() });
                self.prompt = None;
                self.phase = Phase::Starting;
                self.set_status(Status::Info(format!("LOADING {name}")));
            }
            Response::Success => {}
            Response::Error { error_type, description } => {
                let msg = match error_type {
                    ErrorType::AuthError => "ACCESS DENIED".to_string(),
                    ErrorType::Error => description.to_uppercase(),
                };
                self.cancel(auth, Status::Error(msg));
            }
        }
    }

    pub fn draw(&self, buf: &mut [u8]) {
        let t = self.time();
        match &self.bg {
            Some(bg) => buf.copy_from_slice(bg),
            None => buf.fill(0),
        }
        let mut c = Canvas { buf, w: self.w, h: self.h, font: &self.font };
        let (cw, ch) = (self.font.width, self.font.height);
        let cols = self.w / cw;
        let rows = self.h / ch;

        let typed = c.header(&self.header, t, self.demo);
        self.battery.draw(&mut c);
        // Login box, appears once the header has finished typing.
        if !typed {
            return;
        }
        let bc = (cols.saturating_sub(BOX_COLS)) / 2;
        let br = (rows.saturating_sub(BOX_ROWS)) / 2 + 1;
        let (x0, y0) = (bc * cw, br * ch);
        c.fill(x0.saturating_sub(cw), y0.saturating_sub(ch / 2), (BOX_COLS + 2) * cw, BOX_ROWS * ch + ch, 0);
        c.frame(bc, br, BOX_COLS, BOX_ROWS, " SYSTEM LOGIN ", NORMAL);

        let blink = self.blink && ((t * 2.0) as u32).is_multiple_of(2);
        let input = matches!(self.phase, Phase::Idle | Phase::Prompt);
        let value_col = bc + 4 + LABEL_COLS;
        let value_cols = BOX_COLS - 6 - LABEL_COLS;

        let (secret_label, mask) = match &self.prompt {
            Some((label, secret)) => (label.as_str(), *secret),
            None => ("PASSWORD", true),
        };
        let secret_shown = if mask { "*".repeat(self.secret.chars().count()) } else { self.secret.clone() };
        let session_name = self.sessions[self.session].name.to_uppercase();
        let session_shown = if self.focus == Field::Session && input {
            format!("< {session_name} >")
        } else {
            format!("  {session_name}")
        };

        let fields = [
            (Field::User, "USER", self.user.clone()),
            (Field::Secret, secret_label, secret_shown),
            (Field::Session, "SESSION", session_shown),
        ];
        for (i, (field, label, value)) in fields.iter().enumerate() {
            let row = br + 2 + i;
            let focused = self.focus == *field && input;
            let level = if focused { BRIGHT } else { DIM };
            if focused {
                c.text((bc + 2) * cw, row * ch, ">", BRIGHT);
            }
            let label: String = label.chars().take(LABEL_COLS - 1).collect();
            c.text((bc + 4) * cw, row * ch, &format!("{label:.<width$}", width = LABEL_COLS - 1), level);

            // Keep the end of long values visible.
            let skip = value.chars().count().saturating_sub(value_cols - 1);
            let shown: String = value.chars().skip(skip).collect();
            c.text(value_col * cw, row * ch, &shown, if focused { BRIGHT } else { NORMAL });
            if focused && *field != Field::Session && blink {
                c.fill((value_col + shown.chars().count()) * cw, row * ch, cw, ch, BRIGHT);
            }
        }

        let since = t - self.status_at;
        let (status, level) = match &self.status {
            _ if self.halting.is_some() => {
                let dots = ".".repeat((t * 3.0) as usize % 4);
                let msg = if self.halting == Some(Action::PowerOff) { "SYSTEM HALTING" } else { "SYSTEM RESTARTING" };
                (format!("{msg}{dots}"), BRIGHT)
            }
            _ if self.confirm.is_some() => {
                let what = if self.confirm == Some(Action::PowerOff) { "POWER OFF" } else { "REBOOT" };
                (format!("{what} SYSTEM? [Y/N]"), BRIGHT)
            }
            _ if matches!(self.phase, Phase::Auth | Phase::Starting) => {
                let dots = ".".repeat((t * 3.0) as usize % 4);
                let msg = match &self.status {
                    Status::Info(m) => m.clone(),
                    _ => "WORKING".into(),
                };
                (format!("{msg}{dots}"), NORMAL)
            }
            Status::Ready => ("READY.".into(), DIM),
            Status::Info(m) => (m.clone(), NORMAL),
            // Flash a few times, then stay lit.
            Status::Error(_) if since < 1.5 && (since * 4.0) as u32 % 2 == 1 => (String::new(), 0),
            Status::Error(m) => (format!("*** {m} ***"), BRIGHT),
        };
        let status: String = status.chars().take(BOX_COLS - 6).collect();
        c.text((bc + 4) * cw, (br + 6) * ch, &status, level);

        let screen = if self.can_switch { "[F3] SCREEN   " } else { "" };
        let power = format!("[F1] POWER OFF   [F2] REBOOT   {screen}[F4] ROTATE");
        let footer = ["[TAB] FIELD   [</>] SESSION   [ENTER] LOGIN   [ESC] CLEAR", power.as_str()];
        for (i, line) in footer.iter().enumerate() {
            c.text(cols.saturating_sub(line.len()) / 2 * cw, rows.saturating_sub(3).saturating_add(i) * ch, line, DIM);
        }
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        foongreet::wipe(&mut self.secret);
        self.wipe_pending_secret();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_font(width: u32, height: u32) -> Font {
        let charsize = width.div_ceil(8) * height;
        let mut data = vec![0x72, 0xb5, 0x4a, 0x86, 0, 0, 0, 0];
        for v in [32u32, 0, 1, charsize, height, width] {
            data.extend_from_slice(&v.to_le_bytes());
        }
        data.resize(32 + charsize as usize, 0);
        Font::from_bytes(&data).unwrap()
    }

    fn test_ui(font_w: u32, font_h: u32, w: usize, h: usize) -> Ui {
        let dir = std::env::temp_dir().join(format!("foongreet-ui-test-{}", std::process::id()));
        let sessions = vec![Session { name: "Shell".into(), cmd: Vec::new(), env: Vec::new() }];
        Ui::new(
            test_font(font_w, font_h),
            None,
            w,
            h,
            sessions,
            "alice".into(),
            State::load(dir),
            Power::new(Vec::new(), Vec::new(), true),
            true,
        )
    }

    #[test]
    fn cancel_during_auth_drains_both_responses() {
        let mut ui = test_ui(8, 16, 640, 480);
        let (auth, req_rx, _resp_tx) = Auth::test_pair();

        // Type password and submit -> CreateSession in flight (in_flight == 1).
        ui.key(Key::Char('p'), &auth);
        ui.key(Key::Enter, &auth);
        assert!(matches!(req_rx.try_recv().unwrap(), Request::CreateSession { .. }));
        assert_eq!(ui.in_flight, 1);

        // Press Esc while CreateSession is still in flight -> CancelSession queued (in_flight == 2).
        ui.key(Key::Esc, &auth);
        assert!(matches!(req_rx.try_recv().unwrap(), Request::CancelSession));
        assert_eq!(ui.phase, Phase::Cancelling);
        assert_eq!(ui.in_flight, 2);

        // First reply (from CreateSession) must not leave Cancelling.
        ui.response(
            Response::AuthMessage { auth_message_type: AuthMessageType::Secret, auth_message: "Password:".into() },
            &auth,
        );
        assert_eq!(ui.phase, Phase::Cancelling);
        assert_eq!(ui.in_flight, 1);
        assert!(req_rx.try_recv().is_err());

        // Second reply (from CancelSession) must return to Idle without StartSession.
        ui.response(Response::Success, &auth);
        assert_eq!(ui.phase, Phase::Idle);
        assert_eq!(ui.in_flight, 0);
        assert!(req_rx.try_recv().is_err());
        assert!(!ui.done);
    }

    #[test]
    fn draw_on_narrow_screen_with_wide_font_does_not_panic() {
        for (fw, fh, w, h) in [(16, 32, 480, 800), (16, 32, 32, 32)] {
            let mut ui = test_ui(fw, fh, w, h);
            ui.start = Instant::now() - Duration::from_secs(10);
            let mut buf = vec![0u8; w * h];
            ui.draw(&mut buf);
        }
    }
}
