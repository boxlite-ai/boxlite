// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

/* Freestanding init for the virtio-fs snapshot/restore E2E test:
 * 1. Creates /mnt, mounts the "snapfs" tag there and opens three handles it
 *    never closes: /mnt/shared/journal (O_RDWR), /mnt/shared/held (O_RDONLY)
 *    and /mnt/shared (O_RDONLY | O_DIRECTORY). It stats 300 files and keeps
 *    240 of them open, so the saved session is larger than the transport's
 *    4096-byte envelope. It writes "PHASE1\n" at journal offset 0, fsyncs,
 *    checks held against the host content and reads the directory once.
 *    Prints SNAP_PHASE1_OK.
 * 2. Loops tick = 1..=30 (100 ms each): writes the tick to journal offset
 *    4096, fsyncs, reads it back, re-reads held, tries to read
 *    /mnt/mount-1/note and prints SNAP_TICK <tick> hot=<0|1>. The host
 *    registers mount-1 after the first tick; hot stays 0 until the note reads
 *    back, and any later failure ends the loop.
 * 3. Rewinds the directory handle and enumerates it once more, prints
 *    SNAP_DONE, drains ttyS0 and restarts the machine.
 * Any failed step prints SNAP_FAIL <step> and exits. */

typedef unsigned char u8;
typedef unsigned long word;

#define O_RDONLY 0
#define O_RDWR 2
#define O_DIRECTORY 0x10000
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

static int same(const u8 *a, const u8 *b, word count) {
    for (word i = 0; i < count; i++) {
        if (a[i] != b[i]) return 0;
    }
    return 1;
}

/* "host-held\n" followed by zero padding: the content the host wrote. */
static const u8 HELD[64] = {
    'h', 'o', 's', 't', '-', 'h', 'e', 'l', 'd', '\n',
};

/* "note\n": the content the host writes below mount-1. */
static const u8 NOTE[5] = {
    'n', 'o', 't', 'e', '\n',
};

static void put_le64(u8 *dst, word val) {
    for (int b = 0; b < 8; b++) {
        dst[b] = (u8)((val >> (b * 8)) & 0xff);
    }
}

static word get_le64(const u8 *src) {
    word val = 0;
    for (int b = 0; b < 8; b++) {
        val |= (word)src[b] << (b * 8);
    }
    return val;
}

/* Names f000..f299 below the share. */
static void file_name(char *name, word index) {
    name[0] = 'f';
    name[1] = (char)('0' + (index / 100) % 10);
    name[2] = (char)('0' + (index / 10) % 10);
    name[3] = (char)('0' + index % 10);
    name[4] = 0;
}

__attribute__((aligned(4096))) static u8 dirents[4096];
static u8 statbuf[144];

/* Open read-only descriptors on f000..f239: a FUSE open holds its node until
 * release, so the saved session is large whatever the guest's dcache keeps. */
static long pinned[240];

__attribute__((used, noreturn)) void run(void) {
    u8 held[64];
    u8 tick[8];
    u8 back[8];
    word hot_seen = 0;

    call(83, (long)"/mnt", 0755, 0, 0, 0, 0);
    if (call(165, (long)"snapfs", (long)"/mnt", (long)"virtiofs", 0, 0, 0) < 0)
        finish("SNAP_FAIL mount\n", 16);

    long journal = call(2, (long)"/mnt/shared/journal", O_RDWR, 0, 0, 0, 0);
    if (journal < 0) finish("SNAP_FAIL open_journal\n", 22);
    long held_fd = call(2, (long)"/mnt/shared/held", O_RDONLY, 0, 0, 0, 0);
    if (held_fd < 0) finish("SNAP_FAIL open_held\n", 19);
    long dir = call(2, (long)"/mnt/shared", O_RDONLY | O_DIRECTORY, 0, 0, 0, 0);
    if (dir < 0) finish("SNAP_FAIL open_dir\n", 18);

    for (word i = 0; i < 300; i++) {
        char path[] = "/mnt/shared/f000";
        file_name(path + 12, i);
        if (call(4, (long)path, (long)statbuf, 0, 0, 0, 0) < 0)
            finish("SNAP_FAIL stat\n", 15);
        if (i < 240) {
            pinned[i] = call(2, (long)path, O_RDONLY, 0, 0, 0, 0);
            if (pinned[i] < 0) finish("SNAP_FAIL pin\n", 14);
        }
    }

    if (pwrite_all(journal, (const u8 *)"PHASE1\n", 7, 0) < 0)
        finish("SNAP_FAIL write_phase1\n", 22);
    if (call(74, journal, 0, 0, 0, 0, 0) < 0)
        finish("SNAP_FAIL fsync_phase1\n", 22);

    if (pread_all(held_fd, held, sizeof(held), 0) < 0)
        finish("SNAP_FAIL read_held\n", 19);
    if (!same(held, HELD, sizeof(held)))
        finish("SNAP_FAIL held_content\n", 22);

    if (call(217, dir, (long)dirents, sizeof(dirents), 0, 0, 0) <= 0)
        finish("SNAP_FAIL getdents\n", 18);

    print("SNAP_PHASE1_OK\n", 15);
    call(16, 1, TCSBRK, 1, 0, 0, 0);

    word ts[2] = {0, 100000000}; /* 100 ms */
    for (word tick_no = 1; tick_no <= 30; tick_no++) {
        call(35, (long)ts, 0, 0, 0, 0, 0);

        put_le64(tick, tick_no);
        if (pwrite_all(journal, tick, sizeof(tick), 4096) < 0)
            finish("SNAP_FAIL write_tick\n", 20);
        if (call(74, journal, 0, 0, 0, 0, 0) < 0)
            finish("SNAP_FAIL fsync_tick\n", 20);

        if (pread_all(journal, back, sizeof(back), 4096) < 0)
            finish("SNAP_FAIL read_tick\n", 19);
        if (get_le64(back) != tick_no)
            finish("SNAP_FAIL tick_content\n", 22);

        if (pread_all(held_fd, held, sizeof(held), 0) < 0)
            finish("SNAP_FAIL reread_held\n", 21);
        if (!same(held, HELD, sizeof(held)))
            finish("SNAP_FAIL held_again\n", 21);

        /* mount-1 appears while the VM runs. Until its note reads back the
         * tick reports hot=0; after that, any failure is fatal. */
        word hot = 0;
        long note_fd = call(2, (long)"/mnt/mount-1/note", O_RDONLY, 0, 0, 0, 0);
        if (note_fd >= 0) {
            u8 note[sizeof(NOTE)];
            int ok = pread_all(note_fd, note, sizeof(note), 0) == 0 &&
                     same(note, NOTE, sizeof(note));
            call(3, note_fd, 0, 0, 0, 0, 0);
            if (ok) {
                hot = 1;
                hot_seen = 1;
            } else if (hot_seen) {
                finish("SNAP_FAIL note_content\n", 23);
            }
        } else if (hot_seen) {
            finish("SNAP_FAIL open_note\n", 20);
        }

        print("SNAP_TICK ", 10);
        print_uint(tick_no);
        print(" hot=", 5);
        print_uint(hot);
        print("\n", 1);
    }

    /* A restored directory handle answers a non-zero offset with ESTALE
     * until a read from offset zero restarts it. */
    if (call(8, dir, 0, 0, 0, 0, 0) < 0)
        finish("SNAP_FAIL rewind_dir\n", 21);
    if (call(217, dir, (long)dirents, sizeof(dirents), 0, 0, 0) <= 0)
        finish("SNAP_FAIL getdents_again\n", 24);

    finish("SNAP_DONE\n", 10);
}

__asm__(".global _start\n_start:\n xor %rbp,%rbp\n and $-16,%rsp\n call run\n");
