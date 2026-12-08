#pragma once

#include "gpu_api.h"

typedef struct FrameImporter FrameImporter;

FrameImporter *frame_importer_new(VkDevice device, VkQueue queue, uint32_t family);
int frame_importer_present(FrameImporter *importer, const FramePicture *picture, VkImage images[4], int profile);
uint64_t frame_importer_wait_us(const FrameImporter *importer);
uint64_t frame_importer_record_us(const FrameImporter *importer);
uint64_t frame_importer_submit_us(const FrameImporter *importer);
int64_t frame_importer_unpack_us(const FrameImporter *importer);
void frame_importer_release(FrameImporter *importer);
void frame_importer_free(FrameImporter *importer);
