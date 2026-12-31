#pragma once
#include <switch.h>

#define MODULE_DIR "/atmosphere/contents/420000004e584301/"
#define MODULE_FILE MODULE_DIR "exefs.nsp"

enum { BUILD_ID = 12, SCREEN, UNLOCK, REBOOT, INSTALL, INPUT, BOOT_INPUT = 25, APP_CLOSE = 30, EXT_STATUS = 31 };
enum { BUSY = 0xff000006, WRONG_BOOT, BAD_IMAGE, RESTORE_FAILED, RTC_FAILED, NO_APP = 0xff000010, WRONG_TITLE = 0xff000011 };

typedef struct {
    u64 title_id;
    u8 flags;        // bit 0: home_ready, bit 1: running_hbl_known, bit 2: running_hbl
    u8 foreground;   // 0: unknown, 1: home, 2: game, 3: system_message
    u8 charger_type; // 0: none, 1: official, 2: usb, 3: unsupported, 255: unreadable
    u8 reserved;
    u32 cpu_hz;      // 0: unreadable
    u32 gpu_hz;      // 0: unreadable
    u32 mem_hz;      // 0: unreadable
    s32 soc_temp_mc; // INT32_MIN: unreadable (milli-Celsius)
    s32 pcb_temp_mc; // INT32_MIN: unreadable (milli-Celsius)
} DevExtStatus;

Result dev_request(FsFileSystem *sd, u8 *p, u32 len, u32 *out);
void dev_runtime_info(u64 *title_id, u8 *flags);
void dev_ext_status(DevExtStatus *out);
bool lock_screen(const unsigned char *data, size_t size);
void boot_unlock_start(void);
