// Shared foreground classifier used by switch/dev.c and offline unit tests.
// Only list transient Horizon Library Applets (0x01000000000010XX) that run while
// a system dialog is shown. Never list resident sysmodules (0x...00XX, e.g. fatal
// 0x0034) or always-resident applets (qlaunch 0x1000, overlayDisp 0x100C).
#ifndef NX_FOREGROUND_H
#define NX_FOREGROUND_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

static const uint64_t NX_DIALOG_APPLETS[] = {
    0x0100000000001005ULL, // LibraryAppletError ("The software was closed because an error occurred", error codes)
    0x0100000000001007ULL, // LibraryAppletPlayerSelect ("Who is using the software?")
    0x0100000000001008ULL, // LibraryAppletSwkbd (software keyboard)
    0x0100000000001003ULL, // LibraryAppletController (controller grip/pairing dialog)
};

static inline uint8_t nx_classify_foreground(
    bool (*is_running)(uint64_t tid, void *ctx),
    void *ctx,
    bool app_running,
    bool home_ok
) {
    for (size_t i = 0; i < sizeof NX_DIALOG_APPLETS / sizeof *NX_DIALOG_APPLETS; ++i) {
        if (is_running(NX_DIALOG_APPLETS[i], ctx)) return 3; // system_message
    }
    if (app_running) return 2; // game
    if (home_ok) return 1;     // home
    return 0;                  // unknown
}

#endif
