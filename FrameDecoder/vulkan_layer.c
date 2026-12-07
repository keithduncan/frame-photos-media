/* Enables DMA-BUF import on Godot's Vulkan device. The layer is local to
 * the packaged application and leaves unsupported devices unchanged. */
#include "gpu_api.h"
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vk_layer.h>

typedef struct InstanceRecord {
    void *key;
    VkInstance instance;
    PFN_vkGetInstanceProcAddr next;
    PFN_GetPhysicalDeviceProcAddr physical_proc;
    struct InstanceRecord *link;
} InstanceRecord;

typedef struct DeviceRecord {
    FrameDevice device;
    int dma;
    struct DeviceRecord *link;
} DeviceRecord;

static InstanceRecord *instances;
static DeviceRecord *devices;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static void *dispatch_key(const void *handle) {
    return handle ? *(void *const *)handle : NULL;
}

static InstanceRecord *find_instance(const void *handle) {
    void *key = dispatch_key(handle);
    for (InstanceRecord *i = instances; i; i = i->link)
        if (i->key == key)
            return i;
    return NULL;
}

static DeviceRecord *find_device(VkDevice handle) {
    for (DeviceRecord *d = devices; d; d = d->link)
        if (d->device.device == handle)
            return d;
    return NULL;
}

int frame_device_get(VkDevice device, FrameDevice *result) {
    pthread_mutex_lock(&lock);
    DeviceRecord *record = find_device(device);
    int available = record && record->dma;
    if (available)
        *result = record->device;
    pthread_mutex_unlock(&lock);
    return available;
}

static VkResult VKAPI_CALL layer_create_instance(const VkInstanceCreateInfo *info,
        const VkAllocationCallbacks *allocator, VkInstance *instance) {
    VkLayerInstanceCreateInfo *chain = (void *)info->pNext;
    for (; chain; chain = (void *)chain->pNext)
        if (chain->sType == VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO &&
                chain->function == VK_LAYER_LINK_INFO)
            break;
    if (!chain || !chain->u.pLayerInfo)
        return VK_ERROR_INITIALIZATION_FAILED;
    VkLayerInstanceLink *link = chain->u.pLayerInfo;
    PFN_vkGetInstanceProcAddr gipa = link->pfnNextGetInstanceProcAddr;
    PFN_GetPhysicalDeviceProcAddr physical_proc = link->pfnNextGetPhysicalDeviceProcAddr;
    PFN_vkCreateInstance create = (PFN_vkCreateInstance)gipa(NULL, "vkCreateInstance");
    if (!create)
        return VK_ERROR_INITIALIZATION_FAILED;
    InstanceRecord *record = calloc(1, sizeof(*record));
    if (!record)
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    chain->u.pLayerInfo = link->pNext;
    VkResult result = create(info, allocator, instance);
    if (result != VK_SUCCESS) {
        free(record);
        return result;
    }
    record->key = dispatch_key(*instance);
    record->instance = *instance;
    record->next = gipa;
    record->physical_proc = physical_proc;
    pthread_mutex_lock(&lock);
    record->link = instances;
    instances = record;
    pthread_mutex_unlock(&lock);
    return VK_SUCCESS;
}

static void VKAPI_CALL layer_destroy_instance(VkInstance instance, const VkAllocationCallbacks *allocator) {
    pthread_mutex_lock(&lock);
    InstanceRecord **i = &instances;
    while (*i && (*i)->instance != instance)
        i = &(*i)->link;
    InstanceRecord *record = *i;
    if (record)
        *i = record->link;
    pthread_mutex_unlock(&lock);
    if (record) {
        PFN_vkDestroyInstance destroy = (PFN_vkDestroyInstance)record->next(instance, "vkDestroyInstance");
        destroy(instance, allocator);
        free(record);
    }
}

static int extension_supported(const VkExtensionProperties *properties, uint32_t count, const char *name) {
    for (uint32_t i = 0; i < count; ++i)
        if (strcmp(properties[i].extensionName, name) == 0)
            return 1;
    return 0;
}

static int extension_enabled(const VkDeviceCreateInfo *info, const char *name) {
    for (uint32_t i = 0; i < info->enabledExtensionCount; ++i)
        if (strcmp(info->ppEnabledExtensionNames[i], name) == 0)
            return 1;
    return 0;
}

static const void *device_feature(const VkDeviceCreateInfo *info, VkStructureType type) {
    for (const VkBaseInStructure *feature = info->pNext; feature; feature = feature->pNext)
        if (feature->sType == type)
            return feature;
    return NULL;
}

static int q10c_supported(PFN_vkGetInstanceProcAddr gipa, VkInstance instance, VkPhysicalDevice physical) {
    PFN_vkGetPhysicalDeviceProperties2 properties =
        (PFN_vkGetPhysicalDeviceProperties2)gipa(instance, "vkGetPhysicalDeviceProperties2");
    PFN_vkGetPhysicalDeviceFeatures2 features =
        (PFN_vkGetPhysicalDeviceFeatures2)gipa(instance, "vkGetPhysicalDeviceFeatures2");
    if (!properties || !features)
        return 0;
    VkPhysicalDeviceDriverProperties driver = { .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES };
    VkPhysicalDeviceProperties2 device = { .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &driver };
    properties(physical, &device);
    if (driver.driverID != VK_DRIVER_ID_MESA_TURNIP || device.properties.apiVersion < VK_API_VERSION_1_2)
        return 0;
    VkPhysicalDeviceBufferDeviceAddressFeatures address = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_BUFFER_DEVICE_ADDRESS_FEATURES,
    };
    VkPhysicalDeviceSynchronization2Features synchronization = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES, .pNext = &address,
    };
    VkPhysicalDeviceDescriptorBufferFeaturesEXT descriptor = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_BUFFER_FEATURES_EXT, .pNext = &synchronization,
    };
    VkPhysicalDeviceFeatures2 available = { .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &descriptor };
    features(physical, &available);
    return descriptor.descriptorBuffer && synchronization.synchronization2 && address.bufferDeviceAddress &&
        available.features.shaderStorageImageExtendedFormats;
}

static VkResult VKAPI_CALL layer_create_device(VkPhysicalDevice physical, const VkDeviceCreateInfo *info,
        const VkAllocationCallbacks *allocator, VkDevice *device) {
    VkLayerDeviceCreateInfo *chain = (void *)info->pNext;
    for (; chain; chain = (void *)chain->pNext)
        if (chain->sType == VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO &&
                chain->function == VK_LAYER_LINK_INFO)
            break;
    if (!chain || !chain->u.pLayerInfo)
        return VK_ERROR_INITIALIZATION_FAILED;
    pthread_mutex_lock(&lock);
    InstanceRecord *owner = find_instance(physical);
    VkInstance instance = owner ? owner->instance : NULL;
    pthread_mutex_unlock(&lock);
    if (!instance)
        return VK_ERROR_INITIALIZATION_FAILED;
    VkLayerDeviceLink *link = chain->u.pLayerInfo;
    PFN_vkGetInstanceProcAddr gipa = link->pfnNextGetInstanceProcAddr;
    PFN_vkGetDeviceProcAddr gdpa = link->pfnNextGetDeviceProcAddr;
    PFN_vkCreateDevice create = (PFN_vkCreateDevice)gipa(instance, "vkCreateDevice");
    PFN_vkEnumerateDeviceExtensionProperties enumerate =
        (PFN_vkEnumerateDeviceExtensionProperties)gipa(instance, "vkEnumerateDeviceExtensionProperties");
    if (!create || !enumerate)
        return VK_ERROR_INITIALIZATION_FAILED;
    DeviceRecord *record = calloc(1, sizeof(*record));
    if (!record)
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    const char *extensions[] = {
        VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
        VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
        VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME,
        VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME,
        VK_EXT_DESCRIPTOR_BUFFER_EXTENSION_NAME,
        VK_KHR_SYNCHRONIZATION_2_EXTENSION_NAME,
        VK_KHR_BUFFER_DEVICE_ADDRESS_EXTENSION_NAME,
    };
    uint32_t count = 0;
    VkExtensionProperties *properties = NULL;
    if (enumerate(physical, NULL, &count, NULL) == VK_SUCCESS && count)
        properties = calloc(count, sizeof(*properties));
    int capable = properties && enumerate(physical, NULL, &count, properties) == VK_SUCCESS;
    for (unsigned i = 0; capable && i < 3; ++i)
        capable = extension_supported(properties, count, extensions[i]);
    VkDeviceCreateInfo amended = *info;
    const char **names = NULL;
    int foreign = 0;
    int q10c = capable;
    for (unsigned i = 4; q10c && i < 7; ++i)
        q10c = extension_supported(properties, count, extensions[i]);
    if (q10c)
        q10c = q10c_supported(gipa, instance, physical);
    const VkPhysicalDeviceFeatures2 *features2 = device_feature(info, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2);
    const VkPhysicalDeviceVulkan12Features *v12 = device_feature(info, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES);
    const VkPhysicalDeviceVulkan13Features *v13 = device_feature(info, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES);
    const VkPhysicalDeviceBufferDeviceAddressFeatures *bda = device_feature(info, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_BUFFER_DEVICE_ADDRESS_FEATURES);
    const VkPhysicalDeviceSynchronization2Features *sync = device_feature(info, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES);
    const VkPhysicalDeviceDescriptorBufferFeaturesEXT *db = device_feature(info, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_BUFFER_FEATURES_EXT);
    q10c = q10c && (!features2 || features2->features.shaderStorageImageExtendedFormats) &&
        (!v12 || v12->bufferDeviceAddress) && (!v13 || v13->synchronization2) &&
        (!bda || bda->bufferDeviceAddress) && (!sync || sync->synchronization2) && (!db || db->descriptorBuffer);
    VkPhysicalDeviceFeatures core = {0};
    VkPhysicalDeviceBufferDeviceAddressFeatures address = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_BUFFER_DEVICE_ADDRESS_FEATURES, .bufferDeviceAddress = VK_TRUE,
    };
    VkPhysicalDeviceSynchronization2Features synchronization = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES, .synchronization2 = VK_TRUE,
    };
    VkPhysicalDeviceDescriptorBufferFeaturesEXT descriptor = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_BUFFER_FEATURES_EXT, .descriptorBuffer = VK_TRUE,
    };
    if (capable) {
        unsigned added = q10c ? 7 : 4;
        names = calloc((size_t)info->enabledExtensionCount + added, sizeof(*names));
        if (names) {
            if (info->enabledExtensionCount)
                memcpy(names, info->ppEnabledExtensionNames, (size_t)info->enabledExtensionCount * sizeof(*names));
            for (unsigned i = 0; i < added; ++i)
                if (extension_supported(properties, count, extensions[i]) &&
                        !extension_enabled(info, extensions[i]))
                    names[amended.enabledExtensionCount++] = extensions[i];
            amended.ppEnabledExtensionNames = names;
            foreign = extension_supported(properties, count, extensions[3]);
            if (q10c) {
                if (!features2) {
                    if (info->pEnabledFeatures)
                        core = *info->pEnabledFeatures;
                    core.shaderStorageImageExtendedFormats = VK_TRUE;
                    amended.pEnabledFeatures = &core;
                }
                if (!v12 && !bda) {
                    address.pNext = (void *)amended.pNext;
                    amended.pNext = &address;
                }
                if (!v13 && !sync) {
                    synchronization.pNext = (void *)amended.pNext;
                    amended.pNext = &synchronization;
                }
                if (!db) {
                    descriptor.pNext = (void *)amended.pNext;
                    amended.pNext = &descriptor;
                }
            }
        }
    }
    free(properties);
    chain->u.pLayerInfo = link->pNext;
    VkResult result = create(physical, &amended, allocator, device);
    if (result == VK_SUCCESS) {
        record->device = (FrameDevice){
            .device = *device, .physical = physical, .device_proc = gdpa,
            .instance_proc = gipa, .instance = instance,
            .decoder_family = foreign ? VK_QUEUE_FAMILY_FOREIGN_EXT : VK_QUEUE_FAMILY_EXTERNAL,
            .q10c = names && q10c,
        };
        record->dma = names != NULL;
        pthread_mutex_lock(&lock);
        record->link = devices;
        devices = record;
        pthread_mutex_unlock(&lock);
    } else {
        free(record);
    }
    free(names);
    return result;
}

static void VKAPI_CALL layer_destroy_device(VkDevice device, const VkAllocationCallbacks *allocator) {
    pthread_mutex_lock(&lock);
    DeviceRecord **d = &devices;
    while (*d && (*d)->device.device != device)
        d = &(*d)->link;
    DeviceRecord *record = *d;
    if (record)
        *d = record->link;
    pthread_mutex_unlock(&lock);
    if (record) {
        PFN_vkDestroyDevice destroy = (PFN_vkDestroyDevice)record->device.device_proc(device, "vkDestroyDevice");
        destroy(device, allocator);
        free(record);
    }
}

static PFN_vkVoidFunction VKAPI_CALL layer_gdpa(VkDevice device, const char *name) {
    if (!strcmp(name, "vkGetDeviceProcAddr"))
        return (PFN_vkVoidFunction)layer_gdpa;
    if (!strcmp(name, "vkDestroyDevice"))
        return (PFN_vkVoidFunction)layer_destroy_device;
    pthread_mutex_lock(&lock);
    DeviceRecord *record = find_device(device);
    PFN_vkGetDeviceProcAddr next = record ? record->device.device_proc : NULL;
    pthread_mutex_unlock(&lock);
    return next ? next(device, name) : NULL;
}

static PFN_vkVoidFunction VKAPI_CALL layer_gipa(VkInstance instance, const char *name) {
    if (!strcmp(name, "vkGetInstanceProcAddr")) return (PFN_vkVoidFunction)layer_gipa;
    if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)layer_gdpa;
    if (!strcmp(name, "vkCreateInstance")) return (PFN_vkVoidFunction)layer_create_instance;
    if (!strcmp(name, "vkDestroyInstance")) return (PFN_vkVoidFunction)layer_destroy_instance;
    if (!strcmp(name, "vkCreateDevice")) return (PFN_vkVoidFunction)layer_create_device;
    if (!strcmp(name, "vkDestroyDevice")) return (PFN_vkVoidFunction)layer_destroy_device;
    pthread_mutex_lock(&lock);
    InstanceRecord *record = find_instance(instance);
    PFN_vkGetInstanceProcAddr next = record ? record->next : NULL;
    pthread_mutex_unlock(&lock);
    return next ? next(instance, name) : NULL;
}

static PFN_vkVoidFunction VKAPI_CALL layer_physical_proc(VkInstance instance, const char *name) {
    pthread_mutex_lock(&lock);
    InstanceRecord *record = find_instance(instance);
    PFN_GetPhysicalDeviceProcAddr next = record ? record->physical_proc : NULL;
    pthread_mutex_unlock(&lock);
    return next ? next(instance, name) : NULL;
}

__attribute__((visibility("default")))
VkResult VKAPI_CALL vkNegotiateLoaderLayerInterfaceVersion(VkNegotiateLayerInterface *info) {
    if (!info || info->sType != LAYER_NEGOTIATE_INTERFACE_STRUCT || info->loaderLayerInterfaceVersion < 2)
        return VK_ERROR_INITIALIZATION_FAILED;
    info->loaderLayerInterfaceVersion = 2;
    info->pfnGetInstanceProcAddr = layer_gipa;
    info->pfnGetDeviceProcAddr = layer_gdpa;
    info->pfnGetPhysicalDeviceProcAddr = layer_physical_proc;
    return VK_SUCCESS;
}
