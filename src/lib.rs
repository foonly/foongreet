//! Shared by the greeter and the screen locker: the CRT renderer, fonts,
//! drawing on the luminance buffer, config, and display outputs.

pub mod background;
pub mod battery;
pub mod canvas;
pub mod config;
pub mod crt;
pub mod font;
pub mod idle;
pub mod key;
pub mod output;
pub mod suspend;
pub mod tube;

/// Overwrites a secret string's entire allocated buffer (including spare
/// capacity) with zeroes in a way the compiler cannot elide, then clears it.
pub fn wipe(s: &mut String) {
    let cap = s.capacity();
    if cap > 0 {
        // SAFETY: `s.as_mut_ptr()` points to `cap` allocated bytes owned
        // exclusively by `s`. Setting len to 0 keeps UTF-8 invariants valid.
        unsafe {
            s.as_mut_vec().set_len(0);
            libc::explicit_bzero(s.as_mut_ptr().cast(), cap);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_zeroes_active_and_backspaced_bytes() {
        let mut s = String::with_capacity(64);
        s.push_str("hunter2!");
        s.pop(); // leaves '!' in spare capacity
        let ptr = s.as_ptr();
        let cap = s.capacity();
        wipe(&mut s);
        assert!(s.is_empty());
        assert_eq!(s.as_ptr(), ptr);
        // SAFETY: `s` still owns the same `cap`-byte allocation, now zeroed.
        let raw = unsafe { std::slice::from_raw_parts(ptr, cap) };
        assert!(raw.iter().all(|&b| b == 0));
    }
}
