// Runs files.c against a temporary directory, with failures injected into the file swap.
#include "../dev.h"
#include "../files.h"
#include "../foreground.h"
#include "../lan.h"
#include "../lan_proto.h"
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

enum { PUT = 1, GET = 2, FINISH = 5, ABORT = 6, LIST = 7, MKDIR = 9, MOVE = 10, REMOVE = 11, REPLACE = 26, HASH = 27, SYS_INFO = 28, REPLACE_SET = 29 };
enum { INVALID = 0xff000001, EXISTS, MISMATCH, NO_SPACE, PROTECTED, MISSING = 0x202, IO_FAILED = 0x1234 };

static char root[128];
static int renames, fail_mask, failures, checks;
#define CHECK(x) do { checks++; if (!(x)) { failures++; printf("line %d: %s\n", __LINE__, #x); } } while (0)

static const char *host(const char *path) {
    static char buf[2][1024];
    static int i;
    i ^= 1;
    snprintf(buf[i], sizeof buf[i], "%s%s", root, path);
    return buf[i];
}

// Any deterministic digest works: the test plays both sides.
void sha256ContextCreate(Sha256Context *c) { c->hash = 1469598103934665603ULL; }
void sha256ContextUpdate(Sha256Context *c, const void *data, size_t n) {
    for (const u8 *p = data; n--; p++) c->hash = (c->hash ^ *p) * 1099511628211ULL;
}
void sha256ContextGetHash(Sha256Context *c, void *out) { memset(out, 0, 32); memcpy(out, &c->hash, 8); }

Result fsInitialize(void) { return 0; }
Result fsOpenSdCardFileSystem(FsFileSystem *fs) { (void)fs; return 0; }
void fsFsClose(FsFileSystem *fs) { (void)fs; }
Result fsFsCreateFile(FsFileSystem *fs, const char *path, s64 size, u32 option) {
    (void)fs; (void)option;
    int fd = open(host(path), O_CREAT | O_EXCL | O_WRONLY, 0644);
    if (fd < 0) return 0x402;
    Result rc = ftruncate(fd, size) ? IO_FAILED : 0;
    close(fd);
    return rc;
}
Result fsFsDeleteFile(FsFileSystem *fs, const char *path) { (void)fs; return unlink(host(path)) ? MISSING : 0; }
Result fsFsRenameFile(FsFileSystem *fs, const char *from, const char *to) {
    (void)fs;
    if (fail_mask >> renames++ & 1) return IO_FAILED;
    if (!access(host(to), F_OK)) return 0x402; // Horizon refuses to rename over a file.
    return rename(host(from), host(to)) ? MISSING : 0;
}
Result fsFsCreateDirectory(FsFileSystem *fs, const char *path) { (void)fs; return mkdir(host(path), 0755) ? IO_FAILED : 0; }
Result fsFsDeleteDirectory(FsFileSystem *fs, const char *path) { (void)fs; return rmdir(host(path)) ? IO_FAILED : 0; }
Result fsFsRenameDirectory(FsFileSystem *fs, const char *from, const char *to) { return fsFsRenameFile(fs, from, to); }
Result fsFsGetEntryType(FsFileSystem *fs, const char *path, FsDirEntryType *type) {
    (void)fs;
    struct stat st;
    if (stat(host(path), &st)) return MISSING;
    *type = S_ISDIR(st.st_mode) ? FsDirEntryType_Dir : FsDirEntryType_File;
    return 0;
}
Result fsFsGetFreeSpace(FsFileSystem *fs, const char *path, s64 *space) { (void)fs; (void)path; *space = 1LL << 40; return 0; }
Result fsFsGetTotalSpace(FsFileSystem *fs, const char *path, s64 *space) { (void)fs; (void)path; *space = 2LL << 40; return 0; }
Result fsFsOpenFile(FsFileSystem *fs, const char *path, u32 mode, FsFile *file) {
    (void)fs;
    file->fd = open(host(path), mode & FsOpenMode_Write ? O_RDWR : O_RDONLY);
    return file->fd < 0 ? MISSING : 0;
}
Result fsFsOpenDirectory(FsFileSystem *fs, const char *path, u32 mode, FsDir *dir) { (void)fs; (void)path; (void)mode; (void)dir; return IO_FAILED; }
Result fsDirRead(FsDir *dir, s64 *count, size_t max, FsDirectoryEntry *entries) { (void)dir; (void)count; (void)max; (void)entries; return IO_FAILED; }
void fsDirClose(FsDir *dir) { (void)dir; }
Result fsFileRead(FsFile *file, s64 off, void *buf, u64 n, u32 option, u64 *got) { (void)option; *got = pread(file->fd, buf, n, off); return 0; }
Result fsFileWrite(FsFile *file, s64 off, const void *buf, u64 n, u32 option) { (void)option; return pwrite(file->fd, buf, n, off) == (ssize_t)n ? 0 : IO_FAILED; }
Result fsFileFlush(FsFile *file) { (void)file; return 0; }
Result fsFileGetSize(FsFile *file, s64 *size) { *size = lseek(file->fd, 0, SEEK_END); return 0; }
void fsFileClose(FsFile *file) { close(file->fd); }

static Event event;
static u8 old_data[700001], new_data[3000003];
static u8 outgoing[sizeof old_data];
static size_t sent;
static const u8 *incoming;
static size_t unplug_after;
static u32 last;
static u8 reply[CONTROL_SIZE];
Event *usbCommsGetReadCompletionEvent(u32 iface) { (void)iface; return &event; }
Event *usbCommsGetWriteCompletionEvent(u32 iface) { (void)iface; return &event; }
Result eventWait(Event *e, u64 timeout) { (void)e; (void)timeout; return 0; }
Result usbCommsReadAsync(void *buf, size_t n, u32 *urb, u32 iface) {
    (void)urb; (void)iface;
    last = n <= unplug_after ? n : 0; // A pulled cable completes with no data.
    memcpy(buf, incoming, last);
    incoming += last;
    unplug_after -= last;
    return 0;
}
Result usbCommsGetReadResult(u32 urb, u32 *got, u32 iface) { (void)urb; (void)iface; *got = last; return 0; }
Result usbCommsWriteAsync(const void *buf, size_t n, u32 *urb, u32 iface) {
    (void)urb; (void)iface;
    if (n > sizeof outgoing - sent) return IO_FAILED;
    last = n <= unplug_after ? n : 0;
    memcpy(outgoing + sent, buf, last);
    sent += last;
    unplug_after -= last;
    return 0;
}
Result usbCommsGetWriteResult(u32 urb, u32 *sent, u32 iface) { (void)urb; (void)iface; *sent = last; return 0; }
size_t usbCommsWrite(const void *buf, size_t n) { memcpy(reply, buf, n); return n; }

static bool mock_lan_active;
bool lan_is_active(void) { return mock_lan_active; }
bool io_read_exact(void *buf, size_t n) { (void)buf; (void)n; return false; }
bool io_write_all(const void *buf, size_t n) {
    if (mock_lan_active) {
        if (n <= sizeof reply) memcpy(reply, buf, n);
        return true;
    }
    (void)buf; (void)n; return false;
}
static u8 last_lan_nonce[8];
Result lan_get_info(u8 out[8]) { memset(out, 0, 8); out[0] = 1; out[1] = 1; return 0; }
Result lan_get_info_ext(const u8 nonce[8], u8 out[20]) {
    memset(out, 0, 20);
    if (nonce) memcpy(last_lan_nonce, nonce, 8);
    out[0] = 1; out[1] = 1; out[8] = 2; out[9] = 1; out[10] = 3; out[11] = 1;
    if (nonce) memcpy(out + 12, nonce, 8);
    return 0;
}
static u64 mock_title_id;
static u8 mock_flags = 1;
static u8 mock_fg = 1;
static u8 mock_charger = 2;
static u32 mock_cpu_hz = 1020000000u, mock_gpu_hz = 307200000u, mock_mem_hz = 1331200000u;
static s32 mock_soc_mc = 41500, mock_pcb_mc = 35200;
static u8 last_dev_op;
void dev_runtime_info(u64 *title_id, u8 *flags) { *title_id = mock_title_id; *flags = mock_flags; }
void dev_ext_status(DevExtStatus *out) {
    memset(out, 0, sizeof *out);
    out->title_id = mock_title_id;
    out->flags = mock_flags;
    out->foreground = mock_fg;
    out->charger_type = mock_charger;
    out->cpu_hz = mock_cpu_hz;
    out->gpu_hz = mock_gpu_hz;
    out->mem_hz = mock_mem_hz;
    out->soc_temp_mc = mock_soc_mc;
    out->pcb_temp_mc = mock_pcb_mc;
}
Result dev_request(FsFileSystem *sd, u8 *p, u32 len, u32 *out) {
    (void)sd;
    last_dev_op = p[28];
    if (p[28] == APP_CLOSE) {
        if (len != 8) return BAD_IMAGE;
        u64 pid = 42;
        memcpy(p + 24, &pid, 8);
        p[32] = 1;
        *out = 9;
        return 0;
    }
    return IO_FAILED;
}
void send_screen(void) {}
Result install_request(u8 *p, u32 len, u32 *out) { (void)p; (void)len; (void)out; return IO_FAILED; }
void install_stream_nca(void) {}
void install_reset(void) {}
bool install_active(void) { return false; }

static u64 id;

static u32 control(u8 op, u64 size, const void *data, u32 len) {
    u8 *p = io_buf[0];
    memset(p, 0, 32);
    memcpy(p, "NXFILE03", 8);
    memcpy(p + 8, &id, 8);
    memcpy(p + 16, &size, 8);
    memcpy(p + 24, &len, 4);
    p[28] = op;
    memcpy(p + 32, data, len);
    file_handle(32 + len + ((32 + len) % 64 == 0));
    u32 rc;
    memcpy(&rc, reply + 16, 4);
    return rc;
}

static u32 send_new(u8 op, const char *path, bool corrupt, size_t plug) {
    Sha256Context sha;
    u8 hash[32];
    sha256ContextCreate(&sha);
    sha256ContextUpdate(&sha, new_data, sizeof new_data);
    sha256ContextGetHash(&sha, hash);
    hash[0] ^= corrupt;
    id++;
    renames = 0;
    incoming = new_data;
    unplug_after = plug;
    u32 rc = control(op, sizeof new_data, path, strlen(path));
    return rc ? rc : control(FINISH, 0, hash, sizeof hash);
}
static u32 replace(const char *path) { return send_new(REPLACE, path, false, sizeof new_data); }

static void put_old(const char *path) {
    FILE *f = fopen(host(path), "wb");
    if (!f || fwrite(old_data, 1, sizeof old_data, f) != sizeof old_data || fclose(f)) exit(2);
}
static bool holds(const char *path, const u8 *want, size_t size) {
    static u8 buf[sizeof new_data + 1];
    FILE *f = fopen(host(path), "rb");
    if (!f) return false;
    size_t n = fread(buf, 1, sizeof buf, f);
    fclose(f);
    return n == size && !memcmp(buf, want, size);
}
#define IS_OLD(path) holds(path, old_data, sizeof old_data)
#define IS_NEW(path) holds(path, new_data, sizeof new_data)
static bool leftover(const char *ext) {
    char path[64];
    snprintf(path, sizeof path, "/nx-connect-%016llx.%s", (unsigned long long)id, ext);
    return !access(host(path), F_OK);
}
#define CLEAN() (!leftover("part") && !leftover("old"))

static void interrupted_log(void) {
    const char *path = "/perf.log";
    put_old(path);
    for (int attempt = 0; attempt < 2; attempt++) {
        id++;
        sent = 0;
        unplug_after = attempt ? sizeof outgoing : STREAM_CHUNK;
        CHECK(control(GET, 0, path, strlen(path)) == 0);
        Sha256Context sha;
        u8 hash[32];
        sha256ContextCreate(&sha);
        sha256ContextUpdate(&sha, outgoing, sent);
        sha256ContextGetHash(&sha, hash);
        u32 rc = control(FINISH, 0, hash, sizeof hash);
        if (!attempt) CHECK(rc != 0 && sent == STREAM_CHUNK);
        else CHECK(rc == 0 && sent == sizeof old_data && !memcmp(outgoing, old_data, sent));
        CHECK(IS_OLD(path) && CLEAN());
    }
}

static u32 move_file(const char *from, const char *to) {
    char paths[2 * FS_MAX_PATH];
    snprintf(paths, sizeof paths, "%s%s", from, to);
    return control(MOVE, strlen(from), paths, strlen(paths));
}

static void paired_swap(void) {
    // Take the executable offline first. A lost reply can leave any prefix committed.
    const char *moves[][2] = {
        {"/app.nro", "/app.old"}, {"/data.bin", "/data.old"},
        {"/data.next", "/data.bin"}, {"/app.next", "/app.nro"},
    };
    put_old("/app.nro");
    put_old("/data.bin");
    CHECK(send_new(PUT, "/app.next", false, sizeof new_data) == 0);
    CHECK(send_new(PUT, "/data.next", false, STREAM_CHUNK) != 0 && CLEAN());
    CHECK(send_new(PUT, "/data.next", true, sizeof new_data) == MISMATCH && CLEAN());
    CHECK(access(host("/data.next"), F_OK) != 0);
    CHECK(IS_OLD("/app.nro") && IS_OLD("/data.bin") && IS_NEW("/app.next"));
    CHECK(send_new(PUT, "/data.next", false, sizeof new_data) == 0);
    CHECK(move_file("/data.next", "/data.bin") == EXISTS);

    // An earlier backup blocks the second rename. Never overwrite it or an occupied restore path.
    CHECK(send_new(PUT, "/data.old", false, sizeof new_data) == 0);
    CHECK(move_file("/app.nro", "/app.old") == 0);
    CHECK(move_file("/data.bin", "/data.old") == EXISTS);
    CHECK(IS_OLD("/data.bin") && IS_NEW("/data.old"));
    CHECK(move_file("/data.old", "/data.archive") == 0);
    // Simulate an unexpected file appearing while disconnected.
    CHECK(send_new(PUT, "/app.nro", false, sizeof new_data) == 0);
    CHECK(move_file("/app.old", "/app.nro") == EXISTS);
    CHECK(IS_OLD("/app.old") && IS_NEW("/app.nro"));
    CHECK(move_file("/app.nro", "/app.archive") == 0);
    CHECK(move_file("/app.old", "/app.nro") == 0 && IS_OLD("/app.nro"));
    CHECK(IS_NEW("/data.archive") && IS_NEW("/app.archive") && IS_NEW("/app.next"));

    for (int stop = 1; stop <= 4; stop++) {
        for (int i = 0; i < stop; i++) CHECK(move_file(moves[i][0], moves[i][1]) == 0);
        file_reset();
        if (stop == 4) CHECK(IS_NEW("/app.nro") && IS_NEW("/data.bin"));
        else CHECK(access(host("/app.nro"), F_OK) != 0);
        // Recover from observed files, independent of which reply the host received.
        if (IS_NEW("/app.nro")) CHECK(move_file("/app.nro", "/app.next") == 0);
        if (IS_NEW("/data.bin")) CHECK(move_file("/data.bin", "/data.next") == 0);
        if (IS_OLD("/data.old")) CHECK(move_file("/data.old", "/data.bin") == 0);
        CHECK(IS_OLD("/data.bin") && IS_OLD("/app.old"));
        CHECK(move_file("/app.old", "/app.nro") == 0);
        CHECK(IS_OLD("/app.nro") && IS_NEW("/app.next") && IS_NEW("/data.next"));
    }
}

static void hash_and_sys_info(void) {
    // Empty file hashes in a single round-trip.
    FILE *empty = fopen(host("/empty.bin"), "wb");
    if (!empty || fclose(empty)) exit(2);
    id++;
    CHECK(control(HASH, 0, "/empty.bin", 10) == 0);
    u32 out_len = 0;
    memcpy(&out_len, reply + 20, 4);
    u64 off = 0, sz = 1;
    memcpy(&off, reply + 25, 8);
    memcpy(&sz, reply + 33, 8);
    Sha256Context sha;
    u8 want[32];
    sha256ContextCreate(&sha);
    sha256ContextGetHash(&sha, want);
    CHECK(out_len == 49 && reply[24] == 1 && off == 0 && sz == 0 && !memcmp(reply + 41, want, 32));

    // Multi-slice file (3 MB > 512 KiB test slice) completes across multiple HASH calls.
    CHECK(send_new(PUT, "/big.bin", false, sizeof new_data) == 0);
    sha256ContextCreate(&sha);
    sha256ContextUpdate(&sha, new_data, sizeof new_data);
    sha256ContextGetHash(&sha, want);
    id++;
    int steps = 0;
    u32 rc = control(HASH, 0, "/big.bin", 8);
    while (rc == 0) {
        steps++;
        memcpy(&out_len, reply + 20, 4);
        memcpy(&off, reply + 25, 8);
        memcpy(&sz, reply + 33, 8);
        CHECK(sz == sizeof new_data);
        if (reply[24] == 1) {
            CHECK(out_len == 49 && off == sizeof new_data && !memcmp(reply + 41, want, 32));
            break;
        }
        CHECK(out_len == 17 && reply[24] == 0 && off > 0 && off < sizeof new_data);
        rc = control(HASH, 0, "", 0);
    }
    CHECK(rc == 0 && steps > 1);

    // BUSY from SYS_INFO mid-hash must NOT reset the active hash; FINISH still rejects and resets.
    id++;
    CHECK(control(HASH, 0, "/big.bin", 8) == 0 && reply[24] == 0);
    CHECK(control(SYS_INFO, 0, "", 0) == BUSY);
    CHECK(control(HASH, 0, "", 0) == 0); // active hash survived BUSY!
    CHECK(control(FINISH, 0, want, 32) == INVALID); // resets tx
    CHECK(control(HASH, 0, "", 0) == INVALID);
    id++;
    CHECK(control(HASH, 0, "/big.bin", 8) == 0 && reply[24] == 0);
    CHECK(control(ABORT, 0, "", 0) == 0);
    CHECK(control(HASH, 0, "/missing.bin", 12) == MISSING);
    CHECK(control(HASH, 0, "/switchroot/w", 13) == INVALID);

    // Unknown/future opcodes return INVALID cleanly without wedging subsequent commands.
    id++;
    CHECK(control(32, 0, "", 0) == INVALID);
    CHECK(control(255, 0, "/big.bin", 8) == INVALID);
    // Old-host 32-byte path triggers exact 64-byte packet padding (32 header + 32 path -> 65 bytes).
    const char *pad32 = "/compat_exact_32byte_path_012345";
    CHECK(strlen(pad32) == 32);
    CHECK(send_new(PUT, pad32, false, sizeof new_data) == 0 && IS_NEW(pad32));
    CHECK(control(REMOVE, 0, pad32, 32) == 0 && access(host(pad32), F_OK) != 0);

    // SYS_INFO reports SD free/total space, running title ID, and HOME flag.
    mock_title_id = 0x0100cd801ce5e000ULL;
    mock_flags = 1;
    id++;
    CHECK(control(SYS_INFO, 0, "", 0) == 0);
    memcpy(&out_len, reply + 20, 4);
    u64 free_b = 0, total_b = 0, tid = 0;
    memcpy(&free_b, reply + 24, 8);
    memcpy(&total_b, reply + 32, 8);
    memcpy(&tid, reply + 40, 8);
    CHECK(out_len == 25 && free_b == (1ULL << 40) && total_b == (2ULL << 40) && tid == mock_title_id && reply[48] == 1);
    mock_title_id = 0;
    CHECK(control(SYS_INFO, 0, "", 0) == 0);
    memcpy(&tid, reply + 40, 8);
    CHECK(tid == 0);
}

static u32 run_replace_set(u8 count, u8 keep_mask, const char *const *paths) {
    u8 buf[CONTROL_SIZE - 64];
    u32 pos = 0;
    buf[pos++] = count;
    buf[pos++] = keep_mask;
    for (u8 i = 0; i < count * 3; i++) {
        size_t n = strlen(paths[i]) + 1;
        memcpy(buf + pos, paths[i], n);
        pos += (u32)n;
    }
    id++;
    renames = 0;
    return control(REPLACE_SET, 0, buf, pos);
}

static void replace_set_tests(void) {
    const char *pair[] = {
        "/set_lib.so", "/nx-stage-0.part", "/set_lib.bak",
        "/set_code.apk", "/nx-stage-1.part", "/set_code.bak",
    };
    put_old("/set_lib.so");
    put_old("/set_code.apk");
    CHECK(send_new(PUT, "/nx-stage-0.part", false, sizeof new_data) == 0);
    CHECK(send_new(PUT, "/nx-stage-1.part", false, sizeof new_data) == 0);

    // Pre-flight refusal: existing backup leaves everything untouched.
    put_old("/set_code.bak");
    CHECK(run_replace_set(2, 3, pair) == EXISTS);
    CHECK(IS_OLD("/set_lib.so") && IS_OLD("/set_code.apk") && IS_NEW("/nx-stage-0.part") && IS_NEW("/nx-stage-1.part"));
    unlink(host("/set_code.bak"));

    // Pre-flight refusal: protected path, cross-entry overlaps (case-only FAT aliases),
    // ancestor/descendant collisions, and FAT short-name aliases — all with zero renames.
    const char *bad_prot[] = {"/atmosphere/x", "/nx-stage-0.part", "/set_lib.bak"};
    CHECK(run_replace_set(1, 1, bad_prot) == PROTECTED && renames == 0);
    const char *bad_same_entry[] = {"/set_lib.so", "/nx-stage-0.part", "/SET_LIB.SO"};
    CHECK(run_replace_set(1, 1, bad_same_entry) == INVALID && renames == 0);
    const char *bad_live_dup[] = {
        "/set_lib.so", "/nx-stage-0.part", "/set_lib.bak",
        "/SET_LIB.SO", "/nx-stage-1.part", "/set_code.bak",
    };
    CHECK(run_replace_set(2, 3, bad_live_dup) == INVALID && renames == 0);
    const char *bad_bak_hits_live[] = {
        "/set_lib.so", "/nx-stage-0.part", "/SET_CODE.APK",
        "/set_code.apk", "/nx-stage-1.part", "/set_code.bak",
    };
    CHECK(run_replace_set(2, 3, bad_bak_hits_live) == INVALID && renames == 0);
    const char *bad_bak_dup[] = {
        "/set_lib.so", "/nx-stage-0.part", "/shared.bak",
        "/set_code.apk", "/nx-stage-1.part", "/SHARED.BAK",
    };
    CHECK(run_replace_set(2, 3, bad_bak_dup) == INVALID && renames == 0);
    const char *bad_stage_hits_live[] = {
        "/set_lib.so", "/SET_CODE.APK", "/set_lib.bak",
        "/set_code.apk", "/nx-stage-1.part", "/set_code.bak",
    };
    CHECK(run_replace_set(2, 3, bad_stage_hits_live) == INVALID && renames == 0);
    const char *bad_stage_dup[] = {
        "/set_lib.so", "/nx-stage-0.part", "/set_lib.bak",
        "/set_code.apk", "/NX-STAGE-0.PART", "/set_code.bak",
    };
    CHECK(run_replace_set(2, 3, bad_stage_dup) == INVALID && renames == 0);
    const char *bad_stage_hits_bak[] = {
        "/set_lib.so", "/nx-stage-0.part", "/set_lib.bak",
        "/set_code.apk", "/SET_LIB.BAK", "/set_code.bak",
    };
    CHECK(run_replace_set(2, 3, bad_stage_hits_bak) == INVALID && renames == 0);
    const char *bad_ancestor[] = {
        "/set_lib.so", "/nx-stage-0.part", "/SET_LIB.SO/sub.bak",
    };
    CHECK(run_replace_set(1, 1, bad_ancestor) == INVALID && renames == 0);
    const char *bad_short[] = {
        "/set_lib.so", "/nx-stage-0.part", "/switch/LIBIL2~1.BAK",
    };
    CHECK(run_replace_set(1, 1, bad_short) == INVALID && renames == 0);
    const char *bad_multi_tilde[] = {
        "/set_lib.so", "/nx-stage-0.part", "/switch/foo~bar~1.bak",
    };
    CHECK(run_replace_set(1, 1, bad_multi_tilde) == INVALID && renames == 0);

    // Non-ASCII FAT/exFAT case aliases (Latin-1, Hungarian Latin Ext-A, Greek, Cyrillic, ancestor).
    const char *bad_latin1[] = {
        "/caf\xc3\xa9.bin", "/nx-stage-0.part", "/CAF\xc3\x89.bin",
    };
    CHECK(run_replace_set(1, 1, bad_latin1) == INVALID && renames == 0);
    const char *bad_hungarian[] = {
        "/\xc5\x91.bin", "/nx-stage-0.part", "/set_lib.bak",
        "/\xc5\x90.bin", "/nx-stage-1.part", "/set_code.bak",
    };
    CHECK(run_replace_set(2, 3, bad_hungarian) == INVALID && renames == 0);
    const char *bad_cyrillic[] = {
        "/\xd1\x84\xd0\xb0\xd0\xb9\xd0\xbb.bin", "/nx-stage-0.part", "/\xd0\xa4\xd0\x90\xd0\x99\xd0\x9b.bin",
    };
    CHECK(run_replace_set(1, 1, bad_cyrillic) == INVALID && renames == 0);
    const char *bad_greek_ancestor[] = {
        "/\xcf\x83", "/nx-stage-0.part", "/\xce\xa3/sub.bak",
    };
    CHECK(run_replace_set(1, 1, bad_greek_ancestor) == INVALID && renames == 0);
    // Invalid UTF-8, DEL (0x7f), C1 control (U+0085), and >255 UTF-16 component length rejected.
    CHECK(control(MKDIR, 0, "/\xc0\xaf", 3) == INVALID);
    CHECK(control(MKDIR, 0, "/bad\x7f", 5) == INVALID);
    CHECK(control(MKDIR, 0, "/bad\xc2\x85", 6) == INVALID);
    char long_seg[260];
    long_seg[0] = '/';
    memset(long_seg + 1, 'a', 256);
    long_seg[257] = 0;
    CHECK(control(MKDIR, 0, long_seg, 257) == INVALID);
    // Multi-tilde top-level short name is protected.
    CHECK(control(MKDIR, 0, "/a~b~1", 6) == PROTECTED);
    // Legitimate international UTF-8 filename (Hungarian + Japanese) succeeds cleanly in replace_set.
    put_old("/\xc3\xa1rv\xc3\xadzt\xc5\xb1r\xc5\x91.bin");
    CHECK(send_new(PUT, "/\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e.part", false, sizeof new_data) == 0);
    const char *intl_ok[] = {
        "/\xc3\xa1rv\xc3\xadzt\xc5\xb1r\xc5\x91.bin",
        "/\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e.part",
        "/\xc3\xa1rv\xc3\xadzt\xc5\xb1r\xc5\x91.bak",
    };
    CHECK(run_replace_set(1, 1, intl_ok) == 0);
    CHECK(IS_NEW("/\xc3\xa1rv\xc3\xadzt\xc5\xb1r\xc5\x91.bin") && IS_OLD("/\xc3\xa1rv\xc3\xadzt\xc5\xb1r\xc5\x91.bak"));
    CHECK(IS_OLD("/set_lib.so") && IS_OLD("/set_code.apk"));
    CHECK(IS_NEW("/nx-stage-0.part") && IS_NEW("/nx-stage-1.part"));

    // Inject failure at each of the 4 renames: every failure restores ALL originals and stages.
    for (int bit = 0; bit < 4; bit++) {
        fail_mask = 1 << bit;
        CHECK(run_replace_set(2, 3, pair) == IO_FAILED);
        CHECK(IS_OLD("/set_lib.so") && IS_OLD("/set_code.apk"));
        CHECK(IS_NEW("/nx-stage-0.part") && IS_NEW("/nx-stage-1.part"));
        CHECK(access(host("/set_lib.bak"), F_OK) != 0 && access(host("/set_code.bak"), F_OK) != 0);
    }

    // Failure during rollback reports RESTORE_FAILED.
    fail_mask = (1 << 2) | (1 << 3); // fail 3rd rename (stage0->live0) and rollback (bak1->live1)
    CHECK(run_replace_set(2, 3, pair) == RESTORE_FAILED);
    // Restore test state from surviving backups for the next check.
    fail_mask = 0;
    CHECK(IS_OLD("/set_lib.bak") && IS_OLD("/set_code.bak"));
    rename(host("/set_lib.bak"), host("/set_lib.so"));
    rename(host("/set_code.bak"), host("/set_code.apk"));

    // Happy path with keep_mask=3 (keep both backups on SD).
    CHECK(run_replace_set(2, 3, pair) == 0);
    CHECK(IS_NEW("/set_lib.so") && IS_NEW("/set_code.apk"));
    CHECK(IS_OLD("/set_lib.bak") && IS_OLD("/set_code.bak"));
    CHECK(access(host("/nx-stage-0.part"), F_OK) != 0 && access(host("/nx-stage-1.part"), F_OK) != 0);

    // Happy path with keep_mask=0 (temporary backups removed automatically).
    CHECK(send_new(PUT, "/nx-stage-0.part", false, sizeof new_data) == 0);
    CHECK(send_new(PUT, "/nx-stage-1.part", false, sizeof new_data) == 0);
    const char *temp_pair[] = {
        "/set_lib.so", "/nx-stage-0.part", "/nx-old-0.old",
        "/set_code.apk", "/nx-stage-1.part", "/nx-old-1.old",
    };
    CHECK(run_replace_set(2, 0, temp_pair) == 0);
    CHECK(IS_NEW("/set_lib.so") && IS_NEW("/set_code.apk"));
    CHECK(access(host("/nx-old-0.old"), F_OK) != 0 && access(host("/nx-old-1.old"), F_OK) != 0);
}

typedef struct {
    const uint64_t *tids;
    size_t count;
    uint64_t extra;
} MockProcSet;

static bool mock_proc_running(uint64_t tid, void *ctx) {
    const MockProcSet *s = ctx;
    if (s->extra && tid == s->extra) return true;
    for (size_t i = 0; i < s->count; ++i) {
        if (s->tids[i] == tid) return true;
    }
    return false;
}

static void foreground_classification_tests(void) {
    // Guard against listing any resident sysmodule (0x...00XX) or always-resident
    // system applet (qlaunch 0x1000, overlayDisp 0x100C) in NX_DIALOG_APPLETS.
    for (size_t i = 0; i < sizeof NX_DIALOG_APPLETS / sizeof *NX_DIALOG_APPLETS; ++i) {
        uint64_t tid = NX_DIALOG_APPLETS[i];
        CHECK(tid >= 0x0100000000001001ULL && tid <= 0x0100000000001013ULL);
        CHECK(tid != 0x0100000000001000ULL && tid != 0x010000000000100CULL);
    }

    // Representative idle Switch V2 + Atmosphere process list (resident sysmodules
    // including fatal 0x0034, custom sysmodules, qlaunch, and overlayDisp).
    static const uint64_t idle_home_procs[] = {
        0x0100000000000000ULL, 0x0100000000000005ULL, 0x0100000000000010ULL,
        0x0100000000000013ULL, 0x0100000000000014ULL, 0x0100000000000016ULL,
        0x0100000000000018ULL, 0x0100000000000020ULL, 0x0100000000000028ULL,
        0x010000000000002DULL, 0x0100000000000034ULL, // fatal (always resident!)
        0x0100000000000036ULL, 0x0100000000000037ULL, 0x010000000000003EULL,
        0x0100000000000042ULL, 0x0100000000001000ULL, // qlaunch (always resident)
        0x010000000000100CULL,                        // overlayDisp (always resident)
        0x420000004E584301ULL,                        // nx-connect
        0x420000000007E51AULL,                        // nx-ovlloader
        0x00FF0000636C6BFFULL,                        // sys-clk
    };
    MockProcSet ps = { idle_home_procs, sizeof idle_home_procs / sizeof *idle_home_procs, 0 };

    // Idle HOME must report home (1), never system_message (3).
    CHECK(nx_classify_foreground(mock_proc_running, &ps, false, true) == 1);
    // Running game/hbmenu with no dialog reports game (2).
    CHECK(nx_classify_foreground(mock_proc_running, &ps, true, true) == 2);
    // Neither app nor qlaunch reports unknown (0).
    CHECK(nx_classify_foreground(mock_proc_running, &ps, false, false) == 0);

    // Post-close error dialog (LibraryAppletError 0x1005) -> system_message (3), then dismissed -> home (1).
    ps.extra = 0x0100000000001005ULL;
    CHECK(nx_classify_foreground(mock_proc_running, &ps, false, true) == 3);
    CHECK(nx_classify_foreground(mock_proc_running, &ps, true, true) == 3);
    ps.extra = 0;
    CHECK(nx_classify_foreground(mock_proc_running, &ps, false, true) == 1);

    // User picker / keyboard / controller dialogs -> system_message (3).
    ps.extra = 0x0100000000001007ULL;
    CHECK(nx_classify_foreground(mock_proc_running, &ps, false, true) == 3);
    ps.extra = 0x0100000000001008ULL;
    CHECK(nx_classify_foreground(mock_proc_running, &ps, true, true) == 3);
    ps.extra = 0x0100000000001003ULL;
    CHECK(nx_classify_foreground(mock_proc_running, &ps, false, true) == 3);
}

static void lan_proto_and_acl_tests(void) {
    // Token, port, CIDR, constant-time compare, request line, and Bearer auth validation.
    const char *tok = "0123456789abcdef0123456789abcdef";
    CHECK(nx_valid_token(tok, strlen(tok)));
    CHECK(!nx_valid_token("short-token", 11));
    CHECK(!nx_valid_token("token with spaces 1234", 22));
    CHECK(!nx_valid_token("token\r\nInjected: 1", 18));
    CHECK(nx_const_time_eq(tok, 32, tok, 32));
    CHECK(!nx_const_time_eq(tok, 31, tok, 32));
    CHECK(!nx_const_time_eq("X123456789abcdef0123456789abcdef", 32, tok, 32));

    uint16_t port = 0;
    CHECK(nx_parse_port("7331", &port) && port == 7331);
    CHECK(!nx_parse_port("7331abc", &port));
    CHECK(!nx_parse_port("80", &port));
    CHECK(!nx_parse_port("70000", &port));

    uint32_t net = 0, mask = 0;
    CHECK(nx_parse_cidr("192.168.1.42/24", &net, &mask) && net == 0xc0a80100u);
    CHECK(!nx_parse_cidr("192.168.0.0/15", &net, &mask));
    CHECK(!nx_parse_cidr("8.8.8.0/24", &net, &mask));
    CHECK(!nx_parse_cidr(NULL, &net, &mask));
    CHECK(!nx_parse_cidr(" 192.168.1.0/24", &net, &mask));
    CHECK(!nx_parse_cidr("+192.168.1.0/24", &net, &mask));
    CHECK(!nx_parse_cidr("-0.0.0.0/24", &net, &mask));
    CHECK(!nx_parse_cidr("4294967488.168.1.0/24", &net, &mask));

    CHECK(nx_check_request_line("POST /session HTTP/1.1\r\nHost: x\r\n\r\n", "POST /session"));
    CHECK(!nx_check_request_line("POST /session evil\r\n\r\n", "POST /session"));
    CHECK(nx_check_bearer_auth("POST /session HTTP/1.1\r\nAuthorization: Bearer 0123456789abcdef0123456789abcdef\r\n\r\n", tok, 32));
    CHECK(!nx_check_bearer_auth("POST /session HTTP/1.1\r\nAuthorization: Bearer wrong-token-0000\r\nAuthorization: Bearer 0123456789abcdef0123456789abcdef\r\n\r\n", tok, 32));
    CHECK(!nx_check_bearer_auth("POST /session HTTP/1.1\r\nAuthorization: Bearer 0123456789abcdef0123456789abcdef\r\n", tok, 32));
    CHECK(!nx_check_bearer_auth(NULL, tok, 32));

    // HTTP header reader: preserves pipelined bytes after \r\n\r\n, rejects NUL, enforces deadline.
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    const char *pipelined = "POST /session HTTP/1.1\r\nAuthorization: Bearer 0123456789abcdef0123456789abcdef\r\n\r\nTAIL";
    CHECK(send(sv[0], pipelined, strlen(pipelined), 0) == (ssize_t)strlen(pipelined));
    char hdr[256] = {0};
    CHECK(nx_recv_http_headers(sv[1], hdr, sizeof hdr, 1000, -1, NULL));
    char tail[4] = {0};
    CHECK(recv(sv[1], tail, 4, 0) == 4 && !memcmp(tail, "TAIL", 4));
    close(sv[0]); close(sv[1]);

    // Embedded NUL byte rejected immediately.
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    const char nul_hdr[] = "POST /session\0 HTTP/1.1\r\n\r\n";
    CHECK(send(sv[0], nul_hdr, sizeof nul_hdr - 1, 0) == (ssize_t)(sizeof nul_hdr - 1));
    CHECK(!nx_recv_http_headers(sv[1], hdr, sizeof hdr, 1000, -1, NULL));
    close(sv[0]); close(sv[1]);

    // Slowloris trickle stalls out at wall-clock deadline (~120ms).
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    CHECK(send(sv[0], "POST ", 5, 0) == 5);
    int64_t t0 = nx_mono_ms();
    CHECK(!nx_recv_http_headers(sv[1], hdr, sizeof hdr, 120, -1, NULL));
    int64_t elapsed = nx_mono_ms() - t0;
    CHECK(elapsed >= 100 && elapsed < 1000);
    close(sv[0]); close(sv[1]);

    // Non-blocking NxCand reader: partial headers return 0 without blocking, completes on \r\n\r\n, preserves tail, rejects NUL.
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    NxCand cand = {.fd = sv[1], .pos = 0, .deadline = nx_mono_ms() + 1000};
    CHECK(nx_cand_step(&cand) == 0); // No bytes yet -> non-blocking EAGAIN.
    CHECK(send(sv[0], "POST /session HTTP/1.1\r\n", 24, 0) == 24);
    CHECK(nx_cand_step(&cand) == 0); // Partial headers -> still non-blocking.
    const char *rest = "Authorization: Bearer 0123456789abcdef0123456789abcdef\r\n\r\nNEXT";
    CHECK(send(sv[0], rest, strlen(rest), 0) == (ssize_t)strlen(rest));
    CHECK(nx_cand_step(&cand) == 1);
    CHECK(nx_check_request_line(cand.hdr, "POST /session"));
    CHECK(nx_check_bearer_auth(cand.hdr, tok, 32));
    char next4[4] = {0};
    CHECK(recv(sv[1], next4, 4, 0) == 4 && !memcmp(next4, "NEXT", 4));
    nx_cand_close(&cand);
    close(sv[0]);

    // NxCand rejects embedded NUL immediately.
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    cand = (NxCand){.fd = sv[1], .pos = 0, .deadline = nx_mono_ms() + 1000};
    CHECK(send(sv[0], "POST \0/session\r\n\r\n", 18, 0) == 18);
    CHECK(nx_cand_step(&cand) == -1);
    nx_cand_close(&cand);
    close(sv[0]);

    // Invalid fd returns immediately via POLLNVAL instead of spinning until deadline.
    int bad_fd = dup(STDIN_FILENO);
    CHECK(bad_fd >= 0);
    close(bad_fd);
    t0 = nx_mono_ms();
    CHECK(!nx_recv_http_headers(bad_fd, hdr, sizeof hdr, 1000, -1, NULL));
    CHECK(nx_mono_ms() - t0 < 200);

    // LAN_INFO v1 (len=0 -> 8 B) and v2 (len=9 [1, nonce] -> 20 B); reject len=1 and unknown version.
    CHECK(control(LAN_INFO, 0, "", 0) == 0);
    u32 lan_len = 0;
    memcpy(&lan_len, reply + 20, 4);
    CHECK(lan_len == 8);
    CHECK(control(LAN_INFO, 0, "\x01", 1) == INVALID);
    const char v2_bad[9] = {2, 1, 2, 3, 4, 5, 6, 7, 8};
    CHECK(control(LAN_INFO, 0, v2_bad, 9) == INVALID);
    const char v2_ok[9] = {1, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x08};
    memset(last_lan_nonce, 0, sizeof last_lan_nonce);
    CHECK(control(LAN_INFO, 0, v2_ok, 9) == 0);
    memcpy(&lan_len, reply + 20, 4);
    CHECK(lan_len == 20 && !memcmp(last_lan_nonce, v2_ok + 1, 8) && !memcmp(reply + 36, v2_ok + 1, 8));

    // LAN ACL: /config/nx-connect/lan.ini accessible over USB (lan-setup), blocked over LAN,
    // including parent-directory rename (MOVE /config /exposed) and root-level FAT short names.
    CHECK(control(MKDIR, 0, "/config", 7) == 0);
    CHECK(control(MKDIR, 0, "/config/nx-connect", 18) == 0);
    CHECK(send_new(PUT, "/config/nx-connect/lan.ini", false, sizeof new_data) == 0);
    mock_lan_active = true;
    CHECK(control(GET, 0, "/config/nx-connect/lan.ini", 26) == PROTECTED);
    CHECK(control(HASH, 0, "/config/nx-connect/lan.ini", 26) == PROTECTED);
    CHECK(control(REMOVE, 0, "/config/nx-connect/lan.ini", 26) == PROTECTED);
    CHECK(control(REPLACE, sizeof new_data, "/config/nx-connect/lan.ini", 26) == PROTECTED);
    CHECK(control(GET, 0, "/config/NX-CON~1/lan.ini", 24) == PROTECTED);
    CHECK(control(GET, 0, "/CONFIG~1/nx-connect/lan.ini", 28) == PROTECTED);
    CHECK(control(LIST, 0, "/config/nx-connect", 18) == PROTECTED);
    CHECK(control(LIST, 0, "/config", 7) == IO_FAILED); // Passed LAN ACL and reached mock fsFsOpenDirectory.
    CHECK(control(REMOVE, 0, "/config", 7) == PROTECTED);
    CHECK(control(MOVE, 7, "/config/exposed", 15) == PROTECTED);
    mock_lan_active = false;
    CHECK(control(REMOVE, 0, "/config/nx-connect/lan.ini", 26) == 0);
}

int main(void) {
    static const char file[] = "/switchroot/w/bl33.bin";
    strcpy(root, "/tmp/nx-files-test-XXXXXX");
    if (!mkdtemp(root)) return 2;
    const char *dirs[] = {"/switchroot", "/switchroot/w", "/bootloader", "/bootloader/ini"};
    for (int i = 0; i < 4; i++) if (mkdir(host(dirs[i]), 0755)) return 2;
    for (size_t i = 0; i < sizeof old_data; i++) old_data[i] = i * 7;
    for (size_t i = 0; i < sizeof new_data; i++) new_data[i] = i * 13 + (i >> 9);

    put_old(file);
    CHECK(replace(file) == 0 && IS_NEW(file) && CLEAN());
    unlink(host(file));

    put_old(file);
    CHECK(send_new(REPLACE, file, true, sizeof new_data) == MISMATCH && IS_OLD(file) && CLEAN());
    CHECK(send_new(REPLACE, file, false, 1500000) != 0 && IS_OLD(file) && CLEAN()); // cable pulled
    fail_mask = 1; // moving the old file aside fails
    CHECK(replace(file) == IO_FAILED && IS_OLD(file) && CLEAN());
    fail_mask = 2; // moving the new file in fails, so the old one returns
    CHECK(replace(file) == IO_FAILED && IS_OLD(file) && CLEAN());
    fail_mask = 6; // putting it back fails too: the original must survive at the root
    CHECK(replace(file) == RESTORE_FAILED && leftover("old"));
    char kept[64];
    snprintf(kept, sizeof kept, "/nx-connect-%016llx.old", (unsigned long long)id);
    CHECK(IS_OLD(kept));
    unlink(host(kept));
    fail_mask = 0;

    CHECK(replace("/switchroot/w/none.bin") == MISSING && CLEAN());
    CHECK(replace("/switchroot/w") == INVALID && CLEAN());
    const char *protected[] = {
        "/atmosphere/package3", "/ATMOSPHERE/package3", "/bootloader/hekate_ipl.ini",
        "/bootloader/update.bin", "/bootloader/sys/nyx.bin", "/payload.bin", "/hbmenu.nro",
        "/emuMMC/emummc.ini", "/Nintendo/x", MODULE_FILE,
        "/ATMOSP~1/package3", "/bootlo~1/hekate_ipl.ini", "/BOOTLO~1/ini/w.ini"
    };
    for (size_t i = 0; i < sizeof protected / sizeof *protected; i++) CHECK(replace(protected[i]) == PROTECTED);
    CHECK(replace("/switchroot/../atmosphere/package3") == INVALID);
    put_old("/bootloader/ini/w.ini");
    CHECK(replace("/bootloader/ini/w.ini") == 0 && IS_NEW("/bootloader/ini/w.ini"));

    const char *folder = "/switchroot/new", *blocked = "/atmosphere/new";
    CHECK(control(MKDIR, 0, folder, strlen(folder)) == 0 && !access(host(folder), F_OK));
    CHECK(control(MKDIR, 0, blocked, strlen(blocked)) == PROTECTED);
    CHECK(control(REMOVE, 0, folder, strlen(folder)) == PROTECTED && !access(host(folder), F_OK));
    CHECK(control(REMOVE, 0, "/switchroot", 11) == PROTECTED);
    CHECK(control(REMOVE, 0, "/ATMOSP~1/x", 11) == PROTECTED);
    CHECK(control(MKDIR, 0, "/demo~1", 7) == PROTECTED);
    CHECK(control(MKDIR, 0, "/demo~a", 7) == 0);

    put_old(file);
    CHECK(send_new(PUT, file, false, sizeof new_data) == EXISTS && IS_OLD(file)); // upload never overwrites
    CHECK(send_new(PUT, "/new.bin", false, sizeof new_data) == 0 && IS_NEW("/new.bin") && CLEAN());

    paired_swap();
    interrupted_log();
    hash_and_sys_info();
    replace_set_tests();
    foreground_classification_tests();
    lan_proto_and_acl_tests();

    // Protocol 12: EXT_STATUS (48 B), SYS_INFO backward compat (25 B), and APP_CLOSE routing.
    mock_title_id = 0x0100cd801ce5e000ULL;
    mock_flags = 1 | 2 | 4;
    mock_fg = 2;
    CHECK(control(EXT_STATUS, 0, "", 0) == 0);
    u32 ext_len = 0, cpu_hz = 0, gpu_hz = 0, mem_hz = 0;
    s32 soc_mc = 0, pcb_mc = 0;
    u64 ext_tid = 0;
    memcpy(&ext_len, reply + 20, 4);
    memcpy(&ext_tid, reply + 40, 8);
    memcpy(&cpu_hz, reply + 52, 4);
    memcpy(&gpu_hz, reply + 56, 4);
    memcpy(&mem_hz, reply + 60, 4);
    memcpy(&soc_mc, reply + 64, 4);
    memcpy(&pcb_mc, reply + 68, 4);
    CHECK(ext_len == 48 && ext_tid == 0x0100cd801ce5e000ULL && reply[48] == 7 && reply[49] == 2 && reply[50] == 2);
    CHECK(cpu_hz == 1020000000u && gpu_hz == 307200000u && mem_hz == 1331200000u && soc_mc == 41500 && pcb_mc == 35200);
    // Old SYS_INFO still returns exact 25 bytes for v0.4.0 host compatibility.
    CHECK(control(SYS_INFO, 0, "", 0) == 0);
    u32 sys_len = 0;
    memcpy(&sys_len, reply + 20, 4);
    CHECK(sys_len == 25);
    // APP_CLOSE routes cleanly to dev_request.
    u64 close_tid = 0x0100cd801ce5e000ULL;
    last_dev_op = 0;
    CHECK(control(APP_CLOSE, 0, &close_tid, 8) == 0 && last_dev_op == APP_CLOSE);
    u32 cl_len = 0;
    memcpy(&cl_len, reply + 20, 4);
    CHECK(cl_len == 9 && reply[32] == 1);
    // EXT_STATUS and APP_CLOSE return BUSY without aborting an active multi-slice HASH.
    id++;
    CHECK(control(HASH, 0, "/new.bin", 8) == 0 && reply[24] == 0);
    CHECK(control(EXT_STATUS, 0, "", 0) == BUSY);
    CHECK(control(APP_CLOSE, 0, &close_tid, 8) == BUSY);
    while (reply[24] == 0) CHECK(control(HASH, 0, "", 0) == 0);
    CHECK(reply[24] == 1);

    char cmd[160];
    snprintf(cmd, sizeof cmd, "rm -r '%s'", root);
    if (system(cmd)) return 2;
    printf("%d checks, %d failed\n", checks, failures);
    return failures != 0;
}
