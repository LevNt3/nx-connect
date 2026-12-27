#pragma once
#include <switch.h>

enum { SCREEN_STUCK = 0xff00000f };

// The last picture. Read it only after capture() succeeded.
extern u8 jpeg[];
extern u64 jpeg_size;

Result capture(void);
void send_screen(void);
