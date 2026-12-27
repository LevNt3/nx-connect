#include "screen.h"
#include "dev.h"
#include "lan.h"

// The system answers a capture within a second or two, unless the graphics have hung.
#define CAPTURE_LIMIT 5000000000ULL

u8 jpeg[CAPSSC_JPEG_BUFFER_SIZE] __attribute__((aligned(4096)));
u64 jpeg_size;

static Mutex lock;
static CondVar changed;
static bool started, busy;
static Result result;
static Thread thread;
static alignas(0x1000) u8 stack[0x4000];

static Result shoot(void) {
    Result rc = capsscInitialize();
    if (R_FAILED(rc)) return rc;
    rc = capsscCaptureJpegScreenShot(&jpeg_size, jpeg, sizeof jpeg, ViLayerStack_Default, 1000000000);
    if (R_FAILED(rc))
        rc = capsscCaptureJpegScreenShot(&jpeg_size, jpeg, sizeof jpeg, ViLayerStack_Lcd, 1000000000);
    capsscExit();
    if (R_SUCCEEDED(rc) && (!jpeg_size || jpeg_size > sizeof jpeg)) return BAD_IMAGE;
    return rc;
}

static void worker(void *arg) {
    (void)arg;
    mutexLock(&lock);
    for (;;) {
        while (!busy) condvarWait(&changed, &lock);
        mutexUnlock(&lock);
        Result rc = shoot();
        mutexLock(&lock);
        result = rc;
        busy = false;
        condvarWakeAll(&changed);
    }
}

// With hung graphics the system call ignores its own timeout and never returns. It cannot be
// cancelled, so it gets its own thread and the caller stops waiting for it.
Result capture(void) {
    Result rc = 0;
    mutexLock(&lock);
    if (!started) {
        rc = threadCreate(&thread, worker, NULL, stack, sizeof stack, 45, 3);
        if (R_SUCCEEDED(rc)) {
            rc = threadStart(&thread);
            if (R_FAILED(rc)) threadClose(&thread);
        }
        started = R_SUCCEEDED(rc);
    }
    // While busy, an earlier capture still owns jpeg.
    if (started && busy) rc = SCREEN_STUCK;
    if (R_SUCCEEDED(rc)) {
        busy = true;
        condvarWakeAll(&changed);
        while (busy && R_SUCCEEDED(condvarWaitTimeout(&changed, &lock, CAPTURE_LIMIT))) {}
        rc = busy ? SCREEN_STUCK : result;
    }
    mutexUnlock(&lock);
    return rc;
}

void send_screen(void) {
    io_write_all(jpeg, jpeg_size);
}
