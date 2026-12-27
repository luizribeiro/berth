// Only the guest can supply its PID 1 and the RAM marker across a new QEMU process.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/random.h>
#include <unistd.h>

static int read_line(const char *path, char *line, int size) {
    FILE *file = fopen(path, "r");
    if (!file)
        return -1;
    char *result = fgets(line, size, file);
    fclose(file);
    if (!result)
        return -1;
    line[strcspn(line, "\n")] = 0;
    return 0;
}

static int request(const char *path, const char *value) {
    int fd = open(path, O_WRONLY);
    if (fd < 0)
        return errno;
    size_t size = strlen(value);
    ssize_t written = write(fd, value, size);
    int error = written < 0 ? errno : ((size_t)written == size ? 0 : EIO);
    close(fd);
    return error;
}

static void suspend_guest(void) {
    char modes[128];
    int error = request("/sys/power/mem_sleep", "deep");
    if (error) {
        printf("NO_DEEP errno=%d\n", error);
        return;
    }
    if (read_line("/sys/power/mem_sleep", modes, sizeof modes))
        return;
    printf("ENTER %s\n", modes);
    if (strstr(modes, "[deep]"))
        printf("RETURN errno=%d\n", request("/sys/power/state", "mem"));
}

int main(void) {
    if (getpid() != 1)
        return 1;
    if (mount("devtmpfs", "/dev", "devtmpfs", 0, NULL))
        return 1;
    int tty = open("/dev/ttyS0", O_RDWR);
    for (int i = 0; i < 3; i++)
        if (dup2(tty, i) < 0)
            return 1;
    setvbuf(stdout, NULL, _IONBF, 0);
    if (mount("proc", "/proc", "proc", 0, NULL) || mount("sysfs", "/sys", "sysfs", 0, NULL))
        return 1;

    char modes[128], boot[128], command[64];
    unsigned long long marker;
    // An isolated early boot may have little entropy. This is a uniqueness check only.
    if (getrandom(&marker, sizeof marker, GRND_INSECURE) != sizeof marker ||
        read_line("/sys/power/mem_sleep", modes, sizeof modes) ||
        read_line("/proc/sys/kernel/random/boot_id", boot, sizeof boot))
        return 1;
    printf("MODES %s\nREADY %s %016llx\n", modes, boot, marker);
    for (;;) {
        if (!fgets(command, sizeof command, stdin)) {
            clearerr(stdin);
            sleep(1);
            continue;
        }
        if (!strncmp(command, "sleep", 5))
            suspend_guest();
        if (!strncmp(command, "check", 5)) {
            if (read_line("/proc/sys/kernel/random/boot_id", boot, sizeof boot))
                return 1;
            printf("CHECK %s %016llx\n", boot, marker);
        }
    }
}
