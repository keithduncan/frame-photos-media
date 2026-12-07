//! FFmpeg-linked media interface for the Steam Frame executable and Vulkan bridge.

mod direct;
mod hardware;
mod movie;

use std::ffi::{CStr, c_char, c_int};

#[link(name = "frame_media_frontends", kind = "static")]
unsafe extern "C" {
    fn frame_media_probe(argc: c_int, argv: *mut *mut c_char) -> c_int;
    fn frame_media_transcode(argc: c_int, argv: *mut *mut c_char) -> c_int;
}

/// Dispatches a media operation in the short-lived helper process.
///
/// # Safety
/// `argv` is a writable C `main` argument vector. Its first `argc` entries
/// point to readable, NUL-terminated strings, followed by a null entry.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_photos_media_main(argc: c_int, argv: *mut *mut c_char) -> c_int {
    if argc < 2 || argv.is_null() {
        eprintln!("Usage: frame-photos-media hardware|probe|transcode ...");
        return 2;
    }
    // SAFETY: guaranteed by the executable passing its C argument vector.
    let arguments = unsafe { std::slice::from_raw_parts_mut(argv, argc as usize) };
    let operation = unsafe { CStr::from_ptr(arguments[1]) }.to_bytes();
    match operation {
        b"probe" | b"transcode" => {
            let entry = if operation == b"probe" {
                frame_media_probe
            } else {
                frame_media_transcode
            };
            // Keep argv[0] as the executable name and skip our subcommand.
            arguments[1] = arguments[0];
            unsafe { entry(argc - 1, argv.add(1)) }
        }
        b"hardware" => {
            let result = arguments[2..]
                .iter()
                .map(|&argument| unsafe { CStr::from_ptr(argument) }.to_str())
                .collect::<Result<Vec<_>, _>>();
            let result = match result {
                Ok(arguments) => hardware::run(&arguments),
                Err(error) => Err(error.into()),
            };
            if let Err(error) = result {
                eprintln!("V4L2 MV-HEVC: {error}");
                return 1;
            }
            0
        }
        _ => {
            eprintln!("Unknown Frame Photos media operation.");
            2
        }
    }
}
