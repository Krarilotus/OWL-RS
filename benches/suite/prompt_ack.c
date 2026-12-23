/* Preloaded into a client on Linux: its TCP connections acknowledge at once (TCP_QUICKACK, set again after every send
   and receive, as it doesn't stay set). The client itself is unchanged. At its end it writes how often it did so into
   the file PROMPT_ACK_COUNT names: a client this didn't reach writes none. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/uio.h>

static unsigned long count;

static ssize_t prompt(int fd, ssize_t moved) {
    int one = 1, error = errno;
    if (moved > 0 && setsockopt(fd, IPPROTO_TCP, TCP_QUICKACK, &one, sizeof one) == 0)
        __atomic_add_fetch(&count, 1, __ATOMIC_RELAXED);
    errno = error;
    return moved;
}

#define NEXT(name, ...) ((__typeof__(&name))dlsym(RTLD_NEXT, #name))(__VA_ARGS__)
ssize_t recv(int fd, void *to, size_t n, int flags) { return prompt(fd, NEXT(recv, fd, to, n, flags)); }
ssize_t send(int fd, const void *from, size_t n, int flags) { return prompt(fd, NEXT(send, fd, from, n, flags)); }
ssize_t readv(int fd, const struct iovec *to, int n) { return prompt(fd, NEXT(readv, fd, to, n)); }
ssize_t writev(int fd, const struct iovec *from, int n) { return prompt(fd, NEXT(writev, fd, from, n)); }

__attribute__((destructor)) static void report(void) {
    const char *path = getenv("PROMPT_ACK_COUNT");
    FILE *file = path && count ? fopen(path, "w") : NULL;
    if (file) {
        fprintf(file, "%lu\n", count);
        fclose(file);
    }
}
