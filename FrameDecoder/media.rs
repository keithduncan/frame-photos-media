//! Adapter from the FramePlayerX packet decoder to Frame Photos' media clock.

use crate::decode::{Decoder, Frame, HwDecode, Packet};
use crate::frame::{FrameConverter, VideoFrame};
use crate::input::Input;
use crate::{Error, Result};
use fp_core::ByteSource;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

pub struct MovieDecoder {
    input: Input,
    index: usize,
    decoder: Decoder,
    frame: Frame,
    converter: FrameConverter,
    packet: Packet,
    pending: bool,
    draining: bool,
    drained: bool,
    position: f64,
    camera_frames: Option<u64>,
}

impl MovieDecoder {
    pub fn open(
        source: Arc<dyn ByteSource>,
        index: Option<usize>,
        position: f64,
        stereo: bool,
    ) -> Result<Self> {
        Self::with_buffers(
            source,
            index,
            position,
            Arc::new(AtomicBool::new(false)),
            false,
            stereo,
            false,
        )
    }

    pub fn with_buffers(
        source: Arc<dyn ByteSource>,
        index: Option<usize>,
        position: f64,
        interrupted: Arc<AtomicBool>,
        shared: bool,
        stereo: bool,
        camera: bool,
    ) -> Result<Self> {
        let growing = source.streamed();
        let format = if camera { "camera.h264" } else { "movie.mov" };
        let mut input = Input::open(source, format, Arc::clone(&interrupted))?;
        let index = index
            .or_else(|| input.best_stream(fp_ffmpeg_sys::AVMEDIA_TYPE_VIDEO))
            .ok_or(Error::NoStream("video"))?;
        let stream = *input.streams().get(index).ok_or(Error::NoStream("video"))?;
        let multiview = crate::mv_hevc::stream(&input, index);
        if stereo && !multiview {
            return Err(Error::Unsupported(
                "Expected a tagged MV-HEVC stream".into(),
            ));
        }
        if !stereo {
            // SAFETY: the selected stream belongs to the open input.
            let codec = unsafe { (*(*stream).codecpar).codec_id };
            if camera && codec != fp_ffmpeg_sys::AV_CODEC_ID_H264 {
                return Err(Error::Unsupported("Expected an AVC camera stream".into()));
            }
            if multiview
                || !matches!(
                    codec,
                    fp_ffmpeg_sys::AV_CODEC_ID_H264
                        | fp_ffmpeg_sys::AV_CODEC_ID_HEVC
                        | fp_ffmpeg_sys::AV_CODEC_ID_AV1
                )
            {
                return Err(Error::Unsupported(
                    "Expected an AVC, HEVC or AV1 mono stream".into(),
                ));
            }
        }
        if growing {
            input.start_at(position);
        } else if position > 0.0 {
            input.seek(position)?;
        }
        // The renderer can unpack the Frame's 10-bit Q10C capture buffers.
        crate::decode::set_hevc_10bit_hardware(true);
        crate::decode::set_shared_frames(shared);
        let mut decoder = Decoder::open(&input, index, HwDecode::Auto)?;
        decoder.set_interrupt(interrupted);
        if shared {
            decoder.share_frames();
        }
        let result = Self {
            input,
            index,
            decoder,
            frame: Frame::new(),
            converter: FrameConverter::default(),
            packet: Packet::new(),
            pending: false,
            draining: false,
            drained: false,
            position,
            camera_frames: camera.then_some(0),
        };
        result.require_hardware()?;
        Ok(result)
    }

    fn require_hardware(&self) -> Result<()> {
        if self.decoder.hardware {
            return Ok(());
        }
        Err(Error::Unsupported(
            self.decoder
                .hardware_error
                .clone()
                .unwrap_or_else(|| format!("{} is unavailable in hardware", self.decoder.name)),
        ))
    }

    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        self.decode_next(None)
    }

    pub fn next_frame_with_demux_time(&mut self) -> Result<(Option<VideoFrame>, u64)> {
        let mut elapsed = Duration::ZERO;
        let frame = self.decode_next(Some(&mut elapsed))?;
        Ok((frame, elapsed.as_micros() as u64))
    }

    fn decode_next(&mut self, mut demux: Option<&mut Duration>) -> Result<Option<VideoFrame>> {
        loop {
            if !self.pending && !self.draining {
                loop {
                    let started = demux.is_some().then(Instant::now);
                    let available = self.input.read(self.packet.as_ptr())?;
                    if let (Some(started), Some(elapsed)) = (started, demux.as_deref_mut()) {
                        *elapsed += started.elapsed();
                    }
                    if !available {
                        break;
                    }
                    if self.packet.stream_index() == self.index {
                        self.pending = true;
                        break;
                    }
                    self.packet.unref();
                }
                self.draining = !self.pending;
            }
            if self.pending && self.decoder.send(self.packet.as_ptr())? {
                self.pending = false;
                self.packet.unref();
            }
            if self.draining && !self.drained && self.decoder.send(std::ptr::null())? {
                self.drained = true;
            }
            let received = self.decoder.receive(&mut self.frame)?;
            // The upstream decoder can switch to software mid-stream. Let
            // Frame Photos resume through its own software decoder in that case.
            self.require_hardware()?;
            match received {
                Some(true) => {
                    let pts = if let Some(count) = &mut self.camera_frames {
                        let next = *count as f64 / 30.0;
                        *count += 1;
                        next
                    } else {
                        self.decoder
                            .frame_time(&self.frame)
                            .filter(|time| time.is_finite())
                            .ok_or_else(|| {
                                Error::Unsupported("Missing presentation timestamp".into())
                            })?
                    };
                    if pts + 0.000_001 >= self.position {
                        let frame = self.converter.convert(self.frame.take_raw(), pts, 0.0, 0)?;
                        return Ok(Some(frame));
                    }
                }
                Some(false) => return Ok(None),
                None => {}
            }
        }
    }
}

/// Retains both loaned V4L2 buffers rather than copying or repacking the eyes.
pub(crate) unsafe fn pair_shared(
    out: *mut fp_ffmpeg_sys::AVFrame,
    left: *const fp_ffmpeg_sys::AVFrame,
    right: *const fp_ffmpeg_sys::AVFrame,
) -> Result<()> {
    use fp_ffmpeg_sys as ff;
    // SAFETY: the stereo decoder passes valid frames of the same size/format.
    unsafe {
        if left == right || (*left).buf[0].is_null() || (*right).buf[0].is_null() {
            return Err(Error::Unsupported("Missing shared stereo view".into()));
        }
        ff::av_frame_unref(out);
        crate::check(ff::av_frame_ref(out, left), "shared left eye")?;
        (*out).buf[1] = ff::av_buffer_ref((*right).buf[0]);
        if (*out).buf[1].is_null() {
            ff::av_frame_unref(out);
            return Err(Error::Unsupported("Could not retain the right eye".into()));
        }
        (*out).width *= 2;
    }
    Ok(())
}
