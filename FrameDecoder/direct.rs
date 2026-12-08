//! In-process V4L2 reader used by the optional Vulkan texture bridge.

use crate::movie::{LiveMovie, Movie};
use fp_core::ByteSource;
use fp_media::frame::{Matrix, PixelLayout, SharedPicture, VideoFrame};
use fp_media::frame_photos::MovieDecoder;
use fp_render::frame_photos_gpu::{StereoUnpacker, VulkanHandles};
use std::ffi::{CStr, c_char};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;

struct Decoded {
    frame: VideoFrame,
    decode_us: u64,
    demux_us: u64,
}

pub struct Reader {
    stop: Arc<AtomicBool>,
    demand: mpsc::SyncSender<()>,
    frames: mpsc::Receiver<Option<Decoded>>,
    requested: bool,
    stereo: bool,
    prefetch: bool,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[repr(C)]
pub struct Surface {
    descriptor: i32,
    stride: u32,
    rows: u32,
    capacity: u64,
    chroma_offset: u64,
    id: u64,
}

impl From<&SharedPicture> for Surface {
    fn from(frame: &SharedPicture) -> Self {
        Self {
            descriptor: frame.fd,
            stride: frame.stride,
            rows: frame.rows,
            capacity: frame.len as u64,
            chroma_offset: frame.uv_offset as u64,
            id: frame.buffer,
        }
    }
}

#[repr(C)]
pub struct Picture {
    handle: *mut VideoFrame,
    pts: f64,
    width: u32,
    height: u32,
    depth: u32,
    eyes: u32,
    decode_us: u64,
    demux_us: u64,
    left: Surface,
    right: Surface,
}

/// Starts decoding on a worker. A null return is an invalid setup request.
///
/// # Safety
/// `token` must point to a readable, null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_reader_open(
    port: u16,
    length: u64,
    token: *const c_char,
    track: i32,
    start: f64,
    end: f64,
    mode: i32,
) -> *mut Reader {
    let (hdr, stereo, camera) = match mode {
        0 => (false, true, false),
        1 => (true, true, false),
        2 => (false, false, false),
        3 => (true, false, false),
        4 if length == 0 => (false, false, true),
        _ => return std::ptr::null_mut(),
    };
    let end = if camera { f64::MAX } else { end };
    if token.is_null() || !start.is_finite() || start < 0.0 || !end.is_finite() || start >= end {
        return std::ptr::null_mut();
    }
    let Ok(token) = (unsafe { CStr::from_ptr(token) }).to_str() else {
        return std::ptr::null_mut();
    };
    let (demand, requests) = mpsc::sync_channel(1);
    let (decoded, frames) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let source: std::io::Result<Arc<dyn ByteSource>> = if length == 0 {
        LiveMovie::new(port, token, Arc::clone(&stop))
            .map(|movie| Arc::new(movie) as Arc<dyn ByteSource>)
    } else {
        Movie::new(port, length, token).map(|movie| Arc::new(movie) as Arc<dyn ByteSource>)
    };
    let Ok(source) = source else {
        return std::ptr::null_mut();
    };
    let interrupted = Arc::clone(&stop);
    let diagnostics = std::env::var_os("FRAME_PHOTOS_GPU_DIAGNOSTICS").is_some();
    let worker = std::thread::Builder::new()
        .name("video hardware decoder".into())
        .spawn(move || {
            let mut reader = match MovieDecoder::with_buffers(
                source,
                usize::try_from(track).ok(),
                start,
                Arc::clone(&interrupted),
                true,
                stereo,
                camera,
            ) {
                Ok(reader) => reader,
                Err(error) => {
                    if diagnostics {
                        eprintln!("Direct video initialisation: {error:#}");
                    }
                    return;
                }
            };
            // Decode on demand so displayed frames leave V4L2 room for its
            // reference and reorder buffers.
            while requests.recv().is_ok() && !interrupted.load(Ordering::Acquire) {
                let started = Instant::now();
                match reader.next_frame_with_demux_time() {
                    Ok((Some(frame), demux_us)) if frame.pts < end => {
                        let decode_us = started.elapsed().as_micros() as u64;
                        let compatible = match frame.layout {
                            PixelLayout::Nv12 => !hdr,
                            PixelLayout::Q10c => !camera,
                            _ => false,
                        };
                        if !compatible
                            || frame.shared().is_none()
                            || (stereo && frame.shared_right().is_none())
                            || (!hdr
                                && (frame.color.matrix != Matrix::Bt709 || frame.color.full_range))
                        {
                            if diagnostics {
                                eprintln!(
                                    "Direct video frame at {:.3}: incompatible capture surface",
                                    frame.pts
                                );
                            }
                            return;
                        }
                        if decoded
                            .send(Some(Decoded {
                                frame,
                                decode_us,
                                demux_us,
                            }))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(_) => {
                        let _ = decoded.send(None);
                        return;
                    }
                    Err(error) => {
                        if diagnostics {
                            eprintln!("Direct video decoding: {error:#}");
                        }
                        return;
                    }
                }
            }
        });
    if worker.is_err() {
        return std::ptr::null_mut();
    }
    Box::into_raw(Box::new(Reader {
        stop,
        demand,
        frames,
        requested: false,
        stereo,
        // Offline mono HDR releases capture surfaces after unpacking. Keep one
        // decoded frame ahead of the render thread without adding a live queue
        // or holding extra NV12 display or stereo reference surfaces.
        prefetch: length != 0 && hdr && !stereo,
    }))
}

/// Returns 1 for a frame, 0 while waiting, 2 at end of stream, or -1 on error.
///
/// # Safety
/// A non-null reader belongs to the caller, which must supply writable output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_reader_next(reader: *mut Reader, out: *mut Picture) -> i32 {
    let Some(reader) = (unsafe { reader.as_mut() }) else {
        return -1;
    };
    if out.is_null() {
        return -1;
    }
    match reader.frames.try_recv() {
        Ok(Some(Decoded {
            frame,
            decode_us,
            demux_us,
        })) => {
            reader.requested = reader.prefetch && reader.demand.try_send(()).is_ok();
            let left = Surface::from(frame.shared().unwrap());
            let right = if reader.stereo {
                Surface::from(frame.shared_right().unwrap())
            } else {
                Surface::from(frame.shared().unwrap())
            };
            let eyes = if reader.stereo { 2 } else { 1 };
            let picture = Picture {
                pts: frame.pts,
                width: frame.width / eyes,
                height: frame.height,
                depth: if frame.layout == PixelLayout::Q10c {
                    10
                } else {
                    8
                },
                eyes,
                decode_us,
                demux_us,
                left,
                right,
                handle: Box::into_raw(Box::new(frame)),
            };
            // SAFETY: the caller supplies a writable output, which now owns the frame.
            unsafe { out.write(picture) };
            1
        }
        Ok(None) => 2,
        Err(mpsc::TryRecvError::Empty) if reader.requested => 0,
        Err(mpsc::TryRecvError::Empty) => {
            if reader.demand.try_send(()).is_err() {
                return -1;
            }
            reader.requested = true;
            0
        }
        Err(mpsc::TryRecvError::Disconnected) => -1,
    }
}

/// # Safety
/// A non-null reader came from `frame_gpu_reader_open` and is released once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_reader_close(reader: *mut Reader) {
    if !reader.is_null() {
        // SAFETY: caller transfers the owned pointer.
        drop(unsafe { Box::from_raw(reader) });
    }
}

/// # Safety
/// A non-null frame came from `frame_gpu_reader_next` and is released once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_picture_release(handle: *mut VideoFrame) {
    if !handle.is_null() {
        // SAFETY: caller transfers the owned pointer after GPU usage ends.
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// # Safety
/// The caller supplies live handles from one Vulkan device with the required features.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_q10c_new(handles: *const VulkanHandles) -> *mut StereoUnpacker {
    let Some(handles) = (unsafe { handles.as_ref() }) else {
        return std::ptr::null_mut();
    };
    match unsafe { StereoUnpacker::new(handles) } {
        Ok(unpacker) => Box::into_raw(Box::new(unpacker)),
        Err(error) => {
            if std::env::var_os("FRAME_PHOTOS_GPU_DIAGNOSTICS").is_some() {
                eprintln!("Direct 10-bit video initialisation: {error:#}");
            }
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// `picture` owns the decoder surfaces until GPU completion. `command`
/// is recording, and `images` holds four writable Vulkan image handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_q10c_record(
    unpacker: *mut StereoUnpacker,
    command: u64,
    picture: *const Picture,
    images: *mut [u64; 4],
) -> i32 {
    let (Some(unpacker), Some(picture), Some(images)) = (
        unsafe { unpacker.as_mut() },
        unsafe { picture.as_ref() },
        unsafe { images.as_mut() },
    ) else {
        return 0;
    };
    if !(1..=2).contains(&picture.eyes) {
        return 0;
    }
    let Some(frame) = (unsafe { picture.handle.as_ref() }) else {
        return 0;
    };
    let Some(left) = frame.shared() else {
        return 0;
    };
    let surfaces = if picture.eyes == 1 {
        [left, left]
    } else if let Some(right) = frame.shared_right() {
        [left, right]
    } else {
        return 0;
    };
    match unsafe {
        unpacker.record(
            command,
            picture.width,
            picture.height,
            &surfaces[..picture.eyes as usize],
        )
    } {
        Ok(handles) => {
            *images = handles;
            1
        }
        Err(error) => {
            if std::env::var_os("FRAME_PHOTOS_GPU_DIAGNOSTICS").is_some() {
                eprintln!("Direct 10-bit video conversion: {error:#}");
            }
            0
        }
    }
}

/// # Safety
/// The caller owns the non-null pointer and the last conversion has completed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_q10c_retire_capture_buffers(unpacker: *mut StereoUnpacker) {
    if let Some(unpacker) = unsafe { unpacker.as_mut() } {
        unpacker.retire_capture_buffers();
    }
}

/// # Safety
/// A non-null pointer is owned by the caller. GPU use must have ended.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_gpu_q10c_free(unpacker: *mut StereoUnpacker, device_alive: i32) {
    if !unpacker.is_null() {
        let mut unpacker = unsafe { Box::from_raw(unpacker) };
        if device_alive == 0 {
            unpacker.device_destroyed();
        }
    }
}
