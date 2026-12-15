// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

/* Freestanding init for the virtio-console snapshot/restore E2E test:
 * 1. With console=hvc0, every line it prints crosses the virtio-console TX
 *    queue and reaches the host console sink.
 * 2. Loops tick = 1..=30 (100 ms each) and prints SNAP_TICK <tick>.
 * 3. Prints SNAP_DONE and restarts the machine. */

typedef unsigned long word;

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
    word done = 0;
    while (done < count) {
        long n = call(1, 1, (long)(text + done), (long)(count - done), 0, 0, 0);
        if (n <= 0) call(60, 1, 0, 0, 0, 0, 0);
        done += (word)n;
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

__attribute__((noreturn)) static void finish(void) {
    print("SNAP_DONE\n", 10);
    call(16, 1, TCSBRK, 1, 0, 0, 0);
    call(169, (long)0xfee1deadUL, 0x28121969L, 0x01234567L, 0, 0, 0);
    for (;;) call(34, 0, 0, 0, 0, 0, 0);
}

__attribute__((used, noreturn)) void run(void) {
    word ts[2] = {0, 100000000}; /* 100 ms */
    for (word tick = 1; tick <= 30; tick++) {
        call(35, (long)ts, 0, 0, 0, 0, 0);
        char line[24];
        const char *prefix = "SNAP_TICK ";
        word len = 0;
        for (int i = 0; i < 10; i++) {
            line[len++] = prefix[i];
        }
        len = append_uint(line, len, tick);
        line[len++] = '\n';
        print(line, len);
    }
    finish();
}

__asm__(".global _start\n_start:\n xor %rbp,%rbp\n and $-16,%rsp\n call run\n");
