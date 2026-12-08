/* Import the decoder's NV12 or Q10C buffers without mapping their pixels. */
#include "gpu_import.h"
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef struct {
    VkImage image;
    VkDeviceMemory memory;
} Plane;

typedef struct Import {
    uint64_t id;
    Plane planes[2];
    VkImageLayout layout;
    struct Import *next;
} Import;

struct FrameImporter {
    FrameDevice gpu;
    VkQueue queue;
    uint32_t family;
    VkCommandPool pool;
    VkCommandBuffer command;
    VkFence fence;
    StereoUnpacker *unpacker;
    uint64_t wait_us, record_us, submit_us;
    int64_t unpack_us;
    VkQueryPool timestamps;
    uint64_t timestamp_mask;
    double timestamp_ns_per_tick;
    Import *imports, *current[2];
    uint32_t count;
    void *frame;
    PFN_vkCreateImage create_image;
    PFN_vkDestroyImage destroy_image;
    PFN_vkGetImageMemoryRequirements get_image_memory_requirements;
    PFN_vkGetMemoryFdPropertiesKHR get_memory_fd_properties;
    PFN_vkAllocateMemory allocate_memory;
    PFN_vkFreeMemory free_memory;
    PFN_vkBindImageMemory bind_image_memory;
    PFN_vkCreateCommandPool create_command_pool;
    PFN_vkDestroyCommandPool destroy_command_pool;
    PFN_vkAllocateCommandBuffers allocate_command_buffers;
    PFN_vkResetCommandPool reset_command_pool;
    PFN_vkBeginCommandBuffer begin_command;
    PFN_vkCmdPipelineBarrier barrier;
    PFN_vkEndCommandBuffer end_command;
    PFN_vkCreateFence create_fence;
    PFN_vkDestroyFence destroy_fence;
    PFN_vkResetFences reset_fences;
    PFN_vkQueueSubmit submit;
    PFN_vkWaitForFences wait;
    PFN_vkDestroyQueryPool destroy_queries;
    PFN_vkCmdResetQueryPool reset_queries;
    PFN_vkCmdWriteTimestamp write_timestamp;
    PFN_vkGetQueryPoolResults query_results;
};

FrameImporter *frame_importer_new(VkDevice device, VkQueue queue, uint32_t family) {
    FrameDevice gpu;
    if (!queue || !frame_device_get(device, &gpu))
        return NULL;
    FrameImporter *self = calloc(1, sizeof(*self));
    if (!self)
        return NULL;
    self->gpu = gpu;
    self->queue = queue;
    self->family = family;
    #define LOAD(member, name) self->member = (PFN_##name)gpu.device_proc(device, #name); if (!self->member) goto failed
    LOAD(create_image, vkCreateImage);
    LOAD(destroy_image, vkDestroyImage);
    LOAD(get_image_memory_requirements, vkGetImageMemoryRequirements);
    LOAD(get_memory_fd_properties, vkGetMemoryFdPropertiesKHR);
    LOAD(allocate_memory, vkAllocateMemory);
    LOAD(free_memory, vkFreeMemory);
    LOAD(bind_image_memory, vkBindImageMemory);
    LOAD(create_command_pool, vkCreateCommandPool);
    LOAD(destroy_command_pool, vkDestroyCommandPool);
    LOAD(allocate_command_buffers, vkAllocateCommandBuffers);
    LOAD(reset_command_pool, vkResetCommandPool);
    LOAD(begin_command, vkBeginCommandBuffer);
    LOAD(barrier, vkCmdPipelineBarrier);
    LOAD(end_command, vkEndCommandBuffer);
    LOAD(create_fence, vkCreateFence);
    LOAD(destroy_fence, vkDestroyFence);
    LOAD(reset_fences, vkResetFences);
    LOAD(submit, vkQueueSubmit);
    LOAD(wait, vkWaitForFences);
    #undef LOAD
    const VkCommandPoolCreateInfo pool = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_TRANSIENT_BIT,
        .queueFamilyIndex = family,
    };
    if (self->create_command_pool(device, &pool, NULL, &self->pool) != VK_SUCCESS)
        goto failed;
    const VkCommandBufferAllocateInfo command = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = self->pool,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = 1,
    };
    if (self->allocate_command_buffers(device, &command, &self->command) != VK_SUCCESS)
        goto failed;
    const VkFenceCreateInfo fence = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    if (self->create_fence(device, &fence, NULL, &self->fence) != VK_SUCCESS)
        goto failed;
    return self;

failed:
    frame_importer_free(self);
    return NULL;
}

static void destroy_import(FrameImporter *self, Import *import) {
    VkDevice device = self->gpu.device;
    for (unsigned i = 0; i < 2; ++i) {
        if (import->planes[i].image)
            self->destroy_image(device, import->planes[i].image, NULL);
        if (import->planes[i].memory)
            self->free_memory(device, import->planes[i].memory, NULL);
    }
    free(import);
}

static int make_plane(FrameImporter *self, Plane *plane, const FrameSurface *surface,
        uint32_t width, uint32_t height, unsigned chroma) {
    VkDevice device = self->gpu.device;
    const VkSubresourceLayout layout = {
        .offset = chroma ? surface->chroma_offset : 0,
        .rowPitch = surface->stride,
    };
    const VkImageDrmFormatModifierExplicitCreateInfoEXT linear = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
        .drmFormatModifier = 0, /* DRM_FORMAT_MOD_LINEAR */
        .drmFormatModifierPlaneCount = 1,
        .pPlaneLayouts = &layout,
    };
    const VkExternalMemoryImageCreateInfo external = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .pNext = &linear,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
    };
    const VkImageCreateInfo image = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &external,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = chroma ? VK_FORMAT_R8G8_UNORM : VK_FORMAT_R8_UNORM,
        .extent = { width, height, 1 },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = VK_IMAGE_USAGE_SAMPLED_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (self->create_image(device, &image, NULL, &plane->image) != VK_SUCCESS)
        return 0;
    VkMemoryRequirements need;
    self->get_image_memory_requirements(device, plane->image, &need);
    VkMemoryFdPropertiesKHR available = { .sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR };
    if (need.size > surface->capacity || self->get_memory_fd_properties(device,
            VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, surface->descriptor, &available) != VK_SUCCESS)
        return 0;
    uint32_t types = need.memoryTypeBits & available.memoryTypeBits;
    if (!types)
        return 0;
    int fd = fcntl(surface->descriptor, F_DUPFD_CLOEXEC, 0);
    if (fd < 0)
        return 0;
    const VkMemoryDedicatedAllocateInfo dedicated = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
        .image = plane->image,
    };
    const VkImportMemoryFdInfoKHR dma = {
        .sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
        .pNext = &dedicated,
        .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        .fd = fd,
    };
    const VkMemoryAllocateInfo memory = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .pNext = &dma,
        .allocationSize = surface->capacity,
        .memoryTypeIndex = (uint32_t)__builtin_ctz(types),
    };
    if (self->allocate_memory(device, &memory, NULL, &plane->memory) != VK_SUCCESS) {
        close(fd);
        return 0;
    }
    return self->bind_image_memory(device, plane->image, plane->memory, 0) == VK_SUCCESS;
}

static Import *picture_import(FrameImporter *self, const FrameSurface *surface, uint32_t width,
        uint32_t height) {
    for (Import *i = self->imports; i; i = i->next)
        if (i->id == surface->id)
            return i;
    if (self->count >= 48 || width == 0 || height == 0 || width % 2 || height % 2 ||
            surface->stride < width || surface->rows < height ||
            surface->chroma_offset > surface->capacity ||
            (uint64_t)surface->stride * (height / 2) > surface->capacity - surface->chroma_offset)
        return NULL;
    Import *import = calloc(1, sizeof(*import));
    if (!import)
        return NULL;
    if (!make_plane(self, &import->planes[0], surface, width, height, 0) ||
            !make_plane(self, &import->planes[1], surface, width / 2, height / 2, 1)) {
        destroy_import(self, import);
        return NULL;
    }
    import->id = surface->id;
    import->next = self->imports;
    self->imports = import;
    ++self->count;
    return import;
}

static void ownership(FrameImporter *self, Import *const pictures[2], int acquire) {
    VkImageMemoryBarrier images[4];
    unsigned count = 0;
    for (unsigned eye = 0; eye < 2; ++eye) {
        if (!pictures[eye])
            continue;
        for (unsigned plane = 0; plane < 2; ++plane) {
            images[count++] = (VkImageMemoryBarrier) {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = acquire ? 0 : VK_ACCESS_SHADER_READ_BIT,
                .dstAccessMask = acquire ? VK_ACCESS_SHADER_READ_BIT : 0,
                .oldLayout = pictures[eye]->layout,
                .newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                .srcQueueFamilyIndex = acquire ? self->gpu.decoder_family : self->family,
                .dstQueueFamilyIndex = acquire ? self->family : self->gpu.decoder_family,
                .image = pictures[eye]->planes[plane].image,
                .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
            };
        }
    }
    if (count)
        self->barrier(self->command,
            acquire ? VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT : VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
            acquire ? VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT : VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            0, 0, NULL, 0, NULL, count, images);
}

/* Called on Godot's render thread after it has submitted the prior picture.
 * A fence protects the decoder from recycling a buffer still read by the GPU. */
static uint64_t monotonic_us(void) {
    struct timespec time;
    if (clock_gettime(CLOCK_MONOTONIC, &time))
        return 0;
    return (uint64_t)time.tv_sec * 1000000 + time.tv_nsec / 1000;
}

static void prepare_timestamps(FrameImporter *self) {
    if (self->timestamp_mask || self->timestamps)
        return;
    // A nonzero mask also records that we already tested an unsupported queue.
    self->timestamp_mask = UINT64_MAX;
    VkInstance instance = self->gpu.instance;
    VkDevice device = self->gpu.device;
    PFN_vkGetPhysicalDeviceQueueFamilyProperties get_families =
        (PFN_vkGetPhysicalDeviceQueueFamilyProperties)self->gpu.instance_proc(instance, "vkGetPhysicalDeviceQueueFamilyProperties");
    PFN_vkGetPhysicalDeviceProperties get_properties =
        (PFN_vkGetPhysicalDeviceProperties)self->gpu.instance_proc(instance, "vkGetPhysicalDeviceProperties");
    PFN_vkCreateQueryPool create_queries = (PFN_vkCreateQueryPool)self->gpu.device_proc(device, "vkCreateQueryPool");
    self->destroy_queries = (PFN_vkDestroyQueryPool)self->gpu.device_proc(device, "vkDestroyQueryPool");
    self->reset_queries = (PFN_vkCmdResetQueryPool)self->gpu.device_proc(device, "vkCmdResetQueryPool");
    self->write_timestamp = (PFN_vkCmdWriteTimestamp)self->gpu.device_proc(device, "vkCmdWriteTimestamp");
    self->query_results = (PFN_vkGetQueryPoolResults)self->gpu.device_proc(device, "vkGetQueryPoolResults");
    if (!get_families || !get_properties || !create_queries || !self->destroy_queries ||
            !self->reset_queries || !self->write_timestamp || !self->query_results)
        return;
    uint32_t count = 0;
    get_families(self->gpu.physical, &count, NULL);
    VkQueueFamilyProperties *families = calloc(count, sizeof(*families));
    if (!families)
        return;
    get_families(self->gpu.physical, &count, families);
    uint32_t bits = self->family < count ? families[self->family].timestampValidBits : 0;
    free(families);
    if (!bits)
        return;
    VkPhysicalDeviceProperties properties;
    get_properties(self->gpu.physical, &properties);
    self->timestamp_ns_per_tick = properties.limits.timestampPeriod;
    if (bits < 64)
        self->timestamp_mask = (UINT64_C(1) << bits) - 1;
    const VkQueryPoolCreateInfo info = {
        .sType = VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
        .queryType = VK_QUERY_TYPE_TIMESTAMP,
        .queryCount = 2,
    };
    if (create_queries(device, &info, NULL, &self->timestamps) != VK_SUCCESS)
        self->timestamps = VK_NULL_HANDLE;
}

static int switch_picture(FrameImporter *self, Import *const next[2],
        const FramePicture *unpack, VkImage images[4], int profile) {
    VkDevice device = self->gpu.device;
    if (unpack && profile)
        prepare_timestamps(self);
    VkQueryPool timestamps = unpack && profile ? self->timestamps : VK_NULL_HANDLE;
    uint64_t recorded = profile ? monotonic_us() : 0;
    self->unpack_us = -1;
    const VkCommandBufferBeginInfo begin = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
    };
    if (self->reset_command_pool(device, self->pool, 0) != VK_SUCCESS ||
            self->begin_command(self->command, &begin) != VK_SUCCESS)
        return 0;
    ownership(self, self->current, 0);
    ownership(self, next, 1);
    if (unpack) {
        uint64_t handles[4];
        if (timestamps) {
            self->reset_queries(self->command, timestamps, 0, 2);
            self->write_timestamp(self->command, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, timestamps, 0);
        }
        if (!frame_gpu_q10c_record(self->unpacker, (uintptr_t)self->command, unpack, handles))
            return 0;
        if (timestamps)
            self->write_timestamp(self->command, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, timestamps, 1);
        for (unsigned index = 0; index < 4; ++index)
            images[index] = (VkImage)(uintptr_t)handles[index];
    }
    if (self->end_command(self->command) != VK_SUCCESS ||
            self->reset_fences(device, 1, &self->fence) != VK_SUCCESS)
        return 0;
    const VkSubmitInfo submit = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .commandBufferCount = 1,
        .pCommandBuffers = &self->command,
    };
    uint64_t submitted = profile ? monotonic_us() : 0;
    if (self->submit(self->queue, 1, &submit, self->fence) != VK_SUCCESS)
        return 0;
    uint64_t started = monotonic_us();
    if (self->wait(device, 1, &self->fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS)
        return 0;
    self->wait_us = monotonic_us() - started;
    if (profile) {
        self->record_us = submitted - recorded;
        self->submit_us = started - submitted;
    }
    if (timestamps) {
        uint64_t ticks[2];
        if (self->query_results(device, timestamps, 0, 2, sizeof(ticks), ticks, sizeof(ticks[0]),
                VK_QUERY_RESULT_64_BIT) == VK_SUCCESS)
            self->unpack_us = (int64_t)(((ticks[1] - ticks[0]) & self->timestamp_mask) * self->timestamp_ns_per_tick / 1000.0);
    }
    memcpy(self->current, next, sizeof(self->current));
    for (unsigned i = 0; i < 2; ++i)
        if (self->current[i])
            self->current[i]->layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
    frame_gpu_picture_release(self->frame);
    self->frame = NULL;
    return 1;
}

int frame_importer_present(FrameImporter *self, const FramePicture *picture, VkImage images[4], int profile) {
    if (!self || !picture->handle || picture->eyes < 1 || picture->eyes > 2 ||
            (picture->eyes == 2 && picture->left.id == picture->right.id))
        return 0;
    if (picture->depth == 10) {
        if (!self->gpu.q10c)
            return 0;
        if (!self->unpacker) {
            const FrameVulkanHandles handles = {
                .instance = (uintptr_t)self->gpu.instance, .physical = (uintptr_t)self->gpu.physical,
                .device = (uintptr_t)self->gpu.device, .queue = (uintptr_t)self->queue,
                .instance_proc = (uintptr_t)self->gpu.instance_proc, .device_proc = (uintptr_t)self->gpu.device_proc,
                .queue_family = self->family, .decoder_family = self->gpu.decoder_family,
            };
            self->unpacker = frame_gpu_q10c_new(&handles);
        }
        Import *none[2] = { NULL, NULL };
        if (!self->unpacker || !switch_picture(self, none, picture, images, profile))
            return 0;
        // The resulting images are independent of V4L2's capture surfaces.
        frame_gpu_picture_release(picture->handle);
        return 1;
    }
    if (picture->depth != 8 || self->unpacker)
        return 0;
    Import *next[2] = {
        picture_import(self, &picture->left, picture->width, picture->height),
        picture->eyes == 2 ? picture_import(self, &picture->right, picture->width, picture->height) : NULL,
    };
    if (!next[0] || (picture->eyes == 2 && !next[1]) || !switch_picture(self, next, NULL, NULL, profile))
        return 0;
    for (unsigned eye = 0; eye < 2; ++eye)
        for (unsigned plane = 0; plane < 2; ++plane)
            images[2 * eye + plane] = next[eye < picture->eyes ? eye : 0]->planes[plane].image;
    self->frame = picture->handle;
    return 1;
}

uint64_t frame_importer_wait_us(const FrameImporter *self) {
    return self ? self->wait_us : 0;
}

uint64_t frame_importer_record_us(const FrameImporter *self) {
    return self ? self->record_us : 0;
}

uint64_t frame_importer_submit_us(const FrameImporter *self) {
    return self ? self->submit_us : 0;
}

int64_t frame_importer_unpack_us(const FrameImporter *self) {
    return self ? self->unpack_us : -1;
}

void frame_importer_release(FrameImporter *self) {
    if (!self)
        return;
    FrameDevice registered;
    int alive = frame_device_get(self->gpu.device, &registered);
    // Godot still owns image views for the unpacked outputs. The separate
    // DMA-BUF imports can be retired now, so a seek can reallocate capture.
    if (alive && self->unpacker)
        frame_gpu_q10c_retire_capture_buffers(self->unpacker);
    if (self->frame) {
        Import *none[2] = { NULL, NULL };
        if (!alive || !switch_picture(self, none, NULL, NULL, 0)) {
            frame_gpu_picture_release(self->frame);
            self->frame = NULL;
        }
    }
}

void frame_importer_free(FrameImporter *self) {
    if (!self)
        return;
    FrameDevice registered;
    if (!frame_device_get(self->gpu.device, &registered)) {
        // At application exit Vulkan has already released the device's objects.
        frame_gpu_q10c_free(self->unpacker, 0);
        frame_gpu_picture_release(self->frame);
        while (self->imports) {
            Import *import = self->imports;
            self->imports = import->next;
            free(import);
        }
        free(self);
        return;
    }
    frame_importer_release(self);
    frame_gpu_q10c_free(self->unpacker, 1);
    while (self->imports) {
        Import *import = self->imports;
        self->imports = import->next;
        destroy_import(self, import);
    }
    if (self->fence)
        self->destroy_fence(self->gpu.device, self->fence, NULL);
    if (self->timestamps)
        self->destroy_queries(self->gpu.device, self->timestamps, NULL);
    if (self->pool)
        self->destroy_command_pool(self->gpu.device, self->pool, NULL);
    free(self);
}
