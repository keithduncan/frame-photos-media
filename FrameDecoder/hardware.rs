use crate::movie::Movie;
use fp_core::ByteSource;
use fp_ffmpeg_sys as ff;
use fp_media::frame::{ColorInfo, Matrix, PixelLayout, VideoFrame};
use fp_media::frame_photos::MovieDecoder;
use fp_render::frame_photos::LinearStereo;
use std::error::Error;
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::sync::{Arc, Mutex};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

type Planes = [*const u8; 4];
type Strides = [i32; 4];

struct Scale {
    context: *mut ff::SwsContext,
    key: Option<(u32, u32, ff::AVPixelFormat, ColorInfo)>,
    width: i32,
    height: i32,
    eyes: u32,
    image: Vec<u8>,
}

impl Scale {
    fn new(width: i32, height: i32, stereo: bool) -> Result<Self> {
        let eyes = if stereo { 2 } else { 1 };
        if !(2..=16384).contains(&width)
            || !(2..=8192).contains(&height)
            || width % (2 * eyes as i32) != 0
            || height % 2 != 0
        {
            return Err("Invalid video output dimensions".into());
        }
        let pixels = width as usize * height as usize;
        Ok(Self {
            context: std::ptr::null_mut(),
            key: None,
            width,
            height,
            eyes,
            image: vec![0; pixels * 3 / 2 + 64],
        })
    }

    fn nv12(
        &mut self,
        frame: &VideoFrame,
        format: ff::AVPixelFormat,
        planes: Planes,
        strides: Strides,
        sample_bytes: u32,
    ) -> Result<&[u8]> {
        if frame.width % (2 * self.eyes) != 0 || frame.height % 2 != 0 {
            return Err("Unaligned dimensions for video conversion".into());
        }
        if frame.width as i32 == self.width
            && frame.height as i32 == self.height
            && frame.color.matrix == Matrix::Bt709
            && !frame.color.full_range
            && matches!(format, ff::AV_PIX_FMT_NV12 | ff::AV_PIX_FMT_P010LE)
        {
            let width = self.width as usize;
            let height = self.height as usize;
            let (y, uv) = self.image[..width * height * 3 / 2].split_at_mut(width * height);
            for (output, plane, stride) in [(y, planes[0], strides[0]), (uv, planes[1], strides[1])]
            {
                let bytes_per_row = width * sample_bytes as usize;
                if stride < bytes_per_row as i32 {
                    return Err("Invalid hardware video stride".into());
                }
                for (row, dest) in output.chunks_exact_mut(width).enumerate() {
                    // SAFETY: each supplied plane contains all of its rows at
                    // this stride, and each row includes every visible sample.
                    let source = unsafe {
                        std::slice::from_raw_parts(plane.add(row * stride as usize), bytes_per_row)
                    };
                    if format == ff::AV_PIX_FMT_NV12 {
                        dest.copy_from_slice(source);
                    } else {
                        // P010 places the ten sample bits in the high bits of
                        // a little-endian word. Take the high byte directly.
                        for (value, sample) in dest.iter_mut().zip(source.chunks_exact(2)) {
                            *value = sample[1];
                        }
                    }
                }
            }
            return Ok(&self.image[..width * height * 3 / 2]);
        }
        let key = (frame.width, frame.height, format, frame.color);
        // SAFETY: the caller supplies valid pictures and strides for the declared
        // format. The output allocation holds NV12 views at the requested size.
        unsafe {
            if self.key != Some(key) {
                self.context = ff::sws_getCachedContext(
                    self.context,
                    (frame.width / self.eyes) as i32,
                    frame.height as i32,
                    format,
                    self.width / self.eyes as i32,
                    self.height,
                    ff::AV_PIX_FMT_NV12,
                    ff::SWS_BICUBIC as i32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                if self.context.is_null() {
                    return Err("Cannot configure NV12 conversion".into());
                }
                let matrix = match frame.color.matrix {
                    Matrix::Bt709 => ff::SWS_CS_ITU709,
                    Matrix::Bt601 => ff::SWS_CS_ITU601,
                    Matrix::Bt2020 => ff::SWS_CS_BT2020,
                };
                if ff::sws_setColorspaceDetails(
                    self.context,
                    ff::sws_getCoefficients(matrix as i32),
                    i32::from(frame.color.full_range),
                    ff::sws_getCoefficients(ff::SWS_CS_ITU709 as i32),
                    0,
                    0,
                    1 << 16,
                    1 << 16,
                ) < 0
                {
                    return Err("Cannot configure video colour conversion".into());
                }
                self.key = Some(key);
            }
            let pixels = self.width as usize * self.height as usize;
            for eye in 0..self.eyes {
                let input_offset = (eye * frame.width / self.eyes * sample_bytes) as usize;
                let chroma_offset = if format == ff::AV_PIX_FMT_YUV420P {
                    input_offset / 2
                } else {
                    input_offset
                };
                let input = [
                    planes[0].add(input_offset),
                    planes[1].add(chroma_offset),
                    if planes[2].is_null() {
                        planes[2]
                    } else {
                        planes[2].add(chroma_offset)
                    },
                    std::ptr::null(),
                ];
                let output_offset = eye as usize * self.width as usize / self.eyes as usize;
                let output = [
                    self.image.as_mut_ptr().add(output_offset),
                    self.image.as_mut_ptr().add(pixels + output_offset),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ];
                if ff::sws_scale(
                    self.context,
                    input.as_ptr(),
                    strides.as_ptr(),
                    0,
                    frame.height as i32,
                    output.as_ptr(),
                    [self.width, self.width, 0, 0].as_ptr(),
                ) != self.height
                {
                    return Err("Incomplete NV12 frame".into());
                }
            }
            Ok(&self.image[..pixels * 3 / 2])
        }
    }
}

impl Drop for Scale {
    fn drop(&mut self) {
        // SAFETY: this context belongs to this scaler.
        unsafe { ff::sws_freeContext(self.context) };
    }
}

#[derive(Default)]
struct GrowingMovie {
    offset: Mutex<u64>,
}

impl ByteSource for GrowingMovie {
    fn size(&self) -> Option<u64> {
        None
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let mut position = self.offset.lock().unwrap();
        if offset != *position {
            return Err(io::Error::other(
                "A live conversion can only be read in order",
            ));
        }
        let count = io::stdin().lock().read(buffer)?;
        *position += count as u64;
        Ok(count)
    }

    fn describe(&self) -> String {
        "Frame Photos live conversion".into()
    }

    fn streamed(&self) -> bool {
        true
    }
}

pub fn run(arguments: &[&str]) -> Result<()> {
    let [port, length, track, position, width, height, mode @ ..] = arguments else {
        return Err("Expected movie port, length, track, time and output dimensions".into());
    };
    let stereo = match mode {
        [] | ["stereo" | "stereo-live"] => true,
        ["mono"] => false,
        _ => return Err("Expected mono or stereo video layout".into()),
    };
    let movie: Arc<dyn ByteSource> = if mode == ["stereo-live"] {
        Arc::new(GrowingMovie::default())
    } else {
        let mut bearer = String::new();
        io::stdin().lock().take(128).read_line(&mut bearer)?;
        Arc::new(Movie::new(
            port.parse()?,
            length.parse()?,
            bearer.trim_end(),
        )?)
    };
    let mut scale = Scale::new(width.parse()?, height.parse()?, stereo)?;
    let track = if *track == "-" {
        None
    } else {
        Some(track.parse()?)
    };
    let mut decoder = MovieDecoder::open(movie, track, position.parse()?, stereo)?;
    let mut linear = None;
    let mut output = BufWriter::with_capacity(64 * 1024, io::stdout().lock());
    while let Some(frame) = decoder.next_frame()? {
        let image = if frame.layout == PixelLayout::Q10c {
            if linear.is_none() {
                linear = Some(LinearStereo::new()?);
            }
            let data = linear.as_mut().unwrap().read(&frame)?;
            let stride = frame.width as i32 * 2;
            let uv = frame.width as usize * frame.height as usize * 2;
            scale.nv12(
                &frame,
                ff::AV_PIX_FMT_P010LE,
                [
                    data.as_ptr(),
                    data[uv..].as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                ],
                [stride, stride, 0, 0],
                2,
            )?
        } else {
            let format = match frame.layout {
                PixelLayout::Nv12 => ff::AV_PIX_FMT_NV12,
                PixelLayout::P010 => ff::AV_PIX_FMT_P010LE,
                PixelLayout::I420 { bits: 8 } => ff::AV_PIX_FMT_YUV420P,
                _ => return Err("Unexpected hardware pixel format".into()),
            };
            let planes = frame.planes();
            if planes.len() < 2 || planes.iter().any(|plane| plane.data.is_empty()) {
                return Err("Missing hardware image planes".into());
            }
            let mut data = [std::ptr::null(); 4];
            let mut strides = [0; 4];
            for (index, plane) in planes.iter().enumerate() {
                data[index] = plane.data.as_ptr();
                strides[index] = plane.stride.try_into()?;
            }
            scale.nv12(
                &frame,
                format,
                data,
                strides,
                frame.layout.bytes_per_sample(),
            )?
        };
        output.write_all(&frame.pts.to_le_bytes())?;
        output.write_all(image)?;
        output.flush()?;
    }
    Ok(())
}
