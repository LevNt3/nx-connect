#include "dev.h"
#include "files.h"
#include "install.h"
#include "lan.h"
#include "screen.h"
#include <stdio.h>
#include <string.h>
#include <strings.h>

enum { PUT = 1, GET, FINISH = 5, ABORT = 6, LIST, NEXT, MKDIR, MOVE, REMOVE, REPLACE = 26, HASH = 27, SYS_INFO = 28, REPLACE_SET = 29 };
enum { INVALID = 0xff000001, EXISTS, MISMATCH, NO_SPACE, PROTECTED };
#ifndef HASH_SLICE
#define HASH_SLICE (16 * 1024 * 1024)
#endif

u8 io_buf[2][STREAM_CHUNK] __attribute__((aligned(4096)));

static struct {
    FsFileSystem sd;
    FsFile file;
    FsDir dir;
    bool listing, hashing;
    bool mounted, opened, upload, staged, replace;
    char path[FS_MAX_PATH], temp[FS_MAX_PATH];
    u64 id, size, offset;
    Result io_rc;
    Sha256Context sha;
} tx;

void file_reset(void) {
    if (tx.listing) fsDirClose(&tx.dir);
    if (tx.opened) fsFileClose(&tx.file);
    if (tx.staged) fsFsDeleteFile(&tx.sd, tx.temp);
    if (tx.mounted) fsFsClose(&tx.sd);
    memset(&tx, 0, sizeof tx);
}

bool file_active(void) {
    return tx.opened || tx.listing || tx.hashing;
}

static void reset(void) {
    file_reset();
}

static bool utf8_next(const u8 *p, u32 len, u32 *pos, u32 *cp_out) {
    if (*pos >= len) return false;
    u8 b0 = p[*pos];
    if (b0 < 0x80) {
        *cp_out = b0;
        *pos += 1;
        return true;
    }
    if ((b0 & 0xe0) == 0xc0) {
        if (*pos + 2 > len) return false;
        u8 b1 = p[*pos + 1];
        if ((b1 & 0xc0) != 0x80) return false;
        u32 cp = ((u32)(b0 & 0x1f) << 6) | (b1 & 0x3f);
        if (cp < 0x80) return false;
        *cp_out = cp;
        *pos += 2;
        return true;
    }
    if ((b0 & 0xf0) == 0xe0) {
        if (*pos + 3 > len) return false;
        u8 b1 = p[*pos + 1], b2 = p[*pos + 2];
        if ((b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80) return false;
        u32 cp = ((u32)(b0 & 0x0f) << 12) | ((u32)(b1 & 0x3f) << 6) | (b2 & 0x3f);
        if (cp < 0x800 || (cp >= 0xd800 && cp <= 0xdfff)) return false;
        *cp_out = cp;
        *pos += 3;
        return true;
    }
    if ((b0 & 0xf8) == 0xf0) {
        if (*pos + 4 > len) return false;
        u8 b1 = p[*pos + 1], b2 = p[*pos + 2], b3 = p[*pos + 3];
        if ((b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 || (b3 & 0xc0) != 0x80) return false;
        u32 cp = ((u32)(b0 & 0x07) << 18) | ((u32)(b1 & 0x3f) << 12) | ((u32)(b2 & 0x3f) << 6) | (b3 & 0x3f);
        if (cp < 0x10000 || cp > 0x10ffff) return false;
        *cp_out = cp;
        *pos += 4;
        return true;
    }
    return false;
}

static bool valid_path(const u8 *p, u32 len) {
    if (len < 2 || len >= FS_MAX_PATH || p[0] != '/') return false;
    u32 pos = 1, seg_utf16 = 0, prev = '/';
    while (pos < len) {
        u32 cp = 0;
        if (!utf8_next(p, len, &pos, &cp)) return false;
        if (cp < 0x20 || cp == 0x7f || (cp >= 0x80 && cp <= 0x9f)) return false;
        if (cp == '/') {
            if (seg_utf16 == 0 || prev == '.' || prev == ' ') return false;
            seg_utf16 = 0;
        } else {
            if (cp < 0x80 && strchr("\\:*?\"<>|", (int)cp)) return false;
            seg_utf16 += cp > 0xffff ? 2 : 1;
            if (seg_utf16 > 255) return false;
        }
        prev = cp;
    }
    return seg_utf16 > 0 && prev != '.' && prev != ' ';
}

static Result mount_sd(void) {
    static bool ready;
    if (!ready) {
        Result rc = fsInitialize();
        if (R_FAILED(rc)) return rc;
        ready = true;
    }
    Result rc = fsOpenSdCardFileSystem(&tx.sd);
    if (R_FAILED(rc)) return rc;
    tx.mounted = true;
    return 0;
}

static bool under(const char *path, const char *const *roots, size_t count) {
    for (size_t i = 0; i < count; ++i) {
        size_t n = strlen(roots[i]);
        if (!strncasecmp(path, roots[i], n) && (!path[n] || path[n] == '/')) return true;
    }
    return false;
}

static bool has_short_name_in(const char *s, size_t n) {
    for (size_t i = 0; i + 1 < n; ++i) {
        if (s[i] == '~' && s[i + 1] >= '0' && s[i + 1] <= '9') return true;
    }
    return false;
}

static bool protected_path(const char *path) {
    static const char *const roots[] = {
        "/atmosphere", "/bootloader", "/emuMMC", "/Nintendo",
        "/switchroot", "/EFI", "/payload.bin", "/hbmenu.nro"
    };
    // FAT also accepts short names, so /ATMOSP~1 or /a~b~1 is ambiguous at the root.
    size_t top_len = strcspn(path + 1, "/");
    return under(path, roots, sizeof roots / sizeof *roots) ||
           has_short_name_in(path + 1, top_len);
}

// LAN sessions must not read or modify /config/nx-connect (holds shared Bearer token).
// USB lan-setup keeps full access while !lan_is_active().
static bool lan_restricted_path(const char *path) {
    if (!lan_is_active()) return false;
    static const char *const secret_roots[] = {"/config/nx-connect"};
    static const char *const cfg_root[] = {"/config"};
    if (under(path, secret_roots, 1)) return true;
    // Block root-level FAT short names (e.g. /CONFIG~1/...) and aliases under /config/ (e.g. /config/NX-CON~1).
    size_t top_len = strcspn(path + 1, "/");
    if (has_short_name_in(path + 1, top_len)) return true;
    if (under(path, cfg_root, 1) && path[7] == '/') {
        size_t seg_len = strcspn(path + 8, "/");
        if (has_short_name_in(path + 8, seg_len)) return true;
    }
    return false;
}

// Port boot files may be replaced. Anything Atmosphere or Hekate needs to start may not.
static bool replaceable(const char *path) {
    static const char *const roots[] = {"/switchroot", "/bootloader/ini", "/EFI"};
    return under(path, roots, sizeof roots / sizeof *roots) || !protected_path(path);
}

// Five maximum-length names plus type, size and terminator fit in a control reply.
static Result list_page(u8 *body, u32 *out) {
    FsDirectoryEntry entries[5];
    s64 count = 0;
    Result rc = fsDirRead(&tx.dir, &count, 5, entries);
    if (R_FAILED(rc)) return rc;
    for (s64 i = 0; i < count; i++) {
        FsDirectoryEntry *e = &entries[i];
        size_t len = strnlen(e->name, FS_MAX_PATH);
        if (!len || len == FS_MAX_PATH) return INVALID;
        body[(*out)++] = e->type;
        memcpy(body + *out, &e->file_size, 8);
        *out += 8;
        memcpy(body + *out, e->name, len + 1);
        *out += len + 1;
    }
    if (!count) reset();
    return 0;
}

static Result manage(u8 op, u64 id, u64 split, u8 *p, u32 len, u32 *out) {
    if (op == NEXT) {
        if (!tx.listing || id != tx.id || len) return INVALID;
        return list_page(p + 24, out);
    }
    const u8 *path = p + 32;
    if (op == MOVE) {
        if (split >= len || !valid_path(path + split, len - split)) return INVALID;
    } else if (split) return INVALID;
    u32 first = op == MOVE ? split : len;
    if (!(op == LIST && first == 1 && path[0] == '/') && !valid_path(path, first))
        return INVALID;

    reset();
    memcpy(tx.path, path, first);
    if (op == MOVE) memcpy(tx.temp, path + first, len - first);
    if (lan_restricted_path(tx.path) || (op == MOVE && lan_restricted_path(tx.temp)))
        return PROTECTED;
    // Prevent renaming or removing /config over LAN, which would move /config/nx-connect outside the ACL.
    if (lan_is_active() && (op == MOVE || op == REMOVE) && !strcasecmp(tx.path, "/config"))
        return PROTECTED;
    // A new folder destroys nothing, and a port's first install needs its own.
    if (op == MKDIR ? !replaceable(tx.path)
                    : op != LIST && (protected_path(tx.path) || protected_path(tx.temp))) return PROTECTED;
    Result rc = mount_sd();
    if (R_FAILED(rc)) return rc;
    if (op == LIST) {
        rc = fsFsOpenDirectory(&tx.sd, tx.path, FsDirOpenMode_ReadDirs | FsDirOpenMode_ReadFiles, &tx.dir);
        if (R_FAILED(rc)) return rc;
        tx.listing = true;
        tx.id = id;
        return list_page(p + 24, out);
    }
    if (op == MKDIR) return fsFsCreateDirectory(&tx.sd, tx.path);
    FsDirEntryType type;
    rc = fsFsGetEntryType(&tx.sd, tx.path, &type);
    if (R_FAILED(rc)) return rc;
    bool dir = type == FsDirEntryType_Dir;
    if (op == REMOVE)
        return dir ? fsFsDeleteDirectory(&tx.sd, tx.path) : fsFsDeleteFile(&tx.sd, tx.path);
    if (R_SUCCEEDED(fsFsGetEntryType(&tx.sd, tx.temp, &type))) return EXISTS;
    return dir ? fsFsRenameDirectory(&tx.sd, tx.path, tx.temp)
               : fsFsRenameFile(&tx.sd, tx.path, tx.temp);
}

static Result begin(u8 op, u64 id, u64 size, const u8 *path, u32 len) {
    if (!valid_path(path, len) || size > UINT32_MAX) return INVALID;
    reset();
    tx.id = id;
    tx.upload = op != GET;
    tx.replace = op == REPLACE;
    memcpy(tx.path, path, len);
    if (lan_restricted_path(tx.path)) return PROTECTED;
    if (tx.replace && !replaceable(tx.path)) return PROTECTED;
    sha256ContextCreate(&tx.sha);
    Result rc = mount_sd();
    if (R_FAILED(rc)) return rc;
    if (tx.upload) {
        FsDirEntryType type;
        rc = fsFsGetEntryType(&tx.sd, tx.path, &type);
        if (tx.replace) {
            if (R_FAILED(rc)) return rc;
            if (type != FsDirEntryType_File) return INVALID;
        } else if (R_SUCCEEDED(rc)) return EXISTS;
        s64 free_space = 0;
        if (R_SUCCEEDED(fsFsGetFreeSpace(&tx.sd, "/", &free_space)) && (u64)free_space < size)
            return NO_SPACE;
        snprintf(tx.temp, sizeof tx.temp, "/nx-connect-%016llx.part", (unsigned long long)id);
        // Reserving the full size up front nearly halves upload time compared with appending.
        rc = fsFsCreateFile(&tx.sd, tx.temp, size, 0);
        if (R_FAILED(rc)) return rc;
        tx.staged = true;
        tx.size = size;
    }
    rc = fsFsOpenFile(&tx.sd, tx.upload ? tx.temp : tx.path,
                      tx.upload ? FsOpenMode_Write : FsOpenMode_Read,
                      &tx.file);
    if (R_FAILED(rc)) return rc;
    tx.opened = true;
    if (!tx.upload) {
        s64 bytes;
        rc = fsFileGetSize(&tx.file, &bytes);
        if (R_FAILED(rc)) return rc;
        tx.size = bytes;
    }
    return 0;
}

static void stream_upload(void) {
    if (lan_is_active()) {
        u64 written = 0;
        Result write_rc = 0;
        while (written < tx.size) {
            u64 rem = tx.size - written;
            u32 want = rem > STREAM_CHUNK ? STREAM_CHUNK : (u32)rem;
            if (!io_read_exact(io_buf[0], want)) {
                reset();
                return;
            }
            if (R_SUCCEEDED(write_rc)) {
                write_rc = fsFileWrite(&tx.file, written, io_buf[0], want, 0);
                if (R_SUCCEEDED(write_rc)) sha256ContextUpdate(&tx.sha, io_buf[0], want);
            }
            written += want;
            tx.offset = written;
        }
        tx.io_rc = write_rc;
        return;
    }
    Event *evt = usbCommsGetReadCompletionEvent(0);
    if (!evt) {
        reset();
        return;
    }
    u64 posted = 0, written = 0;
    u32 urb = 0;
    u32 cur_want = tx.size > STREAM_CHUNK ? STREAM_CHUNK : (u32)tx.size;
    if (R_FAILED(usbCommsReadAsync(io_buf[0], cur_want, &urb, 0))) {
        reset();
        return;
    }
    posted = cur_want;
    int cur = 0;
    Result write_rc = 0;

    while (written < tx.size) {
        Result rc = eventWait(evt, UINT64_MAX);
        u32 got = 0;
        if (R_SUCCEEDED(rc)) rc = usbCommsGetReadResult(urb, &got, 0);
        if (R_FAILED(rc) || got != cur_want) {
            reset();
            return;
        }

        u32 next_want = 0;
        if (posted < tx.size) {
            u64 rem = tx.size - posted;
            next_want = rem > STREAM_CHUNK ? STREAM_CHUNK : (u32)rem;
            if (R_FAILED(usbCommsReadAsync(io_buf[1 - cur], next_want, &urb, 0))) {
                reset();
                return;
            }
            posted += next_want;
        }

        // Overlap SD write and SHA-256 with the next USB DMA receive into io_buf[1 - cur].
        if (R_SUCCEEDED(write_rc)) {
            write_rc = fsFileWrite(&tx.file, written, io_buf[cur], got, 0);
            if (R_SUCCEEDED(write_rc)) sha256ContextUpdate(&tx.sha, io_buf[cur], got);
        }
        written += got;
        tx.offset = written;
        cur ^= 1;
        cur_want = next_want;
    }
    tx.io_rc = write_rc;
}

static void stream_download(void) {
    if (lan_is_active()) {
        u64 read_off = 0;
        while (read_off < tx.size) {
            u64 rem = tx.size - read_off;
            u32 want = rem > STREAM_CHUNK ? STREAM_CHUNK : (u32)rem;
            u64 got = 0;
            Result io_rc = fsFileRead(&tx.file, read_off, io_buf[0], want, 0, &got);
            if (R_FAILED(io_rc) || got != want) {
                reset();
                return;
            }
            sha256ContextUpdate(&tx.sha, io_buf[0], want);
            if (!io_write_all(io_buf[0], want)) {
                reset();
                return;
            }
            read_off += want;
            tx.offset = read_off;
        }
        return;
    }
    Event *evt = usbCommsGetWriteCompletionEvent(0);
    if (!evt) {
        reset();
        return;
    }
    u64 read_off = 0;
    int cur = 0;
    u32 urb = 0, prev_want = 0;
    bool in_flight = false;

    while (read_off < tx.size) {
        u64 rem = tx.size - read_off;
        u32 want = rem > STREAM_CHUNK ? STREAM_CHUNK : (u32)rem;
        u64 got = 0;
        // Overlap SD read and SHA-256 into io_buf[cur] with USB DMA sending io_buf[1 - cur].
        Result io_rc = fsFileRead(&tx.file, read_off, io_buf[cur], want, 0, &got);
        if (R_SUCCEEDED(io_rc) && got != want) io_rc = MISMATCH;
        if (R_SUCCEEDED(io_rc)) sha256ContextUpdate(&tx.sha, io_buf[cur], want);

        if (in_flight) {
            Result rc = eventWait(evt, UINT64_MAX);
            u32 sent = 0;
            if (R_SUCCEEDED(rc)) rc = usbCommsGetWriteResult(urb, &sent, 0);
            if (R_FAILED(rc) || sent != prev_want) {
                reset();
                return;
            }
            in_flight = false;
        }
        if (R_FAILED(io_rc)) {
            reset();
            return;
        }
        if (R_FAILED(usbCommsWriteAsync(io_buf[cur], want, &urb, 0))) {
            reset();
            return;
        }
        in_flight = true;
        prev_want = want;
        read_off += want;
        tx.offset = read_off;
        cur ^= 1;
    }

    if (in_flight) {
        Result rc = eventWait(evt, UINT64_MAX);
        u32 sent = 0;
        if (R_SUCCEEDED(rc)) rc = usbCommsGetWriteResult(urb, &sent, 0);
        if (R_FAILED(rc) || sent != prev_want) reset();
    }
}

static Result next_cstr(const u8 *data, u32 len, u32 *pos, const char **out) {
    if (*pos >= len) return INVALID;
    const u8 *nul = memchr(data + *pos, 0, len - *pos);
    if (!nul) return INVALID;
    u32 slen = (u32)(nul - (data + *pos));
    if (!valid_path(data + *pos, slen)) return INVALID;
    *out = (const char *)(data + *pos);
    *pos += slen + 1;
    return 0;
}

static void fs_path(char dst[FS_MAX_PATH], const char *src) {
    memset(dst, 0, FS_MAX_PATH);
    size_t n = strlen(src);
    if (n >= FS_MAX_PATH) n = FS_MAX_PATH - 1;
    memcpy(dst, src, n);
}

static bool has_short_name(const char *path) {
    return has_short_name_in(path, strlen(path));
}

// Conservative BMP case folder for FAT/exFAT conflict checks (ASCII, Latin-1/Ext-A, Greek, Cyrillic).
static u32 utf8_fold_bmp(u32 cp) {
    if (cp >= 'A' && cp <= 'Z') return cp + 0x20;
    if ((cp >= 0x00c0 && cp <= 0x00d6) || (cp >= 0x00d8 && cp <= 0x00de)) return cp + 0x20;
    if (cp >= 0x0100 && cp <= 0x012e && !(cp & 1)) return cp + 1;
    if (cp == 0x0130 || cp == 0x0131) return 'i';
    if (cp >= 0x0132 && cp <= 0x0136 && !(cp & 1)) return cp + 1;
    if (cp >= 0x0139 && cp <= 0x0147 && (cp & 1)) return cp + 1;
    if (cp >= 0x014a && cp <= 0x0176 && !(cp & 1)) return cp + 1;
    if (cp == 0x0178) return 0x00ff;
    if (cp >= 0x0179 && cp <= 0x017d && (cp & 1)) return cp + 1;
    if (cp == 0x0386) return 0x03ac;
    if (cp >= 0x0388 && cp <= 0x038a) return cp + 0x25;
    if (cp == 0x038c) return 0x03cc;
    if (cp == 0x038e || cp == 0x038f) return cp + 0x3f;
    if ((cp >= 0x0391 && cp <= 0x03a1) || (cp >= 0x03a3 && cp <= 0x03ab)) return cp + 0x20;
    if (cp == 0x03c2) return 0x03c3;
    if (cp >= 0x0400 && cp <= 0x040f) return cp + 0x50;
    if (cp >= 0x0410 && cp <= 0x042f) return cp + 0x20;
    if ((cp >= 0x0460 && cp <= 0x0480 && !(cp & 1)) ||
        (cp >= 0x048a && cp <= 0x04be && !(cp & 1)) ||
        (cp >= 0x04d0 && cp <= 0x04fe && !(cp & 1))) return cp + 1;
    if (cp == 0x2126) return 0x03c9;
    if (cp == 0x212a) return 'k';
    if (cp == 0x212b) return 0x00e5;
    return cp;
}

static bool paths_overlap(const char *a, const char *b) {
    u32 pa = 0, pb = 0, la = (u32)strlen(a), lb = (u32)strlen(b);
    while (pa < la && pb < lb) {
        u32 ca = 0, cb = 0;
        if (!utf8_next((const u8 *)a, la, &pa, &ca) || !utf8_next((const u8 *)b, lb, &pb, &cb))
            return true;
        if (utf8_fold_bmp(ca) != utf8_fold_bmp(cb)) return false;
    }
    if (pa == la && pb == lb) return true;
    return (pa == la && b[pb] == '/') || (pb == lb && a[pa] == '/');
}

static Result replace_set(const u8 *data, u32 len) {
    if (len < 2) return INVALID;
    u8 count = data[0], keep_mask = data[1];
    if (count < 1 || count > 8 || (keep_mask & ~((1u << count) - 1))) return INVALID;
    const char *paths[24];
    u32 pos = 2;
    for (u8 i = 0; i < count * 3; ++i) {
        Result rc = next_cstr(data, len, &pos, &paths[i]);
        if (R_FAILED(rc)) return rc;
        if (!replaceable(paths[i]) || lan_restricted_path(paths[i])) return PROTECTED;
        if (has_short_name(paths[i])) return INVALID;
        for (u8 j = 0; j < i; ++j) {
            if (paths_overlap(paths[i], paths[j])) return INVALID;
        }
    }
    if (pos != len) return INVALID;

    reset();
    Result rc = mount_sd();
    if (R_FAILED(rc)) return rc;

    char a[FS_MAX_PATH], b[FS_MAX_PATH];
    for (u8 i = 0; i < count; ++i) {
        FsDirEntryType type;
        fs_path(a, paths[i * 3]);
        rc = fsFsGetEntryType(&tx.sd, a, &type);
        if (R_FAILED(rc)) return rc;
        if (type != FsDirEntryType_File) return INVALID;
        fs_path(a, paths[i * 3 + 1]);
        rc = fsFsGetEntryType(&tx.sd, a, &type);
        if (R_FAILED(rc)) return rc;
        if (type != FsDirEntryType_File) return INVALID;
        fs_path(a, paths[i * 3 + 2]);
        if (R_SUCCEEDED(fsFsGetEntryType(&tx.sd, a, &type))) return EXISTS;
    }

    // Phase 1: move every live file to its backup path.
    for (u8 i = 0; i < count; ++i) {
        fs_path(a, paths[i * 3]);
        fs_path(b, paths[i * 3 + 2]);
        rc = fsFsRenameFile(&tx.sd, a, b);
        if (R_FAILED(rc)) {
            for (u8 j = i; j > 0; --j) {
                fs_path(a, paths[(j - 1) * 3 + 2]);
                fs_path(b, paths[(j - 1) * 3]);
                if (R_FAILED(fsFsRenameFile(&tx.sd, a, b)))
                    return RESTORE_FAILED;
            }
            return rc;
        }
    }

    // Phase 2: move every staged file into place; roll back the entire set on any error.
    for (u8 i = 0; i < count; ++i) {
        fs_path(a, paths[i * 3 + 1]);
        fs_path(b, paths[i * 3]);
        rc = fsFsRenameFile(&tx.sd, a, b);
        if (R_FAILED(rc)) {
            for (u8 j = i; j > 0; --j) {
                fs_path(a, paths[(j - 1) * 3]);
                fs_path(b, paths[(j - 1) * 3 + 1]);
                if (R_FAILED(fsFsRenameFile(&tx.sd, a, b)))
                    return RESTORE_FAILED;
            }
            for (u8 k = count; k > 0; --k) {
                fs_path(a, paths[(k - 1) * 3 + 2]);
                fs_path(b, paths[(k - 1) * 3]);
                if (R_FAILED(fsFsRenameFile(&tx.sd, a, b)))
                    return RESTORE_FAILED;
            }
            return rc;
        }
    }

    // Phase 3: remove temporary backups that the caller did not ask to keep.
    for (u8 i = 0; i < count; ++i) {
        if (!(keep_mask & (1u << i))) {
            fs_path(a, paths[i * 3 + 2]);
            fsFsDeleteFile(&tx.sd, a);
        }
    }
    return 0;
}

static Result process(u8 *p, u32 *out) {
    u64 id, size;
    u32 len;
    memcpy(&id, p + 8, 8);
    memcpy(&size, p + 16, 8);
    memcpy(&len, p + 24, 4);
    u8 op = p[28];
    if (op == LAN_INFO) {
        if (len == 0) {
            Result rc = lan_get_info(p + 24);
            if (R_SUCCEEDED(rc)) *out = 8;
            return rc;
        }
        if (len == 9 && p[32] == 1) {
            // Copy nonce out first: p + 33 overlaps with the 20-byte reply buffer at p + 24.
            u8 nonce[8];
            memcpy(nonce, p + 33, 8);
            Result rc = lan_get_info_ext(nonce, p + 24);
            if (R_SUCCEEDED(rc)) *out = 20;
            return rc;
        }
        return INVALID;
    }
    if (op == SYS_INFO) {
        if (len || size) return INVALID;
        if (tx.opened || tx.listing || install_active()) return BUSY;
        u64 free_bytes = UINT64_MAX, total_bytes = UINT64_MAX, title_id = UINT64_MAX;
        u8 flags = 0;
        if (R_SUCCEEDED(mount_sd())) {
            s64 v = 0;
            if (R_SUCCEEDED(fsFsGetFreeSpace(&tx.sd, "/", &v)) && v >= 0) free_bytes = (u64)v;
            if (R_SUCCEEDED(fsFsGetTotalSpace(&tx.sd, "/", &v)) && v >= 0) total_bytes = (u64)v;
            reset();
        }
        dev_runtime_info(&title_id, &flags);
        memcpy(p + 24, &free_bytes, 8);
        memcpy(p + 32, &total_bytes, 8);
        memcpy(p + 40, &title_id, 8);
        p[48] = flags;
        *out = 25;
        return 0;
    }
    if (op == EXT_STATUS) {
        if (len || size) return INVALID;
        if (tx.opened || tx.listing || install_active()) return BUSY;
        u64 free_bytes = UINT64_MAX, total_bytes = UINT64_MAX;
        if (R_SUCCEEDED(mount_sd())) {
            s64 v = 0;
            if (R_SUCCEEDED(fsFsGetFreeSpace(&tx.sd, "/", &v)) && v >= 0) free_bytes = (u64)v;
            if (R_SUCCEEDED(fsFsGetTotalSpace(&tx.sd, "/", &v)) && v >= 0) total_bytes = (u64)v;
            reset();
        }
        DevExtStatus ext;
        dev_ext_status(&ext);
        memcpy(p + 24, &free_bytes, 8);
        memcpy(p + 32, &total_bytes, 8);
        memcpy(p + 40, &ext.title_id, 8);
        p[48] = ext.flags;
        p[49] = ext.foreground;
        p[50] = ext.charger_type;
        p[51] = 0;
        memcpy(p + 52, &ext.cpu_hz, 4);
        memcpy(p + 56, &ext.gpu_hz, 4);
        memcpy(p + 60, &ext.mem_hz, 4);
        memcpy(p + 64, &ext.soc_temp_mc, 4);
        memcpy(p + 68, &ext.pcb_temp_mc, 4);
        *out = 48;
        return 0;
    }
    if (op >= INST_NCA && op <= INST_LIST) {
        if (tx.opened || tx.listing) return BUSY;
        return install_request(p, len, out);
    }
    if ((op >= BUILD_ID && op <= INPUT) || op == BOOT_INPUT || op == APP_CLOSE) {
        if (tx.opened || tx.listing || install_active()) return BUSY;
        if (op == INSTALL || op == REBOOT) {
            Result rc = mount_sd();
            if (R_FAILED(rc)) return rc;
        }
        return dev_request(&tx.sd, p, len, out);
    }
    if (install_active()) return BUSY;
    if (op == HASH) {
        if (size) return INVALID;
        if (len > 0) {
            if (!valid_path(p + 32, len)) return INVALID;
            reset();
            memcpy(tx.path, p + 32, len);
            if (lan_restricted_path(tx.path)) return PROTECTED;
            Result rc = mount_sd();
            if (R_FAILED(rc)) return rc;
            FsDirEntryType type;
            rc = fsFsGetEntryType(&tx.sd, tx.path, &type);
            if (R_FAILED(rc)) return rc;
            if (type != FsDirEntryType_File) return INVALID;
            rc = fsFsOpenFile(&tx.sd, tx.path, FsOpenMode_Read, &tx.file);
            if (R_FAILED(rc)) return rc;
            tx.opened = true;
            s64 bytes = 0;
            rc = fsFileGetSize(&tx.file, &bytes);
            if (R_FAILED(rc)) return rc;
            if (bytes < 0) return INVALID;
            tx.size = (u64)bytes;
            tx.offset = 0;
            tx.id = id;
            tx.hashing = true;
            sha256ContextCreate(&tx.sha);
        } else if (!tx.hashing || !tx.opened || id != tx.id) {
            return INVALID;
        }
        u64 left = tx.size - tx.offset;
        u64 slice = left > HASH_SLICE ? HASH_SLICE : left;
        while (slice > 0) {
            u32 want = slice > STREAM_CHUNK ? STREAM_CHUNK : (u32)slice;
            u64 got = 0;
            Result rc = fsFileRead(&tx.file, (s64)tx.offset, io_buf[1], want, 0, &got);
            if (R_FAILED(rc)) return rc;
            if (got != want) return MISMATCH;
            sha256ContextUpdate(&tx.sha, io_buf[1], want);
            tx.offset += want;
            slice -= want;
        }
        bool done = tx.offset == tx.size;
        p[24] = done ? 1 : 0;
        memcpy(p + 25, &tx.offset, 8);
        memcpy(p + 33, &tx.size, 8);
        *out = 17;
        if (done) {
            sha256ContextGetHash(&tx.sha, p + 41);
            *out = 49;
            reset();
        }
        return 0;
    }
    if (op == REPLACE_SET) {
        if (size) return INVALID;
        Result rc = replace_set(p + 32, len);
        reset();
        return rc;
    }
    if (op >= LIST && op <= REMOVE) return manage(op, id, size, p, len, out);
    if (op == PUT || op == GET || op == REPLACE) {
        Result rc = begin(op, id, size, p + 32, len);
        if (R_FAILED(rc)) return rc;
        memcpy(p + 24, &tx.size, 8);
        *out = 8;
        return 0;
    }
    if (!tx.opened || id != tx.id) return INVALID;
    if (op == ABORT) return 0;
    if (op != FINISH || tx.hashing) return INVALID;
    if (R_FAILED(tx.io_rc)) return tx.io_rc;
    if (tx.offset != tx.size || len != 32) return INVALID;
    u8 hash[32];
    sha256ContextGetHash(&tx.sha, hash);
    if (memcmp(hash, p + 32, 32)) return MISMATCH;
    if (!tx.upload) return 0;
    Result rc = fsFileFlush(&tx.file);
    if (R_FAILED(rc)) return rc;
    fsFileClose(&tx.file);
    tx.opened = false;
    char old[FS_MAX_PATH] = {0};
    if (tx.replace) {
        // Power loss between the renames leaves the old file here, at the SD root.
        snprintf(old, sizeof old, "/nx-connect-%016llx.old", (unsigned long long)id);
        rc = fsFsRenameFile(&tx.sd, tx.path, old);
        if (R_FAILED(rc)) return rc;
    }
    rc = fsFsRenameFile(&tx.sd, tx.temp, tx.path);
    if (R_SUCCEEDED(rc)) {
        tx.staged = false;
        if (tx.replace) fsFsDeleteFile(&tx.sd, old);
    } else if (tx.replace && R_FAILED(fsFsRenameFile(&tx.sd, old, tx.path))) return RESTORE_FAILED;
    return rc;
}

void file_handle(size_t n) {
    u8 *p = io_buf[0];
    u32 len, out = 0;
    memcpy(&len, p + 24, 4);
    u8 op = p[28];
    u32 max_len = op == MOVE ? 2 * FS_MAX_PATH
                  : (op == INST_TICKET || op == REPLACE_SET ? CONTROL_SIZE - 64 : FS_MAX_PATH);
    // One trailing byte forces a short USB packet on exact 64-byte boundaries.
    Result rc = len <= max_len && n == 32 + len + ((32 + len) % 64 == 0)
                ? process(p, &out) : INVALID;
    if ((R_FAILED(rc) && rc != BUSY) || op == FINISH || op == ABORT || (op >= MKDIR && op < INST_NCA)) reset();
    memcpy(p + 16, &rc, 4);
    memcpy(p + 20, &out, 4);
    size_t reply_len = 24 + out;
    if (reply_len % 64 == 0) p[reply_len++] = 0;
    if (lan_is_active()) {
        u32 flen = (u32)reply_len;
        if (!io_write_all(&flen, 4) || !io_write_all(p, reply_len)) {
            reset();
            install_reset();
            return;
        }
    } else if (usbCommsWrite(p, reply_len) != reply_len) {
        reset();
        install_reset();
        return;
    }
    if (R_SUCCEEDED(rc) && op == SCREEN) send_screen();
    if (R_SUCCEEDED(rc) && op == INST_NCA && install_active()) install_stream_nca();
    if (R_SUCCEEDED(rc) && tx.opened && tx.size > 0) {
        if (op == PUT || op == REPLACE) stream_upload();
        else if (op == GET) stream_download();
    }
}
