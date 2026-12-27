#include "install.h"
#include "files.h"
#include "lan.h"
#include <stdio.h>
#include <string.h>

#define TRY(call) do { Result result = (call); if (R_FAILED(result)) return result; } while (0)

typedef struct {
    u64 title_id;
    u32 title_version;
    u8 meta_type;
    u8 content_meta_platform;
    NcmContentMetaHeader meta_header;
    u8 install_type;
    u8 reserved_17;
    u32 required_sys_version;
    u8 reserved_1c[4];
} PackagedContentMeta;
_Static_assert(sizeof(PackagedContentMeta) == 0x20, "cnmt header must be 32 bytes");

typedef struct {
    NcmContentMetaKey key;
    u8 storage_id;
    u8 pad[7];
} ContentStorageRecord;
_Static_assert(sizeof(ContentStorageRecord) == 0x18, "ns storage record must be 24 bytes");

static struct {
    bool active;
    bool ncm_ready;
    bool has_cs;
    bool has_ph;
    NcmStorageId storage_id;
    NcmContentStorage cs;
    NcmContentId content_id;
    NcmPlaceHolderId ph_id;
    u64 size;
    u64 offset;
    Result io_rc;
    Sha256Context sha;
} inst;

static Result ensure_ncm(void) {
    if (!inst.ncm_ready) {
        TRY(ncmInitialize());
        inst.ncm_ready = true;
    }
    return 0;
}

static bool valid_storage(u8 id) {
    return id == NcmStorageId_BuiltInUser || id == NcmStorageId_SdCard;
}

bool install_active(void) {
    return inst.active;
}

void install_reset(void) {
    if (inst.has_cs && inst.has_ph)
        ncmContentStorageDeletePlaceHolder(&inst.cs, &inst.ph_id);
    if (inst.has_cs)
        ncmContentStorageClose(&inst.cs);
    bool keep_ncm = inst.ncm_ready;
    memset(&inst, 0, sizeof inst);
    inst.ncm_ready = keep_ncm;
}

static Result nca_begin(const u8 *data, u32 len, u8 *reply, u32 *out) {
    if (len != 25) return INST_BAD;
    u8 sid = data[0];
    if (!valid_storage(sid)) return INST_BAD;
    NcmContentId cid;
    u64 size;
    memcpy(&cid, data + 1, 16);
    memcpy(&size, data + 17, 8);
    if (size < 0xC00) return INST_BAD;

    install_reset();
    TRY(ensure_ncm());
    TRY(ncmOpenContentStorage(&inst.cs, (NcmStorageId)sid));
    inst.has_cs = true;
    inst.storage_id = (NcmStorageId)sid;
    inst.content_id = cid;

    bool has = false;
    if (R_SUCCEEDED(ncmContentStorageHas(&inst.cs, &has, &cid)) && has) {
        s64 cur_size = 0;
        if (R_SUCCEEDED(ncmContentStorageGetSizeFromContentId(&inst.cs, &cur_size, &cid)) &&
            (u64)cur_size == size) {
            install_reset();
            reply[0] = 1; // Already installed with matching size.
            *out = 1;
            return 0;
        }
    }

    s64 free_space = 0;
    if (R_SUCCEEDED(ncmContentStorageGetFreeSpaceSize(&inst.cs, &free_space)) &&
        (u64)free_space < size) {
        install_reset();
        return 0xff000004; // NO_SPACE
    }

    TRY(ncmContentStorageGeneratePlaceHolderId(&inst.cs, &inst.ph_id));
    Result rc = ncmContentStorageCreatePlaceHolder(&inst.cs, &cid, &inst.ph_id, (s64)size);
    if (R_FAILED(rc)) {
        install_reset();
        return rc;
    }
    inst.has_ph = true;
    inst.active = true;
    inst.size = size;
    inst.offset = 0;
    inst.io_rc = 0;
    sha256ContextCreate(&inst.sha);
    reply[0] = 0;
    *out = 1;
    return 0;
}

void install_stream_nca(void) {
    if (!inst.active) return;
    if (lan_is_active()) {
        u64 written = 0;
        Result write_rc = 0;
        while (written < inst.size) {
            u64 rem = inst.size - written;
            u32 want = rem > STREAM_CHUNK ? STREAM_CHUNK : (u32)rem;
            if (!io_read_exact(io_buf[0], want)) {
                install_reset();
                return;
            }
            if (R_SUCCEEDED(write_rc)) {
                write_rc = ncmContentStorageWritePlaceHolder(&inst.cs, &inst.ph_id, written, io_buf[0], want);
                if (R_SUCCEEDED(write_rc)) sha256ContextUpdate(&inst.sha, io_buf[0], want);
            }
            written += want;
            inst.offset = written;
        }
        inst.io_rc = write_rc;
        return;
    }
    Event *evt = usbCommsGetReadCompletionEvent(0);
    if (!evt) {
        install_reset();
        return;
    }
    u64 posted = 0, written = 0;
    u32 urb = 0;
    u32 cur_want = inst.size > STREAM_CHUNK ? STREAM_CHUNK : (u32)inst.size;
    if (R_FAILED(usbCommsReadAsync(io_buf[0], cur_want, &urb, 0))) {
        install_reset();
        return;
    }
    posted = cur_want;
    int cur = 0;
    Result write_rc = 0;

    while (written < inst.size) {
        Result rc = eventWait(evt, UINT64_MAX);
        u32 got = 0;
        if (R_SUCCEEDED(rc)) rc = usbCommsGetReadResult(urb, &got, 0);
        if (R_FAILED(rc) || got != cur_want) {
            install_reset();
            return;
        }

        u32 next_want = 0;
        if (posted < inst.size) {
            u64 rem = inst.size - posted;
            next_want = rem > STREAM_CHUNK ? STREAM_CHUNK : (u32)rem;
            if (R_FAILED(usbCommsReadAsync(io_buf[1 - cur], next_want, &urb, 0))) {
                install_reset();
                return;
            }
            posted += next_want;
        }

        if (R_SUCCEEDED(write_rc)) {
            write_rc = ncmContentStorageWritePlaceHolder(&inst.cs, &inst.ph_id, written, io_buf[cur], got);
            if (R_SUCCEEDED(write_rc)) sha256ContextUpdate(&inst.sha, io_buf[cur], got);
        }
        written += got;
        inst.offset = written;
        cur ^= 1;
        cur_want = next_want;
    }
    inst.io_rc = write_rc;
}

static Result nca_finish(const u8 *data, u32 len) {
    if (!inst.active || len != 32) {
        install_reset();
        return INST_BAD;
    }
    Result rc = inst.io_rc;
    if (R_SUCCEEDED(rc) && inst.offset != inst.size) rc = INST_BAD;
    if (R_SUCCEEDED(rc)) {
        u8 hash[32];
        sha256ContextGetHash(&inst.sha, hash);
        if (memcmp(hash, data, 32)) rc = 0xff000003; // MISMATCH
    }
    if (R_SUCCEEDED(rc)) {
        bool has = false;
        if (R_SUCCEEDED(ncmContentStorageHas(&inst.cs, &has, &inst.content_id)) && has)
            rc = ncmContentStorageDelete(&inst.cs, &inst.content_id);
    }
    if (R_SUCCEEDED(rc)) {
        rc = ncmContentStorageRegister(&inst.cs, &inst.content_id, &inst.ph_id);
        if (R_SUCCEEDED(rc)) inst.has_ph = false;
    }
    install_reset();
    return rc;
}

static Result import_ticket(const u8 *data, u32 len) {
    if (len < 8) return INST_BAD;
    u32 tik_len, cert_len;
    memcpy(&tik_len, data, 4);
    memcpy(&cert_len, data + 4, 4);
    if (!tik_len || !cert_len || (u64)tik_len + cert_len + 8 != len) return INST_BAD;

    Service es;
    TRY(smGetService(&es, "es"));
    Result rc = serviceDispatch(&es, 1,
        .buffer_attrs = {
            SfBufferAttr_HipcMapAlias | SfBufferAttr_In,
            SfBufferAttr_HipcMapAlias | SfBufferAttr_In
        },
        .buffers = { { data + 8, tik_len }, { data + 8 + tik_len, cert_len } }
    );
    serviceClose(&es);
    return rc;
}

static u64 derive_app_id(const PackagedContentMeta *pm, const u8 *ext) {
    if (pm->meta_type == NcmContentMetaType_Patch && pm->meta_header.extended_header_size >= 8) {
        u64 app_id;
        memcpy(&app_id, ext, 8);
        return app_id;
    }
    if (pm->meta_type == NcmContentMetaType_AddOnContent && pm->meta_header.extended_header_size >= 8) {
        u64 app_id;
        memcpy(&app_id, ext, 8);
        return app_id;
    }
    if (pm->meta_type == NcmContentMetaType_DataPatch && pm->meta_header.extended_header_size >= 16) {
        u64 app_id;
        memcpy(&app_id, ext + 8, 8);
        return app_id;
    }
    if (pm->meta_type == NcmContentMetaType_Patch) return pm->title_id ^ 0x800ULL;
    if (pm->meta_type == NcmContentMetaType_AddOnContent || pm->meta_type == NcmContentMetaType_DataPatch)
        return (pm->title_id ^ 0x1000ULL) & ~0xFFFULL;
    return pm->title_id;
}

static Result push_ns_record(u64 app_id, const NcmContentMetaKey *key, NcmStorageId sid) {
    TRY(nsInitialize());
    Service app_srv = {0};
    bool close_app = false;
    Result rc = 0;
    if (hosversionAtLeast(3, 0, 0)) {
        rc = nsGetApplicationManagerInterface(&app_srv);
        close_app = R_SUCCEEDED(rc);
    } else {
        app_srv = *nsGetServiceSession_ApplicationManagerInterface();
    }
    if (R_SUCCEEDED(rc)) {
        const struct {
            u8 event;
            u8 pad[7];
            u64 tid;
        } in = { 3, {0}, app_id }; // ApplicationRecordType_Installed = 3
        ContentStorageRecord rec = { .key = *key, .storage_id = (u8)sid };
        rc = serviceDispatchIn(&app_srv, 16, in,
            .buffer_attrs = { SfBufferAttr_HipcMapAlias | SfBufferAttr_In },
            .buffers = { { &rec, sizeof rec } }
        );
        if (R_SUCCEEDED(rc)) {
            // Best-effort control cache invalidation so HOME refreshes icons/titles.
            serviceDispatchIn(&app_srv, 404, app_id);
        }
        if (close_app) serviceClose(&app_srv);
    }
    nsExit();
    return rc;
}

static Result commit_cnmt(const u8 *data, u32 len, u8 *reply, u32 *out) {
    if (len != 25) return INST_BAD;
    u8 sid = data[0];
    if (!valid_storage(sid)) return INST_BAD;
    NcmContentId cnmt_id;
    u64 cnmt_size;
    memcpy(&cnmt_id, data + 1, 16);
    memcpy(&cnmt_size, data + 17, 8);
    if (cnmt_size < 0xC00) return INST_BAD;

    TRY(ensure_ncm());
    NcmContentStorage cs;
    TRY(ncmOpenContentStorage(&cs, (NcmStorageId)sid));

    char nca_path[FS_MAX_PATH] = {0};
    Result rc = ncmContentStorageGetPath(&cs, nca_path, sizeof nca_path, &cnmt_id);
    if (R_FAILED(rc)) {
        ncmContentStorageClose(&cs);
        return rc;
    }

    static bool fs_ready;
    if (!fs_ready) {
        rc = fsInitialize();
        if (R_FAILED(rc)) {
            ncmContentStorageClose(&cs);
            return rc;
        }
        fs_ready = true;
    }

    FsFileSystem cnmt_fs;
    rc = fsOpenFileSystemWithId(&cnmt_fs, 0, FsFileSystemType_ContentMeta, nca_path, FsContentAttributes_All);
    if (R_FAILED(rc)) {
        ncmContentStorageClose(&cs);
        return rc;
    }

    // Find the single .cnmt file inside the mounted meta NCA.
    FsDir dir;
    char cnmt_path[FS_MAX_PATH] = {0};
    rc = fsFsOpenDirectory(&cnmt_fs, "/", FsDirOpenMode_ReadFiles, &dir);
    if (R_SUCCEEDED(rc)) {
        FsDirectoryEntry entries[8];
        s64 count = 0;
        rc = fsDirRead(&dir, &count, 8, entries);
        fsDirClose(&dir);
        if (R_SUCCEEDED(rc)) {
            for (s64 i = 0; i < count; ++i) {
                size_t nlen = strnlen(entries[i].name, FS_MAX_PATH);
                if (nlen > 5 && nlen + 2 <= sizeof cnmt_path && !strcmp(entries[i].name + nlen - 5, ".cnmt")) {
                    cnmt_path[0] = '/';
                    memcpy(cnmt_path + 1, entries[i].name, nlen + 1);
                    break;
                }
            }
            if (!cnmt_path[0]) rc = INST_BAD;
        }
    }

    // Read raw .cnmt into the first half of io_buf[1] (max 64 KiB).
    u8 *raw = io_buf[1];
    u8 *db_buf = io_buf[1] + 65536;
    s64 raw_size = 0;
    if (R_SUCCEEDED(rc)) {
        FsFile f;
        rc = fsFsOpenFile(&cnmt_fs, cnmt_path, FsOpenMode_Read, &f);
        if (R_SUCCEEDED(rc)) {
            rc = fsFileGetSize(&f, &raw_size);
            if (R_SUCCEEDED(rc) && (raw_size < (s64)sizeof(PackagedContentMeta) || raw_size > 65536))
                rc = INST_BAD;
            u64 got = 0;
            if (R_SUCCEEDED(rc)) rc = fsFileRead(&f, 0, raw, (u64)raw_size, 0, &got);
            if (R_SUCCEEDED(rc) && got != (u64)raw_size) rc = INST_BAD;
            fsFileClose(&f);
        }
    }
    fsFsClose(&cnmt_fs);
    if (R_FAILED(rc)) {
        ncmContentStorageClose(&cs);
        return rc;
    }

    PackagedContentMeta pm;
    memcpy(&pm, raw, sizeof pm);
    u32 ext_size = pm.meta_header.extended_header_size;
    u32 raw_contents = pm.meta_header.content_count;
    u32 raw_metas = pm.meta_header.content_meta_count;
    u64 need = sizeof(PackagedContentMeta) + (u64)ext_size +
               (u64)raw_contents * sizeof(NcmPackagedContentInfo) +
               (u64)raw_metas * sizeof(NcmContentMetaInfo);
    if (need > (u64)raw_size) {
        ncmContentStorageClose(&cs);
        return INST_BAD;
    }

    const u8 *ext_src = raw + sizeof(PackagedContentMeta);
    const u8 *info_src = ext_src + ext_size;
    const u8 *meta_src = info_src + (u64)raw_contents * sizeof(NcmPackagedContentInfo);

    // Build NcmContentMeta record: header + ext + CNMT info + non-delta content infos + sub-metas.
    u32 pos = sizeof(NcmContentMetaHeader);
    if (pos + ext_size > 65536) {
        ncmContentStorageClose(&cs);
        return INST_BAD;
    }
    memcpy(db_buf + pos, ext_src, ext_size);
    // Zero extended_data_size on Patch/DataPatch since delta fragments are omitted.
    if (pm.meta_type == NcmContentMetaType_Patch && ext_size >= sizeof(NcmPatchMetaExtendedHeader)) {
        u32 zero = 0;
        memcpy(db_buf + pos + 12, &zero, 4);
    } else if (pm.meta_type == NcmContentMetaType_DataPatch && ext_size >= sizeof(NcmDataPatchMetaExtendedHeader)) {
        u32 zero = 0;
        memcpy(db_buf + pos + 20, &zero, 4);
    }
    pos += ext_size;

    NcmContentInfo cnmt_info = {0};
    cnmt_info.content_id = cnmt_id;
    ncmU64ToContentInfoSize(cnmt_size, &cnmt_info);
    cnmt_info.content_type = NcmContentType_Meta;
    memcpy(db_buf + pos, &cnmt_info, sizeof cnmt_info);
    pos += sizeof cnmt_info;

    u16 kept = 1;
    for (u32 i = 0; i < raw_contents; ++i) {
        NcmPackagedContentInfo pci;
        memcpy(&pci, info_src + i * sizeof pci, sizeof pci);
        if (pci.info.content_type == NcmContentType_DeltaFragment) continue;
        bool has = false;
        rc = ncmContentStorageHas(&cs, &has, &pci.info.content_id);
        if (R_FAILED(rc) || !has) {
            ncmContentStorageClose(&cs);
            return R_FAILED(rc) ? rc : INST_MISSING_NCA;
        }
        if (pos + sizeof(NcmContentInfo) > 65536) {
            ncmContentStorageClose(&cs);
            return INST_BAD;
        }
        memcpy(db_buf + pos, &pci.info, sizeof(NcmContentInfo));
        pos += sizeof(NcmContentInfo);
        kept++;
    }
    ncmContentStorageClose(&cs);

    u32 meta_bytes = raw_metas * sizeof(NcmContentMetaInfo);
    if (pos + meta_bytes > 65536) return INST_BAD;
    memcpy(db_buf + pos, meta_src, meta_bytes);
    pos += meta_bytes;

    NcmContentMetaHeader db_hdr = pm.meta_header;
    db_hdr.content_count = kept;
    memcpy(db_buf, &db_hdr, sizeof db_hdr);

    NcmContentMetaKey key = {
        .id = pm.title_id,
        .version = pm.title_version,
        .type = pm.meta_type,
        .install_type = NcmContentInstallType_Full,
    };

    NcmContentMetaDatabase db;
    TRY(ncmOpenContentMetaDatabase(&db, (NcmStorageId)sid));
    rc = ncmContentMetaDatabaseSet(&db, &key, db_buf, pos);
    if (R_SUCCEEDED(rc)) rc = ncmContentMetaDatabaseCommit(&db);
    ncmContentMetaDatabaseClose(&db);
    if (R_FAILED(rc)) return rc;

    u64 app_id = derive_app_id(&pm, ext_src);
    TRY(push_ns_record(app_id, &key, (NcmStorageId)sid));

    memcpy(reply, &pm.title_id, 8);
    memcpy(reply + 8, &pm.title_version, 4);
    reply[12] = pm.meta_type;
    memcpy(reply + 13, &kept, 2);
    *out = 15;
    return 0;
}

#define TITLE_PAGE 128

static Result list_titles(s32 first, u8 *reply, u32 *out) {
    TRY(nsInitialize());
    NsApplicationRecord recs[TITLE_PAGE];
    s32 count = 0;
    Result rc = nsListApplicationRecord(recs, TITLE_PAGE, first, &count);
    nsExit();
    if (R_FAILED(rc)) return rc;
    u32 pos = 0;
    for (s32 i = 0; i < count && pos + 16 <= CONTROL_SIZE - 32; ++i) {
        memcpy(reply + pos, &recs[i].application_id, 8);
        reply[pos + 8] = recs[i].last_event;
        memset(reply + pos + 9, 0, 7);
        pos += 16;
    }
    *out = pos;
    return 0;
}

Result install_request(u8 *p, u32 len, u32 *out) {
    const u8 op = p[28];
    if (op == INST_ABORT) {
        install_reset();
        return 0;
    }
    if (op == INST_NCA) return nca_begin(p + 32, len, p + 24, out);
    if (op == INST_NCA_DONE) return nca_finish(p + 32, len);
    if (op == INST_TICKET) return import_ticket(p + 32, len);
    if (op == INST_CNMT) return commit_cnmt(p + 32, len, p + 24, out);
    if (op == INST_LIST) {
        // Hosts before 0.3.3 send no offset and read only the first page.
        s32 first = 0;
        if (len != 0 && len != sizeof first) return INST_BAD;
        memcpy(&first, p + 32, len);
        if (first < 0) return INST_BAD;
        return list_titles(first, p + 24, out);
    }
    return INST_BAD;
}
