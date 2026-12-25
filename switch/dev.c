#include "dev.h"
#include "files.h"
#include <stdio.h>
#include <string.h>

#define TRY(call) do { Result result = (call); if (R_FAILED(result)) return result; } while (0)

static u8 jpeg[CAPSSC_JPEG_BUFFER_SIZE] __attribute__((aligned(4096)));
static u64 jpeg_size;

static Result capture(void) {
    TRY(capsscInitialize());
    Result rc = capsscCaptureJpegScreenShot(&jpeg_size, jpeg, sizeof jpeg,
                                           ViLayerStack_Default, 1000000000);
    if (R_FAILED(rc))
        rc = capsscCaptureJpegScreenShot(&jpeg_size, jpeg, sizeof jpeg, ViLayerStack_Lcd, 1000000000);
    capsscExit();
    if (R_SUCCEEDED(rc) && (!jpeg_size || jpeg_size > sizeof jpeg)) return BAD_IMAGE;
    return rc;
}

void send_screen(void) {
    usbCommsWrite(jpeg, jpeg_size);
}

static Result idle(void) {
    TRY(pmdmntInitialize());
    u64 pid;
    Result rc = pmdmntGetApplicationProcessId(&pid);
    pmdmntExit();
    // PM process-not-found means no game is running or suspended.
    return rc == 0x20f ? 0 : R_SUCCEEDED(rc) ? BUSY : rc;
}

static u8 hdls_work[4096] __attribute__((aligned(4096)));
static bool pad_ready;
static HiddbgHdlsSessionId pad_session;
static HiddbgHdlsHandle pad_handle;

static void pad_detach(void) {
    if (!pad_ready) return;
    hiddbgDetachHdlsVirtualDevice(pad_handle);
    hiddbgReleaseHdlsWorkBuffer(pad_session);
    hiddbgExit();
    pad_ready = false;
}

static Result pad_attach(void) {
    if (pad_ready) {
        bool attached = false;
        if (R_SUCCEEDED(hiddbgIsHdlsVirtualDeviceAttached(pad_session, pad_handle, &attached)) && attached)
            return 0;
        pad_detach();
    }
    HiddbgHdlsDeviceInfo info = {
        .deviceType = HidDeviceType_FullKey3,
        .npadInterfaceType = HidNpadInterfaceType_Bluetooth,
        .singleColorBody = 0xff333333, .singleColorButtons = 0xffcccccc
    };
    TRY(hiddbgInitialize());
    Result rc = hiddbgAttachHdlsWorkBuffer(&pad_session, hdls_work, sizeof hdls_work);
    if (R_SUCCEEDED(rc)) {
        rc = hiddbgAttachHdlsVirtualDevice(&pad_handle, &info);
        if (R_SUCCEEDED(rc)) {
            HiddbgHdlsState state = {.battery_level = 4};
            rc = hiddbgSetHdlsState(pad_handle, &state);
            if (R_SUCCEEDED(rc)) {
                svcSleepThread(450000000);
                pad_ready = true;
                return 0;
            }
            hiddbgDetachHdlsVirtualDevice(pad_handle);
        }
        hiddbgReleaseHdlsWorkBuffer(pad_session);
    }
    hiddbgExit();
    return rc;
}

static Result pad_step(u32 buttons, s16 lx, s16 ly, s16 rx, s16 ry, u16 hold_ms, u16 wait_ms, bool release_after) {
    HiddbgHdlsState state = {
        .battery_level = 4, .buttons = buttons,
        .analog_stick_l = {lx, ly}, .analog_stick_r = {rx, ry}
    };
    if (hold_ms) {
        TRY(hiddbgSetHdlsState(pad_handle, &state));
        svcSleepThread((u64)hold_ms * 1000000ULL);
    }
    if (release_after || wait_ms) {
        HiddbgHdlsState neutral = {.battery_level = 4};
        TRY(hiddbgSetHdlsState(pad_handle, &neutral));
        if (wait_ms) svcSleepThread((u64)wait_ms * 1000000ULL);
    }
    return 0;
}

static Result pad_input(const u8 *data, u32 len) {
    if (!len) {
        pad_detach();
        return 0;
    }
    if (len % 16 || len > 32 * 16) return BAD_IMAGE;
    u32 count = len / 16, total = 0;
    for (u32 i = 0; i < count; ++i) {
        u32 buttons;
        s16 s[4];
        u16 hold_ms, wait_ms;
        memcpy(&buttons, data + i * 16, 4);
        memcpy(s, data + i * 16 + 4, 8);
        memcpy(&hold_ms, data + i * 16 + 12, 2);
        memcpy(&wait_ms, data + i * 16 + 14, 2);
        if ((buttons & ~0x000cffffu) || hold_ms > 10000 || wait_ms > 10000) return BAD_IMAGE;
        for (int j = 0; j < 4; ++j) if (s[j] == -32768) return BAD_IMAGE;
        total += (u32)hold_ms + wait_ms;
        if (total > 25000) return BAD_IMAGE;
    }
    TRY(pad_attach());
    Result rc = 0;
    for (u32 i = 0; i < count && R_SUCCEEDED(rc); ++i) {
        u32 buttons;
        s16 s[4];
        u16 hold_ms, wait_ms;
        memcpy(&buttons, data + i * 16, 4);
        memcpy(s, data + i * 16 + 4, 8);
        memcpy(&hold_ms, data + i * 16 + 12, 2);
        memcpy(&wait_ms, data + i * 16 + 14, 2);
        rc = pad_step(buttons, s[0], s[1], s[2], s[3], hold_ms, wait_ms, i + 1 == count);
    }
    if (R_FAILED(rc)) pad_detach();
    return rc;
}

static Result tap_four(void) {
    TRY(pad_attach());
    Result rc = 0;
    for (int i = 0; i < 4 && R_SUCCEEDED(rc); ++i)
        rc = pad_step(HidNpadButton_A, 0, 0, 0, 0, 100, i == 0 ? 650 : 200, true);
    pad_detach();
    return rc;
}

// Hekate reads the one-shot boot reason from the two MAX77620 RTC alarms.
static Result reg_write(I2cSession *s, u8 addr, u8 value) {
    const u8 pair[] = {addr, value};
    return i2csessionSendAuto(s, pair, sizeof pair, I2cTransactionOption_All);
}

static Result alarms(I2cSession *s, u8 data[14], bool write) {
    if (write) {
        for (u8 i = 0; i < 14; ++i) TRY(reg_write(s, 0x0e + i, data[i]));
    }
    TRY(reg_write(s, 4, write ? 1 : 16));
    svcSleepThread(16000000);
    if (!write) {
        for (u8 i = 0; i < 14; ++i) {
            u8 reg = 0x0e + i;
            TRY(i2csessionSendAuto(s, &reg, 1, I2cTransactionOption_All));
            TRY(i2csessionReceiveAuto(s, data + i, 1, I2cTransactionOption_All));
        }
    }
    return 0;
}

static Result restart(I2cSession *s) {
    u8 saved[14], next[14], check[14];
    TRY(alarms(s, saved, false));
    for (int i = 0; i < 14; ++i) next[i] = saved[i] & 0x7f;
    next[3] = next[10] = 0x77;
    next[5] = 0x11; // REBOOT_REASON_SELF, first hekate_ipl.ini entry.
    next[12] = 0;
    Result rc = alarms(s, next, true);
    if (R_SUCCEEDED(rc)) rc = alarms(s, check, false);
    if (R_SUCCEEDED(rc) && (check[3] != 0x77 || check[10] != 0x77 ||
                            check[5] != 0x11 || check[12] != 0)) rc = RTC_FAILED;
    if (R_SUCCEEDED(rc)) rc = spsmShutdown(true);
    if (R_FAILED(rc) && R_FAILED(alarms(s, saved, true))) return RTC_FAILED;
    return rc;
}

static Result reboot(void) {
    pad_detach();
    TRY(spsmInitialize());
    Result rc = i2cInitialize();
    if (R_SUCCEEDED(rc)) {
        I2cSession session;
        rc = i2cOpenSession(&session, I2cDevice_Max77620Rtc);
        if (R_SUCCEEDED(rc)) {
            rc = restart(&session);
            i2csessionClose(&session);
        }
        i2cExit();
    }
    spsmExit();
    return rc;
}

static bool nx_package(const u8 *p, u64 n) {
    // Only the two-entry PFS0 produced by this project's Makefile.
    if (n < 0x200 || memcmp(p, "PFS0", 4) || memcmp(p+64,"main\0main.npdm",15)) return false;
    u32 count, strings, aci;
    u64 size, offset, meta, program;
    memcpy(&count, p+4, 4);
    memcpy(&strings, p+8, 4);
    memcpy(&size, p+24, 8);
    memcpy(&offset, p+40, 8);
    memcpy(&meta, p+48, 8);
    if (count != 2 || strings != 32 || offset != size || size < 256 ||
        size > n-96 || meta != n-96-size || meta < 128 || memcmp(p+96,"NSO0",4)) return false;
    const u8 *npdm = p+96+size;
    memcpy(&aci, npdm+112, 4);
    if (memcmp(npdm,"META",4) || aci > meta-24 || memcmp(npdm+aci,"ACI0",4)) return false;
    memcpy(&program, npdm+aci+16, 8);
    return program == 0x420000004e584301ULL;
}

static Result verify(FsFileSystem *sd, const char *name, const u8 *expected, bool package) {
    char path[FS_MAX_PATH] = {0};
    snprintf(path, sizeof path, "%s", name);
    FsFile file;
    TRY(fsFsOpenFile(sd, path, FsOpenMode_Read, &file));
    s64 size = 0;
    Result rc = fsFileGetSize(&file, &size);
    if (R_SUCCEEDED(rc) && (size <= 0 || size > STREAM_CHUNK)) rc = BAD_IMAGE;
    Sha256Context sha;
    sha256ContextCreate(&sha);
    for (s64 pos = 0; R_SUCCEEDED(rc) && pos < size; pos += STREAM_CHUNK) {
        u64 n = size - pos > STREAM_CHUNK ? STREAM_CHUNK : size - pos, got;
        rc = fsFileRead(&file, pos, io_buf[1], n, 0, &got);
        if (R_SUCCEEDED(rc) && got != n) rc = BAD_IMAGE;
        if (R_SUCCEEDED(rc)) sha256ContextUpdate(&sha, io_buf[1], n);
    }
    fsFileClose(&file);
    if (R_FAILED(rc)) return rc;
    if (package && !nx_package(io_buf[1], size)) return BAD_IMAGE;
    u8 hash[32];
    sha256ContextGetHash(&sha, hash);
    return memcmp(hash, expected, 32) ? BAD_IMAGE : 0;
}

static Result install(FsFileSystem *sd, const u8 *hashes) {
    char live[FS_MAX_PATH] = MODULE_FILE, staged[FS_MAX_PATH] = {0}, backup[FS_MAX_PATH] = {0};
    u64 tag;
    memcpy(&tag, hashes + 32, 8);
    snprintf(staged, sizeof staged, MODULE_DIR "stage-%016llx", (unsigned long long)tag);
    TRY(verify(sd, staged, hashes + 32, true));
    TRY(verify(sd, live, hashes, true));
    snprintf(backup, sizeof backup, MODULE_DIR "backup-%016llx", (unsigned long long)armGetSystemTick());
    TRY(fsFsRenameFile(sd, live, backup));
    Result rc = fsFsRenameFile(sd, staged, live);
    if (R_FAILED(rc) && R_FAILED(fsFsRenameFile(sd, backup, live))) return RESTORE_FAILED;
    return rc;
}

Result dev_request(FsFileSystem *sd, u8 *p, u32 len, u32 *out) {
    const u8 op = p[28];
    if (op == INPUT) return pad_input(p + 32, len);
    if (len != (op == INSTALL ? 64 : 0)) return BAD_IMAGE;
    if (op == BUILD_ID) {
        // The linker places the SHA-1 build ID 16 bytes into the GNU note.
        const u8 *id;
        __asm__("adr %0, nx_build_id" : "=r"(id));
        memcpy(p + 24, id, 20);
        *out = 20;
        return 0;
    }
    if (op == SCREEN) {
        TRY(capture());
        memcpy(p + 24, &jpeg_size, 8);
        *out = 8;
        return 0;
    }
    TRY(setsysInitialize());
    SetSysProductModel model;
    Result rc = setsysGetProductModel(&model);
    setsysExit();
    if (R_FAILED(rc) || model != SetSysProductModel_Iowa) return WRONG_BOOT;
    TRY(idle());
    if (op == UNLOCK) return tap_four();
    // Pin the reviewed Mariko configuration, including emummcforce=1 in slot 1.
    static const u8 ini_hash[32] = {
        0x08,0xf1,0xa1,0x7a,0x58,0x8c,0xaa,0xbd,0x06,0xcd,0xdb,0x7d,0x63,0x42,0x28,0x45,
        0x89,0xdd,0xba,0x25,0x3e,0x23,0x74,0x5a,0xb0,0x3a,0x27,0xc3,0xe2,0xec,0x46,0x85
    };
    if (R_FAILED(verify(sd, "/bootloader/hekate_ipl.ini", ini_hash, false))) return WRONG_BOOT;
    if (op == INSTALL) return install(sd, p + 32);
    return reboot();
}
