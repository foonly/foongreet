//! Legacy /dev/fb0 output. Only works while no DRM master is active.

use super::{Output, Screen};
use std::{fs, fs::OpenOptions, io, os::fd::AsRawFd};

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;

#[repr(C)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

#[repr(C)]
struct FbVarScreeninfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
    transp: FbBitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct FbFixScreeninfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    type_: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

pub struct Fbdev {
    ptr: *mut u32,
    len: usize,
    width: usize,
    height: usize,
    stride: usize,
    offset: usize,
    _file: fs::File,
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

impl Fbdev {
    pub fn open() -> io::Result<Fbdev> {
        let file = OpenOptions::new().read(true).write(true).open("/dev/fb0")?;
        let mut var: FbVarScreeninfo = unsafe { std::mem::zeroed() };
        let mut fix: FbFixScreeninfo = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(file.as_raw_fd(), FBIOGET_VSCREENINFO, &mut var) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::ioctl(file.as_raw_fd(), FBIOGET_FSCREENINFO, &mut fix) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if var.bits_per_pixel != 32 {
            return Err(bad(format!("fb0 is {} bpp, only 32 is supported", var.bits_per_pixel)));
        }
        let width = var.xres as usize;
        let height = var.yres as usize;
        let xoffset = var.xoffset as usize;
        let yoffset = var.yoffset as usize;
        let stride_bytes = fix.line_length as usize;
        if width == 0 || height == 0 {
            return Err(bad(format!("fb0 has zero visible size ({width}x{height})")));
        }
        let row_bytes = xoffset
            .checked_add(width)
            .and_then(|w| w.checked_mul(4))
            .ok_or_else(|| bad("fb0 row size overflow".into()))?;
        if !stride_bytes.is_multiple_of(4) || stride_bytes < row_bytes {
            return Err(bad(format!("fb0 stride ({stride_bytes}) incompatible with {width}x{height}")));
        }
        let map_rows = yoffset.checked_add(height).ok_or_else(|| bad("fb0 height overflow".into()))?;
        let len = stride_bytes.checked_mul(map_rows).ok_or_else(|| bad("fb0 mapping size overflow".into()))?;
        if fix.smem_len > 0 && len > fix.smem_len as usize {
            return Err(bad(format!("fb0 mapping ({len}) exceeds smem_len ({})", fix.smem_len)));
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let stride = stride_bytes / 4;
        let offset = yoffset * stride + xoffset;
        Ok(Fbdev { ptr: ptr.cast(), len, width, height, stride, offset, _file: file })
    }
}

impl Output for Fbdev {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn present(&mut self, draw: &mut dyn FnMut(&mut [u32], usize)) -> io::Result<()> {
        let buf = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len / 4) };
        draw(&mut buf[self.offset..], self.stride);
        Ok(())
    }

    /// One screen, so its rotation can be remembered.
    fn screens(&self) -> Vec<Screen> {
        vec![Screen { id: "fb0".into(), usable: true }]
    }
}

impl Drop for Fbdev {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}
