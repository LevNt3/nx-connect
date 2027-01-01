#include "lan.h"
#include "lan_proto.h"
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
                    if (!nx_parse_port(val, &port)) return false;
                } else if (!strcasecmp(p, "token")) {
                    size_t n = strlen(val);
                    if (nx_valid_token(val, n) && n < sizeof(tok)) memcpy(tok, val, n + 1);
                } else if (!strcasecmp(p, "allow_cidr")) {
                    if (count == 8 || !nx_parse_cidr(val, &profiles[count].net, &profiles[count].mask))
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

static u32 current_ip(void);
static void discovery_reply(int fd);
static bool trusted_pair(u32 local, u32 peer);

static void send_http(int fd, const char *status, const char *ctype, const char *body) {
    char resp[512];
    int blen = body ? (int)strlen(body) : 0;
    int n = snprintf(resp, sizeof resp,
        "HTTP/1.1 %s\r\nContent-Type: %s\r\nContent-Length: %d\r\nConnection: close\r\n\r\n%s",
        status, ctype, blen, body ? body : "");
    if (n > 0 && n < (int)sizeof resp) {
        nx_send_all_timeout(fd, resp, (size_t)n, 2000);
    }
}

static void format_status_json(char body[256]) {
    u8 st[24] = {0};
    memcpy(st, "NXSTAT0100000000", 16);
    fill_status_packet(st);
    if (st[20] <= 100) {
        snprintf(body, 256,
            "{\"connected\":true,\"transport\":\"lan\",\"os\":\"Atmosphère\","
            "\"product_model_id\":%u,\"firmware\":\"%u.%u.%u\",\"battery_percent\":%u,"
            "\"transfer_version\":%u,\"file_management\":%s,\"lan_support\":true}",
            st[16], st[17], st[18], st[19], st[20], st[21], st[22] ? "true" : "false");
    } else {
        snprintf(body, 256,
            "{\"connected\":true,\"transport\":\"lan\",\"os\":\"Atmosphère\","
            "\"product_model_id\":%u,\"firmware\":\"%u.%u.%u\",\"battery_percent\":null,"
            "\"transfer_version\":%u,\"file_management\":%s,\"lan_support\":true}",
            st[16], st[17], st[18], st[19], st[21], st[22] ? "true" : "false");
    }
}

static void send_status_http(int fd, bool nowait) {
    char body[256];
    format_status_json(body);
    if (nowait) nx_send_http_nowait(fd, "200 OK", body);
    else send_http(fd, "200 OK", "application/json", body);
}

static void configure_session_sock(int fd) {
    struct timeval tv = {.tv_sec = 20, .tv_usec = 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof one);
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
}

// Takes ownership of fd and closes it before returning.
static void handle_client(int fd, int udp_fd, int srv_fd, u32 bind_ip) {
    char hdr[1024];
    if (!nx_recv_http_headers(fd, hdr, sizeof hdr, 2000, udp_fd, discovery_reply)) {
        close(fd);
        return;
    }
    if (!nx_check_bearer_auth(hdr, g_token, g_token_len)) {
        send_http(fd, "401 Unauthorized", "application/json", "{\"error\":\"unauthorized\"}");
        close(fd);
        return;
    }

    if (nx_check_request_line(hdr, "GET /status")) {
        send_status_http(fd, false);
        close(fd);
        return;
    }

    if (!nx_check_request_line(hdr, "POST /session")) {
        send_http(fd, "404 Not Found", "application/json", "{\"error\":\"not found\"}");
        close(fd);
        return;
    }

    static const char ok[] = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
    if (!nx_send_all_timeout(fd, ok, sizeof(ok) - 1, 2000)) {
        close(fd);
        return;
    }
    configure_session_sock(fd);

    bool locked = false;
    NxCand cand = {.fd = -1};
    for (;;) {
        // Release io_lock between commands whenever no multi-step transfer is active so USB,
        // UDP discovery, and authenticated new clients are never stalled by an idle socket.
        if (locked && !file_active() && !install_active()) {
            g_active_sock = -1;
            lan_unlock();
            locked = false;
        }
        if (locked && cand.fd >= 0) nx_cand_close(&cand);

        int64_t deadline = nx_mono_ms() + (locked ? 20000 : 5000);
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

            struct pollfd pfds[3];
            nfds_t nfds = 1;
            pfds[0] = (struct pollfd){fd, POLLIN, 0};
            int udp_idx = -1, cand_idx = -1, srv_idx = -1;
            if (udp_fd >= 0) { udp_idx = (int)nfds; pfds[nfds++] = (struct pollfd){udp_fd, POLLIN, 0}; }
            if (!locked) {
                if (cand.fd >= 0) {
                    cand_idx = (int)nfds;
                    pfds[nfds++] = (struct pollfd){cand.fd, POLLIN, 0};
                } else if (srv_fd >= 0) {
                    srv_idx = (int)nfds;
                    pfds[nfds++] = (struct pollfd){srv_fd, POLLIN, 0};
                }
            }
            int r = poll(pfds, nfds, slice);
            if (r < 0 && errno == EINTR) continue;
            if (r < 0) break;
            if (udp_idx >= 0 && (pfds[udp_idx].revents & POLLIN)) discovery_reply(udp_fd);
            // Active session always has priority and is never stalled by pre-auth candidates.
            if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) {
                ready_fd = true;
                break;
            }
            if (cand_idx >= 0 && (pfds[cand_idx].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL))) {
                int st = nx_cand_step(&cand);
                if (st < 0) {
                    nx_cand_close(&cand);
                } else if (st == 1) {
                    if (!nx_check_bearer_auth(cand.hdr, g_token, g_token_len)) {
                        nx_send_http_nowait(cand.fd, "401 Unauthorized", "{\"error\":\"unauthorized\"}");
                        nx_cand_close(&cand);
                    } else if (nx_check_request_line(cand.hdr, "GET /status")) {
                        // Never block the active session while replying to a candidate status probe.
                        send_status_http(cand.fd, true);
                        nx_cand_close(&cand);
                    } else if (!nx_check_request_line(cand.hdr, "POST /session")) {
                        nx_send_http_nowait(cand.fd, "404 Not Found", "{\"error\":\"not found\"}");
                        nx_cand_close(&cand);
                    } else if (nx_send_all_timeout(cand.fd, ok, sizeof(ok) - 1, 2000)) {
                        // Only drop the old idle session AFTER the new client authenticated.
                        close(fd);
                        fd = cand.fd;
                        cand.fd = -1;
                        cand.pos = 0;
                        cand.deadline = 0;
                        configure_session_sock(fd);
                        deadline = nx_mono_ms() + 5000;
                    } else {
                        nx_cand_close(&cand);
                    }
                }
            } else if (srv_idx >= 0 && (pfds[srv_idx].revents & POLLIN)) {
                struct sockaddr_in peer = {0};
                socklen_t plen = sizeof peer;
                int c = accept(srv_fd, (struct sockaddr *)&peer, &plen);
                if (c >= 0) {
                    struct timeval pre_tv = {.tv_sec = 2, .tv_usec = 0};
                    setsockopt(c, SOL_SOCKET, SO_RCVTIMEO, &pre_tv, sizeof pre_tv);
                    setsockopt(c, SOL_SOCKET, SO_SNDTIMEO, &pre_tv, sizeof pre_tv);
                    int one = 1;
                    setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
                    if (!trusted_pair(ntohl(current_ip()), ntohl(peer.sin_addr.s_addr))) {
                        nx_send_http_nowait(c, "403 Forbidden", "{\"error\":\"forbidden\"}");
                        close(c);
                    } else {
                        cand.fd = c;
                        cand.pos = 0;
                        cand.deadline = nx_mono_ms() + 1500;
                    }
                }
            }
            if (current_ip() != bind_ip) break;
        }
        if (!ready_fd) break;
        if (!locked) {
            lan_lock();
            g_active_sock = fd;
            locked = true;
        }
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
    nx_cand_close(&cand);
    if (locked) {
        file_reset();
        install_reset();
        g_active_sock = -1;
        lan_unlock();
    }
    close(fd);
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
        NifmInternetConnectionType ct = 0;
        u32 bars = 0;
        NifmInternetConnectionStatus st = 0;
        // Require nifm to report a live or connecting link; 0xd46ed means Wi-Fi/Ethernet is down.
        if (R_SUCCEEDED(nifmGetInternetConnectionStatus(&ct, &bars, &st))) {
            if (R_FAILED(nifmGetCurrentIpAddress(&ip))) ip = 0;
        }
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

        if (bind(srv, (struct sockaddr *)&addr, sizeof addr) < 0 || listen(srv, 4) < 0) {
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
        int64_t last_ip_check = nx_mono_ms();
        for (;;) {
            int ready = poll(fds, 2, 1000);
            if (ready < 0 && errno == EINTR) continue;
            if (ready < 0 || ((fds[0].revents | fds[1].revents) & (POLLERR | POLLHUP | POLLNVAL))) break;
            int64_t now = nx_mono_ms();
            if (!ready || now - last_ip_check >= 1000) {
                last_ip_check = now;
                if (current_ip() != ip) break;
            }
            if (fds[1].revents & POLLIN) discovery_reply(udp);
            if (!(fds[0].revents & POLLIN)) continue;
            struct sockaddr_in peer = {0};
            socklen_t plen = sizeof peer;
            int cli = accept(srv, (struct sockaddr *)&peer, &plen);
            if (cli < 0) {
                if (errno == EINTR) continue;
                break;
            }
            // Bound every accepted socket immediately so rejected 403 peers cannot block lan_worker.
            struct timeval pre_tv = {.tv_sec = 2, .tv_usec = 0};
            setsockopt(cli, SOL_SOCKET, SO_RCVTIMEO, &pre_tv, sizeof pre_tv);
            setsockopt(cli, SOL_SOCKET, SO_SNDTIMEO, &pre_tv, sizeof pre_tv);
            int one = 1;
            setsockopt(cli, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
            u32 peer_ip = ntohl(peer.sin_addr.s_addr);
            if (trusted_pair(ntohl(current_ip()), peer_ip)) {
                handle_client(cli, udp, srv, ip);
            } else {
                send_http(cli, "403 Forbidden", "application/json", "{\"error\":\"forbidden\"}");
                close(cli);
            }
        }
        g_lan_listening = 0;
        close(udp);
        close(srv);
        // Fast-poll briefly after sleep/wake or DHCP lease renewal before backing off to 3 s.
        fast_polls = 30;
        svcSleepThread(500000000ULL);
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
    u32 ip = current_ip();
    out[0] = g_lan_enabled;
    out[1] = (ip != 0) ? g_lan_listening : 0;
    memcpy(out + 2, &g_lan_port, 2);
    memcpy(out + 4, &ip, 4); // Network byte order (0 when link is down)
    return 0;
}

// Extended 20-byte LAN_INFO reply: adds link_state, conn_type, wifi_bars, and an
// 8-byte HMAC-SHA256 tag of (domain || nonce || ssid) keyed by the shared LAN token
// (never transmitting the raw SSID or an unsalted dictionary-guessable hash).
Result lan_get_info_ext(const u8 nonce[8], u8 out[20]) {
    memset(out, 0, 20);
    u32 ip = 0;
    u8 link_state = 0; // 0=down, 1=connecting, 2=connected
    u8 conn_type = 0;  // 0=none, 1=wifi, 2=ethernet
    u8 wifi_bars = 255;
    u8 ssid_flags = 0;
    u8 ssid_tag[8] = {0};

    if (R_SUCCEEDED(nifmInitialize(NifmServiceType_User))) {
        NifmInternetConnectionType ct = 0;
        u32 bars = 0;
        NifmInternetConnectionStatus st = 0;
        if (R_SUCCEEDED(nifmGetInternetConnectionStatus(&ct, &bars, &st))) {
            link_state = (st == NifmInternetConnectionStatus_Connected) ? 2 : 1;
            if (ct == NifmInternetConnectionType_WiFi) {
                conn_type = 1;
                if (bars <= 3) wifi_bars = (u8)bars;
            } else if (ct == NifmInternetConnectionType_Ethernet) {
                conn_type = 2;
            }
            if (R_FAILED(nifmGetCurrentIpAddress(&ip))) ip = 0;
            if (ip == 0) link_state = 0;
            if (conn_type == 1 && g_lan_enabled && g_token_len > 0 && nonce) {
                NifmNetworkProfileData prof;
                memset(&prof, 0, sizeof prof);
                if (R_SUCCEEDED(nifmGetCurrentNetworkProfile(&prof))) {
                    size_t slen = prof.wireless_setting_data.ssid_len;
                    if (slen > 0 && slen <= 32) {
                        u8 msg[16 + 32];
                        memcpy(msg, "NXSSID01", 8);
                        memcpy(msg + 8, nonce, 8);
                        memcpy(msg + 16, prof.wireless_setting_data.ssid, slen);
                        u8 mac[SHA256_HASH_SIZE];
                        hmacSha256CalculateMac(mac, g_token, g_token_len, msg, 16 + slen);
                        memcpy(ssid_tag, mac, 8);
                        ssid_flags = 1;
                    }
                }
            }
        }
        nifmExit();
    }

    out[0] = g_lan_enabled;
    out[1] = (ip != 0 && link_state > 0) ? g_lan_listening : 0;
    memcpy(out + 2, &g_lan_port, 2);
    memcpy(out + 4, &ip, 4);
    out[8] = link_state;
    out[9] = conn_type;
    out[10] = wifi_bars;
    out[11] = ssid_flags;
    memcpy(out + 12, ssid_tag, 8);
    return 0;
}
