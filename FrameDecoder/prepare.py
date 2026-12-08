#!/usr/bin/env python3
"""Prepare the small FramePlayerX workspace used by the headset decoder."""

from pathlib import Path
import sys
from zipfile import ZipFile

sources, workspace, release, output = map(Path, sys.argv[1:])
workspace.mkdir(parents=True, exist_ok=True)
output.mkdir(parents=True, exist_ok=True)

def update(path, before, after):
    contents = path.read_text()
    if contents.count(before) != 1:
        raise ValueError(f"Unexpected upstream source in {path.name}")
    path.write_text(contents.replace(before, after))

update(workspace / "Cargo.toml", 'members = ["crates/*"]',
       'members = ["crates/fp-core", "crates/fp-ffmpeg-sys", "crates/fp-media", "crates/fp-render", "decoder"]')
decoder = workspace / "decoder"
(decoder / "src").mkdir(parents=True, exist_ok=True)
(decoder / "Cargo.toml").write_bytes((sources / "Cargo.toml").read_bytes())
(decoder / "src/main.rs").unlink(missing_ok=True)
for name in ("lib.rs", "hardware.rs", "movie.rs", "direct.rs"):
    (decoder / "src" / name).write_bytes((sources / name).read_bytes())
update(workspace / "crates/fp-ffmpeg-sys/build.rs", '        "ass",\n', "")
media = workspace / "crates/fp-media/src"
render = workspace / "crates/fp-render/src"
with (media / "lib.rs").open("a") as file:
    file.write("\npub mod frame_photos;\n")
with (render / "lib.rs").open("a") as file:
    file.write("\npub mod frame_photos;\npub mod frame_photos_gpu;\n")
(media / "frame_photos.rs").write_bytes((sources / "media.rs").read_bytes())
(render / "frame_photos.rs").write_bytes((sources / "q10c.rs").read_bytes())
(render / "frame_photos_gpu.rs").write_bytes((sources / "gpu_unpack.rs").read_bytes())
update(media / "input.rs", "            (*fmt).pb = io.as_ptr();", """            if src.streamed() && name == "movie.mov" {
                // The live conversion includes the stream configuration in its CMAF init segment.
                (*fmt).probesize = 2_048;
                (*fmt).max_analyze_duration = 1;
            }
            let format = if src.streamed() && name == "camera.h264" {
                // The camera sends Annex B with SPS/PPS at every restart.
                (*fmt).probesize = 65_536;
                (*fmt).max_analyze_duration = 1;
                ff::av_find_input_format(c"h264".as_ptr())
            } else {
                std::ptr::null()
            };
            (*fmt).pb = io.as_ptr();""")
update(media / "input.rs", """                    cname.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),""", """                    cname.as_ptr(),
                    format,
                    std::ptr::null_mut(),""")
update(media / "mv_hevc.rs", "let second = second.as_ref().unwrap_or(&base);",
       'let second = second.as_ref().ok_or_else(|| crate::Error::Unsupported("Missing second view".into()))?;')
update(media / "mv_hevc.rs", """let right = if (l.width, l.height, l.format) == (r.width, r.height, r.format) {
            right
        } else {
            left
        };""", """if (l.width, l.height, l.format) != (r.width, r.height, r.format) {
            return Err(crate::Error::Unsupported(format!(
                "Mismatched stereo views: {}x{} ({:#x}) and {}x{} ({:#x})",
                l.width, l.height, l.format, r.width, r.height, r.format,
            )));
        }""")
update(media / "mv_hevc.rs", "        if l.format == crate::frame::PIX_FMT_Q10C {",
       """        if l.format == crate::frame::PIX_FMT_SHARED {
            return crate::frame_photos::pair_shared(out.as_ptr(), left.as_ptr(), right.as_ptr());
        }
        if l.format == crate::frame::PIX_FMT_Q10C {""")
update(media / "decode.rs", """        if self.paired.is_some() {
            return;
        }
        #[cfg(target_os = "linux")]
        if let Some(n) = self.native.as_mut() {
            n.dec.share_frames();
        }""", """        if let Some(p) = self.paired.as_mut() {
            p.inner().share_frames();
            return;
        }
        #[cfg(target_os = "linux")]
        if let Some(n) = self.native.as_mut() {
            n.dec.share_frames();
        }""")
update(media / "v4l2.rs", "            let lend = if share { MAX_LENT } else { 0 };",
       """            // Frame Photos borrows both capture buffers for each reordered
            // stereo picture, plus the displayed pair and its successor.
            let lend = if share { MAX_LENT + 8 } else { 0 };""")
update(media / "frame.rs", "    pub fn shared(&self) -> Option<&SharedPicture> {",
       """    pub fn shared_right(&self) -> Option<&SharedPicture> {
        // The shared stereo adapter stores the right Lent in AVFrame::buf[1].
        let frame = unsafe { self.frame.as_ref() }?;
        lent(frame)?;
        let entry = unsafe { frame.buf[1].as_ref() }?;
        let right = unsafe { (entry.data as *const Lent).as_ref() }?;
        Some(&right.picture)
    }

    pub fn shared(&self) -> Option<&SharedPicture> {""")
update(render / "video.rs", "let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::STORAGE;",
       "let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC;")
update(render / "gpu.rs", "    pub entry: ash::Entry,", """    pub entry: ash::Entry,
    pub(crate) owns_device: bool,
    pub(crate) device_alive: bool,""")
update(render / "gpu.rs", "        Ok(Gpu {\n            entry,", """        Ok(Gpu {
            entry,
            owns_device: true,
            device_alive: true,""")
update(render / "gpu.rs", """        self.wait_idle();
        // SAFETY: all resources were destroyed by their owners; the
        // allocator must go before the device, the device before the instance.
        unsafe {
            ManuallyDrop::drop(&mut self.allocator);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }""", """        if !self.device_alive {
            return;
        }
        if self.owns_device {
            self.wait_idle();
        }
        // SAFETY: callers retired all resources belonging to this allocator.
        unsafe {
            ManuallyDrop::drop(&mut self.allocator);
            if self.owns_device {
                self.device.destroy_device(None);
                self.instance.destroy_instance(None);
            }
        }""")
update(render / "q10c.rs", """        let packed = dovi
            .filter""", """        self.record_with_layout(gpu, cmd, pictures, outputs, dovi, false)
    }

    pub(crate) fn record_after_sampling(
        &self,
        gpu: &Gpu,
        cmd: vk::CommandBuffer,
        picture: &mut Picture,
        outputs: &[Image],
        sampled: bool,
    ) {
        self.record_with_layout(gpu, cmd, &mut [(picture, 0)], outputs, None, sampled);
    }

    fn record_with_layout(
        &self,
        gpu: &Gpu,
        cmd: vk::CommandBuffer,
        pictures: &mut [(&mut Picture, u32)],
        outputs: &[Image],
        dovi: Option<&Dovi>,
        sampled: bool,
    ) -> bool {
        let packed = dovi
            .filter""")
update(render / "q10c.rs", """        for o in outputs {
            mem::barrier(
                gpu,
                cmd,
                o.image,
                mem::range(0, 1),
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::GENERAL,
                mem::TOP,
                compute_write,""", """        let (layout, source) = if sampled {
            (vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, mem::SHADER_READ)
        } else {
            (vk::ImageLayout::UNDEFINED, mem::TOP)
        };
        for o in outputs {
            mem::barrier(
                gpu,
                cmd,
                o.image,
                mem::range(0, 1),
                layout,
                vk::ImageLayout::GENERAL,
                source,
                compute_write,""")

with ZipFile(release) as archive:
    sections = [
        "Steam Frame media helper",
        "Uses decoder and rendering code from FramePlayerX v0.22.0.\n"
        "https://github.com/remotesojourner/frameplayerx/tree/v0.22.0\n"
        "The hardware directory holds replaceable FFmpeg libraries built from the pinned source. "
        "The helper and Vulkan bridge use the same in-process media module.",
        "Frame Photos media helper licence\n\n" + (sources / "LICENSE").read_text().strip(),
    ]
    for filename in ("NOTICE", "LICENSE"):
        sections.append(archive.read(f"frameplayerx/{filename}").decode().strip())
    for filename in ("rust-crates.txt", "rust-crates-extra.txt"):
        sections.append(archive.read(f"frameplayerx/licenses/{filename}").decode().strip())
    (output / "NOTICES.txt").write_text("\n\n".join(sections) + "\n", encoding="utf-8")
