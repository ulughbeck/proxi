// Tells which clients closed their end of a connection, which std has no call for.
#ifdef __linux__
#define _GNU_SOURCE // POLLRDHUP
#endif
#include <poll.h>
#include <stdint.h>

#ifndef POLLRDHUP
#define POLLRDHUP 0 // macOS reports it as POLLHUP when asked for input.
#endif

// Sets left[i] to 1 when the client of sockets[i] closed it or the connection broke, also when bytes it sent before were not
// read yet, which a peek at the socket would show instead.
void px_left(const int32_t *sockets, uint64_t count, uint8_t *left, uint64_t room) {
    struct pollfd some[128];
    if (room < count) count = room;
    for (uint64_t at = 0; at < count;) {
        nfds_t n = 0;
        for (; n < 128 && at + n < count; n++) some[n] = (struct pollfd){.fd = sockets[at + n], .events = POLLIN | POLLRDHUP};
        int ready = poll(some, n, 0);
        for (nfds_t i = 0; i < n; i++) left[at + i] = ready > 0 && (some[i].revents & (POLLHUP | POLLERR | POLLNVAL | POLLRDHUP)) != 0;
        at += n;
    }
}
