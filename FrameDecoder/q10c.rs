//! Converts the decoder's compressed 10-bit planes into linear P010.

use crate::mem::{self, Buffer};
use crate::q10c::Converter;
use crate::video::VideoPlanes;
use crate::{Error, Gpu, Result, VkContext};
use ash::vk;
use fp_media::{PixelLayout, VideoFrame};
use gpu_allocator::MemoryLocation;

pub struct LinearStereo {
    gpu: Gpu,
    converter: Converter,
    planes: Option<VideoPlanes>,
    buffer: Option<Buffer>,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
}

impl LinearStereo {
    pub fn new() -> Result<Self> {
        let gpu = Gpu::headless()?;
        let converter = Converter::new(&gpu)
            .ok_or_else(|| Error::Unsupported("Vulkan Q10C conversion is unavailable".into()))?;
        // SAFETY: the GPU owns the selected queue family and the command pool.
        unsafe {
            let pool = gpu
                .device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(gpu.queue_family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .ctx("create Q10C command pool")?;
            let command = gpu
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .ctx("allocate Q10C command buffer")?[0];
            let fence = gpu
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .ctx("create Q10C fence")?;
            Ok(Self {
                gpu,
                converter,
                planes: None,
                buffer: None,
                pool,
                command,
                fence,
            })
        }
    }

    pub fn read(&mut self, frame: &VideoFrame) -> Result<&mut [u8]> {
        if frame.layout != PixelLayout::Q10c
            || frame.q10c_right().is_none()
            || frame.width % 4 != 0
            || frame.height % 2 != 0
        {
            return Err(Error::Unsupported(
                "Expected two aligned 10-bit views".into(),
            ));
        }
        let gpu = &self.gpu;
        let device = &gpu.device;
        let cmd = self.command;
        let samples = u64::from(frame.width) * u64::from(frame.height);
        let size = 3 * samples;
        if self
            .buffer
            .as_ref()
            .is_some_and(|buffer| buffer.size < size)
        {
            self.buffer.take().unwrap().destroy(gpu);
        }
        if self.buffer.is_none() {
            self.buffer = Some(Buffer::new(
                gpu,
                size,
                vk::BufferUsageFlags::TRANSFER_DST,
                MemoryLocation::GpuToCpu,
                "Q10C readback",
            )?);
        }
        let buffer = self.buffer.as_mut().unwrap();
        // SAFETY: the previous call waited for its fence. This call owns the
        // command buffer, staging memory, plane images and output buffer.
        unsafe {
            device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .ctx("reset Q10C command buffer")?;
            device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .ctx("begin Q10C command buffer")?;
            let mut retired = Vec::new();
            let upload = VideoPlanes::upload(
                &mut self.planes,
                gpu,
                cmd,
                frame,
                &mut retired,
                Some(&self.converter),
                None,
            );
            for image in &mut retired {
                image.destroy(gpu);
            }
            upload?;
            let planes = self.planes.as_ref().unwrap();
            for (image, offset) in planes.images.iter().zip([0, 2 * samples]) {
                let read = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
                let transfer = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
                let written = (
                    vk::PipelineStageFlags2::COMPUTE_SHADER,
                    vk::AccessFlags2::SHADER_WRITE,
                );
                let copy = (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_READ,
                );
                mem::barrier(
                    gpu,
                    cmd,
                    image.image,
                    mem::range(0, 1),
                    read,
                    transfer,
                    written,
                    copy,
                );
                let region = vk::BufferImageCopy::default()
                    .buffer_offset(offset)
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_extent(vk::Extent3D {
                        width: image.extent.width,
                        height: image.extent.height,
                        depth: 1,
                    });
                device.cmd_copy_image_to_buffer(
                    cmd,
                    image.image,
                    transfer,
                    buffer.buffer,
                    &[region],
                );
                mem::barrier(
                    gpu,
                    cmd,
                    image.image,
                    mem::range(0, 1),
                    transfer,
                    read,
                    copy,
                    (
                        vk::PipelineStageFlags2::COMPUTE_SHADER,
                        vk::AccessFlags2::SHADER_READ,
                    ),
                );
            }
            device
                .end_command_buffer(cmd)
                .ctx("end Q10C command buffer")?;
            device.reset_fences(&[self.fence]).ctx("reset Q10C fence")?;
            device
                .queue_submit(
                    gpu.queue,
                    &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                    self.fence,
                )
                .ctx("submit Q10C readback")?;
            device
                .wait_for_fences(&[self.fence], true, u64::MAX)
                .ctx("read Q10C planes")?;
        }
        Ok(&mut buffer.bytes()[..size as usize])
    }
}

impl Drop for LinearStereo {
    fn drop(&mut self) {
        self.gpu.wait_idle();
        if let Some(planes) = self.planes.as_mut() {
            planes.destroy(&self.gpu);
        }
        if let Some(buffer) = self.buffer.as_mut() {
            buffer.destroy(&self.gpu);
        }
        self.converter.destroy(&self.gpu);
        // SAFETY: the GPU is idle and the pool owns the command buffer.
        unsafe {
            self.gpu.device.destroy_fence(self.fence, None);
            self.gpu.device.destroy_command_pool(self.pool, None);
        }
    }
}
