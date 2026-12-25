#pragma once
#include <switch.h>

enum { INST_NCA = 18, INST_NCA_DONE, INST_TICKET, INST_CNMT, INST_ABORT, INST_LIST };
enum { INST_BAD = 0xff00000b, INST_MISSING_NCA, INST_ES_FAIL, INST_NS_FAIL };

Result install_request(u8 *p, u32 len, u32 *out);
void install_stream_nca(void);
void install_reset(void);
bool install_active(void);
