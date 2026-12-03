//! foonpaper: turns an image into a desktop wallpaper in the foongreet
//! style: low resolution, one phosphor color, scanlines and glow, but on a
//! flat screen rather than a curved tube.

use foongreet::{background, crt, crt::Crt, output::snapshot};
use std::{path::PathBuf, process::ExitCode};

const USAGE: &str = "\
usage: foonpaper [options] IN.png OUT.png

  --size WxH         output size in pixels (default 1920x1080); give
                     portrait screens as e.g. 1440x2560
  --phosphor COLOR   amber or green (default amber)
  --gradient LIST    colors from dark to bright instead of a phosphor,
                     e.g. \"#0d0820,#ff3d9a,#ffb86c\"
  --dim N            image brightness, 0.0 to 1.0 (default 0.5)
";

struct Args {
    input: PathBuf,
    out: PathBuf,
    size: (usize, usize),
    phosphor: crt::Phosphor,
    gradient: Option<Vec<[f32; 3]>>,
    dim: f32,
}

/// "#rrggbb,#rrggbb,..." as RGB stops.
fn parse_gradient(list: &str) -> Result<Vec<[f32; 3]>, String> {
    let stops = list
        .split(',')
        .map(|c| {
            let hex = c.trim().trim_start_matches('#');
            let valid = hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit());
            let v = valid
                .then(|| u32::from_str_radix(hex, 16).ok())
                .flatten()
                .ok_or_else(|| format!("--gradient: bad color {c}"))?;
            Ok([(v >> 16) as f32 / 255.0, (v >> 8 & 0xff) as f32 / 255.0, (v & 0xff) as f32 / 255.0])
        })
        .collect::<Result<Vec<_>, String>>()?;
    if stops.len() < 2 {
        return Err("--gradient: needs at least two colors".into());
    }
    Ok(stops)
}

fn parse_args() -> Result<Args, String> {
    let mut files = Vec::new();
    let mut size = (1920, 1080);
    let mut phosphor = crt::Phosphor::Amber;
    let mut gradient = None;
    let mut dim = 0.5;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--size" => {
                let v = val()?;
                let (w, h) = v.split_once('x').ok_or("--size: expected WxH")?;
                size = (w.parse().map_err(|_| "--size: bad width")?, h.parse().map_err(|_| "--size: bad height")?);
                if size.0 == 0 || size.1 == 0 {
                    return Err("--size: must not be zero".into());
                }
            }
            "--phosphor" => {
                phosphor = match val()?.as_str() {
                    "amber" => crt::Phosphor::Amber,
                    "green" => crt::Phosphor::Green,
                    p => return Err(format!("--phosphor: unknown color {p}")),
                }
            }
            "--gradient" => gradient = Some(parse_gradient(&val()?)?),
            "--dim" => {
                let d: f32 = val()?.parse().map_err(|_| "--dim: expected a number")?;
                if !d.is_finite() {
                    return Err("--dim: expected a finite number".into());
                }
                dim = d.clamp(0.0, 1.0);
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n\n{USAGE}")),
            _ => files.push(PathBuf::from(arg)),
        }
    }
    let [input, out]: [PathBuf; 2] = files.try_into().map_err(|_| format!("expected IN.png and OUT.png\n\n{USAGE}"))?;
    Ok(Args { input, out, size, phosphor, gradient, dim })
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    crt::init_threads();
    let (w, h) = args.size;
    let mut crt = Crt::flat(w, h, args.phosphor);
    // A single frame: no flicker or rolling bar, and the noise stays put.
    crt.still = true;
    if let Some(stops) = &args.gradient {
        crt.set_palette(crt::gradient(stops));
    }
    let lum = background::load(&args.input, crt.lw, crt.lh, args.dim)?;
    let mut px = vec![0u32; w * h];
    crt.render(&lum, 0.0, 0.0, &mut px, w);
    snapshot::save(&args.out, &px, w, h)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("foonpaper: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradient_rejects_signed_and_short_colors() {
        assert!(parse_gradient("#+000ff,#ffffff").is_err());
        assert!(parse_gradient("#-000ff,#ffffff").is_err());
        assert!(parse_gradient("#fff,#ffffff").is_err());
        assert!(parse_gradient("#0d0820").is_err());
        assert_eq!(parse_gradient("#000000,#ffffff").unwrap().len(), 2);
    }
}
