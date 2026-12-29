#pragma once
#include <switch.h>

#define MODULE_DIR "/atmosphere/contents/420000004e584301/"
#define MODULE_FILE MODULE_DIR "exefs.nsp"

enum { BUILD_ID = 12, SCREEN, UNLOCK, REBOOT, INSTALL, INPUT, BOOT_INPUT = 25 };
enum { BUSY = 0xff000006, WRONG_BOOT, BAD_IMAGE, RESTORE_FAILED, RTC_FAILED };

Result dev_request(FsFileSystem *sd, u8 *p, u32 len, u32 *out);
void dev_runtime_info(u64 *title_id, u8 *flags);
bool lock_screen(const unsigned char *data, size_t size);
void boot_unlock_start(void);
