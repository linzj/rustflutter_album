# rustflutter_album

A high-density photo album: point it at a folder and it shows every photograph
in it as a scrolling grid of thumbnails, and any one of them full size when you
click it.

<p align="center">
  <img src="docs/album.png" width="70%">
</p>

Ported from `../flutter_album`, which was itself ported from `../WinUI3Album` —
the same application written three times, so that what differs between them is
the framework and not the problem. An application that already existed, with
requirements decided before the framework was.

```sh
cargo run --release                          # opens empty; pick a folder
cargo run --release -- D:\Photos             # opens that folder
cargo run --release -- --open 12 D:\Photos   # straight into the viewer
cargo run --release -- --png out.png D:\Photos    # one frame, headless
cargo test
```

`--open` is the original's second command-line argument, kept for the reason it
was added there: it drives the full-image decode and draw without a hand on the
mouse, which is what makes the viewer checkable from a command line. Combined
with `--png` it renders the viewer rather than the grid.

## Building

An ordinary Cargo project. It is **not** part of the rustflutter repository and
not a GN target — an application is not engine code, and putting one in the
engine tree would mean every engine upgrade had to carry it.

What makes that possible is that the engine build produces a single archive
holding all of its C++, which `build.rs` links against:

```sh
cd K:\rustflutter\src
vpython3 flutter/tools/gn --runtime-mode=release --no-rbe
ninja -C out/host_release flutter/rust:rustflutter_engine
```

`build.rs` then points rustc at that archive and copies `icudtl.dat` next to the
executable. `RUSTFLUTTER_ENGINE_OUT` overrides which build is used.

It has to be a **release** engine build: everything links the static CRT
(`/MT`), which is what rustc uses, and a debug engine build uses `/MTd`
instead. Mixing them fails with every CRT symbol defined twice.

Scaffolded with `rustflutter create rustflutter_album --path E:/sources/winui3album`.

### On another machine

A generated project is bound to the checkout it was generated against, so a
fresh clone has three paths to point at a local one. Two are edits and one is
an environment variable:

| Where | What |
|---|---|
| `Cargo.toml` | `rustflutter = { path = ... }` -- the framework crate in your checkout |
| `.cargo/config.toml` | `linker` -- `lld-link.exe` under `flutter/buildtools` |
| `build.rs` | `DEFAULT_ENGINE_OUT`, or set `RUSTFLUTTER_ENGINE_OUT` instead of editing |

The linker can also be set without editing, via
`CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER`. Cargo has no way to resolve a
path dependency from an environment variable, so that one has to be edited.

### On Android

The same album, packaged as an APK. Three things differ, and each is why the
last commit touched the files it did:

- **It is a shared library, not a program.** An Activity owns the process, so
  the entry point is `rustflutter_app_main` in `src/lib.rs` and `src/main.rs`
  is four lines that exist only for the desktop. Hence
  `crate-type = ["lib", "cdylib"]`.

- **The JNI entry points have to be named back.** rustc gives a cdylib a
  version script listing the crate's own exports and localising everything
  else -- which is every symbol the engine archive brought with it, including
  the fourteen Android looks up after `System.loadLibrary`.
  `native/android_exports.map` is a second version script that exports them.

- **The decoder is Rust.** On Windows it is WIC: a system component that reads
  the reduced-size copy a camera embeds in a JPEG rather than decoding the
  frame. Android's equivalent is `BitmapFactory`, which is Java, and reaching
  it would mean this example carrying an Activity of its own. So `image`
  decodes and then scales, which costs a full-size decode per thumbnail on a
  worker thread. It is the only crate this application depends on.

```sh
cd K:/rustflutter/src
ninja -C out/android_release_arm64 flutter/rust:rustflutter_engine

cd E:/sources/winui3album/rustflutter_album
RUSTFLUTTER_ENGINE_OUT=K:/rustflutter/src/out/android_release_arm64     cargo build --release --target aarch64-linux-android

python K:/rustflutter/src/flutter/rust/host/tools/make_apk.py     --name album --abi arm64-v8a --label "高密度相册"     --library target/aarch64-linux-android/release/libalbum.so     --java K:/rustflutter/src/flutter/rust/host/android     --icu K:/rustflutter/src/out/android_release_arm64/icudtl.dat     --output target/apk/album.apk     --sdk "$ANDROID_SDK_ROOT" --java-home "$JAVA_HOME"
```

The linker there is the *engine's* clang rather than the NDK's, because the
engine archive holds LLVM bitcode and bitcode is only readable by the compiler
that wrote it. See `.cargo/config.toml`.

There is no folder picker: Android has no dialog an application can open
without an Activity of its own. So the album looks instead, in the order a
person would -- `ALBUM_FOLDER`, then its own external files directory, then the
shared Pictures and DCIM -- and opens on the first one that has anything in it,
printing every candidate it considered. Put photographs where it can see them
with:

```sh
adb push photos/. /sdcard/Android/data/io.flutter.rustflutter.album/files/Pictures/
```

That directory has to be one Android created, which it does the first time the
Activity asks for it. One made by hand under `Android/data` cannot be listed by
the application it is named after.


## The viewer

Clicking a thumbnail opens the photograph over the whole window: fitted and
centred, wheel to zoom about the pointer, drag to pan, double-click to toggle
between fitted and its own pixels, Escape to close, the arrow keys to step, and
Previous / Next / Close along the edges. The original's geometry, down to the
zoom limits.

Resizing the window refits a photograph the reader has not zoomed into, and
leaves one they have exactly where they put it — the original's rule, from
`OnViewerCanvasSizeChanged`. It is asked slightly differently, though. The
original compares the current zoom against the fit for the *new* window, which
answers correctly while the window grows and wrongly while it shrinks: a fitted
photograph looks zoomed in when measured against a smaller window, so dragging
the original's window narrower leaves the picture at its old size, spilling past
the edges. Here the transform remembers the window it was made for and the
question is asked of that, which answers both directions.

The three key bindings are the original's three, from its `OnViewerKeyDown`,
and they arrive somewhere different. There the handler hangs off the overlay's
`KeyDown` and is reached through focus; here there is no focus tree, so
`AlbumApp::on_key` sees every key the window gets and the check on "is the
viewer open" is what stands in for one. With the grid showing, all three are
left to the system -- which matters for Escape in particular, because nothing
here can stop the platform acting on a key as well.

One thing is different, and it is the framework rather than the album:

- **There is no colour management.** WinUI3Album decodes to 16 bits, converts
  PQ or HLG into scRGB linear and presents through an FP16 swapchain, so an HDR
  photograph on an HDR display is HDR. The engine's image path is one format --
  8-bit premultiplied RGBA -- so a wide-gamut or HDR source arrives here already
  flattened. That is a rendering capability the engine would have to grow; it is
  not something the album can work around.

What it does inherit is the decode discipline. The grid's decoder prefers the
container's embedded thumbnail, because that is what makes a folder of phone
photographs scroll; the viewer's must not, because the embedded copy is a couple
of hundred pixels across. Same WIC pipeline, one flag apart. The full decode runs
on a thread of its own rather than in the thumbnail pool, where a
forty-megapixel frame would hold a worker for a second while a screenful of
cells queued behind it.

And the cancellation disappears again, for the third time in this port: opening
a photograph keeps the receiving end of a channel, and opening the next one
drops it, so a superseded decode finds nobody listening and exits. That is what
the C# version's `CancellationTokenSource` is for.

## What it has to get right

Four things, and all four are about a folder being larger than a screen.

**Only the visible rows exist.** A phone backup holds a hundred thousand files
and the window shows two hundred. `grid.rs` computes which rows intersect the
viewport from the scroll offset and builds those; the rest are arithmetic that
was never performed. `GridView.builder` and `ItemsRepeater` do the same thing
by asking a delegate for the children a sliver overlaps and recycling the ones
that leave — here the visible range is a value, recomputed each frame, because
the framework rebuilds the tree every frame anyway.

**Decoding never touches the UI thread.** `thumbnails.rs` runs a pool of worker
threads over the platform decoder and hands back plain bytes; the UI thread
turns those into engine images and nothing else. A single thumbnail is a
millisecond or two, and a screenful on the UI thread would be a second of
frozen window.

**What is wanted is bounded by the screen.** Each frame the grid replaces the
decode queue with exactly the photographs in the window, plus two rows of
overscan. Scrolling past a thousand thumbnails does not queue a thousand
decodes: it queues, and forgets, a screenful at a time.

**Memory is flat.** The thumbnail cache holds 800 entries and evicts the least
recently drawn. A folder of five hundred photographs and a folder of five
hundred thousand cost the same to have open.

## What the port had to build

The earlier versions leaned on things this framework does not have, and each one
turned into something rather than nothing.

| There | Here | Why it is different, not just rewritten |
|---|---|---|
| `GridView.builder` | `grid.rs` | The window is arithmetic, not widget lifecycle |
| `Isolate` + `SendPort` | `scanner.rs`, `thumbnails.rs` | Threads and channels; cancellation is a generation counter, not `Isolate.kill` |
| `dart:ffi` + `album_decoder.dll` | `native/` | Compiled straight into the binary by `cc` — nothing to load, nothing to ship beside it |
| `decodeImageFromPixels` | `rf_image_from_pixels` | Added to rustflutter itself |
| `file_picker` | `native::pick_folder` | `IFileOpenDialog` on a thread of its own, so the album keeps drawing behind it |
| a `Tapped` handler per cell | `GridMetrics::index_at` | There are no cell widgets, so the tap lands on the grid and the layout arithmetic runs backwards |
| `PointerWheelChanged` with a position | `ScrollEvent` | The framework's scroll callback carried only a delta; a zoom about the pointer needs where, so it now carries both |
| `KeyDown` on the focused overlay | `Application::on_key` | No key reached Rust at all; added to the engine as a platform message on `flutter/keydata`, the way every Flutter embedder sends one |
| `SizeChanged` on the viewer canvas | `Viewer::fit_if_needed` | There is no per-element size event; `build` runs again on a resize, so the refit happens where the size arrives |
| `CanvasSwapChain` + `ColorManagementEffect` | — | Not portable. See [The viewer](#the-viewer) |

### The cancellation token that disappeared

The Dart version threaded a `CancelToken` through every layer, and dispatched
its decode queue LIFO. Both existed for the same reason: a `PhotoItem` learned
it was wanted when its cell was constructed and unwanted when the cell was
disposed, so a request in flight had to be cancellable, and a freed worker had
to prefer the newest request over a backlog of rows the reader had already
scrolled past.

Neither survives here, and not because they were dropped. When the wanted set
is recomputed every frame, a request that stops being wanted stops being in the
queue — which is what cancelling it was for, and is free. And a queue that is
replaced rather than appended to cannot hold a backlog, so there is no backlog
to prefer against and it can be first-row-first. LIFO was the right answer to a
question this design does not ask.

The one thing that does survive is that a decode already handed to a worker
runs to completion: it has been paid for, and caching the result is cheaper
than deciding not to.

## Layout

```
src/
├── main.rs        entry point, arguments, the headless render
├── album.rs       the model: a folder, its photographs, the pipeline
├── scanner.rs     the folder walk, on a thread, in batches
├── thumbnails.rs  the decode pool, the queue and the bounded cache
├── grid.rs        the virtualisation arithmetic and the cells
├── viewer.rs      the full-image viewer: its decode, its transform, its layer
├── ui.rs          the toolbar, the scrolling, the wiring to the frame loop
└── native/        WIC decoding and the folder picker
```

57 `#[test]` functions cover the walk, the pipeline's bookkeeping, the grid's
arithmetic, the scroll, the viewer's transform and the key bindings — including
a wheel and a tap dispatched through the real gesture router, which is what pins
the two claims that are easy to assert and hard to keep true: that scrolling
moves the window rather than the whole album, and that a click opens the
photograph it landed on.

They run on one thread, and `.cargo/config.toml` says why: laying out a widget
tree lays out text, the engine's text stack is single-threaded by design, and
two tests shaping text at once corrupt the heap — after reporting every test as
passed.

## Notes

- **HEIC needs the system HEVC Video Extensions**, the same dependency both
  earlier versions had. Without them WIC has no codec and those files show a
  placeholder for good — a failed decode is remembered rather than retried
  sixty times a second.
- **The embedded-thumbnail fast path is what makes phone photographs scroll.**
  A HEIC or JPEG usually carries a small copy of itself; decoding that instead
  of the full frame is the difference between a folder that scrolls and one
  that stutters. `native/album_native_win.cc` tries it first and falls back to a
  reduced-size decode — and skips it entirely for the viewer, which wants the
  frame.
- **The viewer decodes to 4096 pixels on its longest edge.** One engine image is
  one texture, and a 48-megapixel photograph at full size would be a 256 MB one.
  At 4096 it is 67 MB and still more detail than any window here can show.
- **The folder picker has no owner window**, so it is not modal to the album.
  Making it modal needs the host to hand out its `HWND`, which nothing else
  wants yet.
- **Windows only**, like the host it runs on. `native/album_native_stub.cc`
  keeps the build working elsewhere; there is no portable stand-in for WIC
  worth writing until there is a host to run it on.
