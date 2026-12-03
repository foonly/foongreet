mod auth;
mod power;
mod sessions;
mod state;
mod tty;
mod ui;

use foongreet::{
    background, config, crt, font,
    crt::{Crt, Rotation},
    idle::Idle,
    key::Key,
    output,
    output::Output,
    tube::{Frame, Tube},
};
use std::{
    path::PathBuf,
    process::ExitCode,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

const FRAME: Duration = Duration::from_millis(33);

const USAGE: &str = "\
usage: foongreet [options]

Settings live in the config file; see config.example.toml.

  --config FILE    config file (default /etc/foongreet/config.toml)
  --list-outputs   show connected screens and which one gets the login
  --mock           fake greetd (password: \"password\"); implies --dev
  --dev            Ctrl+C quits (raw mode otherwise swallows it); power
                   keys only show their command (also with --mock/--preview)
  --preview WxH    render in a desktop window (implies --mock unless
                   GREETD_SOCK is set; needs the `preview` feature)
  --snapshot FILE  render offscreen at the --preview size (default
                   1920x1080) for ~3s with --mock, then save a PNG
  --demo           made-up hostname, kernel, memory and clock, and no
                   remembered user (for screenshots)
";

struct Args {
    config: PathBuf,
    list_outputs: bool,
    mock: bool,
    dev: bool,
    preview: Option<(usize, usize)>,
    snapshot: Option<PathBuf>,
    demo: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        config: config::DEFAULT_PATH.into(),
        list_outputs: false,
        mock: false,
        dev: false,
        preview: None,
        snapshot: None,
        demo: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--config" => a.config = val()?.into(),
            "--list-outputs" => a.list_outputs = true,
            "--mock" => a.mock = true,
            "--dev" => a.dev = true,
            "--preview" => {
                let v = val()?;
                let (w, h) = v.split_once('x').ok_or("--preview: expected WxH")?;
                let (w, h) = (
                    w.parse().map_err(|_| "--preview: bad width")?,
                    h.parse().map_err(|_| "--preview: bad height")?,
                );
                if w == 0 || h == 0 {
                    return Err("--preview: size must not be zero".into());
                }
                a.preview = Some((w, h));
                a.mock |= std::env::var_os("GREETD_SOCK").is_none();
            }
            "--snapshot" => {
                a.snapshot = Some(val()?.into());
                a.mock = true;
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

fn open_output(args: &Args, display: &config::Display) -> Result<Box<dyn Output>, String> {
    if args.snapshot.is_some() {
        let (w, h) = args.preview.unwrap_or((1920, 1080));
        return Ok(Box::new(output::snapshot::Snapshot::new(w, h)));
    }
    if let Some((w, h)) = args.preview {
        #[cfg(feature = "preview")]
        return output::preview::Preview::open(w, h)
            .map(|p| Box::new(p) as Box<dyn Output>)
            .map_err(|e| e.to_string());
        #[cfg(not(feature = "preview"))]
        {
            let _ = (w, h);
            return Err("built without the `preview` feature".into());
        }
    }
    if !display.fbdev {
        // Other screens: an empty tube, just the glass glow and vignette.
        let mut blank = |w, h, buf: &mut [u32], stride| {
            let mut crt = Crt::new(w, h, display.phosphor);
            let lum = vec![0; crt.lw * crt.lh];
            crt.render(&lum, 0.0, 0.0, buf, stride);
        };
        match output::kms::Kms::open(display.output.as_deref(), &mut blank) {
            Ok(k) => return Ok(Box::new(k)),
            Err(e) => eprintln!("foongreet: KMS unavailable ({e}), falling back to fbdev"),
        }
    }
    output::fbdev::Fbdev::open().map(|f| Box::new(f) as Box<dyn Output>).map_err(|e| format!("fbdev: {e}"))
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    tty::install_signal_handlers();
    crt::init_threads();

    // Problems that should not stop the greeter: logged, and the first one
    // is shown on screen.
    let mut warnings: Vec<(String, String)> = Vec::new();
    let (config, warning) = config::load(&args.config);
    warnings.extend(warning.map(|w| (w, "CONFIG ERROR, USING DEFAULTS".into())));

    if args.list_outputs {
        if let Some((detail, _)) = warnings.first() {
            eprintln!("foongreet: {detail}");
        }
        for line in output::kms::Kms::list(config.display.output.as_deref()).map_err(|e| e.to_string())? {
            println!("{line}");
        }
        return Ok(());
    }

    let auth = if args.mock { auth::Auth::mock() } else { auth::Auth::connect()? };
    let font = match font::Font::load(&config.display.font) {
        Ok(font) => font,
        Err(e) => {
            warnings.push((e, "FONT NOT LOADED, USING DEFAULT".into()));
            font::Font::load(config::DEFAULT_FONT.as_ref())?
        }
    };
    let sessions = sessions::discover(&config.sessions);
    let state = state::State::load(config.login.cache_dir.clone());
    let power = power::Power::new(
        sessions::split_words(&config.power.poweroff),
        sessions::split_words(&config.power.reboot),
        args.dev || args.mock || args.preview.is_some(),
    );

    // Declared before `out` so the display is released before the VT goes
    // back to text mode.
    let mut tty = match (&args.preview, &args.snapshot) {
        (None, None) => Some(tty::Tty::open(true).map_err(|e| format!("tty: {e}"))?),
        _ => None,
    };
    let mut out = open_output(&args, &config.display)?;
    warnings.extend(out.warning().map(|w| (w.clone(), w)));

    // The screen and rotation picked with F3/F4 last time these screens
    // were connected.
    let screens = out.screens();
    let ids: Vec<String> = screens.iter().map(|s| s.id.clone()).collect();
    if let Some(i) = state.screen(&ids).and_then(|id| ids.iter().position(|x| x == id)) {
        out.select(i);
    }
    let mut rotation = ids.get(out.current()).map_or(Rotation::R0, |id| state.rotation(id));

    let (w, h) = out.size();
    let mut crt = Crt::rotated(w, h, config.display.phosphor, rotation);
    let bg = load_background(&config.display, &crt).map_err(|e| warnings.push((e, "BACKGROUND NOT LOADED".into()))).ok().flatten();
    let mut ui = ui::Ui::new(font, bg, crt.lw, crt.lh, sessions, config.login.default_user.clone(), state, power, args.demo);
    ui.can_switch = screens.iter().filter(|s| s.usable).count() > 1;
    for (detail, _) in &warnings {
        eprintln!("foongreet: {detail}");
    }
    if let Some((_, short)) = warnings.first() {
        ui.warn(short);
    }
    let mut lum = vec![0u8; crt.lw * crt.lh];

    // Startup: black until frames reach the display plus the warm-up delay,
    // then the power-on animation, then the UI clock starts.
    let mut tube = Tube::new(if tty.is_some() { config.display.startup_delay } else { 0.0 });
    // Keys and greetd messages keep the screen awake.
    let mut idle = Idle::default();

    // On another VT: nothing is drawn (fbdev would draw over its console).
    let mut away = false;

    let mut next = Instant::now();
    loop {
        if let Some(t) = &tty {
            match t.switch() {
                Some(tty::Switch::Away) => {
                    out.release();
                    t.allow_away();
                    away = true;
                }
                Some(tty::Switch::Back) => {
                    t.allow_back();
                    out.acquire();
                    away = false;
                    idle.input();
                    next = Instant::now();
                }
                None => {}
            }
        }
        // Away, only VT signals matter; they interrupt the wait.
        let wait = if away { FRAME } else { next.saturating_duration_since(Instant::now()) };
        let keys = match &mut tty {
            Some(t) => t.keys(wait),
            None => out.keys(wait),
        };
        if !tube.powering_off() {
            for k in keys {
                idle.input();
                let moved = match k {
                    Key::F3 => {
                        let cur = out.current();
                        (1..ids.len()).any(|step| out.select((cur + step) % ids.len()))
                    }
                    Key::F4 => true,
                    _ => {
                        ui.key(k, &auth);
                        continue;
                    }
                };
                if !moved {
                    continue;
                }
                let id = ids.get(out.current());
                let state = ui.state_mut();
                match (k, id) {
                    (Key::F3, Some(id)) => {
                        state.set_screen(&ids, id);
                        rotation = state.rotation(id);
                    }
                    (_, Some(id)) => {
                        rotation = rotation.next();
                        state.set_rotation(id, rotation);
                    }
                    _ => rotation = rotation.next(),
                }
                if id.is_some()
                    && let Err(e) = state.save()
                {
                    eprintln!("foongreet: saving state: {e}");
                }
                let (w, h) = out.size();
                crt = Crt::rotated(w, h, config.display.phosphor, rotation);
                lum = vec![0; crt.lw * crt.lh];
                ui.resize(crt.lw, crt.lh, load_background(&config.display, &crt).ok().flatten());
            }
            ui.tick();
            while let Ok(resp) = auth.rx.try_recv() {
                ui.response(resp, &auth);
                idle.input();
            }
        }

        if let Some(path) = &args.snapshot
            && tube.is_on()
            && ui.time() > 3.0
        {
            let (w, h) = out.size();
            let mut px = vec![0u32; w * h];
            crt.render(&lum, ui.time(), 0.0, &mut px, w);
            return output::snapshot::save(path, &px, w, h);
        }

        let quit = tty::QUIT.load(Ordering::SeqCst) || !out.is_open() || (ui.interrupted && (args.dev || args.mock));
        if quit && !tube.powering_off() && !ui.done {
            break;
        }
        if ui.done {
            // Away, there is no one to show the power-off to.
            if away {
                break;
            }
            tube.power_off();
        }

        if !away && Instant::now() >= next {
            let collapse = match tube.frame() {
                Frame::Collapse(c) => c,
                Frame::PoweredOn => {
                    ui.restart_clock();
                    idle.restart();
                    0.0
                }
                Frame::Off => break,
            };
            let busy = !tube.is_on() || tube.powering_off() || ui.typing() || ui.busy();
            if let Some(dormant) = idle.update(ui.time(), busy) {
                ui.blink = !dormant;
                crt.still = dormant;
            }
            // Dormant, a frame is only due when the clock ticks.
            if let Some(second) = idle.due() {
                let t = idle.crt_time(ui.time());
                if tube.is_on() {
                    ui.draw(&mut lum);
                }
                out.present(&mut |buf, stride| crt.render(&lum, t, collapse, buf, stride)).map_err(|e| e.to_string())?;
                idle.drawn(second);
                if out.shown() {
                    tube.shown();
                }
            }
            next += FRAME;
            if next < Instant::now() {
                next = Instant::now() + FRAME;
            }
        }
    }
    Ok(())
}

/// The background image at the CRT's low-res size, if one is configured.
fn load_background(display: &config::Display, crt: &Crt) -> Result<Option<Vec<u8>>, String> {
    display.background.as_ref().map(|path| background::load(path, crt.lw, crt.lh, display.background_dim)).transpose()
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("foongreet: {e}");
            ExitCode::FAILURE
        }
    }
}
