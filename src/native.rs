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
    /// embedded thumbnail, and either all of it or one rectangle of it.
    fn album_decode_region(
        path: *const u16,
        crop_x: i32,
        crop_y: i32,
        crop_w: i32,
        crop_h: i32,
        max_edge: i32,
        out_pixels: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
        out_frame_w: *mut i32,
        out_frame_h: *mut i32,
        out_orientation: *mut i32,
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

    #[allow(clippy::too_many_arguments)]
    pub unsafe fn album_decode_region(
        _path: *const u16,
        _crop_x: i32,
        _crop_y: i32,
        _crop_w: i32,
        _crop_h: i32,
        _max_edge: i32,
        out_pixels: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
        out_frame_w: *mut i32,
        out_frame_h: *mut i32,
        out_orientation: *mut i32,
    ) -> i32 {
        unsafe {
            *out_frame_w = 0;
            *out_frame_h = 0;
            *out_orientation = 1;
            no_decoder(out_pixels, out_w, out_h)
        }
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
use stubs::{album_decode_region, album_decode_thumbnail, album_free, album_pick_folder};

/// A rectangle of a frame's own pixels, the way the decoder addresses them.
///
/// "The frame's own pixels" is the file's coordinate system, before its EXIF
/// orientation is applied -- which for a photograph taken with the phone
/// turned sideways is not the one the reader sees. Everything above this
/// module works in the upright photograph, so the two are told apart here and
/// nowhere else: [`Region::from_upright`] is the only crossing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Region {
    /// The frame rectangle that shows as the given rectangle of the *upright*
    /// photograph.
    ///
    /// `frame` is the frame's own size and `orientation` its EXIF tag, both as
    /// the decoder reported them. The eight cases are the eight orientations,
    /// and each is the inverse of the transform WIC applies on the way out:
    /// for a photograph turned a quarter clockwise to be seen upright
    /// (orientation 6), the top-left of what the reader sees is the
    /// bottom-left of what is in the file, and a rectangle's width in the one
    /// is its height in the other.
    ///
    /// Clamped to the frame, because the caller works this out from a window
    /// and a zoom and the arithmetic lands a pixel outside more often than it
    /// does not.
    pub fn from_upright(
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        frame: (i32, i32),
        orientation: u16,
    ) -> Region {
        let (fw, fh) = frame;
        // Named for what they are on the way back: the far edges of the
        // rectangle in upright coordinates, which is what a mirrored or
        // rotated axis is measured from.
        let (right, bottom) = (x + width, y + height);
        let (rx, ry, rw, rh) = match orientation {
            2 => (fw - right, y, width, height),
            3 => (fw - right, fh - bottom, width, height),
            4 => (x, fh - bottom, width, height),
            5 => (y, x, height, width),
            6 => (y, fh - right, height, width),
            7 => (fw - bottom, fh - right, height, width),
            8 => (fw - bottom, x, height, width),
            _ => (x, y, width, height),
        };
        let left = rx.clamp(0, fw.max(0));
        let top = ry.clamp(0, fh.max(0));
        Region {
            x: left,
            y: top,
            width: (rx + rw).clamp(0, fw.max(0)) - left,
            height: (ry + rh).clamp(0, fh.max(0)) - top,
        }
    }
}

/// The photograph's size as the reader sees it: the frame's own size, with the
/// axes swapped for the four orientations that turn it a quarter of the way
/// round.
pub fn upright_size(frame: (i32, i32), orientation: u16) -> (i32, i32) {
    match orientation {
        5..=8 => (frame.1, frame.0),
        _ => frame,
    }
}

/// A decode, and what the file said about the frame it was taken from.
///
/// The frame's size and orientation come back with every decode because a
/// caller holding one rectangle of a photograph cannot work out either from
/// the pixels it was given, and needs both to ask for the next rectangle.
pub struct Decode {
    pub pixels: Pixels,
    /// The frame's own size, before orientation. Pass it back through
    /// [`Region::from_upright`]; for the photograph as the reader sees it, ask
    /// [`upright_size`].
    pub frame: (i32, i32),
    /// The EXIF orientation tag, 1 to 8.
    pub orientation: u16,
}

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
/// `region` is a rectangle of the frame's own pixels -- see [`Region`] -- or
/// `None` for the whole photograph. The rectangle is clipped before anything
/// is scaled, so what a zoomed-in reader costs is a window's worth of pixels
/// rather than a file's worth: see `album_decode_region` in
/// `native/album_native_win.cc`.
///
/// Blocking, and far more so than [`decode_thumbnail`] -- a modern phone
/// photograph is tens of megapixels. It runs on a thread of its own; see
/// `viewer::Viewer::open`.
#[cfg(not(windows))]
pub fn decode_region(
    path: &std::path::Path,
    region: Option<Region>,
    max_edge: i32,
) -> Option<Decode> {
    portable::decode_region(path, region, max_edge)
}

#[cfg(windows)]
pub fn decode_region(
    path: &std::path::Path,
    region: Option<Region>,
    max_edge: i32,
) -> Option<Decode> {
    let wide = to_utf16(path);
    let mut pixels: *mut u8 = std::ptr::null_mut();
    let mut width: i32 = 0;
    let mut height: i32 = 0;
    let mut frame_width: i32 = 0;
    let mut frame_height: i32 = 0;
    let mut orientation: i32 = 1;
    let crop = region.unwrap_or(Region {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    });

    let status = unsafe {
        album_decode_region(
            wide.as_ptr(),
            crop.x,
            crop.y,
            crop.width,
            crop.height,
            max_edge,
            &mut pixels,
            &mut width,
            &mut height,
            &mut frame_width,
            &mut frame_height,
            &mut orientation,
        )
    };
    let pixels = collect(status, pixels, width, height)?;
    Some(Decode {
        pixels,
        frame: (frame_width, frame_height),
        orientation: orientation.clamp(1, 8) as u16,
    })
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

        scale_and_premultiply(decoded, max_edge)
    }

    /// The half of a portable decode that is the same whether or not a
    /// rectangle was asked for: down to `max_edge`, then into the one layout
    /// the engine takes.
    fn scale_and_premultiply(decoded: image::DynamicImage, max_edge: i32) -> Option<Pixels> {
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

    /// [`super::decode_region`] without a system codec.
    ///
    /// The crop happens after the decode rather than inside it, because
    /// `image` decodes whole files and there is nothing here to ask for a
    /// band. So this saves the texture but not the decode -- the same trade
    /// the rest of this module makes.
    ///
    /// The orientation is reported as 1 and the frame as what came out.
    /// `image` applies no EXIF transform, so what it produced *is* upright as
    /// far as anything above can tell, and a `Region` computed against that is
    /// the identity case.
    pub fn decode_region(
        path: &Path,
        region: Option<super::Region>,
        max_edge: i32,
    ) -> Option<super::Decode> {
        let reader = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?;
        let decoded = reader.decode().ok()?;
        let frame = (decoded.width() as i32, decoded.height() as i32);

        let cropped = match region {
            Some(region) if region.width > 0 && region.height > 0 => decoded.crop_imm(
                region.x.max(0) as u32,
                region.y.max(0) as u32,
                region.width as u32,
                region.height as u32,
            ),
            _ => decoded,
        };

        Some(super::Decode {
            pixels: scale_and_premultiply(cropped, max_edge)?,
            frame,
            orientation: 1,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The photograph a phone takes with its long edge upright: 4000x3000 in
    /// the file, 3000x4000 on the screen.
    const FRAME: (i32, i32) = (4000, 3000);

    #[test]
    fn a_photograph_the_camera_turned_is_shown_the_other_way_round() {
        assert_eq!(upright_size(FRAME, 1), (4000, 3000));
        assert_eq!(
            upright_size(FRAME, 3),
            (4000, 3000),
            "half a turn is not a turn"
        );
        assert_eq!(upright_size(FRAME, 6), (3000, 4000));
        assert_eq!(upright_size(FRAME, 8), (3000, 4000));
    }

    #[test]
    fn the_whole_upright_photograph_is_the_whole_frame() {
        // Whatever the orientation, asking for all of what the reader sees has
        // to be asking for all of what is in the file. It is the case that
        // says the axes were swapped in the right direction.
        for orientation in 1..=8 {
            let (uw, uh) = upright_size(FRAME, orientation);
            assert_eq!(
                Region::from_upright(0, 0, uw, uh, FRAME, orientation),
                Region {
                    x: 0,
                    y: 0,
                    width: FRAME.0,
                    height: FRAME.1
                },
                "orientation {orientation}"
            );
        }
    }

    #[test]
    fn a_corner_of_what_is_seen_is_the_corner_of_the_file_that_became_it() {
        // Orientation 6 is the file turned a quarter clockwise to be shown
        // upright, so the top-left of the photograph is the bottom-left of the
        // file -- and a rectangle 100 wide and 200 tall on screen is 200 wide
        // and 100 tall in the file.
        assert_eq!(
            Region::from_upright(0, 0, 100, 200, FRAME, 6),
            Region {
                x: 0,
                y: 2900,
                width: 200,
                height: 100
            }
        );

        // Orientation 8 turns it the other way, so the same corner comes from
        // the top-right of the file.
        assert_eq!(
            Region::from_upright(0, 0, 100, 200, FRAME, 8),
            Region {
                x: 3800,
                y: 0,
                width: 200,
                height: 100
            }
        );

        // And the mirrored ones move along one axis and leave the other.
        assert_eq!(
            Region::from_upright(0, 0, 100, 200, FRAME, 2),
            Region {
                x: 3900,
                y: 0,
                width: 100,
                height: 200
            }
        );
    }

    #[test]
    fn a_rectangle_reaching_past_the_frame_is_cut_to_it() {
        // The caller works these out from a window and a zoom, and a rectangle
        // a pixel outside an 8000-pixel frame is what WIC answers E_INVALIDARG
        // to -- which on screen is a photograph that goes black.
        let region = Region::from_upright(-50, -50, 200, 200, FRAME, 1);
        assert_eq!(
            region,
            Region {
                x: 0,
                y: 0,
                width: 150,
                height: 150
            }
        );

        let region = Region::from_upright(3900, 2900, 400, 400, FRAME, 1);
        assert_eq!(
            region,
            Region {
                x: 3900,
                y: 2900,
                width: 100,
                height: 100
            }
        );
    }
}
