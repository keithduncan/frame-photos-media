/* Godot 4.6 GDExtension adapter. Only presentation timestamps and Vulkan
 * image handles cross the script boundary. */
#include "gpu_import.h"
#include "gdextension_interface.h"
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    FrameReader *reader;
    FrameImporter *importer;
    FramePicture pending;
    VkImage images[4];
    int terminal;
} Video;

/* String and StringName hold a single pointer in the 64-bit Godot ABI. */
typedef uint64_t GodotString;
static GDExtensionClassLibraryPtr library;
static GDExtensionInterfaceStringNameNewWithLatin1Chars make_name;
static GDExtensionInterfaceClassdbConstructObject2 construct;
static GDExtensionInterfaceObjectSetInstance set_instance;
static GDExtensionInterfaceClassdbRegisterExtensionClass4 register_class;
static GDExtensionInterfaceClassdbRegisterExtensionClassMethod register_method;
static GDExtensionInterfaceClassdbUnregisterExtensionClass unregister_class;
static GDExtensionInterfaceVariantGetType variant_type;
static GDExtensionInterfaceVariantDestroy destroy_variant;
static GDExtensionInterfaceStringToUtf8Chars string_utf8;
static GDExtensionVariantFromTypeConstructorFunc integer_result;
static GDExtensionTypeFromVariantConstructorFunc as_integer, as_float, as_string;
static GDExtensionPtrDestructor destroy_name, destroy_string;
static GodotString video_name, parent_name;

static void video_stop(Video *video) {
    frame_gpu_picture_release(video->pending.handle);
    video->pending.handle = NULL;
    frame_gpu_reader_close(video->reader);
    video->reader = NULL;
    frame_importer_release(video->importer);
}

static void video_clear(Video *video) {
    video_stop(video);
    frame_importer_free(video->importer);
    memset(video, 0, sizeof(*video));
}

static GDExtensionObjectPtr video_create(void *userdata, GDExtensionBool notify) {
    (void)userdata;
    (void)notify;
    Video *video = calloc(1, sizeof(*video));
    if (!video)
        return NULL;
    GDExtensionObjectPtr object = construct(&parent_name);
    if (!object) {
        free(video);
        return NULL;
    }
    set_instance(object, &video_name, video);
    return object;
}

static void video_free(void *userdata, GDExtensionClassInstancePtr instance) {
    (void)userdata;
    Video *video = instance;
    video_clear(video);
    free(video);
}

static int64_t int_arg(GDExtensionConstVariantPtr arg) {
    int64_t value = 0;
    if (variant_type(arg) == GDEXTENSION_VARIANT_TYPE_INT)
        as_integer(&value, (void *)arg);
    return value;
}

static double float_arg(GDExtensionConstVariantPtr arg) {
    double value = 0;
    if (variant_type(arg) == GDEXTENSION_VARIANT_TYPE_FLOAT)
        as_float(&value, (void *)arg);
    else if (variant_type(arg) == GDEXTENSION_VARIANT_TYPE_INT)
        value = (double)int_arg(arg);
    return value;
}

static int token_arg(GDExtensionConstVariantPtr arg, char token[44]) {
    if (variant_type(arg) != GDEXTENSION_VARIANT_TYPE_STRING)
        return 0;
    GodotString string = 0;
    as_string(&string, (void *)arg);
    GDExtensionInt length = string_utf8(&string, NULL, 0);
    if (length == 43)
        string_utf8(&string, token, 43);
    destroy_string(&string);
    token[43] = '\0';
    return length == 43;
}

typedef enum { AVAILABLE, OPEN, PEEK, PRESENT, WIDTH, HEIGHT, DEPTH, IMAGE, WAIT_US,
    DECODE_US, DEMUX_US, RECORD_US, SUBMIT_US, UNPACK_US, STOP, CLOSE } Operation;

typedef struct {
    const char *name;
    Operation operation;
    uint32_t argc;
} Method;

static const Method methods[] = {
    { "available", AVAILABLE, 1 },
    { "open_video", OPEN, 7 },
    { "peek_video", PEEK, 0 },
    { "present_video", PRESENT, 4 },
    { "picture_width", WIDTH, 0 },
    { "picture_height", HEIGHT, 0 },
    { "picture_depth", DEPTH, 0 },
    { "picture_image", IMAGE, 1 },
    { "fence_wait_us", WAIT_US, 0 },
    { "decode_us", DECODE_US, 0 },
    { "demux_us", DEMUX_US, 0 },
    { "record_us", RECORD_US, 0 },
    { "queue_submit_us", SUBMIT_US, 0 },
    { "unpack_us", UNPACK_US, 0 },
    { "stop_video", STOP, 0 },
    { "close_video", CLOSE, 0 },
};

static int64_t call(Video *video, Operation operation, const GDExtensionConstVariantPtr *args) {
    switch (operation) {
        case AVAILABLE: {
            FrameDevice device;
            const char *disabled = getenv("FRAME_PHOTOS_DISABLE_DIRECT_GPU");
            return (!disabled || strcmp(disabled, "1") != 0) &&
                frame_device_get((VkDevice)(intptr_t)int_arg(args[0]), &device);
        }
        case OPEN: {
            char token[44];
            int64_t port = int_arg(args[0]), length = int_arg(args[1]), track = int_arg(args[3]);
            int64_t mode = int_arg(args[6]);
            if (video->reader || port <= 0 || port > 65535 || length < 0 ||
                    track < -1 || track > INT32_MAX || mode < 0 || mode > 4 || !token_arg(args[2], token))
                return 0;
            video->reader = frame_gpu_reader_open((uint16_t)port, (uint64_t)length, token, (int32_t)track,
                float_arg(args[4]), float_arg(args[5]), (int32_t)mode);
            return video->reader != NULL;
        }
        case PEEK:
            if (video->terminal)
                return video->terminal;
            if (!video->pending.handle) {
                switch (frame_gpu_reader_next(video->reader, &video->pending)) {
                    case 1: break;
                    case 0: return -2;
                    case 2: return video->terminal = -3;
                    default: return video->terminal = -1;
                }
            }
            return (int64_t)(video->pending.pts * 1000000.0 + 0.5);
        case PRESENT:
            if (!video->pending.handle)
                return 0;
            if (!video->importer)
                video->importer = frame_importer_new((VkDevice)(intptr_t)int_arg(args[0]),
                    (VkQueue)(intptr_t)int_arg(args[1]), (uint32_t)int_arg(args[2]));
            if (!frame_importer_present(video->importer, &video->pending, video->images, int_arg(args[3]) != 0))
                return 0;
            video->pending.handle = NULL;
            return 1;
        case WIDTH: return video->pending.width;
        case HEIGHT: return video->pending.height;
        case DEPTH: return video->pending.depth;
        case IMAGE: {
            int64_t index = int_arg(args[0]);
            return index >= 0 && index < 4 ? (int64_t)(uintptr_t)video->images[index] : 0;
        }
        case WAIT_US: return (int64_t)frame_importer_wait_us(video->importer);
        case DECODE_US: return (int64_t)video->pending.decode_us;
        case DEMUX_US: return (int64_t)video->pending.demux_us;
        case RECORD_US: return (int64_t)frame_importer_record_us(video->importer);
        case SUBMIT_US: return (int64_t)frame_importer_submit_us(video->importer);
        case UNPACK_US: return frame_importer_unpack_us(video->importer);
        case STOP:
            video_stop(video);
            return 1;
        case CLOSE:
            video_clear(video);
            return 1;
    }
    return 0;
}

static void method_call(void *userdata, GDExtensionClassInstancePtr instance,
        const GDExtensionConstVariantPtr *args, GDExtensionInt count,
        GDExtensionVariantPtr result, GDExtensionCallError *error) {
    const Method *method = userdata;
    if (count != method->argc) {
        error->error = count < method->argc ? GDEXTENSION_CALL_ERROR_TOO_FEW_ARGUMENTS :
            GDEXTENSION_CALL_ERROR_TOO_MANY_ARGUMENTS;
        error->expected = method->argc;
        return;
    }
    int64_t value = call(instance, method->operation, args);
    destroy_variant(result);
    integer_result(result, &value);
    error->error = GDEXTENSION_CALL_OK;
}

static void initialize(void *userdata, GDExtensionInitializationLevel level) {
    (void)userdata;
    if (level != GDEXTENSION_INITIALIZATION_SCENE)
        return;
    make_name(&video_name, "FrameGpuDecoder", false);
    make_name(&parent_name, "RefCounted", false);
    const GDExtensionClassCreationInfo4 info = {
        .is_exposed = true,
        .is_runtime = true,
        .create_instance_func = video_create,
        .free_instance_func = video_free,
    };
    register_class(library, &video_name, &parent_name, &info);
    GodotString empty = 0;
    const GDExtensionPropertyInfo returns = {
        .type = GDEXTENSION_VARIANT_TYPE_INT, .name = &empty, .class_name = &empty, .hint_string = &empty,
    };
    for (unsigned i = 0; i < sizeof(methods) / sizeof(methods[0]); ++i) {
        GodotString name = 0;
        make_name(&name, methods[i].name, false);
        GDExtensionPropertyInfo args[7] = { 0 };
        GDExtensionClassMethodArgumentMetadata metadata[7] = { 0 };
        for (unsigned j = 0; j < methods[i].argc; ++j) {
            args[j] = (GDExtensionPropertyInfo){
                .type = GDEXTENSION_VARIANT_TYPE_NIL,
                .name = &empty, .class_name = &empty, .hint_string = &empty,
                .usage = 131072, /* PROPERTY_USAGE_NIL_IS_VARIANT */
            };
        }
        const GDExtensionClassMethodInfo method = {
            .name = &name,
            .method_userdata = (void *)&methods[i],
            .call_func = method_call,
            .method_flags = GDEXTENSION_METHOD_FLAG_NORMAL,
            .has_return_value = true,
            .return_value_info = (GDExtensionPropertyInfo *)&returns,
            .return_value_metadata = GDEXTENSION_METHOD_ARGUMENT_METADATA_INT_IS_INT64,
            .argument_count = methods[i].argc,
            .arguments_info = args,
            .arguments_metadata = metadata,
        };
        register_method(library, &video_name, &method);
        destroy_name(&name);
    }
}

static void deinitialize(void *userdata, GDExtensionInitializationLevel level) {
    (void)userdata;
    if (level == GDEXTENSION_INITIALIZATION_SCENE) {
        unregister_class(library, &video_name);
        destroy_name(&video_name);
        destroy_name(&parent_name);
    }
}

__attribute__((visibility("default")))
GDExtensionBool frame_gpu_init(GDExtensionInterfaceGetProcAddress address,
        GDExtensionClassLibraryPtr handle, GDExtensionInitialization *initialization) {
    library = handle;
    #define LOAD(variable, type, name) \
        do { \
            GDExtensionInterfaceFunctionPtr proc = address(name); \
            _Static_assert(sizeof(type) == sizeof(proc), "Godot function pointer size"); \
            if (!proc) return false; \
            memcpy(&variable, &proc, sizeof(proc)); \
        } while (0)
    LOAD(make_name, GDExtensionInterfaceStringNameNewWithLatin1Chars, "string_name_new_with_latin1_chars");
    LOAD(construct, GDExtensionInterfaceClassdbConstructObject2, "classdb_construct_object2");
    LOAD(set_instance, GDExtensionInterfaceObjectSetInstance, "object_set_instance");
    LOAD(register_class, GDExtensionInterfaceClassdbRegisterExtensionClass4, "classdb_register_extension_class4");
    LOAD(unregister_class, GDExtensionInterfaceClassdbUnregisterExtensionClass, "classdb_unregister_extension_class");
    LOAD(register_method, GDExtensionInterfaceClassdbRegisterExtensionClassMethod, "classdb_register_extension_class_method");
    LOAD(variant_type, GDExtensionInterfaceVariantGetType, "variant_get_type");
    LOAD(destroy_variant, GDExtensionInterfaceVariantDestroy, "variant_destroy");
    LOAD(string_utf8, GDExtensionInterfaceStringToUtf8Chars, "string_to_utf8_chars");
    GDExtensionInterfaceVariantGetPtrDestructor destructor;
    GDExtensionInterfaceGetVariantFromTypeConstructor from;
    GDExtensionInterfaceGetVariantToTypeConstructor to;
    LOAD(destructor, GDExtensionInterfaceVariantGetPtrDestructor, "variant_get_ptr_destructor");
    LOAD(from, GDExtensionInterfaceGetVariantFromTypeConstructor, "get_variant_from_type_constructor");
    LOAD(to, GDExtensionInterfaceGetVariantToTypeConstructor, "get_variant_to_type_constructor");
    #undef LOAD
    destroy_name = destructor(GDEXTENSION_VARIANT_TYPE_STRING_NAME);
    destroy_string = destructor(GDEXTENSION_VARIANT_TYPE_STRING);
    integer_result = from(GDEXTENSION_VARIANT_TYPE_INT);
    as_integer = to(GDEXTENSION_VARIANT_TYPE_INT);
    as_float = to(GDEXTENSION_VARIANT_TYPE_FLOAT);
    as_string = to(GDEXTENSION_VARIANT_TYPE_STRING);
    initialization->minimum_initialization_level = GDEXTENSION_INITIALIZATION_SCENE;
    initialization->initialize = initialize;
    initialization->deinitialize = deinitialize;
    return true;
}
