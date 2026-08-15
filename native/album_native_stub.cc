// The album's native layer on the platforms that do not have one.
//
// Every one of these is a Windows API -- WIC for the two decodes,
// IFileOpenDialog for the picker -- and none has a portable stand-in worth
// writing here. The
// symbols exist so the target still links; the Rust side reads the failure and
// shows an empty album, which is also what it does when a folder holds no
// photographs.
//
// The host is Windows-only today anyway (see the README's known limitations),
// so nothing reaches this file yet. It is here so that the day the host is not,
// this example is a Rust problem rather than a link error.

#include <cstdint>

namespace {

int32_t NoDecoder(uint8_t** out_pixels, int32_t* out_w, int32_t* out_h) {
  if (out_pixels) {
    *out_pixels = nullptr;
  }
  if (out_w) {
    *out_w = 0;
  }
  if (out_h) {
    *out_h = 0;
  }
  return -1;
}

}  // namespace

extern "C" {

int32_t album_decode_thumbnail(const uint16_t* path,
                               int32_t target_width,
                               uint8_t** out_pixels,
                               int32_t* out_w,
                               int32_t* out_h) {
  return NoDecoder(out_pixels, out_w, out_h);
}

int32_t album_decode_full(const uint16_t* path,
                          int32_t max_edge,
                          uint8_t** out_pixels,
                          int32_t* out_w,
                          int32_t* out_h) {
  return NoDecoder(out_pixels, out_w, out_h);
}

void album_free(uint8_t* pixels) {}

int32_t album_pick_folder(char* out, int32_t capacity) {
  if (out != nullptr && capacity > 0) {
    out[0] = '\0';
  }
  return -1;
}

}  // extern "C"
