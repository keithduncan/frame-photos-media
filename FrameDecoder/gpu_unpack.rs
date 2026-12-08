//! Records the Q10C conversion on the game's Vulkan device, without readback.

use crate::mem::Image;
use crate::q10c::{Converter, Geometry, Picture};
use crate::{Error, Gpu, Result};
use ash::vk::{self, Handle};
use fp_media::frame::SharedPicture;
use gpu_allocator::vulkan::{Allocator, AllocatorCreateDesc};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::Mutex;

#[repr(C)]
pub struct VulkanHandles {
    pub instance: u64,
    pub physical: u64,
    pub device: u64,
    pub queue: u64,
    pub instance_proc: u64,
    pub device_proc: u64,
    pub queue_family: u32,
    pub decoder_family: u32,
}

pub struct StereoUnpacker {
    gpu: Gpu,
    converter: Converter,
    extent: Option<(u32, u32, usize)>,
    planes: [Vec<Image>; 2],
    imports: HashMap<(u64, usize), Picture>,
    sampled: bool,
}

impl StereoUnpacker {
    /// # Safety
    /// The Vulkan handles belong to one live device, with descriptor buffers,
    /// buffer device addresses, synchronisation2, and DMA-BUF import enabled.
    /// Callers serialize all access with the graphics queue and move resource
    /// cleanup after earlier game draws have released their image views.
    pub unsafe fn new(handles: &VulkanHandles) -> Result<Self> {
        let entry = unsafe { ash::Entry::load() }.map_err(|e| Error::Load(e.to_string()))?;
        let raw_instance = vk::Instance::from_raw(handles.instance);
        // The layer sees the physical-device handle below the Vulkan loader.
        // Resolve function calls at that same layer.
        let get_instance: vk::PFN_vkGetInstanceProcAddr =
            unsafe { std::mem::transmute(handles.instance_proc) };
        let get_device: vk::PFN_vkGetDeviceProcAddr =
            unsafe { std::mem::transmute(handles.device_proc) };
        let instance = unsafe {
            ash::Instance::load_with(
                |name| {
                    if name == c"vkGetDeviceProcAddr" {
                        return get_device as *const _;
                    }
                    get_instance(raw_instance, name.as_ptr())
                        .map_or(std::ptr::null(), |function| function as *const _)
                },
                raw_instance,
            )
        };
        let pdev = vk::PhysicalDevice::from_raw(handles.physical);
        let queue = vk::Queue::from_raw(handles.queue);
        let raw = vk::Device::from_raw(handles.device);
        let queue_family = handles.queue_family;
        if unsafe { get_device(raw, c"vkCmdPipelineBarrier2KHR".as_ptr()) }.is_none()
            && unsafe { get_device(raw, c"vkCmdPipelineBarrier2".as_ptr()) }.is_none()
        {
            return Err(Error::Unsupported(
                "The Vulkan driver cannot synchronise video compute writes".into(),
            ));
        }
        let families = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
        if !families
            .get(queue_family as usize)
            .is_some_and(|family| family.queue_flags.contains(vk::QueueFlags::COMPUTE))
        {
            return Err(Error::Unsupported(
                "The graphics queue cannot run video compute shaders".into(),
            ));
        }
        let device = unsafe {
            ash::Device::load_with(
                |name| {
                    // Godot requests Vulkan 1.2. The device exposes synchronisation2 as an extension.
                    let mut pointer = if name == c"vkCmdPipelineBarrier2" {
                        get_device(raw, c"vkCmdPipelineBarrier2KHR".as_ptr())
                    } else {
                        None
                    };
                    if pointer.is_none() {
                        pointer = get_device(raw, name.as_ptr());
                    }
                    pointer.map_or(std::ptr::null(), |function| function as *const _)
                },
                raw,
            )
        };
        let allocator = Allocator::new(&AllocatorCreateDesc {
            instance: instance.clone(),
            device: device.clone(),
            physical_device: pdev,
            debug_settings: Default::default(),
            buffer_device_address: false,
            allocation_sizes: Default::default(),
        })
        .map_err(|e| Error::Alloc(e.to_string()))?;
        let memory_fd = Some(ash::khr::external_memory_fd::Device::new(
            &instance, &device,
        ));
        let gpu = Gpu {
            entry,
            instance,
            pdev,
            device,
            queue,
            queue_family,
            owns_device: false,
            device_alive: true,
            allocator: ManuallyDrop::new(Mutex::new(allocator)),
            device_name: String::new(),
            driver: String::new(),
            q10c_features: true,
            storage_formats: true,
            memory_fd,
            decoder_family: handles.decoder_family,
            shading_rates: None,
        };
        let converter = Converter::new(&gpu).ok_or_else(|| {
            Error::Unsupported("The Vulkan driver cannot import Q10C pictures".into())
        })?;
        Ok(Self {
            gpu,
            converter,
            extent: None,
            planes: [Vec::new(), Vec::new()],
            imports: HashMap::new(),
            sampled: false,
        })
    }

    /// # Safety
    /// `command` is recording on this device. The pictures are lent by
    /// V4L2 until the caller observes completion of the command buffer.
    pub unsafe fn record(
        &mut self,
        command: u64,
        width: u32,
        height: u32,
        pictures: &[&SharedPicture],
    ) -> Result<[u64; 4]> {
        let extent = (width, height, pictures.len());
        if self.extent.is_some_and(|old| old != extent)
            || !(1..=2).contains(&pictures.len())
            || width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
        {
            return Err(Error::Unsupported(
                "The 10-bit video changed to an incompatible size".into(),
            ));
        }
        if self.extent.is_none() {
            let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::STORAGE;
            for eye in &mut self.planes[..pictures.len()] {
                eye.push(Image::new(
                    &self.gpu,
                    width,
                    height,
                    &[vk::Format::R16_UNORM],
                    usage,
                    1,
                    "P010 luma",
                )?);
                eye.push(Image::new(
                    &self.gpu,
                    width / 2,
                    height / 2,
                    &[vk::Format::R16G16_UNORM],
                    usage,
                    1,
                    "P010 chroma",
                )?);
            }
            self.extent = Some(extent);
        }
        for (eye, surface) in pictures.iter().enumerate() {
            let key = (surface.buffer, eye);
            if let std::collections::hash_map::Entry::Vacant(slot) = self.imports.entry(key) {
                let geometry = Geometry {
                    width,
                    height,
                    stride: surface.stride,
                    rows: surface.rows,
                    uv_offset: surface.uv_offset,
                    len: surface.len,
                };
                slot.insert(self.converter.import(
                    &self.gpu,
                    geometry,
                    surface.fd,
                    &self.planes[eye],
                )?);
            }
        }
        let command = vk::CommandBuffer::from_raw(command);
        let mut handles = [0; 4];
        for (eye, surface) in pictures.iter().enumerate() {
            let picture = self.imports.get_mut(&(surface.buffer, eye)).unwrap();
            let planes = &self.planes[eye];
            self.converter
                .record_after_sampling(&self.gpu, command, picture, planes, self.sampled);
            for (index, plane) in planes.iter().enumerate() {
                handles[2 * eye + index] = plane.image.as_raw();
            }
        }
        if pictures.len() == 1 {
            handles[2] = handles[0];
            handles[3] = handles[1];
        }
        self.sampled = true;
        Ok(handles)
    }

    pub fn device_destroyed(&mut self) {
        self.gpu.device_alive = false;
    }

    pub fn retire_capture_buffers(&mut self) {
        for (_, mut picture) in self.imports.drain() {
            picture.destroy(&self.gpu);
        }
    }
}

impl Drop for StereoUnpacker {
    fn drop(&mut self) {
        if self.gpu.device_alive {
            self.retire_capture_buffers();
            for plane in self.planes.iter_mut().flatten() {
                plane.destroy(&self.gpu);
            }
            self.converter.destroy(&self.gpu);
        }
    }
}
