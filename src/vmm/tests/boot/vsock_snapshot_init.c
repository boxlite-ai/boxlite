// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

/* Freestanding init for the virtio-vsock snapshot/restore E2E test.
 * 1. Listens on guest port 2695 and connects a blocking stream to host port
 *    2696, where the host echoes bytes.
 * 2. Loops tick = 1..=30 (100 ms each): sends "PING <tick>", reads the echo
 *    back, and prints SNAP_TICK <tick> on the serial console.
 * 3. From tick 5 it also holds a non-blocking connect to host port 2697, and
 *    keeps the first host connection to 2695 open (SNAP_HOST_ACCEPTED).
 * 4. A reset or EOF from the host closes a flow with a marker: SNAP_RESET
 *    (main flow, then reconnect), SNAP_CONNECT_RESET or SNAP_CONNECT_EOF
 *    (non-blocking connect), SNAP_HOST_RESET or SNAP_HOST_CLOSED (host
 *    connection). After 30 ticks it prints SNAP_DONE and restarts. */

typedef unsigned long word;

#define TCSBRK 0x5409
#define AF_VSOCK 40
#define SOCK_STREAM 1
#define SOCK_NONBLOCK 0x800
#define SOL_SOCKET 1
#define SO_ERROR 4
#define EINPROGRESS 115
#define ECONNRESET 104

struct sockaddr_vm {
    unsigned short family;
    unsigned short reserved;
    unsigned int port;
    unsigned int cid;
    unsigned char zero[4];
};

static long call(long n, long a, long b, long c, long d, long e, long f) {
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = f;
    long result;
    __asm__ volatile("syscall"
                     : "=a"(result)
                     : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
                     : "rcx", "r11", "memory");
    return result;
}

static void print(const char *text, word count) {
    word done = 0;
    while (done < count) {
        long n = call(1, 1, (long)(text + done), (long)(count - done), 0, 0, 0);
        if (n <= 0) call(60, 1, 0, 0, 0, 0, 0);
        done += (word)n;
    }
}

static word append_text(char *dst, word pos, const char *text, word len) {
    for (word i = 0; i < len; i++) {
        dst[pos++] = text[i];
    }
    return pos;
}

static word append_uint(char *dst, word pos, word val) {
    char tmp[24];
    word n = 0;
    if (val == 0) {
        tmp[n++] = '0';
    } else {
        while (val > 0) {
            tmp[n++] = (char)('0' + (val % 10));
            val /= 10;
        }
    }
    while (n > 0) {
        dst[pos++] = tmp[--n];
    }
    return pos;
}

__attribute__((noreturn)) static void restart(void) {
    call(16, 1, TCSBRK, 1, 0, 0, 0);
    call(169, (long)0xfee1deadUL, 0x28121969L, 0x01234567L, 0, 0, 0);
    for (;;) call(34, 0, 0, 0, 0, 0, 0);
}

__attribute__((noreturn)) static void finish(const char *line, word count) {
    print(line, count);
    restart();
}

static int same(const char *a, const char *b, word count) {
    for (word i = 0; i < count; i++) {
        if (a[i] != b[i]) return 0;
    }
    return 1;
}

static long vsock_socket(int flags) {
    return call(41, AF_VSOCK, SOCK_STREAM | flags, 0, 0, 0, 0);
}

static long vsock_connect(long fd, unsigned int port) {
    struct sockaddr_vm addr;
    addr.family = AF_VSOCK;
    addr.reserved = 0;
    addr.port = port;
    addr.cid = 2; /* VMADDR_CID_HOST */
    for (int i = 0; i < 4; i++) addr.zero[i] = 0;
    return call(42, fd, (long)&addr, (long)sizeof(addr), 0, 0, 0);
}

/* Returns a connected blocking stream to the host, or -1. */
static long vsock_stream(unsigned int port) {
    long fd = vsock_socket(0);
    if (fd < 0) return -1;
    if (vsock_connect(fd, port) < 0) {
        call(3, fd, 0, 0, 0, 0, 0);
        return -1;
    }
    return fd;
}

static long vsock_listen(unsigned int port) {
    long fd = vsock_socket(SOCK_NONBLOCK);
    if (fd < 0) return -1;
    struct sockaddr_vm addr;
    addr.family = AF_VSOCK;
    addr.reserved = 0;
    addr.port = port;
    addr.cid = 0xffffffffUL; /* VMADDR_CID_ANY */
    for (int i = 0; i < 4; i++) addr.zero[i] = 0;
    if (call(49, fd, (long)&addr, (long)sizeof(addr), 0, 0, 0) < 0 ||
        call(50, fd, 8, 0, 0, 0, 0) < 0) {
        call(3, fd, 0, 0, 0, 0, 0);
        return -1;
    }
    return fd;
}

/* Reads exactly count bytes; returns 0, or -1 on reset, EOF or error. */
static int read_all(long fd, char *buf, word count) {
    word done = 0;
    while (done < count) {
        long n = call(45, fd, (long)(buf + done), (long)(count - done), 0, 0, 0);
        if (n <= 0) return -1;
        done += (word)n;
    }
    return 0;
}

/* Reports how the non-blocking connect ends: reset or EOF. A pending or
 * idle established socket stays. */
static void check_pending(long *pending) {
    if (*pending < 0) return;
    int error = 0;
    word len = sizeof(error);
    if (call(55, *pending, SOL_SOCKET, SO_ERROR, (long)&error, (long)&len, 0) < 0) return;
    if (error == ECONNRESET) {
        call(3, *pending, 0, 0, 0, 0, 0);
        *pending = -1;
        print("SNAP_CONNECT_RESET\n", 19);
        return;
    }
    if (error != 0) return;
    char byte;
    long n = call(45, *pending, (long)&byte, 1, 0, 0, 0);
    if (n == 0 || n == -ECONNRESET) {
        call(3, *pending, 0, 0, 0, 0, 0);
        *pending = -1;
        if (n == 0) {
            print("SNAP_CONNECT_EOF\n", 17);
        } else {
            print("SNAP_CONNECT_RESET\n", 19);
        }
    }
}

/* Accepts the first host connection to the listen port and keeps it until the
 * host resets or closes it. */
static void check_host(long listen_fd, long *host_fd) {
    if (*host_fd < 0) {
        *host_fd = call(288, listen_fd, 0, 0, SOCK_NONBLOCK, 0, 0); /* accept4 */
        if (*host_fd < 0) return;
        print("SNAP_HOST_ACCEPTED\n", 19);
    }
    char byte;
    long n = call(45, *host_fd, (long)&byte, 1, 0, 0, 0);
    if (n > 0 || n == -11 /* EAGAIN */) return;
    call(3, *host_fd, 0, 0, 0, 0, 0);
    *host_fd = -1;
    if (n == 0) {
        print("SNAP_HOST_CLOSED\n", 17);
    } else {
        print("SNAP_HOST_RESET\n", 16);
    }
}

__attribute__((used, noreturn)) void run(void) {
    word ts[2] = {0, 100000000}; /* 100 ms */
    long listen_fd = vsock_listen(2695);
    if (listen_fd < 0) finish("SNAP_FAIL listen\n", 17);
    long fd = vsock_stream(2696);
    if (fd < 0) finish("SNAP_FAIL connect\n", 18);
    long pending = -1;
    long host_fd = -1;
    for (word tick = 1; tick <= 30; tick++) {
        call(35, (long)ts, 0, 0, 0, 0, 0);
        if (tick == 5) {
            pending = vsock_socket(SOCK_NONBLOCK);
            if (pending >= 0 && vsock_connect(pending, 2697) != -EINPROGRESS) {
                call(3, pending, 0, 0, 0, 0, 0);
                pending = -1;
            }
        }
        check_pending(&pending);
        check_host(listen_fd, &host_fd);

        char line[32];
        word len = append_text(line, 0, "PING ", 5);
        len = append_uint(line, len, tick);
        word remaining = len;
        while (remaining > 0) {
            long n = call(44, fd, (long)(line + (len - remaining)), (long)remaining, 0, 0, 0);
            if (n <= 0) break;
            remaining -= (word)n;
        }
        char echo[32];
        if (remaining > 0 || read_all(fd, echo, len) < 0 || !same(echo, line, len)) {
            call(3, fd, 0, 0, 0, 0, 0);
            print("SNAP_RESET\n", 11);
            fd = vsock_stream(2696);
            if (fd < 0) finish("SNAP_FAIL reconnect\n", 20);
            continue;
        }
        len = append_text(line, 0, "SNAP_TICK ", 10);
        len = append_uint(line, len, tick);
        line[len++] = '\n';
        print(line, len);
    }
    call(3, fd, 0, 0, 0, 0, 0);
    finish("SNAP_DONE\n", 10);
}

__asm__(".global _start\n_start:\n xor %rbp,%rbp\n and $-16,%rsp\n call run\n");
