// Copyright 2013 The Flutter Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The desktop entry point.
//!
//! The application itself is the library beside this file, because on Android
//! there is no `main` to be: the Activity owns the process and loads the
//! application as a shared library. Everything that is not "where did the
//! process start" lives in lib.rs.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match album::album_main(args) {
        0 => ExitCode::SUCCESS,
        code => ExitCode::from(code.clamp(1, 255) as u8),
    }
}
