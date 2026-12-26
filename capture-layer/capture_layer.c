// VK_LAYER_DLR_capture: headless swapchain + frame capture for the Deadlock renderer.
//
// Swapchains are replaced by plain device images. Acquire/present are emulated, so nothing is
// ever presented to the X server: that removes the (very slow, CPU-copy) presentation to Xvfb and
// lets the game render as fast as the GPU allows.
//
// Capture control (directory $DLR_CAPTURE_DIR, default /tmp/dlr-capture):
//   swapchain  written by the layer on swapchain creation: "<width> <height> <vkformat>\n"
//   device     written by the layer on device creation: "<vendor id> <device id> <name>\n"
//   arm        written by the controller: "<output path> <frames> <skip_frames> <lockstep>\n"
//              The layer renames it to "armed", then writes <frames> raw frames (tightly
//              packed, swapchain pixel format) to <output path> (usually a FIFO read by ffmpeg).
//              Leading frames identical to the first armed frame (demo still paused) are dropped,
//              then <skip_frames> more (preroll).
//              With lockstep=1 the layer connects to the UNIX socket $DLR_CAPTURE_DIR/lock.sock
//              and, on every present while armed, sends a report (see lockstep_wait) and waits for
//              one byte before continuing. The controller uses the pause to send per-frame console
//              commands (camera paths).
//   done       written when finished: "<frames written>\n"
//
// Frames are copied into a ring of host-visible buffers and read back RING-1 presents later,
// so the readback never stalls the game's render thread.
#define _GNU_SOURCE
#include <vulkan/vulkan.h>
#include <vulkan/vk_layer.h>

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#define EXPORT __attribute__((visibility("default")))
#define MAX_OBJS 64
#define MAX_IMAGES 8
#define MAX_SWAPCHAINS 8
#define RING 3

typedef struct {
    void *key;
    VkInstance instance;
    PFN_vkGetInstanceProcAddr gipa;
    PFN_vkDestroyInstance DestroyInstance;
    PFN_vkGetPhysicalDeviceMemoryProperties GetPhysicalDeviceMemoryProperties;
    PFN_vkGetPhysicalDeviceProperties GetPhysicalDeviceProperties;
    PFN_vkGetPhysicalDeviceProperties2 GetPhysicalDeviceProperties2;
    PFN_vkGetPhysicalDeviceProperties2 GetPhysicalDeviceProperties2KHR;
} InstanceData;

typedef struct {
    VkSwapchainKHR handle;
    VkExtent2D extent;
    VkFormat format;
    uint32_t image_count;
    VkImage images[MAX_IMAGES];
    VkDeviceMemory memory[MAX_IMAGES];
    uint32_t next_image;
} SwapchainData;

typedef struct {
    void *key;
    VkDevice device;
    VkPhysicalDevice phys;
    InstanceData *inst;
    PFN_vkGetDeviceProcAddr gdpa;
    PFN_vkSetDeviceLoaderData set_loader_data;
#define DEVICE_FUNCS(X) \
    X(DestroyDevice) X(GetDeviceQueue) X(GetDeviceQueue2) \
    X(CreateCommandPool) X(DestroyCommandPool) X(AllocateCommandBuffers) X(BeginCommandBuffer) \
    X(EndCommandBuffer) X(ResetCommandBuffer) X(CmdPipelineBarrier) X(CmdCopyImageToBuffer) X(QueueSubmit) \
    X(CreateFence) X(DestroyFence) X(WaitForFences) X(ResetFences) \
    X(CreateBuffer) X(DestroyBuffer) X(GetBufferMemoryRequirements) X(AllocateMemory) X(FreeMemory) \
    X(BindBufferMemory) X(MapMemory) X(InvalidateMappedMemoryRanges) X(CreateImage) X(DestroyImage) \
    X(GetImageMemoryRequirements) X(BindImageMemory) X(DeviceWaitIdle) X(SignalSemaphore)
#define DECL(name) PFN_vk##name name;
    DEVICE_FUNCS(DECL)
#undef DECL

    struct { VkQueue queue; uint32_t family; } queues[MAX_OBJS];
    uint32_t queue_count;
    SwapchainData swapchains[MAX_SWAPCHAINS];

    // capture resources (lazily created for one queue family)
    int cap_ready;
    uint32_t cap_family;
    VkCommandPool pool;
    struct {
        VkCommandBuffer cmd;
        VkFence fence;
        VkBuffer buf;
        VkDeviceMemory mem;
        void *mapped;
        int coherent;
        int pending;
        uint64_t gen;
        uint64_t present; // present index (since arming) of the frame in this slot
    } slots[RING];
    uint32_t next_slot;
    VkDeviceSize buf_size;
} DeviceData;

static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static InstanceData g_instances[MAX_OBJS];
static DeviceData g_devices[MAX_OBJS];

// capture state
static char g_dir[512];
static int g_out_fd = -1;
static uint64_t g_remaining, g_written, g_skip_frames, g_first_hash, g_gen;
static int g_skip_static, g_have_first; // dropping frames of the still paused demo
static int g_lock_fd = -1;
static uint64_t g_armed_presents;
// lockstep feedback: when the demo started moving, and a thumbnail of the latest read-back frame
static int64_t g_moving_start = -1;
static int64_t g_drained_index = -1;
static uint8_t g_drained_thumb[16];

static void *dkey(const void *h) { return *(void **)h; }

static InstanceData *inst_get(const void *h) {
    void *k = dkey(h);
    for (int i = 0; i < MAX_OBJS; i++) if (g_instances[i].key == k) return &g_instances[i];
    return NULL;
}

static DeviceData *dev_get(const void *h) {
    void *k = dkey(h);
    for (int i = 0; i < MAX_OBJS; i++) if (g_devices[i].key == k) return &g_devices[i];
    return NULL;
}

static const char *cap_dir(void) {
    if (!g_dir[0]) {
        const char *d = getenv("DLR_CAPTURE_DIR");
        snprintf(g_dir, sizeof g_dir, "%s", d && *d ? d : "/tmp/dlr-capture");
        mkdir(g_dir, 0777);
    }
    return g_dir;
}

static void write_file(const char *name, const char *content) {
    char path[640], tmp[660];
    snprintf(path, sizeof path, "%s/%s", cap_dir(), name);
    snprintf(tmp, sizeof tmp, "%s.tmp", path);
    FILE *f = fopen(tmp, "w");
    if (!f) return;
    fputs(content, f);
    fclose(f);
    rename(tmp, path);
}

static void log_msg(const char *fmt, const char *a) {
    fprintf(stderr, "[dlr-capture] ");
    fprintf(stderr, fmt, a);
    fputc('\n', stderr);
}

// ---------------------------------------------------------------- instance

static VKAPI_ATTR VkResult VKAPI_CALL layer_CreateInstance(const VkInstanceCreateInfo *ci, const VkAllocationCallbacks *alloc, VkInstance *out) {
    VkLayerInstanceCreateInfo *lci = (VkLayerInstanceCreateInfo *)ci->pNext;
    while (lci && !(lci->sType == VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO && lci->function == VK_LAYER_LINK_INFO))
        lci = (VkLayerInstanceCreateInfo *)lci->pNext;
    if (!lci) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = lci->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    lci->u.pLayerInfo = lci->u.pLayerInfo->pNext;
    PFN_vkCreateInstance create = (PFN_vkCreateInstance)gipa(VK_NULL_HANDLE, "vkCreateInstance");
    VkResult r = create(ci, alloc, out);
    if (r != VK_SUCCESS) return r;
    pthread_mutex_lock(&g_lock);
    for (int i = 0; i < MAX_OBJS; i++) {
        if (!g_instances[i].key) {
            InstanceData *d = &g_instances[i];
            d->key = dkey(*out);
            d->instance = *out;
            d->gipa = gipa;
            d->DestroyInstance = (PFN_vkDestroyInstance)gipa(*out, "vkDestroyInstance");
            d->GetPhysicalDeviceMemoryProperties = (PFN_vkGetPhysicalDeviceMemoryProperties)gipa(*out, "vkGetPhysicalDeviceMemoryProperties");
            d->GetPhysicalDeviceProperties = (PFN_vkGetPhysicalDeviceProperties)gipa(*out, "vkGetPhysicalDeviceProperties");
            d->GetPhysicalDeviceProperties2 = (PFN_vkGetPhysicalDeviceProperties2)gipa(*out, "vkGetPhysicalDeviceProperties2");
            d->GetPhysicalDeviceProperties2KHR = (PFN_vkGetPhysicalDeviceProperties2)gipa(*out, "vkGetPhysicalDeviceProperties2KHR");
            break;
        }
    }
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL layer_DestroyInstance(VkInstance instance, const VkAllocationCallbacks *alloc) {
    InstanceData *d = inst_get(instance);
    if (!d) return;
    PFN_vkDestroyInstance fn = d->DestroyInstance;
    pthread_mutex_lock(&g_lock);
    memset(d, 0, sizeof *d);
    pthread_mutex_unlock(&g_lock);
    fn(instance, alloc);
}

// Source 2 ignores VK_PHYSICAL_DEVICE_TYPE_CPU devices; report software rasterizers (lavapipe)
// as integrated GPUs so the game can render without any GPU.
static VKAPI_ATTR void VKAPI_CALL layer_GetPhysicalDeviceProperties(VkPhysicalDevice phys, VkPhysicalDeviceProperties *p) {
    inst_get(phys)->GetPhysicalDeviceProperties(phys, p);
    if (p->deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU) p->deviceType = VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU;
}

static VKAPI_ATTR void VKAPI_CALL layer_GetPhysicalDeviceProperties2(VkPhysicalDevice phys, VkPhysicalDeviceProperties2 *p) {
    InstanceData *d = inst_get(phys);
    (d->GetPhysicalDeviceProperties2 ? d->GetPhysicalDeviceProperties2 : d->GetPhysicalDeviceProperties2KHR)(phys, p);
    if (p->properties.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU) p->properties.deviceType = VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU;
}

// ---------------------------------------------------------------- device

static VKAPI_ATTR VkResult VKAPI_CALL layer_CreateDevice(VkPhysicalDevice phys, const VkDeviceCreateInfo *ci, const VkAllocationCallbacks *alloc, VkDevice *out) {
    VkLayerDeviceCreateInfo *lci = (VkLayerDeviceCreateInfo *)ci->pNext;
    while (lci && !(lci->sType == VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO && lci->function == VK_LAYER_LINK_INFO))
        lci = (VkLayerDeviceCreateInfo *)lci->pNext;
    if (!lci) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = lci->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    PFN_vkGetDeviceProcAddr gdpa = lci->u.pLayerInfo->pfnNextGetDeviceProcAddr;
    lci->u.pLayerInfo = lci->u.pLayerInfo->pNext;

    VkLayerDeviceCreateInfo *ldci = (VkLayerDeviceCreateInfo *)ci->pNext;
    while (ldci && !(ldci->sType == VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO && ldci->function == VK_LOADER_DATA_CALLBACK))
        ldci = (VkLayerDeviceCreateInfo *)ldci->pNext;

    InstanceData *inst = inst_get(phys);
    PFN_vkCreateDevice create = (PFN_vkCreateDevice)gipa(inst ? inst->instance : VK_NULL_HANDLE, "vkCreateDevice");
    VkResult r = create(phys, ci, alloc, out);
    if (r != VK_SUCCESS) return r;
    if (inst && inst->GetPhysicalDeviceProperties) {
        VkPhysicalDeviceProperties props;
        inst->GetPhysicalDeviceProperties(phys, &props);
        char line[320];
        snprintf(line, sizeof line, "%u %u %s\n", props.vendorID, props.deviceID, props.deviceName);
        write_file("device", line);
    }

    pthread_mutex_lock(&g_lock);
    for (int i = 0; i < MAX_OBJS; i++) {
        if (!g_devices[i].key) {
            DeviceData *d = &g_devices[i];
            memset(d, 0, sizeof *d);
            d->key = dkey(*out);
            d->device = *out;
            d->phys = phys;
            d->inst = inst;
            d->gdpa = gdpa;
            d->set_loader_data = ldci ? ldci->u.pfnSetDeviceLoaderData : NULL;
#define LOAD(name) d->name = (PFN_vk##name)gdpa(*out, "vk" #name);
            DEVICE_FUNCS(LOAD)
#undef LOAD
            break;
        }
    }
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

static void cap_release(DeviceData *d) {
    if (!d->cap_ready) return;
    for (int i = 0; i < RING; i++) {
        if (d->slots[i].pending) d->WaitForFences(d->device, 1, &d->slots[i].fence, VK_TRUE, UINT64_MAX);
        if (d->slots[i].buf) d->DestroyBuffer(d->device, d->slots[i].buf, NULL);
        if (d->slots[i].mem) d->FreeMemory(d->device, d->slots[i].mem, NULL);
        if (d->slots[i].fence) d->DestroyFence(d->device, d->slots[i].fence, NULL);
    }
    d->DestroyCommandPool(d->device, d->pool, NULL);
    memset(d->slots, 0, sizeof d->slots);
    d->cap_ready = 0;
}

static void destroy_images(DeviceData *d, SwapchainData *s) {
    for (uint32_t i = 0; i < s->image_count; i++) {
        if (s->images[i]) d->DestroyImage(d->device, s->images[i], NULL);
        if (s->memory[i]) d->FreeMemory(d->device, s->memory[i], NULL);
    }
}

static VKAPI_ATTR void VKAPI_CALL layer_DestroyDevice(VkDevice device, const VkAllocationCallbacks *alloc) {
    DeviceData *d = dev_get(device);
    if (!d) return;
    PFN_vkDestroyDevice fn = d->DestroyDevice;
    d->DeviceWaitIdle(device);
    cap_release(d);
    for (int i = 0; i < MAX_SWAPCHAINS; i++)
        if (d->swapchains[i].handle) destroy_images(d, &d->swapchains[i]);
    pthread_mutex_lock(&g_lock);
    memset(d, 0, sizeof *d);
    pthread_mutex_unlock(&g_lock);
    fn(device, alloc);
}

static void remember_queue(DeviceData *d, VkQueue q, uint32_t family) {
    pthread_mutex_lock(&g_lock);
    for (uint32_t i = 0; i < d->queue_count; i++)
        if (d->queues[i].queue == q) { pthread_mutex_unlock(&g_lock); return; }
    if (d->queue_count < MAX_OBJS) {
        d->queues[d->queue_count].queue = q;
        d->queues[d->queue_count].family = family;
        d->queue_count++;
    }
    pthread_mutex_unlock(&g_lock);
}

static VKAPI_ATTR void VKAPI_CALL layer_GetDeviceQueue(VkDevice device, uint32_t family, uint32_t index, VkQueue *q) {
    DeviceData *d = dev_get(device);
    d->GetDeviceQueue(device, family, index, q);
    if (*q) remember_queue(d, *q, family);
}

static VKAPI_ATTR void VKAPI_CALL layer_GetDeviceQueue2(VkDevice device, const VkDeviceQueueInfo2 *info, VkQueue *q) {
    DeviceData *d = dev_get(device);
    d->GetDeviceQueue2(device, info, q);
    if (*q) remember_queue(d, *q, info->queueFamilyIndex);
}

// ---------------------------------------------------------------- swapchain

static SwapchainData *sc_get(DeviceData *d, VkSwapchainKHR h) {
    for (int i = 0; i < MAX_SWAPCHAINS; i++) if (h && d->swapchains[i].handle == h) return &d->swapchains[i];
    return NULL;
}

static int find_memory(DeviceData *d, uint32_t bits, VkMemoryPropertyFlags want, VkMemoryPropertyFlags prefer, int *coherent) {
    VkPhysicalDeviceMemoryProperties mp;
    d->inst->GetPhysicalDeviceMemoryProperties(d->phys, &mp);
    VkMemoryPropertyFlags opts[2] = {want | prefer, want};
    for (int p = 0; p < 2; p++)
        for (uint32_t i = 0; i < mp.memoryTypeCount; i++)
            if ((bits & (1u << i)) && (mp.memoryTypes[i].propertyFlags & opts[p]) == opts[p]) {
                if (coherent) *coherent = (mp.memoryTypes[i].propertyFlags & VK_MEMORY_PROPERTY_HOST_COHERENT_BIT) != 0;
                return (int)i;
            }
    return -1;
}

static VkResult create_images(DeviceData *d, const VkSwapchainCreateInfoKHR *ci, SwapchainData *s) {
    uint32_t count = ci->minImageCount < 3 ? 3 : ci->minImageCount;
    if (count > MAX_IMAGES) count = MAX_IMAGES;
    // keep format lists for mutable-format swapchains
    const void *chain = NULL;
    for (const VkBaseInStructure *p = ci->pNext; p; p = p->pNext)
        if (p->sType == VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO) {
            static VkImageFormatListCreateInfo fl;
            fl = *(const VkImageFormatListCreateInfo *)p;
            fl.pNext = NULL;
            chain = &fl;
        }
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = chain,
        .flags = (ci->flags & VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR) ? (VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT) : 0,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = ci->imageFormat,
        .extent = {ci->imageExtent.width, ci->imageExtent.height, 1},
        .mipLevels = 1,
        .arrayLayers = ci->imageArrayLayers,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_OPTIMAL,
        .usage = ci->imageUsage | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        .sharingMode = ci->imageSharingMode,
        .queueFamilyIndexCount = ci->queueFamilyIndexCount,
        .pQueueFamilyIndices = ci->pQueueFamilyIndices,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    memset(s, 0, sizeof *s);
    s->extent = ci->imageExtent;
    s->format = ci->imageFormat;
    for (uint32_t i = 0; i < count; i++) {
        s->image_count = i + 1;
        if (d->CreateImage(d->device, &ici, NULL, &s->images[i]) != VK_SUCCESS) goto fail;
        VkMemoryRequirements req;
        d->GetImageMemoryRequirements(d->device, s->images[i], &req);
        int mt = find_memory(d, req.memoryTypeBits, 0, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT, NULL);
        if (mt < 0) goto fail;
        VkMemoryAllocateInfo mai = {VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, NULL, req.size, (uint32_t)mt};
        if (d->AllocateMemory(d->device, &mai, NULL, &s->memory[i]) != VK_SUCCESS) goto fail;
        if (d->BindImageMemory(d->device, s->images[i], s->memory[i], 0) != VK_SUCCESS) goto fail;
    }
    s->handle = (VkSwapchainKHR)(uintptr_t)s; // unique, never handed to the driver
    return VK_SUCCESS;
fail:
    destroy_images(d, s);
    memset(s, 0, sizeof *s);
    return VK_ERROR_OUT_OF_DEVICE_MEMORY;
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_CreateSwapchainKHR(VkDevice device, const VkSwapchainCreateInfoKHR *ci, const VkAllocationCallbacks *alloc, VkSwapchainKHR *out) {
    DeviceData *d = dev_get(device);
    pthread_mutex_lock(&g_lock);
    SwapchainData *s = NULL;
    for (int i = 0; i < MAX_SWAPCHAINS; i++) if (!d->swapchains[i].handle) { s = &d->swapchains[i]; break; }
    pthread_mutex_unlock(&g_lock);
    if (!s) return VK_ERROR_OUT_OF_HOST_MEMORY;

    VkResult r = create_images(d, ci, s);
    if (r != VK_SUCCESS) return r;
    *out = s->handle;
    char line[128];
    snprintf(line, sizeof line, "%u %u %d\n", ci->imageExtent.width, ci->imageExtent.height, (int)ci->imageFormat);
    write_file("swapchain", line);
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL layer_DestroySwapchainKHR(VkDevice device, VkSwapchainKHR sc, const VkAllocationCallbacks *alloc) {
    DeviceData *d = dev_get(device);
    SwapchainData *s = sc_get(d, sc);
    if (!s) return;
    d->DeviceWaitIdle(device);
    destroy_images(d, s);
    pthread_mutex_lock(&g_lock);
    memset(s, 0, sizeof *s);
    pthread_mutex_unlock(&g_lock);
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_GetSwapchainImagesKHR(VkDevice device, VkSwapchainKHR sc, uint32_t *count, VkImage *images) {
    DeviceData *d = dev_get(device);
    SwapchainData *s = sc_get(d, sc);
    if (!s) return VK_ERROR_SURFACE_LOST_KHR;
    if (!images) { *count = s->image_count; return VK_SUCCESS; }
    uint32_t n = *count < s->image_count ? *count : s->image_count;
    memcpy(images, s->images, n * sizeof(VkImage));
    *count = n;
    return n < s->image_count ? VK_INCOMPLETE : VK_SUCCESS;
}

// Signals an acquire's semaphore/fence with an empty submission.
static VkResult signal_acquire(DeviceData *d, VkSemaphore sem, VkFence fence) {
    if (!sem && !fence) return VK_SUCCESS;
    if (!d->queue_count) return VK_ERROR_DEVICE_LOST;
    VkSubmitInfo si = {VK_STRUCTURE_TYPE_SUBMIT_INFO, NULL, 0, NULL, NULL, 0, NULL, sem ? 1u : 0u, sem ? &sem : NULL};
    return d->QueueSubmit(d->queues[0].queue, 1, &si, fence);
}

// Hands out the images round-robin; the acquire's semaphore/fence signal right away.
static VkResult acquire(VkDevice device, VkSwapchainKHR sc, VkSemaphore sem, VkFence fence, uint32_t *index) {
    DeviceData *d = dev_get(device);
    SwapchainData *s = sc_get(d, sc);
    if (!s) return VK_ERROR_SURFACE_LOST_KHR;
    *index = s->next_image;
    s->next_image = (s->next_image + 1) % s->image_count;
    return signal_acquire(d, sem, fence);
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_AcquireNextImageKHR(VkDevice device, VkSwapchainKHR sc, uint64_t timeout, VkSemaphore sem, VkFence fence, uint32_t *index) {
    return acquire(device, sc, sem, fence, index);
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_AcquireNextImage2KHR(VkDevice device, const VkAcquireNextImageInfoKHR *info, uint32_t *index) {
    return acquire(device, info->swapchain, info->semaphore, info->fence, index);
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_WaitForPresentKHR(VkDevice device, VkSwapchainKHR sc, uint64_t id, uint64_t timeout) {
    return VK_SUCCESS;
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_GetSwapchainStatusKHR(VkDevice device, VkSwapchainKHR sc) {
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL layer_SetHdrMetadataEXT(VkDevice device, uint32_t n, const VkSwapchainKHR *sc, const VkHdrMetadataEXT *md) {
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_ReleaseSwapchainImagesEXT(VkDevice device, const VkReleaseSwapchainImagesInfoEXT *info) {
    return VK_SUCCESS;
}

// NVIDIA Reflex (VK_NV_low_latency2) takes swapchain handles, which the driver never saw:
// emulate it (the latency sleep returns immediately).
static VKAPI_ATTR VkResult VKAPI_CALL layer_SetLatencySleepModeNV(VkDevice device, VkSwapchainKHR sc, const VkLatencySleepModeInfoNV *info) {
    return VK_SUCCESS;
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_LatencySleepNV(VkDevice device, VkSwapchainKHR sc, const VkLatencySleepInfoNV *info) {
    DeviceData *d = dev_get(device);
    VkSemaphoreSignalInfo si = {VK_STRUCTURE_TYPE_SEMAPHORE_SIGNAL_INFO, NULL, info->signalSemaphore, info->value};
    if (!d->SignalSemaphore) d->SignalSemaphore = (PFN_vkSignalSemaphore)d->gdpa(device, "vkSignalSemaphoreKHR");
    if (d->SignalSemaphore) d->SignalSemaphore(device, &si);
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL layer_SetLatencyMarkerNV(VkDevice device, VkSwapchainKHR sc, const VkSetLatencyMarkerInfoNV *info) {
}

static VKAPI_ATTR void VKAPI_CALL layer_GetLatencyTimingsNV(VkDevice device, VkSwapchainKHR sc, VkGetLatencyMarkerInfoNV *info) {
    info->timingCount = 0;
}

// ---------------------------------------------------------------- capture

static int cap_prepare(DeviceData *d, uint32_t family, VkDeviceSize size) {
    if (d->cap_ready && d->cap_family == family && d->buf_size >= size) return 1;
    cap_release(d);
    VkCommandPoolCreateInfo pci = {VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, NULL, VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, family};
    if (d->CreateCommandPool(d->device, &pci, NULL, &d->pool) != VK_SUCCESS) return 0;
    d->cap_ready = 1; // from here on cap_release cleans up partial state
    d->cap_family = family;
    d->buf_size = size;
    d->next_slot = 0;
    for (int i = 0; i < RING; i++) {
        __typeof__(d->slots[0]) *sl = &d->slots[i];
        VkCommandBufferAllocateInfo cai = {VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, NULL, d->pool, VK_COMMAND_BUFFER_LEVEL_PRIMARY, 1};
        if (d->AllocateCommandBuffers(d->device, &cai, &sl->cmd) != VK_SUCCESS) goto fail;
        if (d->set_loader_data) d->set_loader_data(d->device, sl->cmd);
        else *(void **)sl->cmd = *(void **)d->device;
        VkFenceCreateInfo fci = {VK_STRUCTURE_TYPE_FENCE_CREATE_INFO, NULL, 0};
        if (d->CreateFence(d->device, &fci, NULL, &sl->fence) != VK_SUCCESS) goto fail;
        VkBufferCreateInfo bci = {VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, NULL, 0, size, VK_BUFFER_USAGE_TRANSFER_DST_BIT, VK_SHARING_MODE_EXCLUSIVE, 0, NULL};
        if (d->CreateBuffer(d->device, &bci, NULL, &sl->buf) != VK_SUCCESS) goto fail;
        VkMemoryRequirements req;
        d->GetBufferMemoryRequirements(d->device, sl->buf, &req);
        int mt = find_memory(d, req.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT, VK_MEMORY_PROPERTY_HOST_CACHED_BIT, &sl->coherent);
        if (mt < 0) goto fail;
        VkMemoryAllocateInfo mai = {VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, NULL, req.size, (uint32_t)mt};
        if (d->AllocateMemory(d->device, &mai, NULL, &sl->mem) != VK_SUCCESS) goto fail;
        d->BindBufferMemory(d->device, sl->buf, sl->mem, 0);
        if (d->MapMemory(d->device, sl->mem, 0, VK_WHOLE_SIZE, 0, &sl->mapped) != VK_SUCCESS) goto fail;
    }
    return 1;
fail:
    cap_release(d);
    return 0;
}

static void check_control(void) {
    if (g_out_fd >= 0) return;
    char path[640];
    snprintf(path, sizeof path, "%s/arm", cap_dir());
    FILE *f = fopen(path, "r");
    if (!f) return;
    char out[512] = {0};
    unsigned long long n = 0, skip_frames = 0;
    int lockstep = 0;
    int got = fscanf(f, "%511s %llu %llu %d", out, &n, &skip_frames, &lockstep);
    fclose(f);
    char armed[640];
    snprintf(armed, sizeof armed, "%s/armed", cap_dir());
    rename(path, armed);
    if (got < 2 || n == 0) return;
    g_out_fd = open(out, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (g_out_fd < 0) { log_msg("cannot open output %s", out); return; }
    // a larger pipe buffer lets the game run ahead of ffmpeg for a moment (best effort)
    fcntl(g_out_fd, F_SETPIPE_SZ, 1 << 20);
    g_remaining = n;
    g_written = 0;
    g_skip_static = 1;
    g_skip_frames = skip_frames;
    g_have_first = 0;
    g_gen++;
    g_armed_presents = 0;
    g_moving_start = -1;
    g_drained_index = -1;
    if (lockstep == 1) {
        struct sockaddr_un addr = {.sun_family = AF_UNIX};
        int len = snprintf(addr.sun_path, sizeof addr.sun_path, "%s/lock.sock", cap_dir());
        if (len < 0 || (size_t)len >= sizeof addr.sun_path) {
            log_msg("lockstep: the path of the capture directory is too long: %s", cap_dir());
            return;
        }
        g_lock_fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (g_lock_fd >= 0 && connect(g_lock_fd, (struct sockaddr *)&addr, sizeof addr) != 0) {
            log_msg("lockstep: cannot connect to %s", addr.sun_path);
            close(g_lock_fd);
            g_lock_fd = -1;
        }
    }
    log_msg("armed: %s", out);
}

// Lockstep: report the present (plus feedback about read-back frames) and wait for the
// controller's go. Message: u64 present index, i64 present index at which the demo started
// moving (-1 = not yet), i64 present index of the latest read-back frame (-1 = none new), and a
// 4x4 luma thumbnail of that frame. All little endian.
static void lockstep_wait(void) {
    if (g_lock_fd < 0) return;
    uint8_t msg[40];
    uint64_t index = g_armed_presents++;
    memcpy(msg, &index, 8);
    memcpy(msg + 8, &g_moving_start, 8);
    memcpy(msg + 16, &g_drained_index, 8);
    memcpy(msg + 24, g_drained_thumb, 16);
    g_drained_index = -1;
    char go;
    if (send(g_lock_fd, msg, sizeof msg, MSG_NOSIGNAL) != (ssize_t)sizeof msg || recv(g_lock_fd, &go, 1, 0) != 1) {
        log_msg("lockstep: controller went away%s", "");
        close(g_lock_fd);
        g_lock_fd = -1;
    }
}

static uint64_t frame_hash(const uint8_t *p, size_t len) {
    uint64_t h = 1469598103934665603ULL;
    size_t step = len / 4096 + 1;
    for (size_t i = 0; i < len; i += step) { h ^= p[i]; h *= 1099511628211ULL; }
    return h;
}

static void finish_capture(void) {
    if (g_lock_fd >= 0) {
        close(g_lock_fd);
        g_lock_fd = -1;
    }
    close(g_out_fd);
    g_out_fd = -1;
    char line[64];
    snprintf(line, sizeof line, "%llu\n", (unsigned long long)g_written);
    write_file("done", line);
    log_msg("capture finished (%s)", line);
}

static int write_all(int fd, const uint8_t *p, size_t len) {
    while (len) {
        ssize_t w = write(fd, p, len);
        if (w < 0) { if (errno == EINTR) continue; return 0; }
        p += w;
        len -= (size_t)w;
    }
    return 1;
}

// 4x4 grid of average green values (a cheap luma proxy) for lockstep calibration.
static void thumbnail(const uint8_t *px, VkExtent2D e, uint8_t out[16]) {
    for (uint32_t cy = 0; cy < 4; cy++)
        for (uint32_t cx = 0; cx < 4; cx++) {
            uint32_t sum = 0;
            for (uint32_t sy = 0; sy < 8; sy++)
                for (uint32_t sx = 0; sx < 8; sx++) {
                    uint32_t x = (cx * 8 + sx) * e.width / 32, y = (cy * 8 + sy) * e.height / 32;
                    sum += px[((size_t)y * e.width + x) * 4 + 1];
                }
            out[cy * 4 + cx] = (uint8_t)(sum / 64);
        }
}

// Waits for a readback slot (if a copy is in flight) and hands its frame to the output.
static void drain_slot(DeviceData *d, uint32_t slot, VkExtent2D e) {
    VkDeviceSize size = (VkDeviceSize)e.width * e.height * 4;
    __typeof__(d->slots[0]) *sl = &d->slots[slot];
    if (!sl->pending) return;
    d->WaitForFences(d->device, 1, &sl->fence, VK_TRUE, UINT64_MAX);
    sl->pending = 0;
    if (g_out_fd < 0 || sl->gen != g_gen) return; // frame belongs to a finished capture
    if (!sl->coherent) {
        VkMappedMemoryRange range = {VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE, NULL, sl->mem, 0, VK_WHOLE_SIZE};
        d->InvalidateMappedMemoryRanges(d->device, 1, &range);
    }
    const uint8_t *px = sl->mapped;
    if (g_lock_fd >= 0) {
        thumbnail(px, e, g_drained_thumb);
        g_drained_index = (int64_t)sl->present;
    }
    int keep = 1;
    if (g_skip_static) {
        uint64_t h = frame_hash(px, (size_t)size);
        if (!g_have_first) { g_first_hash = h; g_have_first = 1; keep = 0; }
        else if (h == g_first_hash) keep = 0;
        else { g_skip_static = 0; g_moving_start = (int64_t)sl->present; }
    }
    if (keep && g_skip_frames) { g_skip_frames--; keep = 0; }
    if (!keep) return;
    if (!write_all(g_out_fd, px, (size_t)size)) { log_msg("write failed: %s", strerror(errno)); finish_capture(); return; }
    g_written++;
    if (--g_remaining == 0) finish_capture();
}

// Wait stages for a present's semaphores (at most 16 are honoured).
static uint32_t wait_stages(uint32_t count, VkPipelineStageFlags stages[16]) {
    if (count > 16) count = 16;
    for (uint32_t i = 0; i < count; i++) stages[i] = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
    return count;
}

// Records a copy of `img` into the next readback slot. Waits for `waits` before copying.
static int submit_copy(DeviceData *d, VkQueue queue, uint32_t family, SwapchainData *s, VkImage img,
                       uint32_t wait_count, const VkSemaphore *waits) {
    VkExtent2D e = s->extent;
    VkDeviceSize size = (VkDeviceSize)e.width * e.height * 4;
    if (!cap_prepare(d, family, size)) {
        log_msg("capture resource setup failed%s", "");
        return 0;
    }
    uint32_t slot = d->next_slot;
    d->next_slot = (slot + 1) % RING;
    drain_slot(d, slot, e); // reuse the slot holding the oldest in-flight frame
    if (g_out_fd < 0) return 0;
    __typeof__(d->slots[0]) *sl = &d->slots[slot];

    d->ResetCommandBuffer(sl->cmd, 0);
    VkCommandBufferBeginInfo bi = {VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, NULL, VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT, NULL};
    d->BeginCommandBuffer(sl->cmd, &bi);
    VkImageMemoryBarrier to_src = {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, NULL, VK_ACCESS_MEMORY_WRITE_BIT, VK_ACCESS_TRANSFER_READ_BIT,
        VK_IMAGE_LAYOUT_PRESENT_SRC_KHR, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, VK_QUEUE_FAMILY_IGNORED, VK_QUEUE_FAMILY_IGNORED, img,
        {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    d->CmdPipelineBarrier(sl->cmd, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, NULL, 0, NULL, 1, &to_src);
    VkBufferImageCopy region = {0, 0, 0, {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, {0, 0, 0}, {e.width, e.height, 1}};
    d->CmdCopyImageToBuffer(sl->cmd, img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, sl->buf, 1, &region);
    VkImageMemoryBarrier to_present = to_src;
    to_present.srcAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
    to_present.dstAccessMask = 0;
    to_present.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
    to_present.newLayout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
    VkBufferMemoryBarrier host_read = {VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER, NULL, VK_ACCESS_TRANSFER_WRITE_BIT, VK_ACCESS_HOST_READ_BIT,
        VK_QUEUE_FAMILY_IGNORED, VK_QUEUE_FAMILY_IGNORED, sl->buf, 0, VK_WHOLE_SIZE};
    d->CmdPipelineBarrier(sl->cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT | VK_PIPELINE_STAGE_HOST_BIT,
        0, 0, NULL, 1, &host_read, 1, &to_present);
    d->EndCommandBuffer(sl->cmd);

    VkPipelineStageFlags stages[16];
    wait_count = wait_stages(wait_count, stages);
    VkSubmitInfo si = {VK_STRUCTURE_TYPE_SUBMIT_INFO, NULL, wait_count, waits, stages, 1, &sl->cmd, 0, NULL};
    d->ResetFences(d->device, 1, &sl->fence);
    if (d->QueueSubmit(queue, 1, &si, sl->fence) != VK_SUCCESS) return 0;
    sl->pending = 1;
    sl->gen = g_gen;
    sl->present = g_armed_presents;
    return 1;
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_QueuePresentKHR(VkQueue queue, const VkPresentInfoKHR *info) {
    DeviceData *d = dev_get(queue);
    check_control();
    uint32_t family = UINT32_MAX;
    for (uint32_t i = 0; i < d->queue_count; i++) if (d->queues[i].queue == queue) family = d->queues[i].family;
    SwapchainData *s = info->swapchainCount == 1 ? sc_get(d, info->pSwapchains[0]) : NULL;

    int copied = 0;
    if (s && g_out_fd >= 0 && family != UINT32_MAX)
        copied = submit_copy(d, queue, family, s, s->images[info->pImageIndices[0]], info->waitSemaphoreCount, info->pWaitSemaphores);
    if (!copied && info->waitSemaphoreCount) {
        // consume the wait semaphores, as a real present would
        VkPipelineStageFlags stages[16];
        uint32_t n = wait_stages(info->waitSemaphoreCount, stages);
        VkSubmitInfo si = {VK_STRUCTURE_TYPE_SUBMIT_INFO, NULL, n, info->pWaitSemaphores, stages, 0, NULL, 0, NULL};
        d->QueueSubmit(queue, 1, &si, VK_NULL_HANDLE);
    }
    // VK_EXT_swapchain_maintenance1: present fences must signal once the "presentation" is done
    for (const VkBaseInStructure *p = info->pNext; p; p = p->pNext) {
        if (p->sType != VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT) continue;
        const VkSwapchainPresentFenceInfoEXT *pf = (const VkSwapchainPresentFenceInfoEXT *)p;
        for (uint32_t i = 0; i < pf->swapchainCount; i++) {
            if (!pf->pFences[i]) continue;
            VkSubmitInfo si = {VK_STRUCTURE_TYPE_SUBMIT_INFO, NULL, 0, NULL, NULL, 0, NULL, 0, NULL};
            d->QueueSubmit(queue, 1, &si, pf->pFences[i]);
        }
    }
    if (info->pResults) for (uint32_t i = 0; i < info->swapchainCount; i++) info->pResults[i] = VK_SUCCESS;
    if (g_out_fd >= 0) lockstep_wait();
    return VK_SUCCESS;
}

// ---------------------------------------------------------------- dispatch

static PFN_vkVoidFunction intercept(const char *name) {
#define I(fn) if (!strcmp(name, "vk" #fn)) return (PFN_vkVoidFunction)layer_##fn
    I(CreateInstance); I(DestroyInstance); I(CreateDevice); I(GetPhysicalDeviceProperties); I(GetPhysicalDeviceProperties2);
    if (!strcmp(name, "vkGetPhysicalDeviceProperties2KHR")) return (PFN_vkVoidFunction)layer_GetPhysicalDeviceProperties2;
    I(DestroyDevice); I(GetDeviceQueue); I(GetDeviceQueue2);
    I(CreateSwapchainKHR); I(DestroySwapchainKHR); I(GetSwapchainImagesKHR); I(AcquireNextImageKHR);
    I(AcquireNextImage2KHR); I(QueuePresentKHR);
#undef I
    return NULL;
}

// Functions that only exist with optional extensions: only intercepted if the driver has them.
static PFN_vkVoidFunction intercept_optional(const char *name) {
#define I(fn) if (!strcmp(name, "vk" #fn)) return (PFN_vkVoidFunction)layer_##fn
    I(WaitForPresentKHR); I(GetSwapchainStatusKHR); I(SetHdrMetadataEXT); I(ReleaseSwapchainImagesEXT);
    I(SetLatencySleepModeNV); I(LatencySleepNV); I(SetLatencyMarkerNV); I(GetLatencyTimingsNV);
#undef I
    if (!strcmp(name, "vkReleaseSwapchainImagesKHR")) return (PFN_vkVoidFunction)layer_ReleaseSwapchainImagesEXT;
    return NULL;
}

EXPORT VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL dlr_GetDeviceProcAddr(VkDevice device, const char *name);

EXPORT VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL dlr_GetInstanceProcAddr(VkInstance instance, const char *name) {
    if (!strcmp(name, "vkGetInstanceProcAddr")) return (PFN_vkVoidFunction)dlr_GetInstanceProcAddr;
    if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)dlr_GetDeviceProcAddr;
    PFN_vkVoidFunction f = intercept(name);
    if (f) return f;
    if (!instance) return NULL;
    InstanceData *d = inst_get(instance);
    if (!d) return NULL;
    PFN_vkVoidFunction next = d->gipa(instance, name);
    if (next && (f = intercept_optional(name))) return f;
    return next;
}

EXPORT VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL dlr_GetDeviceProcAddr(VkDevice device, const char *name) {
    if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)dlr_GetDeviceProcAddr;
    PFN_vkVoidFunction f = intercept(name);
    if (f && strcmp(name, "vkCreateInstance") && strcmp(name, "vkDestroyInstance") && strcmp(name, "vkCreateDevice")
        && strncmp(name, "vkGetPhysicalDevice", 19)) return f;
    DeviceData *d = dev_get(device);
    if (!d) return NULL;
    PFN_vkVoidFunction next = d->gdpa(device, name);
    if (next && (f = intercept_optional(name))) return f;
    return next;
}

EXPORT VKAPI_ATTR VkResult VKAPI_CALL dlr_NegotiateLoaderLayerInterfaceVersion(VkNegotiateLayerInterface *v) {
    if (v->loaderLayerInterfaceVersion > 2) v->loaderLayerInterfaceVersion = 2;
    v->pfnGetInstanceProcAddr = dlr_GetInstanceProcAddr;
    v->pfnGetDeviceProcAddr = dlr_GetDeviceProcAddr;
    v->pfnGetPhysicalDeviceProcAddr = NULL;
    return VK_SUCCESS;
}
