#pragma once
#include <switch.h>

#define STREAM_CHUNK (256 * 1024)
#define CONTROL_SIZE 4096

extern u8 io_buf[2][STREAM_CHUNK];

void file_handle(size_t received);
void file_reset(void);
bool file_active(void);
