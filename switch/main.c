#include "files.h"
#include <string.h>
#include <switch.h>

u32 __nx_applet_type = AppletType_None;

void __libnx_initheap(void) {
    static char heap[128 * 1024] __attribute__((aligned(16)));
    extern char *fake_heap_start, *fake_heap_end;
    fake_heap_start = heap;
    fake_heap_end = heap + sizeof heap;
}

u32 __nx_fs_num_sessions = 1;
void __appInit(void) {}
void __appExit(void) {}

int main(void) {
    if (R_FAILED(smInitialize())) return 1;
    SetSysFirmwareVersion fw = {0};
    SetSysProductModel model = SetSysProductModel_Invalid;
    if (R_FAILED(setsysInitialize())) return 1;
    Result rc = setsysGetFirmwareVersion(&fw);
    setsysGetProductModel(&model);
    setsysExit();
    if (R_FAILED(rc)) return 1;
    hosversionSet(MAKEHOSVERSION(fw.major, fw.minor, fw.micro));

    const UsbCommsInterfaceInfo iface = {0xff, 0x4e, 0x58};
    if (R_FAILED(usbCommsInitializeEx(1, &iface, 0x057e, 0x3000))) return 1;

    for (;;) {
        size_t n = usbCommsRead(io_buf[0], CONTROL_SIZE);
        if (!n) {
            svcSleepThread(100000000);
            continue;
        }
        if (n >= 32 && !memcmp(io_buf[0], "NXFILE03", 8)) {
            file_handle(n);
            continue;
        }
        if (n != 16 || memcmp(io_buf[0], "NXSTAT01", 8)) continue;

        // Echo the request ID so a delayed reply cannot confirm a later probe.
        io_buf[0][16] = model;
        io_buf[0][17] = fw.major;
        io_buf[0][18] = fw.minor;
        io_buf[0][19] = fw.micro;
        io_buf[0][20] = 255;
        if (R_SUCCEEDED(psmInitialize())) {
            u32 battery;
            if (R_SUCCEEDED(psmGetBatteryChargePercentage(&battery)) && battery <= 100)
                io_buf[0][20] = battery;
            psmExit();
        }
        io_buf[0][21] = 2; // Streamed file transfer support.
        io_buf[0][22] = 1; // File management.
        io_buf[0][23] = model == SetSysProductModel_Iowa ? 4 : 0;
        usbCommsWrite(io_buf[0], 24);
    }
}
