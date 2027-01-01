// Shared LAN HTTP/auth/CIDR helpers compiled into switch/lan.c, e2e_server.c, and C unit tests.
#ifndef NX_LAN_PROTO_H
#define NX_LAN_PROTO_H

#include <errno.h>
#include <poll.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

typedef struct {
    int fd;
    char hdr[1024];
    size_t pos;
    int64_t deadline;
} NxCand;

static inline void nx_cand_close(NxCand *c) {
    if (c->fd >= 0) {
        close(c->fd);
        c->fd = -1;
    }
    c->pos = 0;
    c->deadline = 0;
}

// Read available non-blocking header bytes up to \r\n\r\n without blocking the active session.
// Returns: 0 = need more bytes, 1 = complete headers in c->hdr, -1 = error/NUL/EOF/overflow.
static inline int nx_cand_step(NxCand *c) {
    while (c->pos + 1 < sizeof c->hdr) {
        char ch = 0;
        ssize_t n = recv(c->fd, &ch, 1, MSG_DONTWAIT);
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) return 0;
            return -1;
        }
        if (n == 0 || ch == '\0') return -1;
        c->hdr[c->pos++] = ch;
        c->hdr[c->pos] = '\0';
        if (c->pos >= 4 && c->hdr[c->pos - 4] == '\r' && c->hdr[c->pos - 3] == '\n' &&
            c->hdr[c->pos - 2] == '\r' && c->hdr[c->pos - 1] == '\n') {
            return 1;
        }
    }
    return -1;
}

static inline void nx_send_http_nowait(int fd, const char *status, const char *body) {
    char resp[512];
    int blen = body ? (int)strlen(body) : 0;
    int n = snprintf(resp, sizeof resp,
        "HTTP/1.1 %s\r\nContent-Type: application/json\r\nContent-Length: %d\r\nConnection: close\r\n\r\n%s",
        status, blen, body ? body : "");
    if (n > 0 && n < (int)sizeof resp) {
        (void)send(fd, resp, (size_t)n, MSG_DONTWAIT);
    }
}

static inline int64_t nx_mono_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static inline bool nx_is_private_ipv4(uint32_t ip) {
    // RFC1918 only: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16.
    return ((ip & 0xff000000u) == 0x0a000000u) ||
           ((ip & 0xfff00000u) == 0xac100000u) ||
           ((ip & 0xffff0000u) == 0xc0a80000u);
}

static inline bool nx_parse_u8_dec(const char **p, unsigned *out) {
    const char *s = *p;
    if (*s < '0' || *s > '9') return false;
    unsigned v = 0;
    int digits = 0;
    while (*s >= '0' && *s <= '9') {
        if (++digits > 3) return false;
        v = v * 10u + (unsigned)(*s++ - '0');
    }
    if (v > 255u) return false;
    *p = s;
    *out = v;
    return true;
}

static inline bool nx_parse_cidr(const char *s, uint32_t *net_out, uint32_t *mask_out) {
    if (!s) return false;
    unsigned oct[4], prefix = 0;
    const char *p = s;
    for (int i = 0; i < 4; ++i) {
        if (!nx_parse_u8_dec(&p, &oct[i])) return false;
        if (i < 3) {
            if (*p++ != '.') return false;
        } else if (*p++ != '/') {
            return false;
        }
    }
    if (!nx_parse_u8_dec(&p, &prefix) || *p != '\0' || prefix < 8 || prefix > 32) return false;
    uint32_t ip = (oct[0] << 24) | (oct[1] << 16) | (oct[2] << 8) | oct[3];
    uint32_t mask = prefix == 32 ? 0xffffffffu : (~0u << (32 - prefix));
    uint32_t net = ip & mask;
    if (!nx_is_private_ipv4(net) || !nx_is_private_ipv4(net | ~mask)) return false;
    *net_out = net;
    *mask_out = mask;
    return true;
}

static inline bool nx_parse_port(const char *s, uint16_t *out) {
    if (!s || s[0] < '0' || s[0] > '9') return false;
    char *end = NULL;
    long v = strtol(s, &end, 10);
    if (!end || *end != '\0' || v < 1024 || v > 65535) return false;
    *out = (uint16_t)v;
    return true;
}

static inline bool nx_valid_token(const char *s, size_t n) {
    if (!s || n < 16 || n > 67) return false;
    for (size_t i = 0; i < n; ++i) {
        unsigned char c = (unsigned char)s[i];
        if (c < 0x21 || c > 0x7e) return false;
    }
    return true;
}

static inline bool nx_const_time_eq(const char *a, size_t alen, const char *b, size_t blen) {
    volatile uint8_t diff = (alen != blen) ? 1u : 0u;
    for (size_t i = 0; i < blen; ++i) {
        uint8_t ca = i < alen ? (uint8_t)a[i] : 0u;
        diff |= (uint8_t)(ca ^ (uint8_t)b[i]);
    }
    return diff == 0 && alen == blen;
}

static inline bool nx_check_request_line(const char *hdr, const char *method_path) {
    size_t n = strlen(method_path);
    if (strncmp(hdr, method_path, n) != 0) return false;
    const char *rest = hdr + n;
    return strncmp(rest, " HTTP/1.1\r\n", 11) == 0 || strncmp(rest, " HTTP/1.0\r\n", 11) == 0;
}

static inline bool nx_check_bearer_auth(const char *headers, const char *tok, size_t tok_len) {
    if (!headers || !tok || !tok_len) return false;
    const char *p = strstr(headers, "\r\n");
    if (!p) return false;
    p += 2;
    bool seen_auth = false;
    bool matched = false;
    while (*p && !(p[0] == '\r' && p[1] == '\n')) {
        const char *eol = strstr(p, "\r\n");
        if (!eol) return false;
        if ((size_t)(eol - p) >= 14 && !strncasecmp(p, "Authorization:", 14)) {
            // Reject duplicate Authorization headers to avoid proxy/parser ambiguity.
            if (seen_auth) return false;
            seen_auth = true;
            const char *v = p + 14;
            while (v < eol && (*v == ' ' || *v == '\t')) v++;
            if ((size_t)(eol - v) > 7 && !strncasecmp(v, "Bearer ", 7)) {
                v += 7;
                while (v < eol && (*v == ' ' || *v == '\t')) v++;
                const char *end = eol;
                while (end > v && (end[-1] == ' ' || end[-1] == '\t')) end--;
                matched = nx_const_time_eq(v, (size_t)(end - v), tok, tok_len);
            }
        }
        p = eol + 2;
    }
    return p[0] == '\r' && p[1] == '\n' && seen_auth && matched;
}

static inline bool nx_send_all_timeout(int fd, const void *buf, size_t len, int timeout_ms) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t sent = 0;
    int64_t deadline = nx_mono_ms() + timeout_ms;
    while (sent < len) {
        int64_t left = deadline - nx_mono_ms();
        if (left <= 0) return false;
        struct pollfd pfd = {fd, POLLOUT, 0};
        int r = poll(&pfd, 1, (int)left);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0 || (pfd.revents & (POLLERR | POLLHUP | POLLNVAL))) return false;
        ssize_t w = send(fd, p + sent, len - sent, 0);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) return false;
        sent += (size_t)w;
    }
    return true;
}

// Read HTTP headers strictly up to \r\n\r\n with a hard wall-clock deadline.
// Reading 1 byte at a time guarantees framed session bytes after \r\n\r\n are never consumed.
static inline bool nx_recv_http_headers(
    int fd,
    char *buf,
    size_t cap,
    int timeout_ms,
    int udp_fd,
    void (*on_udp)(int)
) {
    size_t pos = 0;
    int64_t deadline = nx_mono_ms() + timeout_ms;
    while (pos + 1 < cap) {
        int64_t left = deadline - nx_mono_ms();
        if (left <= 0) return false;
        struct pollfd fds[2];
        nfds_t nfds = 1;
        fds[0].fd = fd;
        fds[0].events = POLLIN;
        fds[0].revents = 0;
        if (udp_fd >= 0 && on_udp) {
            fds[1].fd = udp_fd;
            fds[1].events = POLLIN;
            fds[1].revents = 0;
            nfds = 2;
        }
        int r = poll(fds, nfds, (int)left);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) return false;
        if (nfds == 2 && (fds[1].revents & POLLIN)) on_udp(udp_fd);
        if (fds[0].revents & POLLNVAL) return false;
        if (!(fds[0].revents & (POLLIN | POLLHUP | POLLERR))) continue;
        char c = 0;
        ssize_t n = recv(fd, &c, 1, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0 || c == '\0') return false;
        buf[pos++] = c;
        buf[pos] = '\0';
        if (pos >= 4 && buf[pos - 4] == '\r' && buf[pos - 3] == '\n' &&
            buf[pos - 2] == '\r' && buf[pos - 1] == '\n') {
            return true;
        }
    }
    return false;
}

#endif
