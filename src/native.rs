//! The C functions in `native/`, and safe wrappers over them.
//!
//! The Dart original reached the same entry points through `dart:ffi`:
//! `DynamicLibrary.open('album_decoder.dll')`, a `lookupFunction` pair per
//! isolate because function pointers cannot cross an isolate boundary, and
//! `calloc`/`free` around every call to marshal the out-parameters. None of
//! that has a counterpart here -- the functions are linked into the executable
//! and Rust calls them the way it calls anything else -- so what is left is the
//! `extern "C"` declarations and the ownership rules around the buffer.

#[cfg(any(windows, test))]
use std::os::raw::c_char;

#[cfg(all(windows, not(test)))]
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

    unsafe fn no_decoder(out_pixels: *mut *mut u8, out_w: *mut i32, out_h: *mut i32) -> i32 {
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
    pub pixels: PixelBuffer,
    pub width: i32,
    pub height: i32,
}

/// The bytes themselves, and who has to free them.
///
/// Two variants because there are two decoders and they allocate differently.
/// The Windows one hands back a buffer it got from `malloc`, and this adopts it
/// where it used to be copied out into a `Vec`. That copy was not free: a
/// full-size frame is tens of megabytes, so it was a second allocation of the
/// same size, live at the same time, and then returned to a heap that keeps
/// large blocks rather than giving them back to the system. Adopting costs an
/// `unsafe` block and a `Drop`; copying cost 48 MiB a photograph.
pub enum PixelBuffer {
    /// What the portable decoder produced. There is nothing to adopt: `image`
    /// already allocated it with Rust's allocator, which is the one that has
    /// to free it.
    ///
    /// Nothing constructs this on Windows, where the decoder is WIC and the
    /// variant below is the only one there is. It is still matched on, in
    /// `Deref` and in `Drop`, so it is not `cfg`ed away with its constructor.
    #[cfg_attr(windows, allow(dead_code))]
    Owned(Vec<u8>),
    /// What the Windows decoder produced, freed with `album_free` rather than
    /// by Rust -- which is the whole reason this is not a `Vec`.
    #[cfg(any(windows, test))]
    Native {
        pixels: std::ptr::NonNull<u8>,
        length: usize,
    },
}

impl std::ops::Deref for PixelBuffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            PixelBuffer::Owned(bytes) => bytes,
            #[cfg(any(windows, test))]
            // SAFETY: `collect` is the only thing that builds this variant and
            // it takes the length from the dimensions the decoder reported for
            // the buffer it returned alongside them. Nothing hands the pointer
            // out, so the only way to reach these bytes is through here, for as
            // long as `self` is borrowed.
            PixelBuffer::Native { pixels, length } => unsafe {
                std::slice::from_raw_parts(pixels.as_ptr(), *length)
            },
        }
    }
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        #[cfg(any(windows, test))]
        if let PixelBuffer::Native { pixels, .. } = self {
            // SAFETY: the decoder's buffer, freed once -- `Drop` runs once and
            // nothing else calls `album_free` on it.
            unsafe { album_free(pixels.as_ptr()) };
        }
    }
}

// SAFETY: a decoded image is sent from the worker that decoded it to the UI
// thread that draws it, which is the entire reason this type exists. The
// pointer is owned exclusively -- the decoder returned it and kept nothing --
// so moving the buffer moves the only way to reach it, and `malloc`'s
// counterpart is callable from whichever thread ends up holding it.
unsafe impl Send for PixelBuffer {}

/// Decodes `path` to a thumbnail whose longest edge is at most `target_width`.
///
/// Blocking, and meant to be: it is what the pool's worker threads run. Calling
/// it on the UI thread is the mistake this whole example exists to avoid.
///
/// Returns None when the file is not an image, is corrupt, or is a format the
/// system has no codec for -- an HEIC without the HEVC extensions installed
/// being the common one.
#[cfg(not(windows))]
pub fn decode_thumbnail(path: &std::path::Path, target_width: i32) -> Option<Pixels> {
    portable::decode(path, target_width)
}

#[cfg(windows)]
pub fn decode_thumbnail(path: &std::path::Path, target_width: i32) -> Option<Pixels> {
    let wide = to_utf16(path);
    let mut pixels: *mut u8 = std::ptr::null_mut();
    let mut width: i32 = 0;
    let mut height: i32 = 0;

    let status = unsafe {
        album_decode_thumbnail(
            wide.as_ptr(),
            target_width,
            &mut pixels,
            &mut width,
            &mut height,
        )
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
#[cfg(not(windows))]
pub fn decode_full(path: &std::path::Path, max_edge: i32) -> Option<Pixels> {
    portable::decode(path, max_edge)
}

#[cfg(windows)]
pub fn decode_full(path: &std::path::Path, max_edge: i32) -> Option<Pixels> {
    let wide = to_utf16(path);
    let mut pixels: *mut u8 = std::ptr::null_mut();
    let mut width: i32 = 0;
    let mut height: i32 = 0;

    let status = unsafe {
        album_decode_full(
            wide.as_ptr(),
            max_edge,
            &mut pixels,
            &mut width,
            &mut height,
        )
    };
    collect(status, pixels, width, height)
}

/// Takes ownership of what a decoder produced, or frees it and reports nothing.
///
/// # Safety
///
/// `pixels` is either null or a buffer one of the two decoders allocated with
/// the dimensions it reported alongside it. Nothing else may be passed here.
#[cfg(any(windows, test))]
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
    // Adopted rather than copied out. A `Vec` cannot hold this -- the buffer
    // came from malloc and has to go back to free, and a Vec would hand it to
    // Rust's allocator instead -- so `PixelBuffer::Native` is the `Vec` that
    // frees it the right way. See the type for what the copy used to cost.
    let pixels = match std::ptr::NonNull::new(pixels) {
        Some(pixels) => pixels,
        None => return None,
    };

    Some(Pixels {
        pixels: PixelBuffer::Native { pixels, length },
        width,
        height,
    })
}

/// Shows the system folder picker and returns what was chosen, or None if the
/// dialog was cancelled or could not be shown.
///
/// Blocks for as long as the dialog is up. Call it on a thread that has nothing
/// else to do -- see `Album::pick_folder`.
#[cfg(not(windows))]
pub fn pick_folder() -> Option<std::path::PathBuf> {
    portable::default_folder()
}

#[cfg(windows)]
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
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(all(not(windows), test))]
fn to_utf16(path: &std::path::Path) -> Vec<u16> {
    path.to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// The decoder for platforms with no system codec to reach.
///
/// Windows has WIC: a system component that decodes every format the machine
/// knows, and -- the part that matters for an album -- reads the reduced-size
/// copy a camera embeds in a JPEG rather than the frame itself. There is no
/// equivalent to reach from a plain Rust process elsewhere: Android's is
/// `BitmapFactory`, which is Java, and reaching it would mean this example
/// carrying Java of its own and so its own Activity.
///
/// So this decodes in Rust, and pays for it: the frame is decoded at full size
/// and then scaled down, where WIC would have decoded straight to the size
/// asked for. That is a few tens of milliseconds and a few tens of megabytes
/// per photograph, on a worker thread, and it is why `image` is the only crate
/// this application depends on.
#[cfg(not(windows))]
mod portable {
    use std::path::{Path, PathBuf};

    use super::Pixels;

    /// Decodes `path`, scaled so its longest edge is at most `max_edge`.
    ///
    /// The same contract as the Windows decoder: premultiplied RGBA, tightly
    /// packed, or None for anything that is not an image this build can read.
    pub fn decode(path: &Path, max_edge: i32) -> Option<Pixels> {
        let reader = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?;
        let decoded = reader.decode().ok()?;

        let (width, height) = (decoded.width(), decoded.height());
        if width == 0 || height == 0 {
            return None;
        }
        let longest = width.max(height);
        let scaled = if max_edge > 0 && longest > max_edge as u32 {
            let ratio = max_edge as f64 / longest as f64;
            decoded.resize(
                ((width as f64 * ratio).round() as u32).max(1),
                ((height as f64 * ratio).round() as u32).max(1),
                // Triangle rather than Lanczos: this runs once per photograph
                // on a worker thread, and at thumbnail size the difference is
                // not visible while the cost is.
                image::imageops::FilterType::Triangle,
            )
        } else {
            decoded
        };

        let mut rgba = scaled.to_rgba8();
        // Premultiplied, because that is what the engine's own decoder produces
        // and what `rf_image_from_pixels` documents. A PNG with soft edges
        // drawn without this has a halo.
        for pixel in rgba.pixels_mut() {
            let alpha = pixel[3] as u32;
            if alpha != 255 {
                for channel in 0..3 {
                    pixel[channel] = ((pixel[channel] as u32 * alpha + 127) / 255) as u8;
                }
            }
        }

        Some(Pixels {
            width: rgba.width() as i32,
            height: rgba.height() as i32,
            pixels: super::PixelBuffer::Owned(rgba.into_raw()),
        })
    }

    /// Where the photographs are, with nothing to ask.
    ///
    /// There is no folder picker here. Android has no dialog an application can
    /// open without an Activity of its own, and the reader of this example is
    /// not choosing a folder so much as looking for one that has photographs in
    /// it. So this looks, in the order a person would:
    ///
    ///   * `ALBUM_FOLDER`, so a run can be pointed anywhere;
    ///   * this application's own external files directory, which needs no
    ///     permission and is where `adb push` can put a test set;
    ///   * the shared Pictures and DCIM folders, which need one.
    pub fn default_folder() -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(named) = std::env::var("ALBUM_FOLDER") {
            candidates.push(PathBuf::from(named));
        }
        // What the host was told by Android and put in the environment. Working
        // the path out by hand instead does not work: a directory under
        // `Android/data` that the application did not have Android create is
        // one the application cannot list, whatever its name says.
        for variable in ["RUSTFLUTTER_EXTERNAL_FILES_DIR", "RUSTFLUTTER_FILES_DIR"] {
            if let Ok(directory) = std::env::var(variable) {
                if !directory.is_empty() {
                    candidates.push(PathBuf::from(&directory).join("Pictures"));
                    candidates.push(PathBuf::from(directory));
                }
            }
        }
        candidates.push(PathBuf::from("/sdcard/Pictures"));
        candidates.push(PathBuf::from("/sdcard/DCIM"));
        if let Ok(home) = std::env::var("HOME") {
            candidates.push(PathBuf::from(home).join("Pictures"));
        }
        // Reported, because "which folder" is the first thing anyone asks when
        // an album comes up empty, and on Android nobody chose it.
        for candidate in &candidates {
            let entries = std::fs::read_dir(candidate)
                .map(|entries| entries.count())
                .unwrap_or(usize::MAX);
            println!(
                "album: {} -- {}",
                candidate.display(),
                match entries {
                    usize::MAX => String::from("cannot be read"),
                    count => format!("{count} entries"),
                }
            );
        }
        candidates.into_iter().find(|path| {
            // Readable, not merely present: a directory that exists and cannot
            // be listed is worse than one that is not there, because the album
            // opens on it and shows nothing.
            std::fs::read_dir(path)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false)
        })
    }
}
