// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

/* Freestanding init for the virtio-blk snapshot/restore E2E test:
 * 1. Mounts devtmpfs on /dev and opens /dev/vda.
 * 2. Verifies sector 0 magic "BLKEXP01", writes 0x5A to sector 1 + fsync,
 *    and prints SNAP_PHASE1_OK.
 * 3. Loops tick = 1..=30 (100 ms each): writes tick + check byte to sector 2,
 *    fsyncs, flushes the block page cache via BLKFLSBUF (0x1261), reads back
 *    sectors 1 and 2, verifies them, and prints SNAP_TICK <tick>.
 * 4. Reads /dev/rtc0 via RTC_RD_TIME, prints SNAP_DONE, drains ttyS0, and
 *    restarts the machine. */

typedef unsigned char u8;
typedef unsigned long word;

#define O_RDONLY 0
#define O_RDWR 2
#define TCSBRK 0x5409
#define BLKFLSBUF 0x1261
#define RTC_RD_TIME 0x80247009UL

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

static void print_uint(word val) {
    char buf[24];
    word i = sizeof(buf);
    if (val == 0) {
        buf[--i] = '0';
    } else {
        while (val > 0) {
            buf[--i] = (char)('0' + (val % 10));
            val /= 10;
        }
    }
    print(&buf[i], sizeof(buf) - i);
}

__attribute__((noreturn)) static void finish(const char *line, word count) {
    print(line, count);
    call(16, 1, TCSBRK, 1, 0, 0, 0);
    call(169, (long)0xfee1deadUL, 0x28121969L, 0x01234567L, 0, 0, 0);
    for (;;) call(34, 0, 0, 0, 0, 0, 0);
}

static void fill_bytes(volatile u8 *dst, u8 value, word count) {
    for (word i = 0; i < count; i++) {
        dst[i] = value;
    }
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
    u8 sec2[512];
    u8 read1[512];
    u8 read2[512];

    call(83, (long)"/dev", 0755, 0, 0, 0, 0);
    if (call(165, (long)"devtmpfs", (long)"/dev", (long)"devtmpfs", 0, 0, 0) < 0)
        finish("SNAP_FAIL mount\n", 16);

    long fd = call(2, (long)"/dev/vda", O_RDWR, 0, 0, 0, 0);
    if (fd < 0) finish("SNAP_FAIL open\n", 15);

    if (pread_all(fd, sec0, 512, 0) < 0)
        finish("SNAP_FAIL read0\n", 16);
    const char *magic = "BLKEXP01";
    for (int i = 0; i < 8; i++) {
        if (sec0[i] != (u8)magic[i])
            finish("SNAP_FAIL magic\n", 16);
    }

    fill_bytes(sec1, 0x5a, sizeof(sec1));
    if (pwrite_all(fd, sec1, 512, 512) < 0)
        finish("SNAP_FAIL write1\n", 17);
    if (call(74, fd, 0, 0, 0, 0, 0) < 0)
        finish("SNAP_FAIL fsync1\n", 17);

    print("SNAP_PHASE1_OK\n", 15);
    call(16, 1, TCSBRK, 1, 0, 0, 0);

    word ts[2] = {0, 100000000}; /* 100 ms */
    for (word tick = 1; tick <= 30; tick++) {
        call(35, (long)ts, 0, 0, 0, 0, 0);

        fill_bytes(sec2, 0, sizeof(sec2));
        for (int b = 0; b < 8; b++) {
            sec2[b] = (u8)((tick >> (b * 8)) & 0xff);
        }
        sec2[8] = (u8)(tick ^ 0xa5);

        if (pwrite_all(fd, sec2, 512, 1024) < 0)
            finish("SNAP_FAIL write2\n", 17);
        if (call(74, fd, 0, 0, 0, 0, 0) < 0)
            finish("SNAP_FAIL fsync2\n", 17);
        if (call(16, fd, BLKFLSBUF, 0, 0, 0, 0) < 0)
            finish("SNAP_FAIL flsbuf\n", 17);

        if (pread_all(fd, read1, 512, 512) < 0)
            finish("SNAP_FAIL read1\n", 16);
        for (int i = 0; i < 512; i++) {
            if (read1[i] != 0x5a)
                finish("SNAP_FAIL cmp1\n", 15);
        }

        if (pread_all(fd, read2, 512, 1024) < 0)
            finish("SNAP_FAIL read2\n", 16);
        word got = 0;
        for (int b = 0; b < 8; b++) {
            got |= ((word)read2[b]) << (b * 8);
        }
        if (got != tick || read2[8] != (u8)(tick ^ 0xa5))
            finish("SNAP_FAIL cmp2\n", 15);

        print("SNAP_TICK ", 10);
        print_uint(tick);
        print("\n", 1);
    }

    int rtc_time[9];
    long rtc_fd = call(2, (long)"/dev/rtc0", O_RDONLY, 0, 0, 0, 0);
    if (rtc_fd < 0)
        finish("SNAP_FAIL rtc_open\n", 19);
    if (call(16, rtc_fd, (long)RTC_RD_TIME, (long)rtc_time, 0, 0, 0) < 0)
        finish("SNAP_FAIL rtc_ioctl\n", 20);
    call(3, rtc_fd, 0, 0, 0, 0, 0);

    call(3, fd, 0, 0, 0, 0, 0);
    finish("SNAP_DONE\n", 10);
}

__asm__(".global _start\n_start:\n xor %rbp,%rbp\n and $-16,%rsp\n call run\n");
