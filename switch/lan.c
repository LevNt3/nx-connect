#include "lan.h"
#include "files.h"
#include "install.h"
#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

static Mutex g_io_lock;
static int g_active_sock = -1;
static u8 g_lan_enabled;
static volatile u8 g_lan_listening;
static u16 g_lan_port = 7331;
typedef struct { u32 net, mask; } Profile;
static Profile profiles[8];
static size_t profile_count; // host byte order
static char g_token[68];
static size_t g_token_len;
static u8 g_model, g_fw_maj, g_fw_min, g_fw_mic;

static Thread g_lan_thread;
static alignas(0x1000) u8 g_lan_stack[0x8000];

void lan_lock(void) {
    mutexLock(&g_io_lock);
}

void lan_unlock(void) {
    mutexUnlock(&g_io_lock);
}

bool lan_is_active(void) {
    return g_active_sock >= 0;
}

bool io_write_all(const void *buf, size_t len) {
    if (g_active_sock < 0)
        return usbCommsWrite(buf, len) == len;
    const u8 *p = (const u8 *)buf;
    size_t sent = 0;
    while (sent < len) {
        size_t step = len - sent > 16384 ? 16384 : len - sent;
        ssize_t n = send(g_active_sock, p + sent, step, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        sent += (size_t)n;
    }
    return true;
}

bool io_read_exact(void *buf, size_t len) {
    if (g_active_sock < 0)
        return usbCommsRead(buf, len) == len;
    u8 *p = (u8 *)buf;
    size_t got = 0;
    while (got < len) {
        size_t step = len - got > 16384 ? 16384 : len - got;
        ssize_t n = recv(g_active_sock, p + got, step, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        got += (size_t)n;
    }
    return true;
}

static bool is_private_ipv4(u32 ip) {
    // RFC1918 only: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16.
    return ((ip & 0xff000000u) == 0x0a000000u) ||
           ((ip & 0xfff00000u) == 0xac100000u) ||
           ((ip & 0xffff0000u) == 0xc0a80000u);
}

static bool parse_cidr(const char *s, u32 *net_out, u32 *mask_out) {
    unsigned a, b, c, d, prefix;
    char extra;
    if (sscanf(s, "%u.%u.%u.%u/%u%c", &a, &b, &c, &d, &prefix, &extra) != 5) return false;
    if (a > 255 || b > 255 || c > 255 || d > 255 || prefix < 8 || prefix > 32) return false;
    u32 ip = (a << 24) | (b << 16) | (c << 8) | d;
    u32 mask = prefix == 32 ? 0xffffffffu : (~0u << (32 - prefix));
    u32 net = ip & mask;
    // Both the network base and broadcast must stay inside RFC1918 private space.
    if (!is_private_ipv4(net) || !is_private_ipv4(net | ~mask)) return false;
    *net_out = net;
    *mask_out = mask;
    return true;
}

static bool const_time_eq(const char *a, size_t alen, const char *b, size_t blen) {
    if (alen != blen) return false;
    u8 diff = 0;
    for (size_t i = 0; i < alen; ++i) diff |= (u8)(a[i] ^ b[i]);
    return diff == 0;
}

static void trim_line(char *s) {
    size_t n = strlen(s);
    while (n && (s[n - 1] == '\r' || s[n - 1] == '\n' || s[n - 1] == ' ' || s[n - 1] == '\t'))
        s[--n] = 0;
}

static bool load_lan_config(void) {
    static bool fs_ready;
    if (!fs_ready) {
        if (R_FAILED(fsInitialize())) return false;
        fs_ready = true;
    }
    FsFileSystem sd;
    if (R_FAILED(fsOpenSdCardFileSystem(&sd))) return false;
    char path[FS_MAX_PATH] = "/config/nx-connect/lan.ini";
    FsFile f;
    Result rc = fsFsOpenFile(&sd, path, FsOpenMode_Read, &f);
    if (R_FAILED(rc)) {
        fsFsClose(&sd);
        return false;
    }
    char buf[1024] = {0};
    s64 size = 0;
    u64 got = 0;
    rc = fsFileGetSize(&f, &size);
    if (R_SUCCEEDED(rc) && size > 0 && size < (s64)sizeof(buf))
        rc = fsFileRead(&f, 0, buf, (u64)size, 0, &got);
    else
        rc = 1;
    fsFileClose(&f);
    fsFsClose(&sd);
    if (R_FAILED(rc) || got != (u64)size) return false;

    bool enabled = false;
    size_t count = 0;
    u16 port = 7331;
    char tok[68] = {0};

    char *p = buf;
    while (*p) {
        char *eol = strchr(p, '\n');
        if (eol) *eol = 0;
        trim_line(p);
        while (*p == ' ' || *p == '\t') p++;
        if (*p && *p != '#' && *p != ';' && *p != '[') {
            char *eq = strchr(p, '=');
            if (eq) {
                *eq = 0;
                char *val = eq + 1;
                trim_line(p);
                while (*val == ' ' || *val == '\t') val++;
                trim_line(val);
                if (!strcasecmp(p, "enabled")) {
                    enabled = !strcmp(val, "1") || !strcasecmp(val, "true");
                } else if (!strcasecmp(p, "port")) {
                    long v = strtol(val, NULL, 10);
                    if (v >= 1024 && v <= 65535) port = (u16)v;
                } else if (!strcasecmp(p, "token")) {
                    size_t n = strlen(val);
                    if (n >= 16 && n < sizeof(tok)) memcpy(tok, val, n + 1);
                } else if (!strcasecmp(p, "allow_cidr")) {
                    if (count == 8 || !parse_cidr(val, &profiles[count].net, &profiles[count].mask))
                        return false;
                    count++;
                }
            }
        }
        if (!eol) break;
        p = eol + 1;
    }

    if (!enabled || !count || !tok[0]) return false;
    g_lan_enabled = 1;
    g_lan_port = port;
    profile_count = count;
    g_token_len = strlen(tok);
    memcpy(g_token, tok, g_token_len + 1);
    return true;
}

static void send_http(int fd, const char *status, const char *ctype, const char *body) {
    char resp[512];
    int blen = body ? (int)strlen(body) : 0;
    int n = snprintf(resp, sizeof resp,
        "HTTP/1.1 %s\r\nContent-Type: %s\r\nContent-Length: %d\r\nConnection: close\r\n\r\n%s",
        status, ctype, blen, body ? body : "");
    if (n > 0 && n < (int)sizeof resp) {
        size_t sent = 0;
        while (sent < (size_t)n) {
            ssize_t w = send(fd, resp + sent, (size_t)n - sent, 0);
            if (w <= 0) break;
            sent += (size_t)w;
        }
    }
}

static bool recv_http_headers(int fd, char *buf, size_t cap) {
    size_t pos = 0;
    while (pos + 1 < cap) {
        ssize_t n = recv(fd, buf + pos, cap - 1 - pos, 0);
        if (n <= 0) return false;
        pos += (size_t)n;
        buf[pos] = 0;
        if (strstr(buf, "\r\n\r\n")) return true;
    }
    return false;
}

static bool check_bearer_auth(const char *headers) {
    const char *p = strstr(headers, "\r\n");
    if (!p) return false;
    p += 2;
    while (*p && !(p[0] == '\r' && p[1] == '\n')) {
        const char *eol = strstr(p, "\r\n");
        if (!eol) break;
        if ((size_t)(eol - p) > 21 && !strncasecmp(p, "Authorization:", 14)) {
            const char *v = p + 14;
            while (v < eol && (*v == ' ' || *v == '\t')) v++;
            if ((size_t)(eol - v) > 7 && !strncasecmp(v, "Bearer ", 7)) {
                v += 7;
                while (v < eol && (*v == ' ' || *v == '\t')) v++;
                const char *end = eol;
                while (end > v && (end[-1] == ' ' || end[-1] == '\t')) end--;
                return const_time_eq(v, (size_t)(end - v), g_token, g_token_len);
            }
        }
        p = eol + 2;
    }
    return false;
}

static void handle_client(int fd) {
    struct timeval tv = {.tv_sec = 15, .tv_usec = 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);

    char hdr[1024];
    if (!recv_http_headers(fd, hdr, sizeof hdr)) return;
    if (!check_bearer_auth(hdr)) {
        send_http(fd, "401 Unauthorized", "application/json", "{\"error\":\"unauthorized\"}");
        return;
    }

    if (!strncmp(hdr, "GET /status ", 12)) {
        u8 st[24] = {0};
        memcpy(st, "NXSTAT0100000000", 16);
        fill_status_packet(st);
        char body[256];
        if (st[20] <= 100) {
            snprintf(body, sizeof body,
                "{\"connected\":true,\"transport\":\"lan\",\"os\":\"Atmosphère\","
                "\"product_model_id\":%u,\"firmware\":\"%u.%u.%u\",\"battery_percent\":%u,"
                "\"transfer_version\":%u,\"file_management\":%s,\"lan_support\":true}",
                st[16], st[17], st[18], st[19], st[20], st[21], st[22] ? "true" : "false");
        } else {
            snprintf(body, sizeof body,
                "{\"connected\":true,\"transport\":\"lan\",\"os\":\"Atmosphère\","
                "\"product_model_id\":%u,\"firmware\":\"%u.%u.%u\",\"battery_percent\":null,"
                "\"transfer_version\":%u,\"file_management\":%s,\"lan_support\":true}",
                st[16], st[17], st[18], st[19], st[21], st[22] ? "true" : "false");
        }
        send_http(fd, "200 OK", "application/json", body);
        return;
    }

    if (strncmp(hdr, "POST /session ", 14)) {
        send_http(fd, "404 Not Found", "application/json", "{\"error\":\"not found\"}");
        return;
    }

    static const char ok[] = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
    if (send(fd, ok, sizeof(ok) - 1, 0) != (ssize_t)(sizeof(ok) - 1)) return;

    // Hold io_lock for the duration of this framed session so USB and LAN never interleave.
    lan_lock();
    g_active_sock = fd;
    for (;;) {
        u32 flen = 0;
        if (!io_read_exact(&flen, 4)) break;
        if (flen == 0 || flen > CONTROL_SIZE) break;
        if (!io_read_exact(io_buf[0], flen)) break;
        if (flen >= 32 && !memcmp(io_buf[0], "NXFILE03", 8)) {
            file_handle(flen);
            continue;
        }
        if (flen == 16 && !memcmp(io_buf[0], "NXSTAT01", 8)) {
            fill_status_packet(io_buf[0]);
            u32 rlen = 24;
            if (!io_write_all(&rlen, 4) || !io_write_all(io_buf[0], 24)) break;
            continue;
        }
        break;
    }
    file_reset();
    install_reset();
    g_active_sock = -1;
    lan_unlock();
}

static bool trusted_pair(u32 local, u32 peer) {
    for (size_t i = 0; i < profile_count; i++) {
        Profile p = profiles[i];
        if ((local & p.mask) == p.net && (peer & p.mask) == p.net) return true;
    }
    return false;
}

static u32 current_ip(void) {
    u32 ip = 0;
    if (R_SUCCEEDED(nifmInitialize(NifmServiceType_User))) {
        nifmGetCurrentIpAddress(&ip);
        nifmExit();
    }
    return ip;
}

// Sign the nonce and the current network-order address. Never broadcast credentials.
static void discovery_reply(int fd) {
    struct sockaddr_in peer = {0};
    socklen_t len = sizeof peer;
    u8 packet[28];
    ssize_t n = recvfrom(fd, packet, sizeof packet, 0, (struct sockaddr *)&peer, &len);
    if (n != 24 || memcmp(packet, "NXFIND01", 8)) return;
    u32 ip = current_ip();
    if (!trusted_pair(ntohl(ip), ntohl(peer.sin_addr.s_addr))) return;
    memcpy(packet + 24, &ip, 4);
    u8 mac[32];
    hmacSha256CalculateMac(mac, g_token, g_token_len, packet, sizeof packet);
    sendto(fd, mac, sizeof mac, 0, (struct sockaddr *)&peer, len);
}

static void lan_worker(void *arg) {
    (void)arg;
    // Wait briefly for SD card mount availability right after boot.
    for (int tries = 0; tries < 20; ++tries) {
        if (load_lan_config()) break;
        svcSleepThread(500000000ULL);
    }
    if (!g_lan_enabled) return;

    static const SocketInitConfig sock_cfg = {
        .tcp_tx_buf_size     = 0x8000,
        .tcp_rx_buf_size     = 0x8000,
        .tcp_tx_buf_max_size = 0x10000,
        .tcp_rx_buf_max_size = 0x10000,
        .udp_tx_buf_size     = 4096,
        .udp_rx_buf_size     = 8192,
        .sb_efficiency       = 2,
        .num_bsd_sessions    = 1,
        .bsd_service_type    = BsdServiceType_User,
    };

    while (R_FAILED(socketInitialize(&sock_cfg)))
        svcSleepThread(3000000000ULL);

    // Catch DHCP promptly during boot, then back off if Wi-Fi stays offline.
    int fast_polls = 60;
    for (;;) {
        u32 ip = current_ip();
        if (!trusted_pair(ntohl(ip), ntohl(ip))) {
            g_lan_listening = 0;
            svcSleepThread(fast_polls ? 500000000ULL : 3000000000ULL);
            if (fast_polls) --fast_polls;
            continue;
        }
        fast_polls = 0;

        int srv = socket(AF_INET, SOCK_STREAM, 0);
        if (srv < 0) {
            svcSleepThread(3000000000ULL);
            continue;
        }
        int yes = 1;
        setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof yes);
        struct sockaddr_in addr = {0};
        addr.sin_family = AF_INET;
        addr.sin_port = htons(g_lan_port);
        addr.sin_addr.s_addr = INADDR_ANY;

        if (bind(srv, (struct sockaddr *)&addr, sizeof addr) < 0 || listen(srv, 2) < 0) {
            close(srv);
            g_lan_listening = 0;
            svcSleepThread(3000000000ULL);
            continue;
        }

        int udp = socket(AF_INET, SOCK_DGRAM, 0);
        if (udp < 0 || bind(udp, (struct sockaddr *)&addr, sizeof addr) < 0) {
            if (udp >= 0) close(udp);
            close(srv);
            svcSleepThread(1000000000ULL);
            continue;
        }
        g_lan_listening = 1;
        struct pollfd fds[] = {{srv, POLLIN, 0}, {udp, POLLIN, 0}};
        for (;;) {
            int ready = poll(fds, 2, 3000);
            if (ready < 0 && errno == EINTR) continue;
            if (ready < 0 || ((fds[0].revents | fds[1].revents) & (POLLERR | POLLHUP | POLLNVAL))) break;
            if (!ready && current_ip() != ip) break;
            if (fds[1].revents & POLLIN) discovery_reply(udp);
            if (!(fds[0].revents & POLLIN)) continue;
            struct sockaddr_in peer = {0};
            socklen_t plen = sizeof peer;
            int cli = accept(srv, (struct sockaddr *)&peer, &plen);
            if (cli < 0) {
                if (errno == EINTR) continue;
                break;
            }
            u32 peer_ip = ntohl(peer.sin_addr.s_addr);
            if (trusted_pair(ntohl(current_ip()), peer_ip))
                handle_client(cli);
            else
                send_http(cli, "403 Forbidden", "application/json", "{\"error\":\"forbidden\"}");
            close(cli);
        }
        g_lan_listening = 0;
        close(udp);
        close(srv);
        svcSleepThread(2000000000ULL);
    }
}

void lan_init(u8 model, u8 fw_major, u8 fw_minor, u8 fw_micro) {
    mutexInit(&g_io_lock);
    g_model = model;
    g_fw_maj = fw_major;
    g_fw_min = fw_minor;
    g_fw_mic = fw_micro;
    if (R_SUCCEEDED(threadCreate(&g_lan_thread, lan_worker, NULL, g_lan_stack, sizeof g_lan_stack, 45, 3)))
        threadStart(&g_lan_thread);
}

Result lan_get_info(u8 out[8]) {
    u32 ip = 0;
    if (R_SUCCEEDED(nifmInitialize(NifmServiceType_User))) {
        nifmGetCurrentIpAddress(&ip);
        nifmExit();
    }
    out[0] = g_lan_enabled;
    out[1] = g_lan_listening;
    memcpy(out + 2, &g_lan_port, 2);
    memcpy(out + 4, &ip, 4); // Network byte order (from nifmGetCurrentIpAddress)
    return 0;
}
