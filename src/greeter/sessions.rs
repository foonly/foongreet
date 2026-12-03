//! Session discovery from wayland-sessions desktop entries.

use foongreet::config;
use std::{
    ffi::{CStr, CString},
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
};

pub struct Session {
    pub name: String,
    /// Empty means "the user's login shell", resolved at start time.
    pub cmd: Vec<String>,
    pub env: Vec<String>,
}

/// Custom sessions from the config first, then the discovered ones, then
/// the user's shell.
pub fn discover(custom: &[config::Session]) -> Vec<Session> {
    let mut out: Vec<Session> = custom
        .iter()
        .filter_map(|s| {
            let cmd = split_words(&s.command);
            if cmd.is_empty() {
                eprintln!("foongreet: ignoring session {:?} with empty command", s.name);
                return None;
            }
            Some(Session { name: s.name.clone(), cmd, env: s.env.clone() })
        })
        .collect();

    let mut found = Vec::new();
    if let Ok(dir) = fs::read_dir("/usr/share/wayland-sessions") {
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "desktop")
                && let Some(s) = parse_desktop(&path)
            {
                found.push(s);
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(found);

    out.push(Session { name: "Shell".into(), cmd: Vec::new(), env: Vec::new() });
    out
}

fn parse_desktop(path: &Path) -> Option<Session> {
    let text = fs::read_to_string(path).ok()?;
    let (mut name, mut exec, mut try_exec) = (None, None, None);
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "Name" => name = Some(v.trim().to_string()),
            "Exec" => exec = Some(v.trim().to_string()),
            "TryExec" => try_exec = Some(v.trim().to_string()),
            "Hidden" | "NoDisplay" if v.trim() == "true" => return None,
            _ => {}
        }
    }
    if let Some(te) = try_exec
        && !executable_exists(&te)
    {
        return None;
    }
    let cmd: Vec<String> = split_words(&exec?).into_iter().filter(|w| !w.starts_with('%')).collect();
    if cmd.is_empty() {
        return None;
    }
    Some(Session { name: name?, cmd, env: vec!["XDG_SESSION_TYPE=wayland".into()] })
}

fn executable_exists(name: &str) -> bool {
    let is_exec = |p: &Path| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let path = Path::new(name);
    if path.is_absolute() {
        return is_exec(path);
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| is_exec(&dir.join(path))))
}

/// Minimal shell-style word splitting with single/double quotes.
pub fn split_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    let mut has_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, ' ' | '\t') => {
                if has_word {
                    words.push(std::mem::take(&mut cur));
                    has_word = false;
                }
            }
            (None, '\'' | '"') => {
                quote = Some(c);
                has_word = true;
            }
            (Some(q), _) if c == q => quote = None,
            (q, '\\') if q != Some('\'') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    has_word = true;
                }
            }
            _ => {
                cur.push(c);
                has_word = true;
            }
        }
    }
    if has_word {
        words.push(cur);
    }
    words
}

/// The login shell for `user` via NSS (`getpwnam_r`), falling back to `/bin/sh`.
pub fn login_shell(user: &str) -> String {
    let Ok(c_user) = CString::new(user) else { return "/bin/sh".into() };
    let mut buf_len = match unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) } {
        n if n > 0 => (n as usize).clamp(1024, 65536),
        _ => 1024,
    };
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; buf_len];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(c_user.as_ptr(), &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut result)
        };
        if rc == libc::ERANGE && buf_len < 1 << 20 {
            buf_len *= 2;
            continue;
        }
        if rc == 0 && !result.is_null() && !pwd.pw_shell.is_null() {
            let shell = unsafe { CStr::from_ptr(pwd.pw_shell) }.to_string_lossy();
            if !shell.is_empty() {
                return shell.into_owned();
            }
        }
        return "/bin/sh".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_empty_command_is_skipped() {
        let sessions = discover(&[config::Session { name: "Broken".into(), command: "   ".into(), env: Vec::new() }]);
        assert!(!sessions.iter().any(|s| s.name == "Broken"));
        assert_eq!(sessions.last().unwrap().name, "Shell");
    }

    #[test]
    fn login_shell_resolves_root_and_falls_back() {
        assert!(!login_shell("root").is_empty());
        assert_eq!(login_shell("foongreet-no-such-user"), "/bin/sh");
    }
}
