// anamanti-launch: run a command as a child process and wait for it.
//
// Why: the production Core lives on /Volumes/External, which macOS privacy (TCC)
// treats as a removable volume. A launchd agent is its own "responsible process",
// so /bin/bash or python started directly by launchd is denied ("Operation not
// permitted") and cannot show a permission prompt. Children of this launcher inherit
// it as their responsible process, so granting Full Disk Access to this one binary
// (once, in System Settings) covers the Core and every speech server. It is built once
// by install-mac.sh and only rebuilt when this source changes, because a rebuilt
// ad-hoc-signed binary has a new identity and loses the grant.
//
// Usage: anamanti-launch /absolute/program [args...]
// SIGTERM/SIGINT/SIGHUP/SIGQUIT are forwarded to the child (launchd stops a job with
// SIGTERM); the exit status mirrors the child's (128+signal if it was killed).
#include <errno.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>

extern char **environ;

static volatile pid_t child = 0;

static void forward(int sig) {
    if (child > 0) kill(child, sig);
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s /absolute/program [args...]\n", argv[0]);
        return 64;
    }

    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = forward;
    sigemptyset(&sa.sa_mask);
    const int sigs[] = {SIGTERM, SIGINT, SIGHUP, SIGQUIT};
    for (size_t i = 0; i < sizeof sigs / sizeof sigs[0]; i++) sigaction(sigs[i], &sa, NULL);

    pid_t pid;
    int err = posix_spawn(&pid, argv[1], NULL, NULL, argv + 1, environ);
    if (err != 0) {
        fprintf(stderr, "anamanti-launch: %s: %s\n", argv[1], strerror(err));
        return 127;
    }
    child = pid;

    int status;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) {
            perror("anamanti-launch: waitpid");
            return 1;
        }
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    return 128 + WTERMSIG(status);
}
