#include <sys/socket.h>
#include <linux/vm_sockets.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int checked(int result, const char *operation) {
    if (result < 0) {
        perror(operation);
        exit(1);
    }
    return result;
}

static int open_port(unsigned port, unsigned cid) {
    int fd = checked(socket(AF_VSOCK, SOCK_STREAM, 0), "socket");
    struct sockaddr_vm addr = {.svm_family = AF_VSOCK, .svm_port = port, .svm_cid = cid};
    if (cid == VMADDR_CID_ANY) {
        checked(bind(fd, (struct sockaddr *)&addr, sizeof(addr)), "bind");
        checked(listen(fd, 2), "listen");
    } else {
        checked(connect(fd, (struct sockaddr *)&addr, sizeof(addr)), "connect");
    }
    return fd;
}

static void send_all(int fd, const char *data, int count) {
    while (count > 0) {
        int sent = checked(write(fd, data, count), "write");
        data += sent;
        count -= sent;
    }
}

static void echo(int listener) {
    int fd = checked(accept(listener, NULL, NULL), "accept");
    send_all(fd, "A", 1);
    usleep(50000);
    send_all(fd, "B", 1);
    char buffer[8192];
    int n;
    while ((n = checked(read(fd, buffer, sizeof(buffer)), "read")) > 0)
        send_all(fd, buffer, n);
    send_all(fd, "DONE", 4);
    close(fd);
}

int main(int argc, char **argv) {
    if (argc != 2)
        return 1;
    int rounds = atoi(argv[1]);
    int control = open_port(1000, VMADDR_CID_ANY);
    int stream = open_port(1001, VMADDR_CID_ANY);
    int api = open_port(1083, VMADDR_CID_HOST);
    send_all(api, "REQUEST", 7);
    char answer[5];
    if (recv(api, answer, 5, MSG_WAITALL) != 5 || memcmp(answer, "REPLY", 5))
        return 1;
    close(api);
    puts("VSOCK READY");
    fflush(stdout);
    for (int i = 0; i < rounds; i++) {
        echo(control);
        echo(stream);
    }
    puts("VSOCK DONE");
    return 0;
}
