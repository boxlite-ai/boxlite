// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

/* Freestanding init for the virtio-net snapshot/restore E2E test:
 * 1. Reads "boxlite.port=<n>" from the kernel command line (procfs).
 * 2. Configures eth0 as 192.168.127.2/24 and brings it up through ioctl.
 * 3. Loops tick = 1..=30 (100 ms each): sends "PING <tick>" over UDP to
 *    192.168.127.3, which gvproxy maps to the host's 127.0.0.1, reads the echo
 *    back, and prints SNAP_TICK <tick> on the serial console.
 * 4. After 30 ticks it prints SNAP_DONE and restarts. */

typedef unsigned long word;

#define TCSBRK 0x5409
#define AF_INET 2
#define SOCK_DGRAM 2
#define O_RDONLY 0
#define IFF_UP 0x1
#define SIOCGIFFLAGS 0x8913
#define SIOCSIFFLAGS 0x8914
#define SIOCSIFADDR 0x8916
#define SIOCSIFNETMASK 0x891c
#define SOL_SOCKET 1
#define SO_RCVTIMEO 20

struct sockaddr_in {
    unsigned short family;
    unsigned short port;
    unsigned int addr;
    unsigned char zero[8];
};

struct ifreq {
    char name[16];
    union {
        struct sockaddr_in addr;
        char pad[24];
        short flags;
    } data;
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

__attribute__((noreturn)) static void finish(const char *line, word count) {
    print(line, count);
    call(16, 1, TCSBRK, 1, 0, 0, 0);
    call(169, (long)0xfee1deadUL, 0x28121969L, 0x01234567L, 0, 0, 0);
    for (;;) call(34, 0, 0, 0, 0, 0, 0);
}

static unsigned int ip(unsigned char a, unsigned char b, unsigned char c, unsigned char d) {
    return (unsigned int)a | ((unsigned int)b << 8) | ((unsigned int)c << 16) | ((unsigned int)d << 24);
}

/* Returns the value of "boxlite.port=" in /proc/cmdline, or 0. */
static word host_port(void) {
    call(83, (long)"/proc", 0555, 0, 0, 0, 0);
    call(165, (long)"proc", (long)"/proc", (long)"proc", 0, 0, 0);
    long fd = call(2, (long)"/proc/cmdline", O_RDONLY, 0, 0, 0, 0);
    if (fd < 0) return 0;
    char buffer[2048];
    long count = call(0, fd, (long)buffer, sizeof(buffer), 0, 0, 0);
    call(3, fd, 0, 0, 0, 0, 0);
    if (count <= 0) return 0;
    const char *key = "boxlite.port=";
    for (long i = 0; i + 13 < count; i++) {
        int match = 1;
        for (int k = 0; k < 13; k++) {
            if (buffer[i + k] != key[k]) {
                match = 0;
                break;
            }
        }
        if (!match) continue;
        word value = 0;
        for (long j = i + 13; j < count && buffer[j] >= '0' && buffer[j] <= '9'; j++) {
            value = value * 10 + (word)(buffer[j] - '0');
        }
        return value;
    }
    return 0;
}

static int configure_eth0(void) {
    long fd = call(41, AF_INET, SOCK_DGRAM, 0, 0, 0, 0);
    if (fd < 0) return -1;
    struct ifreq ifr;
    for (int i = 0; i < 16; i++) ifr.name[i] = 0;
    ifr.name[0] = 'e'; ifr.name[1] = 't'; ifr.name[2] = 'h'; ifr.name[3] = '0';
    for (int i = 0; i < 24; i++) ifr.data.pad[i] = 0;
    ifr.data.addr.family = AF_INET;
    ifr.data.addr.addr = ip(192, 168, 127, 2);
    if (call(16, fd, SIOCSIFADDR, (long)&ifr, 0, 0, 0) < 0) return -1;
    for (int i = 0; i < 24; i++) ifr.data.pad[i] = 0;
    ifr.data.addr.family = AF_INET;
    ifr.data.addr.addr = ip(255, 255, 255, 0);
    if (call(16, fd, SIOCSIFNETMASK, (long)&ifr, 0, 0, 0) < 0) return -1;
    for (int i = 0; i < 24; i++) ifr.data.pad[i] = 0;
    if (call(16, fd, SIOCGIFFLAGS, (long)&ifr, 0, 0, 0) < 0) return -1;
    short flags = ifr.data.flags | IFF_UP;
    for (int i = 0; i < 24; i++) ifr.data.pad[i] = 0;
    ifr.data.flags = flags;
    if (call(16, fd, SIOCSIFFLAGS, (long)&ifr, 0, 0, 0) < 0) return -1;
    call(3, fd, 0, 0, 0, 0, 0);
    return 0;
}

__attribute__((used, noreturn)) void run(void) {
    word ts[2] = {0, 100000000}; /* 100 ms */
    word port = host_port();
    if (port == 0) finish("SNAP_FAIL cmdline\n", 18);
    if (configure_eth0() < 0) finish("SNAP_FAIL eth0\n", 15);

    long fd = call(41, AF_INET, SOCK_DGRAM, 0, 0, 0, 0);
    if (fd < 0) finish("SNAP_FAIL socket\n", 17);
    word timeout[2] = {5, 0}; /* five seconds */
    if (call(54, fd, SOL_SOCKET, SO_RCVTIMEO, (long)timeout, sizeof(timeout), 0) < 0)
        finish("SNAP_FAIL timeout\n", 18);
    struct sockaddr_in server;
    server.family = AF_INET;
    server.port = ((port & 0xff) << 8) | ((port >> 8) & 0xff); /* network order */
    server.addr = ip(192, 168, 127, 3);
    for (int i = 0; i < 8; i++) server.zero[i] = 0;

    for (word tick = 1; tick <= 30; tick++) {
        call(35, (long)ts, 0, 0, 0, 0, 0);
        char line[32];
        word len = append_text(line, 0, "PING ", 5);
        len = append_uint(line, len, tick);
        if (call(44, fd, (long)line, (long)len, 0, (long)&server, sizeof(server)) != (long)len)
            finish("SNAP_FAIL send\n", 15);
        char echo[32];
        long count = call(45, fd, (long)echo, sizeof(echo), 0, 0, 0);
        if (count != (long)len) finish("SNAP_FAIL echo\n", 15);
        for (word i = 0; i < len; i++) {
            if (echo[i] != line[i]) finish("SNAP_FAIL echo\n", 15);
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
