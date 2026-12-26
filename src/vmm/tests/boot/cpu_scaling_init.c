// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

#include <errno.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <linux/vm_sockets.h>

/* Freestanding CPU scaling init: no shell, libc, or guest service.
 * It uses sysfs for CPU state and waits for host acknowledgements over vsock. */
typedef unsigned long word;
static long call(long n, long a, long b, long c, long d, long e, long f) {
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = f;
    long result;
    __asm__ volatile("syscall" : "=a"(result) : "a"(n), "D"(a), "S"(b), "d"(c),
                     "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
    return result;
}
static word length(const char *text) { word n = 0; while (text[n]) n++; return n; }
static void print(const char *text) { call(1, 1, (long)text, length(text), 0, 0, 0); }
static void decimal(long value) {
    char text[24]; int at = 23; text[at] = 0;
    int negative = value < 0; word v = negative ? -value : value;
    do { text[--at] = '0' + v % 10; v /= 10; } while (v);
    if (negative) text[--at] = '-';
    print(text + at);
}
__attribute__((noreturn)) static void finish(const char *failure) {
    if (failure) { print("CPU_SCALING_FAIL "); print(failure); print("\n"); }
    else print("CPU_SCALING_OK\n");
    call(16, 1, 0x5409, 1, 0, 0, 0); /* drain tty */
    call(169, 0xfee1dead, 0x28121969, 0x01234567, 0, 0, 0); /* restart */
    for (;;) call(34, 0, 0, 0, 0, 0, 0);
}
static word millis(void) {
    word time[2];
    if (call(228, 1 /* CLOCK_MONOTONIC */, (long)time, 0, 0, 0, 0) < 0) finish("clock");
    return time[0] * 1000 + time[1] / 1000000;
}
static char path[] = "/sys/devices/system/cpu/cpuN/online";
/* Writes `value` to cpu<cpu>/online; returns 0 or the negative errno. */
static long set_cpu(int cpu, const char *value) {
    path[sizeof("/sys/devices/system/cpu/cpu") - 1] = '0' + cpu;
    long fd = call(2, (long)path, 1 /* O_WRONLY */, 0, 0, 0, 0);
    if (fd < 0) return fd;
    long written = call(1, fd, (long)value, 1, 0, 0, 0);
    call(3, fd, 0, 0, 0, 0, 0);
    return written < 0 ? written : 0;
}
static void show_online(const char *marker) {
    char text[64];
    long fd = call(2, (long)"/sys/devices/system/cpu/online", 0, 0, 0, 0, 0);
    if (fd < 0) finish("open online");
    long count = call(0, fd, (long)text, sizeof(text) - 1, 0, 0, 0);
    call(3, fd, 0, 0, 0, 0, 0);
    if (count <= 0) finish("read online");
    text[count] = 0;
    print(marker); print(" "); print(text);
}
/* Cold restore resets an open vsock stream. Reconnect and report the
 * restored Linux online set before accepting the host's next grant. */
static void wait_for_host(const char *marker) {
    const struct sockaddr_vm host = {
        .svm_family = AF_VSOCK,
        .svm_port = 2700,
        .svm_cid = VMADDR_CID_HOST,
    };
    for (;;) {
        long fd = call(SYS_socket, AF_VSOCK, SOCK_STREAM, 0, 0, 0, 0);
        if (fd < 0 || call(SYS_connect, fd, (long)&host, sizeof(host), 0, 0, 0) != 0)
            finish("connect ACK");
        show_online(marker);
        struct pollfd waiting = {.fd = (int)fd, .events = POLLIN};
        if (call(SYS_poll, (long)&waiting, 1, 20000, 0, 0, 0) != 1)
            finish("wait for ACK");
        char ack;
        long n = call(SYS_read, fd, (long)&ack, 1, 0, 0, 0);
        call(SYS_close, fd, 0, 0, 0, 0, 0);
        if (n == 0 || n == -ECONNRESET) continue;
        if (n != 1 || ack != 'R') finish("read ACK");
        return;
    }
}
/* Onlines an ungranted CPU as guest root would, and reports how it failed. */
static void bypass(const char *marker, int cpu) {
    word start = millis();
    long result = set_cpu(cpu, "1");
    print(marker); print(" "); decimal(result); print(" "); decimal(millis() - start); print("\n");
}
static void grow_then_shrink(int first, int target) {
    for (int cpu = first; cpu < 4; cpu++)
        if (set_cpu(cpu, "1") != 0) finish("online after grant");
    show_online("CPU_GROWN");
    for (int cpu = 3; cpu >= target; cpu--)
        if (set_cpu(cpu, "0") != 0) finish("offline");
}
__attribute__((noreturn)) void run(word argc, const char **argv) {
    call(83, (long)"/sys", 0755, 0, 0, 0, 0);
    if (call(165, (long)"sysfs", (long)"/sys", (long)"sysfs", 0, 0, 0) < 0) finish("mount");
    if (argc > 2) finish("unexpected argument");
    const int snapshot = argc == 2;
    if (snapshot) {
        const char *flag = "--cpu-snapshot-test";
        const char *arg = argv[1];
        while (*flag && *flag == *arg) { flag++; arg++; }
        if (*flag || *arg) finish("unknown test");
        wait_for_host("CPU_BOOT");
    } else {
        show_online("CPU_BOOT");
        bypass("CPU_BYPASS", 3);
        wait_for_host("CPU_WAIT_GRANT");
    }
    grow_then_shrink(1, 2);
    wait_for_host("CPU_OFFLINED");
    bypass("CPU_BYPASS_REVOKED", 3);
    if (snapshot) {
        wait_for_host("CPU_STILL_TWO");
        grow_then_shrink(2, 1);
        wait_for_host("CPU_SHRUNK");
    }
    finish(0);
}
/* The kernel enters with a 16-byte aligned stack; align it as a call expects. */
__asm__(".global _start\n_start:\n xor %rbp,%rbp\n"
        " mov (%rsp),%rdi\n lea 8(%rsp),%rsi\n and $-16,%rsp\n call run\n");
