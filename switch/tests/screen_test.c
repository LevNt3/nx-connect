// Runs screen.c with a system call that can hang, one Switch second taking 20 ms.
#include "../dev.h"
#include "../screen.h"
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

enum { NO_DISPLAY = 0x1234, NO_THREADS = 0x4321, TIMED_OUT = 0xea01 };

static int failures, checks;
#define CHECK(x) do { checks++; if (!(x)) { failures++; printf("line %d: %s\n", __LINE__, #x); } } while (0)

static bool refuse_thread;
static _Atomic bool hang;
static _Atomic int calls;
static ViLayerStack works = ViLayerStack_Default;
static _Atomic u8 picture = 1;
static size_t sent;

Result condvarWaitTimeout(CondVar *c, Mutex *m, u64 ns) {
    struct timespec t;
    clock_gettime(CLOCK_REALTIME, &t);
    u64 end = t.tv_nsec + ns / 50;
    t.tv_sec += end / 1000000000;
    t.tv_nsec = end % 1000000000;
    return pthread_cond_timedwait(c, m, &t) ? TIMED_OUT : 0;
}

static void (*thread_entry)(void *);
static void *run(void *arg) { thread_entry(arg); return NULL; }
Result threadCreate(Thread *t, void (*entry)(void *), void *arg, void *stack, size_t size, int prio, int cpu) {
    (void)t; (void)arg; (void)stack; (void)size; (void)prio; (void)cpu;
    thread_entry = entry;
    return refuse_thread ? NO_THREADS : 0;
}
Result threadStart(Thread *t) { return pthread_create(t, NULL, run, NULL) ? NO_THREADS : 0; }
Result threadClose(Thread *t) { (void)t; return 0; }

Result capsscInitialize(void) { return 0; }
void capsscExit(void) {}
Result capsscCaptureJpegScreenShot(u64 *size, void *buf, size_t max, ViLayerStack stack, s64 timeout) {
    (void)max; (void)timeout;
    calls++;
    while (hang) usleep(1000);
    if (stack != works) return NO_DISPLAY;
    *size = 1000;
    memset(buf, picture, 1000);
    return 0;
}
bool io_write_all(const void *buf, size_t n) { (void)buf; sent = n; return true; }

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

int main(void) {
    refuse_thread = true;
    CHECK(capture() == NO_THREADS);
    refuse_thread = false;
    CHECK(capture() == 0 && jpeg_size == 1000 && jpeg[999] == 1);
    send_screen();
    CHECK(sent == 1000);
    works = ViLayerStack_Lcd;
    picture = 2;
    CHECK(capture() == 0 && jpeg[0] == 2);
    works = -1;
    CHECK(capture() == NO_DISPLAY);
    works = ViLayerStack_Default;

    hang = true;
    double start = now();
    CHECK(capture() == SCREEN_STUCK && now() - start >= 0.09);
    int before = calls;
    start = now();
    CHECK(capture() == SCREEN_STUCK && now() - start < 0.09 && calls == before); // fails at once
    picture = 3;
    hang = false;
    usleep(100000); // the late picture is dropped, and the next one is fresh
    picture = 4;
    for (int i = 0; i < 100; i++) CHECK(capture() == 0 && jpeg[0] == 4 && jpeg[999] == 4);

    printf("%d checks, %d failed\n", checks, failures);
    return failures != 0;
}
