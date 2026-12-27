#include <slirp/libslirp.h>
#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static struct pollfd fds[64];
static unsigned count;
static int link_fd;

static int add(int fd, int events, void *unused) {
    if (count >= sizeof(fds) / sizeof(*fds))
        exit(1);
    short flags = (events & SLIRP_POLL_IN ? POLLIN : 0)
        | (events & SLIRP_POLL_OUT ? POLLOUT : 0)
        | (events & SLIRP_POLL_PRI ? POLLPRI : 0);
    fds[count] = (struct pollfd){fd, flags, 0};
    return count++;
}

static int ready(int index, void *unused) {
    if (index < 0 || (unsigned)index >= count)
        exit(1);
    int flags = fds[index].revents;
    return (flags & POLLIN ? SLIRP_POLL_IN : 0)
        | (flags & POLLOUT ? SLIRP_POLL_OUT : 0)
        | (flags & POLLERR ? SLIRP_POLL_ERR : 0)
        | (flags & POLLHUP ? SLIRP_POLL_HUP : 0)
        | (flags & POLLPRI ? SLIRP_POLL_PRI : 0);
}

static void interest(int fd, void *unused) {}
static void notify(void *unused) {}

static void guest_error(const char *message, void *unused) {
    fprintf(stderr, "libslirp: %s\n", message);
}

static int64_t now(void *unused) {
    return clock_gettime_nsec_np(CLOCK_MONOTONIC);
}

static ssize_t send_packet(const void *data, size_t size, void *unused) {
    return send(link_fd, data, size, MSG_DONTWAIT);
}

static struct in_addr ip(const char *text) {
    struct in_addr address;
    if (inet_pton(AF_INET, text, &address) != 1)
        exit(1);
    return address;
}

int main(int argc, char **argv) {
    if (argc != 3)
        return 1;
    link_fd = atoi(argv[1]);
    int port = atoi(argv[2]);
    if (link_fd < 3 || port < 49152 || port > 65535)
        return 1;
    SlirpConfig config = {
        .version = 4,
        .restricted = 1,
        .in_enabled = true,
        .in6_enabled = false,
        .vnetwork = ip("10.0.2.0"),
        .vnetmask = ip("255.255.255.0"),
        .vhost = ip("10.0.2.2"),
        .vdhcp_start = ip("10.0.2.15"),
        .vnameserver = ip("10.0.2.3"),
        .disable_host_loopback = true,
        .disable_dns = true,
        .enable_emu = false,
    };
    SlirpCb callbacks = {
        .send_packet = send_packet,
        .guest_error = guest_error,
        .clock_get_ns = now,
        .register_poll_fd = interest,
        .unregister_poll_fd = interest,
        .notify = notify,
    };
    Slirp *stack = slirp_new(&config, &callbacks, NULL);
    if (!stack)
        return 1;
    if (slirp_add_hostfwd(stack, 0, ip("127.0.0.1"), port, config.vdhcp_start, 30000) < 0) {
        fprintf(stderr, "cannot bind loopback TCP port %d\n", port);
        return 1;
    }
    printf("ready libslirp %s\n", slirp_version_string());
    fflush(stdout);
    for (;;) {
        uint32_t timeout = 1000;
        count = 0;
        add(STDIN_FILENO, SLIRP_POLL_IN, NULL);
        add(link_fd, SLIRP_POLL_IN, NULL);
        slirp_pollfds_fill(stack, &timeout, add, NULL);
        if (poll(fds, count, timeout) < 0) {
            if (errno == EINTR)
                continue;
            return 1;
        }
        // The supervisor alone owns the write end of stdin.
        if (fds[0].revents)
            break;
        slirp_pollfds_poll(stack, 0, ready, NULL);
        if (fds[1].revents) {
            unsigned char frame[2048];
            ssize_t size = recv(link_fd, frame, sizeof(frame), 0);
            if (size <= 0)
                return 1;
            slirp_input(stack, frame, size);
        }
    }
    slirp_cleanup(stack);
    return 0;
}
