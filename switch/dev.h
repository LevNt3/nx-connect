#pragma once
#include <switch.h>

#define MODULE_DIR "/atmosphere/contents/420000004e584301/"
#define MODULE_FILE MODULE_DIR "exefs.nsp"

enum { BUILD_ID = 12, SCREEN, UNLOCK, REBOOT, INSTALL, INPUT };
enum { BUSY = 0xff000006, WRONG_BOOT, BAD_IMAGE, RESTORE_FAILED, RTC_FAILED };

Result dev_request(FsFileSystem *sd, u8 *p, u32 len, u32 *out);
void send_screen(void);
