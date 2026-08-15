//! The C functions in `native/`, and safe wrappers over them.
//!
//! The Dart original reached the same entry points through `dart:ffi`:
//! `DynamicLibrary.open('album_decoder.dll')`, a `lookupFunction` pair per
//! isolate because function pointers cannot cross an isolate boundary, and
//! `calloc`/`free` around every call to marshal the out-parameters. None of
//! that has a counterpart here -- the functions are linked into the executable
//! and Rust calls them the way it calls anything else -- so what is left is the
//! `extern "C"` declarations and the ownership rules around the buffer.

use std::os::raw::c_char;

#[cfg(not(test))]
unsafe extern "C" {
    /// Decodes a thumbnail for a UTF-16 path. Returns 0 and a malloc'd
    /// premultiplied-RGBA buffer on success, an HRESULT otherwise.
    fn album_decode_thumbnail(
        path: *const u16,
        target_width: i32,
        out_pixels: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
    ) -> i32;

    /// The same, for the viewer: the frame itself rather than the container's
    /// embedded thumbnail.
    fn album_decode_full(
        path: *const u16,
        max_edge: i32,
        out_pixels: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
    ) -> i32;

    /// Releases a buffer either decoder produced.
    fn album_free(pixels: *mut u8);

    /// Shows the system folder picker. Blocking; see the C side for why it
    /// wants a thread of its own.
    fn album_pick_folder(out: *mut c_char, capacity: i32) -> i32;
}

// The crate's own `#[test]` binary is built by rustc without the C++ half, the
// same arrangement `rustflutter`'s engine stubs are there for. Everything above
// the FFI -- the scanner's walk, the pool's dispatch, the grid's arithmetic --
// is what the tests are about, and none of it needs a real decoder.
#[cfg(test)]
mod stubs {
    use std::os::raw::c_char;

    pub unsafe fn album_decode_thumbnail(
        _path: *const u16,
        _target_width: i32,
        out_pixels: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
    ) -> i32 {
        unsafe { no_decoder(out_pixels, out_w, out_h) }
    }

    pub unsafe fn album_decode_full(
        _path: *const u16,
        _max_edge: i32,
        out_pixels: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
    ) -> i32 {
        unsafe { no_decoder(out_pixels, out_w, out_h) }
    }

    unsafe fn no_decoder(
        out_pixels: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
    ) -> i32 {
        unsafe {
            *out_pixels = std::ptr::null_mut();
            *out_w = 0;
            *out_h = 0;
        }
        -1
    }

    pub unsafe fn album_free(_pixels: *mut u8) {}

    pub unsafe fn album_pick_folder(_out: *mut c_char, _capacity: i32) -> i32 {
        0
    }
}

#[cfg(test)]
use stubs::{album_decode_full, album_decode_thumbnail, album_free, album_pick_folder};

/// A decoded image: tightly packed premultiplied RGBA, ready to hand to
/// `Image::from_pixels` without touching a byte of it.
pub struct Pixels {
    pub pixels: Vec<u8>,
    pub width: i32,
    pub height: i32,
}

/// Decodes `path` to a thumbnail whose longest edge is at most `target_width`.
///
/// Blocking, and meant to be: it is what the pool's worker threads run. Calling
/// it on the UI thread is the mistake this whole example exists to avoid.
///
/// Returns None when the file is not an image, is corrupt, or is a format the
/// system has no codec for -- an HEIC without the HEVC extensions installed
/// being the common one.
pub fn decode_thumbnail(path: &std::path::Path, target_width: i32) -> Option<Pixels> {
    let wide = to_utf16(path);
    let mut pixels: *mut u8 = std::ptr::null_mut();
    let mut width: i32 = 0;
    let mut height: i32 = 0;

    let status = unsafe {
        album_decode_thumbnail(wide.as_ptr(), target_width, &mut pixels, &mut width, &mut height)
    };
    collect(status, pixels, width, height)
}

/// Decodes the frame itself, for the viewer: the same pipeline without the
/// embedded-thumbnail fast path, scaled down only if it is larger than
/// `max_edge`.
///
/// Blocking, and far more so than [`decode_thumbnail`] -- a modern phone
/// photograph is tens of megapixels. It runs on a thread of its own; see
/// `viewer::Viewer::open`.
pub fn decode_full(path: &std::path::Path, max_edge: i32) -> Option<Pixels> {
    let wide = to_utf16(path);
    let mut pixels: *mut u8 = std::ptr::null_mut();
    let mut width: i32 = 0;
    let mut height: i32 = 0;

    let status =
        unsafe { album_decode_full(wide.as_ptr(), max_edge, &mut pixels, &mut width, &mut height) };
    collect(status, pixels, width, height)
}

/// Takes ownership of what a decoder produced, or frees it and reports nothing.
///
/// # Safety
///
/// `pixels` is either null or a buffer one of the two decoders allocated with
/// the dimensions it reported alongside it. Nothing else may be passed here.
fn collect(status: i32, pixels: *mut u8, width: i32, height: i32) -> Option<Pixels> {
    if status != 0 || pixels.is_null() || width <= 0 || height <= 0 {
        // A non-zero status can still have left a buffer behind if the decode
        // failed after the allocation, so it is freed either way.
        if !pixels.is_null() {
            unsafe { album_free(pixels) };
        }
        return None;
    }

    let length = (width as usize) * (height as usize) * 4;
    // Copied out of the C allocation rather than adopted: the buffer came from
    // malloc and has to go back to free, and a Vec that borrowed it would try
    // to hand it to Rust's allocator instead.
    let copied = unsafe { std::slice::from_raw_parts(pixels, length) }.to_vec();
    unsafe { album_free(pixels) };

    Some(Pixels { pixels: copied, width, height })
}

/// Shows the system folder picker and returns what was chosen, or None if the
/// dialog was cancelled or could not be shown.
///
/// Blocks for as long as the dialog is up. Call it on a thread that has nothing
/// else to do -- see `Album::pick_folder`.
pub fn pick_folder() -> Option<std::path::PathBuf> {
    // MAX_PATH is not the limit on a long-path-aware Windows, and a picked
    // folder can be deeper than 260 characters. 4 KiB is past anything the
    // shell will hand back.
    let mut buffer = vec![0u8; 4096];
    let written =
        unsafe { album_pick_folder(buffer.as_mut_ptr() as *mut c_char, buffer.len() as i32) };
    if written <= 0 {
        return None;
    }
    buffer.truncate(written as usize);
    String::from_utf8(buffer).ok().map(std::path::PathBuf::from)
}

/// A path as a NUL-terminated UTF-16 string.
#[cfg(windows)]
fn to_utf16(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    // encode_wide rather than going through str: a Windows path is UTF-16 to
    // begin with, and a name that is not valid Unicode -- which the filesystem
    // permits -- survives this and would not survive a lossy String.
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(not(windows))]
fn to_utf16(path: &std::path::Path) -> Vec<u16> {
    path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect()
}
