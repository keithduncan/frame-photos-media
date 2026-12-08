#pragma once

#include <stdint.h>
#include <vulkan/vulkan.h>

typedef struct FrameReader FrameReader;
typedef struct StereoUnpacker StereoUnpacker;

typedef struct {
    int32_t descriptor;
    uint32_t stride, rows;
    uint64_t capacity, chroma_offset, id;
} FrameSurface;

typedef struct {
    void *handle;
    double pts;
    uint32_t width, height, depth, eyes;
    uint64_t decode_us, demux_us;
    FrameSurface left, right;
} FramePicture;

FrameReader *frame_gpu_reader_open(uint16_t port, uint64_t length, const char *token,
                                  int32_t track, double start, double end, int32_t mode);
int32_t frame_gpu_reader_next(FrameReader *reader, FramePicture *picture);
void frame_gpu_reader_close(FrameReader *reader);
void frame_gpu_picture_release(void *handle);
typedef struct {
    uint64_t instance, physical, device, queue, instance_proc, device_proc;
    uint32_t queue_family, decoder_family;
} FrameVulkanHandles;

StereoUnpacker *frame_gpu_q10c_new(const FrameVulkanHandles *handles);
int32_t frame_gpu_q10c_record(StereoUnpacker *unpacker, uint64_t command,
                              const FramePicture *picture, uint64_t images[4]);
void frame_gpu_q10c_retire_capture_buffers(StereoUnpacker *unpacker);
void frame_gpu_q10c_free(StereoUnpacker *unpacker, int32_t device_alive);

typedef struct {
    VkDevice device;
    VkPhysicalDevice physical;
    PFN_vkGetDeviceProcAddr device_proc;
    PFN_vkGetInstanceProcAddr instance_proc;
    VkInstance instance;
    uint32_t decoder_family;
    int q10c;
} FrameDevice;

// Only devices created with DMA-BUF import enabled are returned here.
int frame_device_get(VkDevice device, FrameDevice *result);
