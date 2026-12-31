LIBNX := $(DEVKITPRO)/libnx
export PATH := $(DEVKITPRO)/devkitA64/bin:$(DEVKITPRO)/tools/bin:$(PATH)
OUT := build/sd/atmosphere/contents/420000004e584301
CC := aarch64-none-elf-gcc

.PHONY: all test e2e
all: $(OUT)/exefs.nsp

$(OUT)/exefs.nsp: main.c files.c dev.c install.c lan.c lock.c screen.c dev.h files.h foreground.h install.h lan.h lan_proto.h screen.h npdm.json package.py Makefile
	mkdir -p build/exefs $(OUT)/flags
	$(CC) -Os -Wall -Wextra -Werror -fPIE -ffunction-sections -fdata-sections \
		-march=armv8-a+crc+crypto -mtune=cortex-a57 -mtp=soft -D__SWITCH__ \
		-I$(DEVKITPRO)/portlibs/switch/include -L$(DEVKITPRO)/portlibs/switch/lib -I$(LIBNX)/include -L$(LIBNX)/lib -specs=$(LIBNX)/switch.specs \
		'-Wl,--defsym=nx_build_id=ADDR(.note.gnu.build-id)+16' main.c files.c dev.c install.c lan.c lock.c screen.c -ljpeg -lnx -o build/nx-connect.elf
	elf2nso build/nx-connect.elf build/exefs/main
	npdmtool npdm.json build/exefs/main.npdm
	python3 package.py $@
	touch $(OUT)/flags/boot2.flag
	cp libnx-LICENSE.md libjpeg-turbo-LICENSE.md build/

# Runs on the computer with its own C compiler. devkitPro is not needed.
test:
	mkdir -p build
	cc -std=gnu11 -Wall -Wextra -Werror -DHASH_SLICE=524288 -Itests tests/files_test.c files.c -o build/files_test
	build/files_test
	cc -std=gnu11 -Wall -Wextra -Werror -pthread -Itests tests/screen_test.c screen.c -o build/screen_test
	build/screen_test

# Runs the real host CLI (NX_BIN) against the real Switch files.c over loopback TCP.
e2e:
	mkdir -p build
	cc -std=gnu11 -Wall -Wextra -Werror -DHASH_SLICE=524288 -Itests tests/e2e_server.c files.c -o build/e2e_server
	python3 tests/e2e_test.py "$${NX_BIN:-../target/debug/nx-connect}" build/e2e_server
	python3 tests/lan_fault_test.py "$${NX_BIN:-../target/debug/nx-connect}" build/e2e_server
