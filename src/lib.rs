//! A high-density photo album: point it at a folder and it shows every
//! photograph in it as a scrolling grid of thumbnails.
//!
//! Ported from `flutter_album`, which is itself a port of WinUI3Album. Three
//! implementations of one application, which is the point: the folder, the
//! thumbnails and the scrolling are the same, so what differs between them is
//! the framework.
//!
//! # What the port had to build
//!
//! The Dart version leaned on four things this framework does not have, and
//! each one turned into something rather than nothing:
//!
//! | Dart | Here |
//! |---|---|
//! | `GridView.builder` | [`grid`]: the visible range as arithmetic, not lifecycle |
//! | isolates + `SendPort` | [`scanner`], [`thumbnails`]: threads and channels |
//! | `dart:ffi` + a DLL | [`native`]: the decoder linked into the executable |
//! | `decodeImageFromPixels` | `rf_image_from_pixels`, added to the engine FFI |
//! | `file_picker` | [`native::pick_folder`]: `IFileOpenDialog` on its own thread |
//!
//! The last two are the only places anything outside this example changed.
//!
//! # Running it
//!
//! An ordinary Cargo project -- see README.md for how it links the engine.
//!
//! ```text
//! cargo run --release -- <folder>
//! cargo run --release -- --png out.png <folder>
//! cargo run --release -- --png out.png --map <folder>   # the travel-map page
//! cargo run --release -- --open 12 <folder>   # straight into the viewer
//! cargo test
//! ```

mod album;
mod grid;
mod map;
mod map_view;
mod native;
mod scanner;
mod thumbnails;
mod ui;
mod viewer;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use rustflutter::prelude::*;
use rustflutter::render::{BoxConstraints, Offset, Size};

use crate::album::Album;
use crate::ui::AlbumApp;

const WIDTH: i32 = 1100;
const HEIGHT: i32 = 760;

/// How long the headless render waits for the folder walk and the decoders.
///
/// A bound rather than a wait, because `--png` is what CI runs and a folder on
/// a disconnected network share should fail the render rather than hang the
/// build. What is decoded by the deadline is what gets drawn.
const HEADLESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The application, whatever started it.
///
/// A library function rather than `main`, because on Android there is no
/// `main`: the Activity owns the process and the application is a shared
/// library it loads. `src/main.rs` is a four-line binary that calls this with
/// the command line; `rustflutter_app_main` below is the same call with no
/// command line, which is what the host's JNI bridge invokes.
///
/// Returns what the process should exit with.
pub fn album_main(args: Vec<String>) -> i32 {
    let folder = folder_argument(&args);
    let open = opened_argument(&args);

    if let Some(path) = named(&args, "--png") {
        return render_png(
            &path,
            folder,
            open,
            flagged(&args, "--map"),
            named(&args, "--seek").and_then(|v| v.parse::<f32>().ok()),
        );
    }

    // The model is made inside the factory rather than captured by it: a
    // factory has to be Send + Sync so the shell can hold it, and the model is
    // full of `Rc` because it is only ever touched from the UI thread. What
    // crosses is the folder name.
    let map_mode = flagged(&args, "--map");
    register_application(move || {
        let model = Rc::new(RefCell::new(Album::new()));
        if map_mode {
            model.borrow_mut().map_mode = true;
        }
        if let Some(folder) = folder.clone() {
            model.borrow_mut().open(folder);
            // Opening the viewer needs the walk to have found the photograph
            // first, so this waits where nothing else does. It is a debugging
            // convenience -- the original's second command-line argument --
            // and not a path a reader ever takes.
            if let Some(index) = open {
                model.borrow_mut().wait_for_scan(HEADLESS_TIMEOUT);
                model.borrow_mut().open_viewer(index);
            }
        }
        Box::new(WidgetHost::new(AlbumApp::new(model)))
    });

    let options = RunOptions {
        width: WIDTH,
        height: HEIGHT,
        title: String::from("高密度相册 - rustflutter"),
        ..RunOptions::default()
    };
    match run(&options) {
        Ok(()) => 0,
        Err(code) => {
            eprintln!("album: the host exited with {code}");
            code
        }
    }
}

/// What the Android host calls once the Surface exists.
///
/// The folder cannot come from a command line there -- an Activity is started
/// by the launcher, not by a shell -- so it is looked for instead, and the
/// application opens on it as if it had been named. `native::pick_folder` is
/// what does the looking; on Android it is the first folder that has anything
/// in it rather than a dialog, because there is no dialog to open. See
/// src/native.rs.
#[unsafe(no_mangle)]
pub extern "C" fn rustflutter_app_main(
    _argc: std::os::raw::c_int,
    _argv: *const *const std::os::raw::c_char,
) -> std::os::raw::c_int {
    let mut args = Vec::new();
    if let Some(folder) = native::pick_folder() {
        args.push(String::from("--folder"));
        args.push(folder.to_string_lossy().into_owned());
    }
    album_main(args)
}

/// Renders one frame to a PNG, with no window and no shell.
///
/// Two builds rather than one: the first is what asks the pipeline for the
/// thumbnails the window would show, and only the second can draw them. A
/// windowed run does the same thing across two frames without noticing.
fn render_png(
    path: &str,
    folder: Option<PathBuf>,
    open: Option<usize>,
    map: bool,
    seek: Option<f32>,
) -> i32 {
    rustflutter::engine::initialize();

    let model = Rc::new(RefCell::new(Album::new()));
    if let Some(folder) = folder {
        model.borrow_mut().open(folder);
        model.borrow_mut().wait_for_scan(HEADLESS_TIMEOUT);
    }
    if let Some(index) = open {
        model.borrow_mut().open_viewer(index);
        model.borrow_mut().wait_for_viewer(HEADLESS_TIMEOUT);
    }

    let size = Size::new(WIDTH as f32, HEIGHT as f32);
    // Built and thrown away: what it leaves behind is the decode window it
    // asked the pipeline for.
    let _ = ui::mount(Rc::clone(&model), size);
    model.borrow_mut().wait_for_thumbnails(HEADLESS_TIMEOUT);

    if map {
        model.borrow_mut().map_mode = true;
        // The map's tiles are asked for by the painter, so a frame has to be
        // composed before there is anything to wait for -- and a composed
        // frame can change the demand: the first one paints before the scan
        // has produced stops, so it has not fitted yet and asks for tiles at
        // the default zoom. The loop therefore breaks only when a frame asked
        // for *nothing* -- no tiles, no decodes, no pipelines -- which is the
        // frame the PNG should be a copy of.
        for _ in 0..6 {
            let (_tree, mut root) = ui::mount(Rc::clone(&model), size);
            root.layout(BoxConstraints::tight(size.width, size.height));
            let _ = rustflutter::app::compose_frame(
                WIDTH,
                HEIGHT,
                1.0,
                size,
                ui::album_theme().background,
                |context| root.paint(context, Offset::ZERO),
            );
            let busy = {
                let album = model.borrow();
                album.map.loading() || album.thumbnails.is_busy()
            };
            if !busy {
                break;
            }
            model
                .borrow_mut()
                .wait_for_map(std::time::Duration::from_secs(20));
            model
                .borrow_mut()
                .wait_for_thumbnails(std::time::Duration::from_secs(10));
        }
        // After the waits, not before: the track only exists once the scan
        // has answered, and a seek before then lands on nothing.
        if let Some(fraction) = seek {
            model.borrow_mut().map.seek(fraction);
        }
    }

    let (_tree, mut root) = ui::mount(Rc::clone(&model), size);
    root.layout(BoxConstraints::tight(size.width, size.height));
    // The build above may have asked for new decodes -- the map page's photo
    // strip asks for its stop's photographs, which only exist as a window
    // once the route is ready. Wait for them before the frame is composed.
    model
        .borrow_mut()
        .wait_for_thumbnails(std::time::Duration::from_secs(10));

    // Through the same composition the windowed path uses, so the picture is of
    // the frame the shell would have rasterized rather than of one assembled a
    // second way.
    let mut layer_tree = rustflutter::app::compose_frame(
        WIDTH,
        HEIGHT,
        1.0,
        size,
        ui::album_theme().background,
        |context| root.paint(context, Offset::ZERO),
    );

    let (photos, decoded, cached, held_mb, workers, wanted, viewing) = {
        let model = model.borrow();
        // What the viewer is showing, if it is open: the name and the size the
        // full decode actually produced, which is the one thing that separates
        // a viewer that opened from a viewer that opened on nothing.
        let viewing = model.viewer.index().map(|index| {
            let name = model.viewer.name().unwrap_or("?").to_string();
            match model.viewer.natural() {
                Some(size) => {
                    format!(
                        ", viewing #{index} {name} at {}x{}",
                        size.width, size.height
                    )
                }
                None => format!(", viewing #{index} {name} -- undecodable"),
            }
        });
        (
            model.photos.len(),
            model.thumbnails.decoded_total(),
            model.thumbnails.cached(),
            model.thumbnails.cached_bytes() / (1024 * 1024),
            model.thumbnails.worker_count(),
            model.thumbnails.window().len(),
            viewing.unwrap_or_default(),
        )
    };
    match layer_tree.write_png(std::path::Path::new(path)) {
        Ok(()) => {
            // Enough to tell a render that drew the album from one that drew a
            // grid of placeholders, which look alike in a log and not at all
            // alike in the PNG.
            println!(
                "album: wrote {path} -- {photos} photographs, {wanted} wanted by \
                 the window, {decoded} decoded on {workers} threads, \
                 {cached} held ({held_mb} MB){viewing}"
            );
            0
        }
        Err(err) => {
            eprintln!("album: render failed: {err}");
            1
        }
    }
}

/// The folder to open: `--folder <path>`, or the first bare argument that is
/// one. The bare form is what the original took, so the same command line
/// drives both applications.
fn folder_argument(args: &[String]) -> Option<PathBuf> {
    if let Some(named) = named(args, "--folder") {
        return Some(PathBuf::from(named));
    }
    // The flags that swallow the argument after them. `--map` stands alone,
    // so it is not here -- treating it as value-taking would eat the folder.
    const VALUE_FLAGS: &[&str] = &["--folder", "--png", "--open", "--seek"];
    let mut skip_next = false;
    for argument in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if argument.starts_with("--") {
            skip_next = VALUE_FLAGS.contains(&argument.as_str());
            continue;
        }
        let path = PathBuf::from(argument);
        if path.is_dir() {
            return Some(path);
        }
    }
    None
}

/// `--open <index>`: which photograph to open in the viewer at startup.
///
/// The original took the same thing as a second bare argument, for the same
/// reason -- it exercises the full-image decode and draw without a hand on the
/// mouse, which is what makes the viewer testable at all from a command line.
fn opened_argument(args: &[String]) -> Option<usize> {
    named(args, "--open")?.parse().ok()
}

fn named(args: &[String], flag: &str) -> Option<String> {
    let index = args.iter().position(|argument| argument == flag)?;
    args.get(index + 1).cloned()
}

/// A flag that stands alone rather than taking a value: `--map`.
fn flagged(args: &[String], flag: &str) -> bool {
    args.iter().any(|argument| argument == flag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn the_png_flag_takes_the_path_after_it() {
        assert_eq!(
            named(&args(&["--png", "out.png"]), "--png"),
            Some("out.png".into())
        );
        assert_eq!(
            named(&args(&["--png"]), "--png"),
            None,
            "a flag with no value"
        );
        assert_eq!(named(&args(&["out.png"]), "--png"), None);
    }

    #[test]
    fn a_flags_value_is_not_mistaken_for_the_folder() {
        let directory = std::env::temp_dir();
        let directory = directory.to_string_lossy().to_string();
        // `out.png` follows a flag, so it is that flag's value even though a
        // bare argument in the same position would be a candidate.
        let parsed = folder_argument(&args(&["--png", "out.png", &directory]));
        assert_eq!(parsed, Some(PathBuf::from(&directory)));
    }

    #[test]
    fn a_folder_that_is_not_one_is_not_opened() {
        assert_eq!(folder_argument(&args(&["nowhere-at-all"])), None);
        assert_eq!(folder_argument(&[]), None);
    }

    #[test]
    fn the_open_flag_takes_an_index_or_nothing() {
        assert_eq!(opened_argument(&args(&["--open", "12"])), Some(12));
        assert_eq!(
            opened_argument(&args(&["--open", "-1"])),
            None,
            "not an index"
        );
        assert_eq!(opened_argument(&args(&["--open", "nope"])), None);
        assert_eq!(opened_argument(&args(&[])), None);
    }

    #[test]
    fn the_named_form_wins_over_a_bare_one() {
        let directory = std::env::temp_dir().to_string_lossy().to_string();
        let parsed = folder_argument(&args(&["--folder", &directory]));
        assert_eq!(parsed, Some(PathBuf::from(&directory)));
    }
}
