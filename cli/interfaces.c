// The machine's network addresses with the name of their interface, which std has no call for.
#include <arpa/inet.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>

// Writes one "name address" line for each address, in the system's order, and returns how many bytes that took, or -1.
// Lines that no longer fit are left out.
int64_t px_interfaces(char *out, size_t size) {
    struct ifaddrs *all;
    if (getifaddrs(&all) != 0) return -1;
    size_t used = 0;
    for (struct ifaddrs *i = all; i; i = i->ifa_next) {
        if (!i->ifa_addr || !i->ifa_name) continue;
        const void *from;
        if (i->ifa_addr->sa_family == AF_INET) from = &((struct sockaddr_in *)i->ifa_addr)->sin_addr;
        else if (i->ifa_addr->sa_family == AF_INET6) from = &((struct sockaddr_in6 *)i->ifa_addr)->sin6_addr;
        else continue;
        char text[INET6_ADDRSTRLEN], line[IF_NAMESIZE + INET6_ADDRSTRLEN + 2];
        if (!inet_ntop(i->ifa_addr->sa_family, from, text, sizeof text)) continue;
        int n = snprintf(line, sizeof line, "%.*s %s\n", IF_NAMESIZE, i->ifa_name, text);
        if (n <= 0 || (size_t)n >= sizeof line || used + (size_t)n > size) continue;
        memcpy(out + used, line, (size_t)n);
        used += (size_t)n;
    }
    freeifaddrs(all);
    return (int64_t)used;
}
