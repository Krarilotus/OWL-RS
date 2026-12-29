/* Preloaded into a client on Linux: its TCP connections acknowledge at once (TCP_QUICKACK, set again after every send
   and receive, as it doesn't stay set). The client itself is unchanged. At its end it writes how many receives it did
   so after into the file PROMPT_ACK_COUNT names. That proves the calls, not when the kernel sent a packet. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/uio.h>

static unsigned long received;

static ssize_t prompt(int fd, ssize_t moved, int receive) {
    int one = 1, error = errno;
    if (moved > 0 && setsockopt(fd, IPPROTO_TCP, TCP_QUICKACK, &one, sizeof one) == 0)
        __atomic_add_fetch(&received, receive, __ATOMIC_RELAXED);
    errno = error;
    return moved;
}

#define NEXT(name, ...) ((__typeof__(&name))dlsym(RTLD_NEXT, #name))(__VA_ARGS__)
ssize_t recv(int fd, void *to, size_t n, int flags) { return prompt(fd, NEXT(recv, fd, to, n, flags), 1); }
ssize_t send(int fd, const void *from, size_t n, int flags) { return prompt(fd, NEXT(send, fd, from, n, flags), 0); }
ssize_t readv(int fd, const struct iovec *to, int n) { return prompt(fd, NEXT(readv, fd, to, n), 1); }
ssize_t writev(int fd, const struct iovec *from, int n) { return prompt(fd, NEXT(writev, fd, from, n), 0); }

__attribute__((destructor)) static void report(void) {
    const char *path = getenv("PROMPT_ACK_COUNT");
    FILE *file = path ? fopen(path, "w") : NULL;
    if (file) {
        fprintf(file, "%lu\n", received);
        fclose(file);
    }
}
