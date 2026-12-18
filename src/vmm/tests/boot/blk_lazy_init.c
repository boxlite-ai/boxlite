// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

/* Freestanding init for the deferred virtio-blk snapshot/restore E2E test:
 * 1. Mounts devtmpfs on /dev and sysfs on /sys.
 * 2. Verifies /sys/class/block/vda/size starts at 0 and reading sector 0 of
 *    /dev/vda fails (returns <= 0), then prints LAZY_READY.
 * 3. Polls /sys/class/block/vda/size until > 0.
 * 4. Reopens /dev/vda, reads the 8-byte label from sector 0 ("LAZY..."),
 *    writes a per-label marker to sector 1 + fsync, prints
 *    "LAZY_ATTACHED <label>", drains ttyS0, and restarts the machine. */

typedef unsigned char u8;
typedef unsigned long word;

#define O_RDONLY 0
#define O_RDWR 2
#define TCSBRK 0x5409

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
    call(1, 1, (long)text, (long)count, 0, 0, 0);
}

__attribute__((noreturn)) static void finish(const char *line, word count) {
    print(line, count);
    call(16, 1, TCSBRK, 1, 0, 0, 0);
    call(169, (long)0xfee1deadUL, 0x28121969L, 0x01234567L, 0, 0, 0);
    for (;;) call(34, 0, 0, 0, 0, 0, 0);
}

static word read_vda_sectors(void) {
    char buf[32];
    long fd = call(2, (long)"/sys/class/block/vda/size", O_RDONLY, 0, 0, 0, 0);
    if (fd < 0) finish("LAZY_FAIL size_open\n", 20);
    long n = call(0, fd, (long)buf, 31, 0, 0, 0);
    call(3, fd, 0, 0, 0, 0, 0);
    if (n <= 0) finish("LAZY_FAIL size_read\n", 20);
    word sectors = 0;
    int saw_digit = 0;
    for (long i = 0; i < n; i++) {
        char c = buf[i];
        if (c == '\n' || c == '\r') break;
        if (c < '0' || c > '9') finish("LAZY_FAIL size_parse\n", 21);
        sectors = sectors * 10 + (word)(c - '0');
        saw_digit = 1;
    }
    if (!saw_digit) finish("LAZY_FAIL size_empty\n", 21);
    return sectors;
}

static int pread_all(long fd, u8 *buf, word count, word offset) {
    word done = 0;
    while (done < count) {
        long n = call(17, fd, (long)(buf + done), (long)(count - done), (long)(offset + done), 0, 0);
        if (n <= 0) return -1;
        done += (word)n;
    }
    return 0;
}

static int pwrite_all(long fd, const u8 *buf, word count, word offset) {
    word done = 0;
    while (done < count) {
        long n = call(18, fd, (long)(buf + done), (long)(count - done), (long)(offset + done), 0, 0);
        if (n <= 0) return -1;
        done += (word)n;
    }
    return 0;
}

__attribute__((used, noreturn)) void run(void) {
    u8 sec0[512];
    u8 sec1[512];

    call(83, (long)"/dev", 0755, 0, 0, 0, 0);
    if (call(165, (long)"devtmpfs", (long)"/dev", (long)"devtmpfs", 0, 0, 0) < 0)
        finish("LAZY_FAIL mount_dev\n", 20);

    call(83, (long)"/sys", 0755, 0, 0, 0, 0);
    if (call(165, (long)"sysfs", (long)"/sys", (long)"sysfs", 0, 0, 0) < 0)
        finish("LAZY_FAIL mount_sys\n", 20);

    if (read_vda_sectors() != 0)
        finish("LAZY_FAIL init_size\n", 20);

    long init_fd = call(2, (long)"/dev/vda", O_RDWR, 0, 0, 0, 0);
    if (init_fd < 0)
        finish("LAZY_FAIL init_open\n", 20);
    long r = call(17, init_fd, (long)sec0, 512, 0, 0, 0);
    call(3, init_fd, 0, 0, 0, 0, 0);
    if (r > 0) finish("LAZY_FAIL init_read\n", 20);

    print("LAZY_READY\n", 11);
    call(16, 1, TCSBRK, 1, 0, 0, 0);

    word ts[2] = {0, 20000000}; /* 20 ms */
    word sectors = 0;
    for (int i = 0; i < 1500; i++) { /* at most 30 s */
        sectors = read_vda_sectors();
        if (sectors > 0) break;
        if ((i % 10) == 0) {
            print("LAZY_POLLING\n", 13);
        }
        call(35, (long)ts, 0, 0, 0, 0, 0);
    }
    if (sectors == 0) finish("LAZY_FAIL timeout\n", 18);

    long fd = call(2, (long)"/dev/vda", O_RDWR, 0, 0, 0, 0);
    if (fd < 0) finish("LAZY_FAIL open\n", 15);

    if (pread_all(fd, sec0, 512, 0) < 0)
        finish("LAZY_FAIL read0\n", 16);

    if (sec0[0] != 'L' || sec0[1] != 'A' || sec0[2] != 'Z' || sec0[3] != 'Y')
        finish("LAZY_FAIL label\n", 16);

    u8 fill = sec0[7];
    for (word i = 0; i < 512; i++) {
        sec1[i] = fill;
    }
    for (word i = 0; i < 8; i++) {
        sec1[i] = sec0[i];
    }

    if (pwrite_all(fd, sec1, 512, 512) < 0)
        finish("LAZY_FAIL write1\n", 17);
    if (call(74, fd, 0, 0, 0, 0, 0) < 0)
        finish("LAZY_FAIL fsync1\n", 17);
    call(3, fd, 0, 0, 0, 0, 0);

    char out[24];
    const char *prefix = "LAZY_ATTACHED ";
    for (int i = 0; i < 14; i++) out[i] = prefix[i];
    for (int i = 0; i < 8; i++) out[14 + i] = (char)sec0[i];
    out[22] = '\n';
    finish(out, 23);
}

__asm__(".global _start\n_start:\n xor %rbp,%rbp\n and $-16,%rsp\n call run\n");
