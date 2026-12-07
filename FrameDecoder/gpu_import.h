#pragma once

#include "gpu_api.h"

typedef struct FrameImporter FrameImporter;

FrameImporter *frame_importer_new(VkDevice device, VkQueue queue, uint32_t family);
int frame_importer_present(FrameImporter *importer, const FramePicture *picture, VkImage images[4]);
void frame_importer_release(FrameImporter *importer);
void frame_importer_free(FrameImporter *importer);
