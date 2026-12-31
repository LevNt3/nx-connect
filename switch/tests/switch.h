// Host stand-in for the parts of libnx that files.c and screen.c use.
#pragma once
#include <pthread.h>
#include <stdalign.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
typedef int64_t s64;
typedef u32 Result;
#define R_FAILED(rc) ((rc) != 0)
#define R_SUCCEEDED(rc) ((rc) == 0)
#define FS_MAX_PATH 0x301

typedef struct { int unused; } FsFileSystem, Event;
typedef struct { void *dir; char path[FS_MAX_PATH]; } FsDir;
typedef struct { int fd; } FsFile;
typedef struct { char name[FS_MAX_PATH]; s64 file_size; signed char type; } FsDirectoryEntry;
typedef enum { FsDirEntryType_Dir, FsDirEntryType_File } FsDirEntryType;
typedef struct { u64 hash; } Sha256Context;
enum { FsDirOpenMode_ReadDirs = 1, FsDirOpenMode_ReadFiles = 2 };
enum { FsOpenMode_Read = 1, FsOpenMode_Write = 2, FsOpenMode_Append = 4 };

void sha256ContextCreate(Sha256Context *c);
void sha256ContextUpdate(Sha256Context *c, const void *data, size_t n);
void sha256ContextGetHash(Sha256Context *c, void *out);

Result fsInitialize(void);
Result fsOpenSdCardFileSystem(FsFileSystem *fs);
void fsFsClose(FsFileSystem *fs);
Result fsFsCreateFile(FsFileSystem *fs, const char *path, s64 size, u32 option);
Result fsFsDeleteFile(FsFileSystem *fs, const char *path);
Result fsFsRenameFile(FsFileSystem *fs, const char *from, const char *to);
Result fsFsCreateDirectory(FsFileSystem *fs, const char *path);
Result fsFsDeleteDirectory(FsFileSystem *fs, const char *path);
Result fsFsRenameDirectory(FsFileSystem *fs, const char *from, const char *to);
Result fsFsGetEntryType(FsFileSystem *fs, const char *path, FsDirEntryType *type);
Result fsFsGetFreeSpace(FsFileSystem *fs, const char *path, s64 *space);
Result fsFsGetTotalSpace(FsFileSystem *fs, const char *path, s64 *space);
Result fsFsOpenFile(FsFileSystem *fs, const char *path, u32 mode, FsFile *file);
Result fsFsOpenDirectory(FsFileSystem *fs, const char *path, u32 mode, FsDir *dir);
Result fsDirRead(FsDir *dir, s64 *count, size_t max, FsDirectoryEntry *entries);
void fsDirClose(FsDir *dir);
Result fsFileRead(FsFile *file, s64 off, void *buf, u64 n, u32 option, u64 *got);
Result fsFileWrite(FsFile *file, s64 off, const void *buf, u64 n, u32 option);
Result fsFileFlush(FsFile *file);
Result fsFileGetSize(FsFile *file, s64 *size);
void fsFileClose(FsFile *file);

Event *usbCommsGetReadCompletionEvent(u32 iface);
Event *usbCommsGetWriteCompletionEvent(u32 iface);
Result eventWait(Event *event, u64 timeout);
Result usbCommsReadAsync(void *buf, size_t n, u32 *urb, u32 iface);
Result usbCommsGetReadResult(u32 urb, u32 *got, u32 iface);
Result usbCommsWriteAsync(const void *buf, size_t n, u32 *urb, u32 iface);
Result usbCommsGetWriteResult(u32 urb, u32 *sent, u32 iface);
size_t usbCommsWrite(const void *buf, size_t n);

typedef pthread_mutex_t Mutex;
typedef pthread_cond_t CondVar;
typedef pthread_t Thread;
typedef enum { ViLayerStack_Lcd, ViLayerStack_Default } ViLayerStack;
#define CAPSSC_JPEG_BUFFER_SIZE 0x80000
#define mutexLock pthread_mutex_lock
#define mutexUnlock pthread_mutex_unlock
#define condvarWait pthread_cond_wait
#define condvarWakeAll pthread_cond_broadcast
Result condvarWaitTimeout(CondVar *c, Mutex *m, u64 ns);
Result threadCreate(Thread *t, void (*entry)(void *), void *arg, void *stack, size_t size, int prio, int cpu);
Result threadStart(Thread *t);
Result threadClose(Thread *t);
Result capsscInitialize(void);
void capsscExit(void);
Result capsscCaptureJpegScreenShot(u64 *size, void *buf, size_t max, ViLayerStack stack, s64 timeout);
