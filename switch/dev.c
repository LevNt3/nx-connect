#include "dev.h"
#include "files.h"
#include "screen.h"
#include <limits.h>
#include <stdio.h>
#include <string.h>

#define TRY(call) do { Result result = (call); if (R_FAILED(result)) return result; } while (0)

static Result idle(void) {
    TRY(pmdmntInitialize());
    u64 pid;
    Result rc = pmdmntGetApplicationProcessId(&pid);
    pmdmntExit();
    // PM process-not-found means no game is running or suspended.
    return rc == 0x20f ? 0 : R_SUCCEEDED(rc) ? BUSY : rc;
}

static bool home_started(void) {
    if (R_FAILED(pmdmntInitialize())) return false;
    u64 pid;
    Result rc = pmdmntGetProcessId(&pid, 0x0100000000001000ULL);
    pmdmntExit();
    return R_SUCCEEDED(rc);
}

void dev_runtime_info(u64 *title_id, u8 *flags) {
    *title_id = UINT64_MAX;
    *flags = 0;
    if (R_FAILED(pmdmntInitialize())) return;
    u64 pid = 0;
    Result rc = pmdmntGetApplicationProcessId(&pid);
    if (rc == 0x20f) {
        *title_id = 0;
    } else if (R_SUCCEEDED(rc)) {
        u64 tid = 0;
        if (R_SUCCEEDED(pmdmntGetProgramId(&tid, pid))) *title_id = tid;
    }
    if (R_SUCCEEDED(pmdmntGetProcessId(&pid, 0x0100000000001000ULL))) *flags |= 1;
    pmdmntExit();
}

// Atmosphere pm:dmnt cmd 65000 (AtmosphereGetProcessInfo) returns OverrideStatus (bit 0 = HBL).
static bool ams_get_hbl_flag(u64 pid, bool *is_hbl) {
    Handle proc_h = INVALID_HANDLE;
    struct {
        NcmProgramLocation loc;
        u64 keys_held;
        u64 flags;
    } out;
    memset(&out, 0, sizeof out);
    Result rc = serviceDispatchInOut(pmdmntGetServiceSession(), 65000, pid, out,
        .out_handle_attrs = { SfOutHandleAttr_HipcCopy },
        .out_handles = &proc_h,
    );
    if (R_FAILED(rc)) return false;
    if (proc_h != INVALID_HANDLE) svcCloseHandle(proc_h);
    *is_hbl = (out.flags & 1) != 0;
    return true;
}

static bool any_system_dialog_running(void) {
    static const u64 dialogs[] = {
        0x0100000000001005ULL, // LibraryAppletError ("The software was closed because an error occurred", error codes)
        0x0100000000000034ULL, // fatal
        0x0100000000001015ULL, // maintenance
        0x0100000000001007ULL, // playerSelect
        0x0100000000001008ULL, // swkbd
        0x0100000000001003ULL, // controller
    };
    u64 pid = 0;
    for (size_t i = 0; i < sizeof dialogs / sizeof *dialogs; ++i) {
        if (R_SUCCEEDED(pmdmntGetProcessId(&pid, dialogs[i]))) return true;
    }
    return false;
}

static u32 read_clock_hz(PcvModuleId mod) {
    ClkrstSession s;
    u32 hz = 0;
    if (R_SUCCEEDED(clkrstOpenSession(&s, mod, 3))) {
        if (R_FAILED(clkrstGetClockRate(&s, &hz))) hz = 0;
        clkrstCloseSession(&s);
    }
    return hz;
}

static s32 read_temp_mc(TsDeviceCode code) {
    TsSession s;
    s32 mc = INT32_MIN;
    if (R_SUCCEEDED(tsOpenSession(&s, code))) {
        float c = 0.0f;
        if (R_SUCCEEDED(tsSessionGetTemperature(&s, &c)) && c > -100.0f && c < 200.0f) {
            mc = (s32)(c * 1000.0f + (c >= 0.0f ? 0.5f : -0.5f));
        }
        tsSessionClose(&s);
    }
    return mc;
}

void dev_ext_status(DevExtStatus *out) {
    memset(out, 0, sizeof *out);
    out->title_id = UINT64_MAX;
    out->charger_type = 255;
    out->soc_temp_mc = INT32_MIN;
    out->pcb_temp_mc = INT32_MIN;

    if (R_SUCCEEDED(pmdmntInitialize())) {
        u64 app_pid = 0;
        bool app_running = false;
        Result rc = pmdmntGetApplicationProcessId(&app_pid);
        if (rc == 0x20f) {
            out->title_id = 0;
        } else if (R_SUCCEEDED(rc)) {
            app_running = true;
            u64 tid = 0;
            if (R_SUCCEEDED(pmdmntGetProgramId(&tid, app_pid))) out->title_id = tid;
            bool hbl = false;
            if (ams_get_hbl_flag(app_pid, &hbl)) {
                out->flags |= 2;
                if (hbl) out->flags |= 4;
            }
        }
        u64 qpid = 0;
        bool home_ok = R_SUCCEEDED(pmdmntGetProcessId(&qpid, 0x0100000000001000ULL));
        if (home_ok) out->flags |= 1;

        if (any_system_dialog_running()) {
            out->foreground = 3; // system_message
        } else if (app_running) {
            out->foreground = 2; // game
        } else if (home_ok) {
            out->foreground = 1; // home
        } else {
            out->foreground = 0; // unknown
        }
        pmdmntExit();
    }

    if (R_SUCCEEDED(psmInitialize())) {
        PsmChargerType ct = PsmChargerType_Unconnected;
        if (R_SUCCEEDED(psmGetChargerType(&ct)) && (u32)ct <= 3) {
            out->charger_type = (u8)ct;
        }
        psmExit();
    }

    if (R_SUCCEEDED(clkrstInitialize())) {
        out->cpu_hz = read_clock_hz(PcvModuleId_CpuBus);
        out->gpu_hz = read_clock_hz(PcvModuleId_GPU);
        out->mem_hz = read_clock_hz(PcvModuleId_EMC);
        clkrstExit();
    }

    if (R_SUCCEEDED(tsInitialize())) {
        out->soc_temp_mc = read_temp_mc(TsDeviceCode_LocationExternal);
        out->pcb_temp_mc = read_temp_mc(TsDeviceCode_LocationInternal);
        tsExit();
    }
}

static Result close_application(u64 expected_tid, u8 *p, u32 *out) {
    if (!expected_tid) return BAD_IMAGE;
    TRY(pmdmntInitialize());
    u64 pid = 0, cur_tid = 0;
    Result rc = pmdmntGetApplicationProcessId(&pid);
    if (rc == 0x20f) {
        pmdmntExit();
        return NO_APP;
    }
    if (R_SUCCEEDED(rc)) rc = pmdmntGetProgramId(&cur_tid, pid);
    pmdmntExit();
    if (R_FAILED(rc)) return rc;
    if (cur_tid != expected_tid) {
        memcpy(p + 24, &cur_tid, 8);
        *out = 8;
        return WRONG_TITLE;
    }
    TRY(pmshellInitialize());
    rc = pmshellTerminateProcess(pid);
    pmshellExit();
    if (R_FAILED(rc)) return rc;

    u8 exited = 0;
    if (R_SUCCEEDED(pmdmntInitialize())) {
        for (int i = 0; i < 25; ++i) {
            u64 check_pid = 0;
            Result crc = pmdmntGetApplicationProcessId(&check_pid);
            if (crc == 0x20f || (R_SUCCEEDED(crc) && check_pid != pid)) {
                exited = 1;
                break;
            }
            svcSleepThread(200000000);
        }
        pmdmntExit();
    }
    memcpy(p + 24, &pid, 8);
    p[32] = exited;
    *out = 9;
    return 0;
}

static u8 boot_presses;
static bool unlocking;
static u64 unlock_start;
static Thread unlock_thread;
static alignas(0x1000) u8 unlock_stack[0x10000];

static bool unlock_running(void) {
    return __atomic_load_n(&unlocking, __ATOMIC_ACQUIRE);
}

static bool unlock_within(u64 seconds) {
    return armTicksToNs(armGetSystemTick() - unlock_start) < seconds * 1000000000ULL;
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
                svcSleepThread(350000000);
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
        rc = pad_step(HidNpadButton_A, 0, 0, 0, 0, 60, i == 0 ? 450 : (i == 3 ? 50 : 120), true);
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

static Result restart(I2cSession *s, u8 reason, u8 idx, u8 list) {
    u8 saved[14], next[14], check[14];
    TRY(alarms(s, saved, false));
    for (int i = 0; i < 14; ++i) next[i] = saved[i] & 0x7f;
    u16 raw = (u16)(reason & 0xf) | ((u16)(idx & 0xf) << 4) | ((u16)(list & 1) << 8);
    next[3] = next[10] = 0x77;
    next[5] = raw & 0x3f;
    next[12] = (raw >> 6) & 0x3f;
    Result rc = alarms(s, next, true);
    if (R_SUCCEEDED(rc)) rc = alarms(s, check, false);
    if (R_SUCCEEDED(rc) && (check[3] != 0x77 || check[10] != 0x77 ||
                            check[5] != next[5] || check[12] != next[12])) rc = RTC_FAILED;
    if (R_SUCCEEDED(rc)) rc = spsmShutdown(true);
    if (R_FAILED(rc) && R_FAILED(alarms(s, saved, true))) return RTC_FAILED;
    return rc;
}

static Result reboot(u8 reason, u8 idx, u8 list) {
    if (!unlock_running()) pad_detach();
    TRY(spsmInitialize());
    Result rc = i2cInitialize();
    if (R_SUCCEEDED(rc)) {
        I2cSession session;
        rc = i2cOpenSession(&session, I2cDevice_Max77620Rtc);
        if (R_SUCCEEDED(rc)) {
            rc = restart(&session, reason, idx, list);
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
    // Use the idle transfer buffers past the request. A stuck capture may still own jpeg.
    u8 *data = (u8 *)io_buf + CONTROL_SIZE;
    s64 size = 0;
    Result rc = fsFileGetSize(&file, &size);
    if (R_SUCCEEDED(rc) && (size <= 0 || size > (s64)(sizeof io_buf - CONTROL_SIZE))) rc = BAD_IMAGE;
    u64 got = 0;
    if (R_SUCCEEDED(rc)) rc = fsFileRead(&file, 0, data, size, 0, &got);
    fsFileClose(&file);
    if (R_FAILED(rc)) return rc;
    if (got != (u64)size || (package && !nx_package(data, got))) return BAD_IMAGE;
    Sha256Context sha;
    sha256ContextCreate(&sha);
    sha256ContextUpdate(&sha, data, got);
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

static Result has_hekate_ini(FsFileSystem *sd) {
    char path[FS_MAX_PATH] = "/bootloader/hekate_ipl.ini";
    FsFile file;
    TRY(fsFsOpenFile(sd, path, FsOpenMode_Read, &file));
    s64 size = 0;
    Result rc = fsFileGetSize(&file, &size);
    fsFileClose(&file);
    return R_SUCCEEDED(rc) && size > 0 && size <= 65536 ? 0 : WRONG_BOOT;
}

static const char unlock_path[FS_MAX_PATH] = MODULE_DIR "unlock.once";

static Result now_seconds(u64 *now) {
    TRY(timeInitialize());
    Result rc = timeGetCurrentTime(TimeType_Default, now);
    timeExit();
    return rc;
}

static Result arm_unlock(FsFileSystem *sd) {
    u64 now;
    TRY(now_seconds(&now));
    TRY(fsFsCreateFile(sd, unlock_path, sizeof now, 0));
    FsFile file;
    Result rc = fsFsOpenFile(sd, unlock_path, FsOpenMode_Write, &file);
    if (R_SUCCEEDED(rc)) {
        rc = fsFileWrite(&file, 0, &now, sizeof now, FsWriteOption_Flush);
        fsFileClose(&file);
    }
    if (R_FAILED(rc)) fsFsDeleteFile(sd, unlock_path);
    return rc;
}

static bool consume_unlock(FsFileSystem *sd) {
    FsFile file;
    if (R_FAILED(fsFsOpenFile(sd, unlock_path, FsOpenMode_Read, &file))) return false;
    u64 issued = 0, got = 0, now = 0;
    Result rc = fsFileRead(&file, 0, &issued, sizeof issued, 0, &got);
    fsFileClose(&file);
    // Consume before input so a crash cannot replay the request.
    if (R_FAILED(fsFsDeleteFile(sd, unlock_path)) || R_FAILED(rc) || got != sizeof issued) return false;
    // Earlier, a capture can catch the display services half started, and a service
    // that is not registered yet would block service lookups for USB requests too.
    while (!home_started() && unlock_within(30)) svcSleepThread(250000000);
    return R_SUCCEEDED(now_seconds(&now)) && now >= issued && now - issued <= 120;
}

static void boot_unlock(void) {
    if (R_FAILED(fsInitialize())) return;
    FsFileSystem sd;
    bool armed = false;
    if (R_SUCCEEDED(fsOpenSdCardFileSystem(&sd))) {
        armed = consume_unlock(&sd);
        fsFsClose(&sd);
    }
    fsExit();
    if (!armed) return;

    // dev_request keeps capture and HID free for this thread until it finishes.
    bool previous = false;
    while (unlock_within(30)) {
        bool locked = R_SUCCEEDED(capture()) && lock_screen(jpeg, jpeg_size);
        if (previous && locked) {
            // A capture that returns late must not press buttons on whatever is open by then.
            if (R_SUCCEEDED(idle()) && unlock_within(35) && R_SUCCEEDED(tap_four())) boot_presses = 4;
            return;
        }
        previous = locked;
        svcSleepThread(250000000);
    }
}

static void unlock_worker(void *arg) {
    (void)arg;
    boot_unlock();
    __atomic_store_n(&unlocking, false, __ATOMIC_RELEASE);
}

// Its own thread, so a hung capture during startup cannot keep USB offline.
void boot_unlock_start(void) {
    unlock_start = armGetSystemTick();
    unlocking = true;
    if (R_FAILED(threadCreate(&unlock_thread, unlock_worker, NULL, unlock_stack, sizeof unlock_stack, 45, 3)) ||
        R_FAILED(threadStart(&unlock_thread)))
        unlocking = false;
}

Result dev_request(FsFileSystem *sd, u8 *p, u32 len, u32 *out) {
    const u8 op = p[28];
    if (op == BOOT_INPUT) {
        // Stay below the 30 second host timeout.
        for (int i = 0; i < 250 && unlock_running(); ++i) svcSleepThread(100000000);
    }
    // A stuck unlock must not block repairing or restarting the console.
    if (op != BUILD_ID && unlock_running() &&
        ((op != INSTALL && op != REBOOT) || unlock_within(45))) return BUSY;
    if (op == INPUT) return pad_input(p + 32, len);
    if (op == REBOOT) {
        if (len != 0 && len != 3 && len != 4) return BAD_IMAGE;
    } else if (op == APP_CLOSE) {
        if (len != 8) return BAD_IMAGE;
    } else if (len != (op == INSTALL ? 64 : 0)) {
        return BAD_IMAGE;
    }
    if (op == BOOT_INPUT) {
        p[24] = boot_presses;
        *out = 1;
        return 0;
    }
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
    if (op == APP_CLOSE) {
        u64 expected_tid = 0;
        memcpy(&expected_tid, p + 32, 8);
        return close_application(expected_tid, p, out);
    }
    bool force_reboot = (op == REBOOT && len == 4 && (p[35] & ~3u) == 0 && (p[35] & 2u) != 0);
    if (!force_reboot) TRY(idle());
    if (op == UNLOCK) return tap_four();
    if (R_FAILED(has_hekate_ini(sd))) return WRONG_BOOT;
    if (op == INSTALL) return install(sd, p + 32);
    u8 reason = 1, idx = 1, list = 0, rflags = 0;
    if (len >= 3) {
        reason = p[32];
        idx = p[33];
        list = p[34];
        bool ok = (reason == 1 && idx >= 1 && idx <= 15 && list <= 1) ||
                  ((reason == 2 || reason == 3) && idx == 0 && list == 0);
        if (!ok) return BAD_IMAGE;
    }
    if (len == 4) {
        rflags = p[35];
        if ((rflags & ~3u) != 0) return BAD_IMAGE;
        if ((rflags & 1u) && reason != 1) return BAD_IMAGE;
    }
    if (!(rflags & 1u)) return reboot(reason, idx, list);
    TRY(arm_unlock(sd));
    rc = reboot(reason, idx, list);
    if (R_FAILED(rc)) fsFsDeleteFile(sd, unlock_path);
    return rc;
}
