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
#define O_DIRECT 0x4000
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

static int eq_magic(const u8 *buf, const char *magic) {
    for (int i = 0; i < 8; i++) {
        if (buf[i] != (u8)magic[i]) return 0;
    }
    return 1;
}

static void put_le64(volatile u8 *dst, word val) {
    for (int b = 0; b < 8; b++) {
        dst[b] = (u8)((val >> (b * 8)) & 0xff);
    }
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

__attribute__((aligned(4096))) static u8 wbuf[4096];
__attribute__((aligned(4096))) static u8 rbuf[4096];

__attribute__((noreturn)) static void stress_worker(word worker_id) {
    long dfd = call(2, (long)"/dev/vda", O_RDWR | O_DIRECT, 0, 0, 0, 0);
    if (dfd < 0) finish("SNAP_FAIL open_direct\n", 22);

    const char *blk_magic = "STRBLK01";
    word offset = (1 + worker_id) * 4096;

    for (word seq = 1;; seq++) {
        for (int i = 0; i < 8; i++) {
            wbuf[i] = (u8)blk_magic[i];
        }
        put_le64(&wbuf[8], worker_id);
        put_le64(&wbuf[16], seq);
        fill_bytes(&wbuf[24], (u8)((seq + worker_id * 31) & 0xff), 4064);
        word csum = seq ^ (worker_id * 0x9e3779b97f4a7c15UL) ^ 0xa55a5aa55aa5a55aUL;
        put_le64(&wbuf[4088], csum);

        if (pwrite_all(dfd, wbuf, 4096, offset) < 0)
            finish("SNAP_FAIL write\n", 16);
        if (pread_all(dfd, rbuf, 4096, offset) < 0)
            finish("SNAP_FAIL read\n", 15);

        volatile const u8 *vr = rbuf;
        volatile const u8 *vw = wbuf;
        for (word i = 0; i < 4096; i++) {
            if (vr[i] != vw[i])
                finish("SNAP_FAIL cmp\n", 14);
        }

        if (seq == 1 || (seq & 63) == 0) {
            char line[64];
            const char *prefix = "STRESS ";
            word len = 0;
            for (int i = 0; i < 7; i++) {
                line[len++] = prefix[i];
            }
            len = append_uint(line, len, worker_id);
            line[len++] = ' ';
            len = append_uint(line, len, seq);
            line[len++] = '\n';
            print(line, len);
        }
    }
}

__attribute__((noreturn)) static void run_stress(void) {
    for (word worker_id = 0; worker_id < 4; worker_id++) {
        long pid = call(57, 0, 0, 0, 0, 0, 0);
        if (pid < 0) finish("SNAP_FAIL fork\n", 15);
        if (pid == 0) stress_worker(worker_id);
    }
    for (;;) call(34, 0, 0, 0, 0, 0, 0);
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
    if (eq_magic(sec0, "BLKSTR01")) {
        call(3, fd, 0, 0, 0, 0, 0);
        run_stress();
    }
    if (!eq_magic(sec0, "BLKEXP01"))
        finish("SNAP_FAIL magic\n", 16);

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
