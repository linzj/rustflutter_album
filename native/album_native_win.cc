// The two things this album needs from Windows: an image decoder and a folder
// picker.
//
// The decoder is asked for two depths from one pipeline -- a grid thumbnail,
// which prefers the container's embedded copy, and the frame itself for the
// full-image viewer, which must not.
//
// Ported from flutter_album's `windows/native/album_decoder.cpp`, which was
// itself the WIC counterpart of WinUI3Album's ThumbnailLoader.DecodeAsync. The
// decode pipeline is unchanged -- embedded thumbnail, reduced-size fallback,
// EXIF orientation -- and two things about its shape are different:
//
//   * It is linked into the executable rather than loaded as a DLL. The Dart
//     version needed a DLL because dart:ffi can only reach one; Rust calls a
//     C function directly, so there is nothing to load, nothing to ship
//     alongside the binary, and no `DynamicLibrary.open` per isolate.
//
//   * It hands back premultiplied RGBA instead of straight BGRA, because that
//     is what rf_image_from_pixels takes. Asking WIC for the final layout costs
//     nothing -- it is one GUID in the format converter it was already running
//     -- whereas converting afterwards is a pass over every pixel of every
//     thumbnail, on whichever thread could least afford it.
//
// HEIC/HEIF works when the system HEVC Video Extensions are installed, the same
// dependency both earlier versions had.

#include <windows.h>

#include <shlobj.h>
#include <shobjidl.h>
#include <wincodec.h>

#include <cstdint>
#include <cstdlib>
#include <cstring>

namespace {

// Maps an EXIF orientation value (1-8) to the WIC transform that makes the
// image display upright. WIC rotations are clockwise; the transposed cases
// (5/7) combine a flip with a rotate.
WICBitmapTransformOptions ExifToTransform(unsigned short exif) {
  switch (exif) {
    case 2:
      return WICBitmapTransformFlipHorizontal;
    case 3:
      return WICBitmapTransformRotate180;
    case 4:
      return WICBitmapTransformFlipVertical;
    case 5:
      return static_cast<WICBitmapTransformOptions>(
          WICBitmapTransformRotate270 | WICBitmapTransformFlipHorizontal);
    case 6:
      return WICBitmapTransformRotate90;
    case 7:
      return static_cast<WICBitmapTransformOptions>(
          WICBitmapTransformRotate90 | WICBitmapTransformFlipHorizontal);
    case 8:
      return WICBitmapTransformRotate270;
    default:
      return WICBitmapTransformRotate0;
  }
}

// Reads the EXIF Orientation tag (0x0112), defaulting to 1 when unavailable.
// Containers expose it under different metadata query paths, so the common ones
// are all tried.
unsigned short ReadOrientation(IWICBitmapFrameDecode* frame) {
  IWICMetadataQueryReader* reader = nullptr;
  if (FAILED(frame->GetMetadataQueryReader(&reader)) || reader == nullptr) {
    return 1;
  }

  static const wchar_t* kPaths[] = {
      L"/app1/ifd/{ushort=274}",  // JPEG
      L"/ifd/{ushort=274}",       // TIFF / HEIF
      L"/app1/{ushort=0}/{ushort=274}",
  };

  unsigned short orientation = 1;
  for (const wchar_t* path : kPaths) {
    PROPVARIANT value;
    PropVariantInit(&value);
    if (SUCCEEDED(reader->GetMetadataByName(path, &value))) {
      if (value.vt == VT_UI2) {
        orientation = value.uiVal;
      } else if (value.vt == VT_UI4) {
        orientation = static_cast<unsigned short>(value.ulVal);
      }
    }
    PropVariantClear(&value);
    if (orientation >= 1 && orientation <= 8 && orientation != 1) {
      break;
    }
  }

  reader->Release();
  return (orientation >= 1 && orientation <= 8) ? orientation : 1;
}

// COM initialised for the life of the call, and uninitialised only if this call
// is what initialised it. Decode workers call in repeatedly, so the alternative
// -- initialise once per thread and never let go -- would work too; this keeps
// the function self-contained instead.
class ScopedCom {
 public:
  explicit ScopedCom(DWORD model) {
    const HRESULT hr = CoInitializeEx(nullptr, model);
    owned_ = (hr == S_OK || hr == S_FALSE);
  }
  ~ScopedCom() {
    if (owned_) {
      CoUninitialize();
    }
  }
  ScopedCom(const ScopedCom&) = delete;
  ScopedCom& operator=(const ScopedCom&) = delete;

 private:
  bool owned_ = false;
};

// Decodes `path`, or a rectangle of it, into a premultiplied-RGBA buffer whose
// longest edge is at most `max_edge`.
//
// `allow_embedded` chooses between the two things this file is asked for. A
// grid thumbnail takes the container's embedded copy when there is one, which
// is what makes a folder of phone photographs scroll at all. The full-image
// viewer must not: the embedded copy is a couple of hundred pixels across, so
// taking it would show a blurred square where the photograph should be.
//
// `crop` is a rectangle of the frame's *own* pixels, before its EXIF
// orientation is applied -- the coordinates WIC addresses the file in. It is
// null for the whole frame, which is every thumbnail and the viewer's first
// decode. Working out which rectangle of the file corresponds to the part of
// the upright photograph the reader is looking at is the caller's; see
// `Region::from_upright` in `src/native.rs`, which is where that arithmetic
// lives and where it is tested.
//
// The clip goes *before* the scaler, and that is the whole point of it. A
// reader zoomed into a 48-megapixel photograph is looking at a window's worth
// of it at close to one pixel for one: scaling first would mean decoding all
// 48 megapixels and throwing nine tenths away, which is the memory this exists
// not to spend. Clipped first, the decoder is asked for the bands the
// rectangle covers and the buffer that comes out is the size of the window.
//
// `out_frame_w`, `out_frame_h` and `out_orientation` report the frame itself
// -- what is in the file, whatever was asked for here -- so that a caller
// holding one crop still knows how big the photograph is and which way up.
int32_t DecodeImage(const uint16_t* path,
                    int32_t max_edge,
                    bool allow_embedded,
                    const WICRect* crop,
                    uint8_t** out_pixels,
                    int32_t* out_w,
                    int32_t* out_h,
                    int32_t* out_frame_w,
                    int32_t* out_frame_h,
                    int32_t* out_orientation) {
  if (!path || !out_pixels || !out_w || !out_h) {
    return E_POINTER;
  }
  const wchar_t* wide_path = reinterpret_cast<const wchar_t*>(path);
  *out_pixels = nullptr;
  *out_w = 0;
  *out_h = 0;
  if (out_frame_w) {
    *out_frame_w = 0;
  }
  if (out_frame_h) {
    *out_frame_h = 0;
  }
  if (out_orientation) {
    *out_orientation = 1;
  }

  ScopedCom com(COINIT_MULTITHREADED);

  IWICImagingFactory* factory = nullptr;
  IWICBitmapDecoder* decoder = nullptr;
  IWICBitmapFrameDecode* frame = nullptr;
  IWICBitmapSource* source = nullptr;  // embedded thumbnail, or the full frame
  IWICBitmapClipper* clipper = nullptr;
  IWICBitmapScaler* scaler = nullptr;
  IWICBitmap* upright_from = nullptr;  // see the rotator below
  IWICBitmapFlipRotator* rotator = nullptr;
  IWICFormatConverter* converter = nullptr;
  uint8_t* buffer = nullptr;

  HRESULT hr = CoCreateInstance(CLSID_WICImagingFactory, nullptr,
                                CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&factory));

  if (SUCCEEDED(hr)) {
    hr = factory->CreateDecoderFromFilename(wide_path, nullptr, GENERIC_READ,
                                            WICDecodeMetadataCacheOnDemand,
                                            &decoder);
  }
  if (SUCCEEDED(hr)) {
    hr = decoder->GetFrame(0, &frame);
  }

  unsigned short orientation = 1;
  if (SUCCEEDED(hr)) {
    orientation = ReadOrientation(frame);

    // The frame's own size and which way up it is, reported whatever is asked
    // for below. A caller holding a crop cannot work either out from the
    // pixels it was given, and needs both to ask for the next one.
    UINT frame_w = 0, frame_h = 0;
    if (SUCCEEDED(frame->GetSize(&frame_w, &frame_h))) {
      if (out_frame_w) {
        *out_frame_w = static_cast<int32_t>(frame_w);
      }
      if (out_frame_h) {
        *out_frame_h = static_cast<int32_t>(frame_h);
      }
    }
    if (out_orientation) {
      *out_orientation = static_cast<int32_t>(orientation);
    }

    // Fast path: the container's own embedded thumbnail (the HEIC thumbnail
    // item, the JPEG EXIF thumb). This is the whole reason a folder of phone
    // photographs scrolls at all.
    IWICBitmapSource* thumb = nullptr;
    if (allow_embedded && SUCCEEDED(frame->GetThumbnail(&thumb)) &&
        thumb != nullptr) {
      source = thumb;  // takes ownership of the ref
    } else {
      frame->AddRef();
      source = frame;  // fall back to the full frame
    }
  }

  // The scaled size: longest edge clamped to target_width.
  UINT sw = 0, sh = 0;
  if (SUCCEEDED(hr)) {
    hr = source->GetSize(&sw, &sh);
  }
  if (SUCCEEDED(hr) && (sw == 0 || sh == 0)) {
    hr = E_FAIL;
  }

  IWICBitmapSource* pipeline = source;

  // Clipped first, so that everything below it -- the scaler's target size,
  // the rotator's cache, the buffer -- is the size of the rectangle rather
  // than the size of the photograph.
  if (SUCCEEDED(hr) && crop != nullptr) {
    WICRect wanted = *crop;
    // Clamped rather than trusted. The caller computes this rectangle from a
    // window and a zoom, and the arithmetic that lands it one pixel outside an
    // 8000-pixel frame is the arithmetic nobody notices until WIC answers
    // E_INVALIDARG and the photograph goes black.
    if (wanted.X < 0) {
      wanted.Width += wanted.X;
      wanted.X = 0;
    }
    if (wanted.Y < 0) {
      wanted.Height += wanted.Y;
      wanted.Y = 0;
    }
    if (wanted.X < static_cast<INT>(sw) && wanted.Y < static_cast<INT>(sh)) {
      if (wanted.X + wanted.Width > static_cast<INT>(sw)) {
        wanted.Width = static_cast<INT>(sw) - wanted.X;
      }
      if (wanted.Y + wanted.Height > static_cast<INT>(sh)) {
        wanted.Height = static_cast<INT>(sh) - wanted.Y;
      }
      // A rectangle that is the whole frame is not worth a clipper, and an
      // empty one is not a rectangle. Either way the pipeline is left alone
      // and the whole frame is decoded, which is a picture rather than a
      // failure.
      const bool whole = wanted.X == 0 && wanted.Y == 0 &&
                         wanted.Width == static_cast<INT>(sw) &&
                         wanted.Height == static_cast<INT>(sh);
      if (wanted.Width > 0 && wanted.Height > 0 && !whole) {
        hr = factory->CreateBitmapClipper(&clipper);
        if (SUCCEEDED(hr)) {
          hr = clipper->Initialize(pipeline, &wanted);
        }
        if (SUCCEEDED(hr)) {
          pipeline = clipper;
          sw = static_cast<UINT>(wanted.Width);
          sh = static_cast<UINT>(wanted.Height);
        }
      }
    }
  }

  if (SUCCEEDED(hr)) {
    UINT tw = sw, th = sh;
    const UINT longest = sw > sh ? sw : sh;
    if (max_edge > 0 && longest > static_cast<UINT>(max_edge)) {
      const double scale = static_cast<double>(max_edge) / longest;
      tw = static_cast<UINT>(sw * scale + 0.5);
      th = static_cast<UINT>(sh * scale + 0.5);
      if (tw < 1) {
        tw = 1;
      }
      if (th < 1) {
        th = 1;
      }
    }

    if (tw != sw || th != sh) {
      hr = factory->CreateBitmapScaler(&scaler);
      if (SUCCEEDED(hr)) {
        hr = scaler->Initialize(pipeline, tw, th,
                                WICBitmapInterpolationModeFant);
      }
      if (SUCCEEDED(hr)) {
        pipeline = scaler;
      }
    }
  }

  if (SUCCEEDED(hr) && orientation != 1) {
    // Everything above, run once into memory before the turn.
    //
    // The rest of this pipeline is pull-based and streams: the format
    // converter asks for the whole image once, the scaler asks the decoder for
    // the bands it needs, and the file is read once. A flip-rotator does not
    // stream, because it cannot -- the first line of a quarter-turned image is
    // a column of the source, so producing it in order means asking for a
    // sliver of every band there is. WIC answers each of those asks by running
    // the source again from the top, and a source that ends in a JPEG decoder
    // means decoding the file again. Once per output line.
    //
    // On this machine that is the difference between 260 ms and nine minutes
    // for the same 26-megapixel photograph: the only thing separating the two
    // is an EXIF orientation of 8 rather than 1. It is not a slow decode, it
    // is the same decode some four thousand times, and while it ran the viewer
    // showed a black screen and "opening" for as long as anyone waited.
    //
    // So the rotator is handed pixels rather than a pipeline. `CacheOnLoad`
    // runs everything above exactly once into memory, which is what the rest
    // of the pipeline was already going to do, and the rotator then reads a
    // buffer it can address in any order it likes. The cost is one transient
    // copy of the scaled image -- at most `max_edge` on its long side, freed
    // before this function returns.
    hr = factory->CreateBitmapFromSource(pipeline, WICBitmapCacheOnLoad,
                                         &upright_from);
    if (SUCCEEDED(hr)) {
      pipeline = upright_from;
      hr = factory->CreateBitmapFlipRotator(&rotator);
    }
    if (SUCCEEDED(hr)) {
      hr = rotator->Initialize(pipeline, ExifToTransform(orientation));
    }
    if (SUCCEEDED(hr)) {
      pipeline = rotator;
    }
  }

  // Premultiplied RGBA: what the engine uploads without touching, so the
  // conversion happens here inside a pass WIC was making anyway.
  if (SUCCEEDED(hr)) {
    hr = factory->CreateFormatConverter(&converter);
  }
  if (SUCCEEDED(hr)) {
    hr = converter->Initialize(pipeline, GUID_WICPixelFormat32bppPRGBA,
                               WICBitmapDitherTypeNone, nullptr, 0.0,
                               WICBitmapPaletteTypeCustom);
  }

  UINT fw = 0, fh = 0;
  if (SUCCEEDED(hr)) {
    hr = converter->GetSize(&fw, &fh);
  }
  if (SUCCEEDED(hr)) {
    const UINT stride = fw * 4;
    const UINT size = stride * fh;
    // Large, short-lived, and given back to Windows rather than to a heap.
    //
    // A full-size decode is tens of megabytes. `malloc` cuts those out of a
    // heap segment and `free` returns them to the heap, not to the system: the
    // segment stays committed, empty and zero, for the life of the process. A
    // reader who opens a dozen photographs leaves a dozen such segments behind
    // -- some hundreds of megabytes of private bytes that never appear in the
    // working set, because nothing in them is ever touched again. That is most
    // of the gap between what this application is holding and what Task
    // Manager says it has.
    //
    // VirtualAlloc has no free list to leave them on. The pages are committed
    // here and released in `album_free`, so the commit charge follows what is
    // actually being held.
    buffer = static_cast<uint8_t*>(
        VirtualAlloc(nullptr, size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE));
    if (!buffer) {
      hr = E_OUTOFMEMORY;
    } else {
      hr = converter->CopyPixels(nullptr, stride, size, buffer);
    }
  }

  if (SUCCEEDED(hr)) {
    *out_pixels = buffer;
    *out_w = static_cast<int32_t>(fw);
    *out_h = static_cast<int32_t>(fh);
    buffer = nullptr;  // ownership handed to the caller
  }

  if (buffer) {
    VirtualFree(buffer, 0, MEM_RELEASE);
  }
  if (converter) {
    converter->Release();
  }
  if (rotator) {
    rotator->Release();
  }
  if (upright_from) {
    upright_from->Release();
  }
  if (scaler) {
    scaler->Release();
  }
  if (clipper) {
    clipper->Release();
  }
  if (source) {
    source->Release();
  }
  if (frame) {
    frame->Release();
  }
  if (decoder) {
    decoder->Release();
  }
  if (factory) {
    factory->Release();
  }

  return static_cast<int32_t>(hr);
}

}  // namespace

extern "C" {

// Decodes a grid thumbnail for `path`, scaled so its longest pre-orientation
// edge is at most `target_width`.
//
// On success returns 0 and fills *out_pixels with a VirtualAlloc'd 32bpp
// premultiplied-RGBA buffer of (*out_w * *out_h * 4) bytes, tightly packed. The
// caller releases it with album_free. Returns a non-zero HRESULT on failure.
//
// `path` is a NUL-terminated UTF-16 string. Spelled as uint16_t rather than
// wchar_t so the signature is the same width everywhere and the Rust
// declaration can be one line rather than two behind a cfg -- wchar_t is 16
// bits here and 32 on the platforms album_native_stub.cc covers.
int32_t album_decode_thumbnail(const uint16_t* path,
                               int32_t target_width,
                               uint8_t** out_pixels,
                               int32_t* out_w,
                               int32_t* out_h) {
  return DecodeImage(path, target_width, /*allow_embedded=*/true,
                     /*crop=*/nullptr, out_pixels, out_w, out_h,
                     /*out_frame_w=*/nullptr, /*out_frame_h=*/nullptr,
                     /*out_orientation=*/nullptr);
}

// The full-image viewer's decode: the frame itself, never the embedded
// thumbnail, and either all of it or one rectangle of it.
//
// `crop_w` or `crop_h` at or below zero asks for the whole frame, which is
// what the viewer wants when it opens a photograph -- the whole picture,
// scaled to the window. Past that the reader zooms, and what they can see is a
// window's worth of a photograph that may be six times the window across. Then
// the rectangle is what is asked for, at close to one pixel for one, and the
// buffer that comes back is the size of the window rather than the size of the
// file. That is the difference between 192 MB and 24 MB for a 48-megapixel
// photograph, and it is the same difference between showing its detail and
// showing a 4096-pixel copy of it stretched.
//
// `crop_x` and `crop_y` are in the frame's own pixels, before orientation.
// See `DecodeImage` above, and `Region::from_upright` in `src/native.rs` for
// where they come from.
//
// Slow -- tens of megapixels for a whole frame -- which is why it runs on a
// thread of its own rather than in the thumbnail pool, where it would hold a
// worker for a second while a screenful of cells waited behind it.
int32_t album_decode_region(const uint16_t* path,
                            int32_t crop_x,
                            int32_t crop_y,
                            int32_t crop_w,
                            int32_t crop_h,
                            int32_t max_edge,
                            uint8_t** out_pixels,
                            int32_t* out_w,
                            int32_t* out_h,
                            int32_t* out_frame_w,
                            int32_t* out_frame_h,
                            int32_t* out_orientation) {
  WICRect crop = {crop_x, crop_y, crop_w, crop_h};
  const bool whole = crop_w <= 0 || crop_h <= 0;
  return DecodeImage(path, max_edge, /*allow_embedded=*/false,
                     whole ? nullptr : &crop, out_pixels, out_w, out_h,
                     out_frame_w, out_frame_h, out_orientation);
}

void album_free(uint8_t* pixels) {
  if (pixels) {
    VirtualFree(pixels, 0, MEM_RELEASE);
  }
}

// Shows the system folder picker and writes the chosen path into `out` as
// NUL-terminated UTF-8. Returns the byte length written, 0 if the user
// cancelled, and -1 on error -- including a buffer too small for the path.
//
// Blocking and modal: it runs its own message loop and does not return until
// the dialog closes. Rust calls it on a thread of its own for that reason, so
// the UI thread keeps drawing frames while the dialog is up. That also settles
// the apartment: the picker wants STA, and the threads the shell already owns
// are not.
int32_t album_pick_folder(char* out, int32_t capacity) {
  if (out == nullptr || capacity <= 0) {
    return -1;
  }
  out[0] = '\0';

  ScopedCom com(COINIT_APARTMENTTHREADED);

  IFileOpenDialog* dialog = nullptr;
  HRESULT hr = CoCreateInstance(CLSID_FileOpenDialog, nullptr,
                                CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&dialog));
  if (FAILED(hr)) {
    return -1;
  }

  int32_t result = -1;
  DWORD options = 0;
  if (SUCCEEDED(dialog->GetOptions(&options))) {
    dialog->SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
  }

  hr = dialog->Show(nullptr);
  if (hr == HRESULT_FROM_WIN32(ERROR_CANCELLED)) {
    result = 0;
  } else if (SUCCEEDED(hr)) {
    IShellItem* item = nullptr;
    if (SUCCEEDED(dialog->GetResult(&item)) && item != nullptr) {
      PWSTR wide = nullptr;
      if (SUCCEEDED(item->GetDisplayName(SIGDN_FILESYSPATH, &wide)) &&
          wide != nullptr) {
        const int bytes = WideCharToMultiByte(CP_UTF8, 0, wide, -1, out,
                                              capacity, nullptr, nullptr);
        // WideCharToMultiByte counts the NUL it wrote; the caller wants the
        // length without it.
        result = bytes > 0 ? bytes - 1 : -1;
        CoTaskMemFree(wide);
      }
      item->Release();
    }
  }

  dialog->Release();
  return result;
}

}  // extern "C"
