// Device-free end-to-end test server linking the real switch/files.c against a mock SD directory
// over loopback TCP (same framed wire protocol as switch/lan.c), with fault injection hooks.
#include "../dev.h"
#include "../files.h"
#include "../install.h"
#include "../lan.h"
#include "../lan_proto.h"
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

enum { MISSING = 0x202, EXISTS_FS = 0x402, IO_FAILED = 0x1234 };

// --- Real RFC 6234 SHA-256 (stored inside Sha256Context via a side table for single-tx server) ---
typedef struct {
    u32 h[8];
    u64 total;
    u8 buf[64];
    size_t len;
} RealSha256;

static RealSha256 g_sha;
static const u32 K256[64] = {
    0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
    0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
    0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
    0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
    0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
    0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
    0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
    0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2,
};
static inline u32 rotr32(u32 x, int n) { return (x >> n) | (x << (32 - n)); }

static void sha_block(RealSha256 *s, const u8 b[64]) {
    u32 w[64];
    for (int i = 0; i < 16; i++)
        w[i] = ((u32)b[i*4]<<24)|((u32)b[i*4+1]<<16)|((u32)b[i*4+2]<<8)|b[i*4+3];
    for (int i = 16; i < 64; i++) {
        u32 s0 = rotr32(w[i-15], 7) ^ rotr32(w[i-15], 18) ^ (w[i-15] >> 3);
        u32 s1 = rotr32(w[i-2], 17) ^ rotr32(w[i-2], 19) ^ (w[i-2] >> 10);
        w[i] = w[i-16] + s0 + w[i-7] + s1;
    }
    u32 a=s->h[0],bb=s->h[1],c=s->h[2],d=s->h[3],e=s->h[4],f=s->h[5],g=s->h[6],h=s->h[7];
    for (int i = 0; i < 64; i++) {
        u32 S1 = rotr32(e,6)^rotr32(e,11)^rotr32(e,25);
        u32 ch = (e&f)^((~e)&g);
        u32 t1 = h + S1 + ch + K256[i] + w[i];
        u32 S0 = rotr32(a,2)^rotr32(a,13)^rotr32(a,22);
        u32 maj = (a&bb)^(a&c)^(bb&c);
        u32 t2 = S0 + maj;
        h=g; g=f; f=e; e=d+t1; d=c; c=bb; bb=a; a=t1+t2;
    }
    s->h[0]+=a; s->h[1]+=bb; s->h[2]+=c; s->h[3]+=d;
    s->h[4]+=e; s->h[5]+=f; s->h[6]+=g; s->h[7]+=h;
}

void sha256ContextCreate(Sha256Context *c) {
    (void)c;
    static const u32 iv[8] = {
        0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,
        0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19
    };
    memcpy(g_sha.h, iv, sizeof iv);
    g_sha.total = 0;
    g_sha.len = 0;
}

void sha256ContextUpdate(Sha256Context *c, const void *data, size_t n) {
    (void)c;
    const u8 *p = (const u8 *)data;
    g_sha.total += n;
    while (n > 0) {
        size_t take = 64 - g_sha.len;
        if (take > n) take = n;
        memcpy(g_sha.buf + g_sha.len, p, take);
        g_sha.len += take;
        p += take;
        n -= take;
        if (g_sha.len == 64) {
            sha_block(&g_sha, g_sha.buf);
            g_sha.len = 0;
        }
    }
}

void sha256ContextGetHash(Sha256Context *c, void *out) {
    (void)c;
    RealSha256 s = g_sha;
    u64 bits = s.total * 8;
    s.buf[s.len++] = 0x80;
    if (s.len > 56) {
        memset(s.buf + s.len, 0, 64 - s.len);
        sha_block(&s, s.buf);
        s.len = 0;
    }
    memset(s.buf + s.len, 0, 56 - s.len);
    for (int i = 0; i < 8; i++) s.buf[56 + i] = (u8)(bits >> (56 - i * 8));
    sha_block(&s, s.buf);
    u8 *dst = (u8 *)out;
    for (int i = 0; i < 8; i++) {
        dst[i*4] = (u8)(s.h[i] >> 24);
        dst[i*4+1] = (u8)(s.h[i] >> 16);
        dst[i*4+2] = (u8)(s.h[i] >> 8);
        dst[i*4+3] = (u8)(s.h[i]);
    }
}

// --- Server configuration & fault injection state ---
static char g_root[512];
static char g_token[128] = "e2e-test-token-1234";
static u8 g_cap = 12;
static u64 g_title_id = 0;
static u8 g_fg_override = 255;
static u8 g_hbl = 0;
static int g_unreadable_sensors = 0;
static int g_lan_v1_only = 0;
static int g_lan_down = 0;
static int g_lan_ethernet = 0;
static int g_home_ready_after = 0;
static int g_drop_status_once = 0;
static int g_status_calls = 0;
static int g_hide_non_ascii = 0;
static int g_reject_horizon_non_ascii = 0;
static int g_fail_rename_mask = 0;
static int g_renames = 0;
static int g_in_replace_set = 0;
static int g_drop_before_op = -1;
static int g_drop_after_op = -1;
static int g_drop_upload_bytes = -1;
static int g_upload_bytes_seen = 0;
static char g_corrupt_mode[64] = "";
static int g_corrupt_once = 1;
static int g_sock = -1;
static int g_drop_reply_now = 0;

static bool is_ascii_str(const char *s) {
    for (const unsigned char *p = (const unsigned char *)s; *p; p++)
        if (*p >= 0x80) return false;
    return true;
}

// Simulates Horizon FW 23.6.0 FAT32: allows ASCII and lowercase "café", rejects other non-ASCII with 0x202.
static bool horizon_rejects_path(const char *path) {
    if (!g_reject_horizon_non_ascii || is_ascii_str(path)) return false;
    for (const unsigned char *p = (const unsigned char *)path; *p; ) {
        if (*p < 0x80) { p++; continue; }
        if (p[0] == 0xc3 && p[1] == 0xa9) { p += 2; continue; } // U+00E9 'é'
        return true;
    }
    return false;
}

static const char *host_path(const char *path) {
    static char buf[2][2048];
    static int idx;
    idx ^= 1;
    snprintf(buf[idx], sizeof buf[idx], "%s%s", g_root, path);
    return buf[idx];
}

// --- Mock libnx FS implementation ---
Result fsInitialize(void) { return 0; }
Result fsOpenSdCardFileSystem(FsFileSystem *fs) { (void)fs; return 0; }
void fsFsClose(FsFileSystem *fs) { (void)fs; }
Result fsFsCreateFile(FsFileSystem *fs, const char *path, s64 size, u32 option) {
    (void)fs; (void)option;
    if (horizon_rejects_path(path)) return MISSING;
    int fd = open(host_path(path), O_CREAT | O_EXCL | O_WRONLY, 0644);
    if (fd < 0) return errno == EEXIST ? EXISTS_FS : MISSING;
    Result rc = ftruncate(fd, size) ? IO_FAILED : 0;
    close(fd);
    return rc;
}
Result fsFsDeleteFile(FsFileSystem *fs, const char *path) {
    (void)fs;
    if (horizon_rejects_path(path)) return MISSING;
    return unlink(host_path(path)) ? MISSING : 0;
}
Result fsFsRenameFile(FsFileSystem *fs, const char *from, const char *to) {
    (void)fs;
    if (horizon_rejects_path(from) || horizon_rejects_path(to)) return MISSING;
    if (g_in_replace_set && ((g_fail_rename_mask >> g_renames++) & 1)) return IO_FAILED;
    if (!access(host_path(to), F_OK)) return EXISTS_FS;
    return rename(host_path(from), host_path(to)) ? MISSING : 0;
}
Result fsFsCreateDirectory(FsFileSystem *fs, const char *path) {
    (void)fs;
    if (horizon_rejects_path(path)) return MISSING;
    if (mkdir(host_path(path), 0755)) return errno == EEXIST ? EXISTS_FS : MISSING;
    return 0;
}
Result fsFsDeleteDirectory(FsFileSystem *fs, const char *path) {
    (void)fs;
    if (horizon_rejects_path(path)) return MISSING;
    return rmdir(host_path(path)) ? IO_FAILED : 0;
}
Result fsFsRenameDirectory(FsFileSystem *fs, const char *from, const char *to) {
    return fsFsRenameFile(fs, from, to);
}
Result fsFsGetEntryType(FsFileSystem *fs, const char *path, FsDirEntryType *type) {
    (void)fs;
    if (horizon_rejects_path(path)) return MISSING;
    struct stat st;
    if (stat(host_path(path), &st)) return MISSING;
    *type = S_ISDIR(st.st_mode) ? FsDirEntryType_Dir : FsDirEntryType_File;
    return 0;
}
Result fsFsGetFreeSpace(FsFileSystem *fs, const char *path, s64 *space) {
    (void)fs; (void)path; *space = 25834356736LL; return 0;
}
Result fsFsGetTotalSpace(FsFileSystem *fs, const char *path, s64 *space) {
    (void)fs; (void)path; *space = 96519323648LL; return 0;
}
Result fsFsOpenFile(FsFileSystem *fs, const char *path, u32 mode, FsFile *file) {
    (void)fs;
    if (horizon_rejects_path(path)) return MISSING;
    file->fd = open(host_path(path), mode & FsOpenMode_Write ? O_RDWR : O_RDONLY);
    return file->fd < 0 ? MISSING : 0;
}
Result fsFsOpenDirectory(FsFileSystem *fs, const char *path, u32 mode, FsDir *dir) {
    (void)fs; (void)mode;
    if (horizon_rejects_path(path)) return MISSING;
    dir->dir = opendir(host_path(path));
    if (!dir->dir) return MISSING;
    snprintf(dir->path, sizeof dir->path, "%s", path);
    return 0;
}
Result fsDirRead(FsDir *dir, s64 *count, size_t max, FsDirectoryEntry *entries) {
    DIR *d = (DIR *)dir->dir;
    *count = 0;
    while ((size_t)*count < max) {
        struct dirent *de = readdir(d);
        if (!de) break;
        if (!strcmp(de->d_name, ".") || !strcmp(de->d_name, "..")) continue;
        if (g_hide_non_ascii && !is_ascii_str(de->d_name)) continue;
        char full[2048];
        if (!strcmp(dir->path, "/")) snprintf(full, sizeof full, "%s/%s", g_root, de->d_name);
        else snprintf(full, sizeof full, "%s%s/%s", g_root, dir->path, de->d_name);
        struct stat st;
        if (stat(full, &st)) continue;
        FsDirectoryEntry *e = &entries[*count];
        memset(e, 0, sizeof *e);
        snprintf(e->name, sizeof e->name, "%s", de->d_name);
        e->type = S_ISDIR(st.st_mode) ? FsDirEntryType_Dir : FsDirEntryType_File;
        e->file_size = S_ISDIR(st.st_mode) ? 0 : st.st_size;
        (*count)++;
    }
    return 0;
}
void fsDirClose(FsDir *dir) {
    if (dir->dir) closedir((DIR *)dir->dir);
    dir->dir = NULL;
}
Result fsFileRead(FsFile *file, s64 off, void *buf, u64 n, u32 option, u64 *got) {
    (void)option;
    ssize_t r = pread(file->fd, buf, n, off);
    if (r < 0) return IO_FAILED;
    *got = (u64)r;
    return 0;
}
Result fsFileWrite(FsFile *file, s64 off, const void *buf, u64 n, u32 option) {
    (void)option;
    return pwrite(file->fd, buf, n, off) == (ssize_t)n ? 0 : IO_FAILED;
}
Result fsFileFlush(FsFile *file) { (void)file; return 0; }
Result fsFileGetSize(FsFile *file, s64 *size) {
    off_t s = lseek(file->fd, 0, SEEK_END);
    if (s < 0) return IO_FAILED;
    *size = s;
    return 0;
}
void fsFileClose(FsFile *file) { close(file->fd); }

// --- USB stubs (unused because lan_is_active() == true) ---
Event *usbCommsGetReadCompletionEvent(u32 i) { (void)i; return NULL; }
Event *usbCommsGetWriteCompletionEvent(u32 i) { (void)i; return NULL; }
Result eventWait(Event *e, u64 t) { (void)e; (void)t; return IO_FAILED; }
Result usbCommsReadAsync(void *b, size_t n, u32 *u, u32 i) { (void)b;(void)n;(void)u;(void)i; return IO_FAILED; }
Result usbCommsGetReadResult(u32 u, u32 *g, u32 i) { (void)u;(void)g;(void)i; return IO_FAILED; }
Result usbCommsWriteAsync(const void *b, size_t n, u32 *u, u32 i) { (void)b;(void)n;(void)u;(void)i; return IO_FAILED; }
Result usbCommsGetWriteResult(u32 u, u32 *s, u32 i) { (void)u;(void)s;(void)i; return IO_FAILED; }
size_t usbCommsWrite(const void *b, size_t n) { (void)b;(void)n; return 0; }

// --- LAN transport hooks called directly by switch/files.c ---
bool lan_is_active(void) { return g_sock >= 0; }

static bool raw_send_all(int fd, const void *buf, size_t len) {
    const u8 *p = (const u8 *)buf;
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, p + sent, len - sent, MSG_NOSIGNAL);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        sent += (size_t)n;
    }
    return true;
}

bool io_write_all(const void *buf, size_t len) {
    if (g_sock < 0) return false;
    if (g_drop_reply_now) {
        g_drop_reply_now = 0;
        shutdown(g_sock, SHUT_RDWR);
        return false;
    }
    if (!strcmp(g_corrupt_mode, "trunc_stream") && len > 64) {
        raw_send_all(g_sock, buf, 32);
        if (g_corrupt_once) g_corrupt_mode[0] = 0;
        shutdown(g_sock, SHUT_RDWR);
        return false;
    }
    return raw_send_all(g_sock, buf, len);
}

bool io_read_exact(void *buf, size_t len) {
    if (g_sock < 0) return false;
    u8 *p = (u8 *)buf;
    size_t got = 0;
    while (got < len) {
        ssize_t n = recv(g_sock, p + got, len - got, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        got += (size_t)n;
        if (g_drop_upload_bytes >= 0) {
            g_upload_bytes_seen += (int)n;
            if (g_upload_bytes_seen >= g_drop_upload_bytes) {
                g_drop_upload_bytes = -1;
                shutdown(g_sock, SHUT_RDWR);
                return false;
            }
        }
    }
    return true;
}

Result lan_get_info(u8 out[8]) {
    memset(out, 0, 8);
    out[0] = 1;
    out[1] = g_lan_down ? 0 : 1;
    u16 port = 7331;
    memcpy(out + 2, &port, 2);
    if (!g_lan_down) { out[4] = 127; out[5] = 0; out[6] = 0; out[7] = 1; }
    return 0;
}
Result lan_get_info_ext(const u8 nonce[8], u8 out[20]) {
    (void)nonce;
    if (g_lan_v1_only) return 0xff000001u;
    memset(out, 0, 20);
    out[0] = 1;
    u16 port = 7331;
    memcpy(out + 2, &port, 2);
    if (g_lan_down) {
        out[1] = 0;
        out[8] = 0;
        out[9] = 0;
        out[10] = 255;
        return 0;
    }
    out[1] = 1;
    out[4] = 127; out[5] = 0; out[6] = 0; out[7] = 1;
    out[8] = 2;
    out[9] = g_lan_ethernet ? 2 : 1;
    out[10] = g_lan_ethernet ? 255 : 3;
    return 0;
}
void dev_runtime_info(u64 *title_id, u8 *flags) {
    *title_id = g_title_id;
    *flags = g_status_calls >= g_home_ready_after ? 1 : 0;
}
void dev_ext_status(DevExtStatus *out) {
    memset(out, 0, sizeof *out);
    out->title_id = g_title_id;
    bool home_ok = g_status_calls >= g_home_ready_after;
    out->flags = home_ok ? 1 : 0;
    if (g_title_id != 0) {
        out->flags |= 2;
        if (g_hbl) out->flags |= 4;
    }
    if (g_fg_override != 255) {
        out->foreground = g_fg_override;
    } else if (g_title_id != 0) {
        out->foreground = 2;
    } else if (home_ok) {
        out->foreground = 1;
    } else {
        out->foreground = 0;
    }
    if (g_unreadable_sensors) {
        out->charger_type = 255;
        out->cpu_hz = 0;
        out->gpu_hz = 0;
        out->mem_hz = 0;
        out->soc_temp_mc = (-2147483647 - 1);
        out->pcb_temp_mc = (-2147483647 - 1);
    } else {
        out->charger_type = 2; // usb
        out->cpu_hz = 1785000000u;
        out->gpu_hz = 614400000u;
        out->mem_hz = 1600000000u;
        out->soc_temp_mc = 43200;
        out->pcb_temp_mc = 36500;
    }
}
Result dev_request(FsFileSystem *sd, u8 *p, u32 len, u32 *out) {
    (void)sd;
    u8 op = p[28];
    if (op == APP_CLOSE) {
        if (len != 8) return BAD_IMAGE;
        u64 want = 0;
        memcpy(&want, p + 32, 8);
        if (!want) return BAD_IMAGE;
        if (g_title_id == 0) return NO_APP;
        if (g_title_id != want) {
            memcpy(p + 24, &g_title_id, 8);
            *out = 8;
            return WRONG_TITLE;
        }
        u64 pid = 1234;
        g_title_id = 0;
        memcpy(p + 24, &pid, 8);
        p[32] = 1;
        *out = 9;
        return 0;
    }
    if (op == REBOOT) {
        bool force = (len == 4 && (p[35] & ~3u) == 0 && (p[35] & 2u) != 0);
        if (!force && g_title_id != 0) return BUSY;
        return IO_FAILED; // Stop mock before actual reboot loop
    }
    return IO_FAILED;
}
void send_screen(void) {}
Result install_request(u8 *p, u32 len, u32 *out) { (void)p;(void)len;(void)out; return IO_FAILED; }
void install_stream_nca(void) {}
void install_reset(void) {}
bool install_active(void) { return false; }

static void fill_status(u8 *buf) {
    buf[16] = 3; // Iowa V2
    buf[17] = 23; buf[18] = 6; buf[19] = 0;
    buf[20] = 95;
    buf[21] = 2;
    buf[22] = 1;
    buf[23] = g_cap;
}

static bool apply_corrupt_reply(int fd, const u8 *req, size_t flen) {
    if (!g_corrupt_mode[0]) return false;
    char mode[64];
    snprintf(mode, sizeof mode, "%s", g_corrupt_mode);
    if (g_corrupt_once) g_corrupt_mode[0] = 0;
    if (!strcmp(mode, "trunc_status") && flen == 16 && !memcmp(req, "NXSTAT01", 8)) {
        u8 rep[20] = {0};
        memcpy(rep, req, 16);
        u32 rlen = 20;
        raw_send_all(fd, &rlen, 4);
        raw_send_all(fd, rep, 20);
        return true;
    }
    if (!strcmp(mode, "bad_id") && flen >= 32 && !memcmp(req, "NXFILE03", 8)) {
        u8 rep[24] = {0};
        memcpy(rep, req, 16);
        rep[8] ^= 0xff;
        u32 rlen = 24;
        raw_send_all(fd, &rlen, 4);
        raw_send_all(fd, rep, 24);
        return true;
    }
    if (!strcmp(mode, "zero_frame") && flen >= 32 && !memcmp(req, "NXFILE03", 8)) {
        u32 rlen = 0;
        raw_send_all(fd, &rlen, 4);
        return true;
    }
    if (!strcmp(mode, "oversize_frame") && flen >= 32 && !memcmp(req, "NXFILE03", 8)) {
        u32 rlen = 999999;
        raw_send_all(fd, &rlen, 4);
        return true;
    }
    if (!strcmp(mode, "trunc_reply") && flen >= 32 && !memcmp(req, "NXFILE03", 8)) {
        u32 rlen = 24;
        u8 rep[10] = {0};
        raw_send_all(fd, &rlen, 4);
        raw_send_all(fd, rep, 10);
        shutdown(fd, SHUT_RDWR);
        return true;
    }
    if (!strcmp(mode, "bad_hash_body") && flen >= 32 && !memcmp(req, "NXFILE03", 8) && req[28] == 27) {
        u8 rep[28] = {0};
        memcpy(rep, req, 16);
        u32 zero = 0, four = 4;
        memcpy(rep + 16, &zero, 4);
        memcpy(rep + 20, &four, 4);
        u32 rlen = 28;
        raw_send_all(fd, &rlen, 4);
        raw_send_all(fd, rep, 28);
        return true;
    }
    // Restore mode if this packet didn't match the targeted message type.
    if (g_corrupt_once) snprintf(g_corrupt_mode, sizeof g_corrupt_mode, "%s", mode);
    return false;
}

static void handle_client(int fd, int srv_fd) {
    char hdr[1024];
    if (!nx_recv_http_headers(fd, hdr, sizeof hdr, 2000, -1, NULL)) {
        close(fd);
        return;
    }
    if (!nx_check_bearer_auth(hdr, g_token, strlen(g_token))) {
        const char *r = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
        nx_send_all_timeout(fd, r, strlen(r), 2000);
        close(fd);
        return;
    }
    if (!nx_check_request_line(hdr, "POST /session")) {
        const char *r = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        nx_send_all_timeout(fd, r, strlen(r), 2000);
        close(fd);
        return;
    }
    if (!strcmp(g_corrupt_mode, "unterminated_http")) {
        if (g_corrupt_once) g_corrupt_mode[0] = 0;
        char junk[1025];
        memset(junk, 'A', sizeof junk - 1);
        memcpy(junk, "HTTP/1.1 200 OK\r\nX-Pad: ", 24);
        nx_send_all_timeout(fd, junk, 1024, 2000);
        close(fd);
        return;
    }
    const char *ok = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
    if (!nx_send_all_timeout(fd, ok, strlen(ok), 2000)) {
        close(fd);
        return;
    }

    g_sock = fd;
    NxCand cand = {.fd = -1};
    for (;;) {
        // Mirror switch/lan.c: only preempt an idle session AFTER the candidate authenticates,
        // while never blocking the active session during candidate pre-auth or interrupting active transfers.
        if (file_active() && cand.fd >= 0) nx_cand_close(&cand);
        if (!file_active() && srv_fd >= 0) {
            int64_t deadline = nx_mono_ms() + 5000;
            bool ready_fd = false;
            while (!ready_fd) {
                int64_t now = nx_mono_ms();
                if (cand.fd >= 0 && now >= cand.deadline) nx_cand_close(&cand);
                int64_t left = deadline - now;
                if (left <= 0) break;
                int slice = left > 500 ? 500 : (int)left;
                if (cand.fd >= 0) {
                    int64_t cleft = cand.deadline - now;
                    if (cleft > 0 && cleft < slice) slice = (int)cleft;
                }
                struct pollfd pfds[2];
                pfds[0] = (struct pollfd){fd, POLLIN, 0};
                pfds[1] = (struct pollfd){cand.fd >= 0 ? cand.fd : srv_fd, POLLIN, 0};
                int r = poll(pfds, 2, slice);
                if (r < 0 && errno == EINTR) continue;
                if (r < 0) break;
                if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) {
                    ready_fd = true;
                    break;
                }
                if (cand.fd >= 0 && (pfds[1].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL))) {
                    int st = nx_cand_step(&cand);
                    if (st < 0) {
                        nx_cand_close(&cand);
                    } else if (st == 1) {
                        if (!nx_check_bearer_auth(cand.hdr, g_token, strlen(g_token))) {
                            nx_send_http_nowait(cand.fd, "401 Unauthorized", "{\"error\":\"unauthorized\"}");
                            nx_cand_close(&cand);
                        } else if (!nx_check_request_line(cand.hdr, "POST /session")) {
                            nx_send_http_nowait(cand.fd, "404 Not Found", "{\"error\":\"not found\"}");
                            nx_cand_close(&cand);
                        } else if (nx_send_all_timeout(cand.fd, ok, strlen(ok), 2000)) {
                            close(fd);
                            fd = cand.fd;
                            g_sock = fd;
                            cand.fd = -1;
                            cand.pos = 0;
                            deadline = nx_mono_ms() + 5000;
                        } else {
                            nx_cand_close(&cand);
                        }
                    }
                } else if (cand.fd < 0 && (pfds[1].revents & POLLIN)) {
                    int c = accept(srv_fd, NULL, NULL);
                    if (c >= 0) {
                        int one = 1;
                        setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
                        cand.fd = c;
                        cand.pos = 0;
                        cand.deadline = nx_mono_ms() + 1500;
                    }
                }
            }
            if (!ready_fd) break;
        }
        u32 flen = 0;
        if (!io_read_exact(&flen, 4)) break;
        if (flen == 0 || flen > CONTROL_SIZE) break;
        if (!io_read_exact(io_buf[0], flen)) break;
        if (apply_corrupt_reply(fd, io_buf[0], flen)) continue;
        if (flen == 16 && !memcmp(io_buf[0], "NXSTAT01", 8)) {
            g_status_calls++;
            if (g_drop_status_once && g_status_calls == g_drop_status_once) {
                g_drop_status_once = 0;
                break;
            }
            fill_status(io_buf[0]);
            u32 rlen = 24;
            if (!io_write_all(&rlen, 4) || !io_write_all(io_buf[0], 24)) break;
            continue;
        }
        if (flen >= 32 && !memcmp(io_buf[0], "NXFILE03", 8)) {
            u8 op = io_buf[0][28];
            if ((g_cap < 11 && op >= 27) || (g_cap < 12 && op >= 30)) {
                u32 inv = 0xff000001u, zero = 0, rlen = 24;
                memcpy(io_buf[0] + 16, &inv, 4);
                memcpy(io_buf[0] + 20, &zero, 4);
                if (!io_write_all(&rlen, 4) || !io_write_all(io_buf[0], 24)) break;
                continue;
            }
            if (g_drop_before_op == (int)op) {
                g_drop_before_op = -1;
                break;
            }
            if (g_drop_after_op == (int)op) {
                g_drop_after_op = -1;
                g_drop_reply_now = 1;
            }
            if (op == 29) { g_renames = 0; g_in_replace_set = 1; }
            file_handle(flen);
            g_in_replace_set = 0;
            if (g_drop_reply_now) { g_drop_reply_now = 0; break; }
            continue;
        }
        break;
    }
    nx_cand_close(&cand);
    file_reset();
    g_sock = -1;
    close(fd);
}

int main(int argc, char **argv) {
    signal(SIGPIPE, SIG_IGN);
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--sd-root") && i + 1 < argc) snprintf(g_root, sizeof g_root, "%s", argv[++i]);
        else if (!strcmp(argv[i], "--token") && i + 1 < argc) snprintf(g_token, sizeof g_token, "%s", argv[++i]);
        else if (!strcmp(argv[i], "--cap") && i + 1 < argc) g_cap = (u8)atoi(argv[++i]);
        else if (!strcmp(argv[i], "--title-id") && i + 1 < argc) g_title_id = strtoull(argv[++i], NULL, 16);
        else if (!strcmp(argv[i], "--foreground") && i + 1 < argc) g_fg_override = (u8)atoi(argv[++i]);
        else if (!strcmp(argv[i], "--hbl")) g_hbl = 1;
        else if (!strcmp(argv[i], "--unreadable-sensors")) g_unreadable_sensors = 1;
        else if (!strcmp(argv[i], "--lan-v1-only")) g_lan_v1_only = 1;
        else if (!strcmp(argv[i], "--lan-down")) g_lan_down = 1;
        else if (!strcmp(argv[i], "--lan-ethernet")) g_lan_ethernet = 1;
        else if (!strcmp(argv[i], "--home-ready-after") && i + 1 < argc) g_home_ready_after = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--drop-status-at") && i + 1 < argc) g_drop_status_once = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--hide-non-ascii")) g_hide_non_ascii = 1;
        else if (!strcmp(argv[i], "--reject-horizon-non-ascii")) g_reject_horizon_non_ascii = 1;
        else if (!strcmp(argv[i], "--fail-rename-mask") && i + 1 < argc) g_fail_rename_mask = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--drop-before-op") && i + 1 < argc) g_drop_before_op = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--drop-after-op") && i + 1 < argc) g_drop_after_op = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--drop-upload-bytes") && i + 1 < argc) g_drop_upload_bytes = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--corrupt") && i + 1 < argc) snprintf(g_corrupt_mode, sizeof g_corrupt_mode, "%s", argv[++i]);
        else if (!strcmp(argv[i], "--corrupt-always")) g_corrupt_once = 0;
    }
    if (!g_root[0]) { fprintf(stderr, "missing --sd-root\n"); return 2; }

    int srv = socket(AF_INET, SOCK_STREAM, 0);
    int yes = 1;
    setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof yes);
    struct sockaddr_in addr = {0};
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;
    if (bind(srv, (struct sockaddr *)&addr, sizeof addr) < 0 || listen(srv, 4) < 0) return 3;
    socklen_t alen = sizeof addr;
    getsockname(srv, (struct sockaddr *)&addr, &alen);
    printf("PORT=%u\n", ntohs(addr.sin_port));
    fflush(stdout);

    for (;;) {
        int cli = accept(srv, NULL, NULL);
        if (cli < 0) { if (errno == EINTR) continue; break; }
        int one = 1;
        setsockopt(cli, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
        handle_client(cli, srv);
    }
    close(srv);
    return 0;
}
