#pragma once
#include <switch.h>

enum { LAN_INFO = 24 };

void lan_init(u8 model, u8 fw_major, u8 fw_minor, u8 fw_micro);
void lan_lock(void);
void lan_unlock(void);
bool lan_is_active(void);

bool io_write_all(const void *buf, size_t len);
bool io_read_exact(void *buf, size_t len);
Result lan_get_info(u8 out[8]);
Result lan_get_info_ext(const u8 nonce[8], u8 out[20]);
void fill_status_packet(u8 *buf);
