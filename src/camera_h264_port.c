#include <stddef.h>
#include <stdint.h>

extern void *camera_h264_alloc(size_t bytes, int zero);
extern void camera_h264_free(void *memory);
extern _Noreturn void camera_h264_unexpected_task(void);

void *heap_caps_malloc_prefer(size_t bytes, size_t count, ...) {
    return camera_h264_alloc(bytes, 0);
}

void *heap_caps_calloc_prefer(size_t count, size_t bytes, size_t preferences, ...) {
    if (count != 0 && bytes > SIZE_MAX / count) {
        return NULL;
    }
    return camera_h264_alloc(count * bytes, 1);
}

void heap_caps_free(void *memory) {
    camera_h264_free(memory);
}

uint32_t esp_log_timestamp(void) {
    return 0;
}

void esp_log_write(int level, const char *tag, const char *format, ...) {}

// The decoder is configured for one task. Fail visibly if a different binary
// unexpectedly reaches the FreeRTOS-only parallel decode path.
#define TASK_ONLY(symbol) \
    void symbol(void) { camera_h264_unexpected_task(); }

TASK_ONLY(vEventGroupDelete)
TASK_ONLY(vTaskDelete)
TASK_ONLY(xEventGroupClearBits)
TASK_ONLY(xEventGroupCreate)
TASK_ONLY(xEventGroupSetBits)
TASK_ONLY(xEventGroupWaitBits)
TASK_ONLY(xTaskCreatePinnedToCore)
TASK_ONLY(xTaskGenericNotify)
TASK_ONLY(xTaskGenericNotifyWait)
