#include "dev.h"
#include "files.h"
#include "lan.h"
#include <string.h>
#include <switch.h>

u32 __nx_applet_type = AppletType_None;

void __libnx_initheap(void) {
    static char heap[384 * 1024] __attribute__((aligned(16)));
    extern char *fake_heap_start, *fake_heap_end;
    fake_heap_start = heap;
    fake_heap_end = heap + sizeof heap;
}

u32 __nx_fs_num_sessions = 1;
void __appInit(void) {}
void __appExit(void) {}

static SetSysFirmwareVersion g_fw;
static SetSysProductModel g_model = SetSysProductModel_Invalid;

void fill_status_packet(u8 *buf) {
    // Echo the request ID so a delayed reply cannot confirm a later probe.
    buf[16] = g_model;
    buf[17] = g_fw.major;
    buf[18] = g_fw.minor;
    buf[19] = g_fw.micro;
    buf[20] = 255;
    if (R_SUCCEEDED(psmInitialize())) {
        u32 battery;
        if (R_SUCCEEDED(psmGetBatteryChargePercentage(&battery)) && battery <= 100)
            buf[20] = battery;
        psmExit();
    }
    buf[21] = 2; // Streamed file transfer support.
    buf[22] = 1; // File management.
    buf[23] = g_model == SetSysProductModel_Iowa ? 10 : 0;
}

int main(void) {
    if (R_FAILED(smInitialize())) return 1;
    if (R_FAILED(setsysInitialize())) return 1;
    Result rc = setsysGetFirmwareVersion(&g_fw);
    setsysGetProductModel(&g_model);
    setsysExit();
    if (R_FAILED(rc)) return 1;
    hosversionSet(MAKEHOSVERSION(g_fw.major, g_fw.minor, g_fw.micro));

    const UsbCommsInterfaceInfo iface = {0xff, 0x4e, 0x58};
    if (R_FAILED(usbCommsInitializeEx(1, &iface, 0x057e, 0x3000))) return 1;
    lan_init(g_model, g_fw.major, g_fw.minor, g_fw.micro);
    if (g_model == SetSysProductModel_Iowa) boot_unlock_start();

    // Dedicated USB receive buffer so idle usb:ds DMA never pins or clobbers io_buf[0].
    static u8 usb_ctrl[CONTROL_SIZE] __attribute__((aligned(4096)));
    for (;;) {
        size_t n = usbCommsRead(usb_ctrl, CONTROL_SIZE);
        if (!n) {
            svcSleepThread(100000000);
            continue;
        }
        lan_lock();
        memcpy(io_buf[0], usb_ctrl, n);
        if (n >= 32 && !memcmp(io_buf[0], "NXFILE03", 8)) {
            file_handle(n);
            lan_unlock();
            continue;
        }
        if (n == 16 && !memcmp(io_buf[0], "NXSTAT01", 8)) {
            fill_status_packet(io_buf[0]);
            usbCommsWrite(io_buf[0], 24);
        }
        lan_unlock();
    }
}
