// Tells a server at once that the process it runs under is gone. std has no call for it, and no signal says it on a Mac.
#include <signal.h>
#include <unistd.h>

#ifdef __linux__
#include <sys/prctl.h>

// Asks for a SIGTERM when process `parent` ends. Returns 0, or -1 when the system refuses.
int px_follow(int parent) {
    if (prctl(PR_SET_PDEATHSIG, SIGTERM) != 0) return -1;
    // It may have ended before the request.
    if (getppid() != parent) kill(getpid(), SIGTERM);
    return 0;
}
#else
#include <pthread.h>
#include <stdint.h>
#include <sys/event.h>

static void *follow(void *parent) {
    int queue = kqueue();
    if (queue < 0) return 0;
    struct kevent change, heard;
    EV_SET(&change, (uintptr_t)parent, EVFILT_PROC, EV_ADD | EV_ONESHOT, NOTE_EXIT, 0, 0);
    // A process that has ended already fails the request, which ends the wait as its end would. An interrupted wait starts
    // over, and asking twice for the same event is harmless.
    while (kevent(queue, &change, 1, &heard, 1, 0) < 0 && getppid() == (int)(intptr_t)parent) usleep(100000);
    close(queue);
    kill(getpid(), SIGTERM);
    return 0;
}

// The same through a small thread that lasts as long as the process.
int px_follow(int parent) {
    pthread_attr_t small;
    pthread_t thread;
    if (pthread_attr_init(&small) != 0) return -1;
    pthread_attr_setstacksize(&small, 65536);
    pthread_attr_setdetachstate(&small, PTHREAD_CREATE_DETACHED);
    sigset_t every, before;
    sigfillset(&every);
    // The server's own threads take the signals.
    pthread_sigmask(SIG_BLOCK, &every, &before);
    int failed = pthread_create(&thread, &small, follow, (void *)(intptr_t)parent);
    pthread_sigmask(SIG_SETMASK, &before, 0);
    pthread_attr_destroy(&small);
    return failed ? -1 : 0;
}
#endif
