// Run the same KVM smoke probe as the host, this time inside the OCI workload.
#include <cpuid.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <termios.h>

int boxlite_kvm_smoke_test(int kvm_fd);

int main(int argc, char **argv) {
    if (getpid() == 1 && argc == 1) {
        mkdir("/sys", 0755);
        if (mount("sysfs", "/sys", "sysfs", 0, NULL)) return 4;
        FILE *online = fopen("/sys/devices/system/cpu/online", "r");
        char cpus[32];
        if (!online || !fgets(cpus, sizeof(cpus), online) || strcmp(cpus, "0-1\n")) return 5;
        puts("BOXLITE_L2_LINUX_READY cpus=2");
        fflush(stdout);
        tcdrain(1);
        reboot(RB_AUTOBOOT);
        return 6;
    }
    if (argc == 3 && !strcmp(argv[1], "cat")) {
        int fd = open(argv[2], O_RDONLY | O_CLOEXEC);
        if (fd < 0) {
            perror(argv[2]);
            return 1;
        }
        char buf[1024];
        for (;;) {
            ssize_t n = read(fd, buf, sizeof(buf));
            if (n < 0) {
                if (errno == EINTR) continue;
                perror("read");
                close(fd);
                return 1;
            }
            if (n == 0) break;
            ssize_t off = 0;
            while (off < n) {
                ssize_t w = write(STDOUT_FILENO, buf + off, (size_t)(n - off));
                if (w < 0) {
                    if (errno == EINTR) continue;
                    perror("write");
                    close(fd);
                    return 1;
                }
                if (w == 0) {
                    fprintf(stderr, "write: unexpected zero-byte write\n");
                    close(fd);
                    return 1;
                }
                off += w;
            }
        }
        if (close(fd) < 0) {
            perror("close");
            return 1;
        }
        return 0;
    }
    if (argc != 2) return 2;
    if (!strcmp(argv[1], "idle")) {
        sleep(120);
        return 0;
    }
    unsigned a, b, c, d;
    int vmx = __get_cpuid(1, &a, &b, &c, &d) && (c & (1u << 5));
    int svm = __get_cpuid(0x80000001, &a, &b, &c, &d) && (c & (1u << 2));
    int fd = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    int err = errno;
    printf("vmx=%d svm=%d kvm=%s\n", vmx, svm, fd >= 0 ? "open" : strerror(err));
    if (!strcmp(argv[1], "off"))
        return vmx || svm || fd >= 0 || err != ENOENT;
    if (fd < 0 || !(vmx || svm) || ioctl(fd, KVM_GET_API_VERSION, 0) != 12)
        return 3;
    alarm(10);
    int reason = boxlite_kvm_smoke_test(fd);
    printf("KVM_RUN exit=%d\n", reason);
    close(fd);
    return reason != KVM_EXIT_HLT;
}
