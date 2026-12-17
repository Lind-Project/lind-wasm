#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile int old_image_data;

static void handler(int signo)
{
    (void)signo;
}

int main(int argc, char **argv)
{
    struct sigaction action;
    sigset_t mask;

    if (argc == 3) {
        int inherited = atoi(argv[1]);
        int cloexec = atoi(argv[2]);
        assert(fcntl(inherited, F_GETFD) >= 0);
        assert(fcntl(cloexec, F_GETFD) == -1 && errno == EBADF);
        assert(sigaction(SIGUSR1, NULL, &action) == 0);
        assert(action.sa_handler == SIG_DFL);
        assert(old_image_data == 0);
        puts("exec commit passed");
        return 0;
    }

    int inherited = open("/dev/null", O_RDONLY);
    int cloexec = open("/dev/null", O_RDONLY | O_CLOEXEC);
    assert(inherited >= 0 && cloexec >= 0);
    memset(&action, 0, sizeof(action));
    action.sa_handler = handler;
    sigemptyset(&action.sa_mask);
    assert(sigaction(SIGUSR1, &action, NULL) == 0);
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    assert(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    old_image_data = 123;

    char *failed_argv[] = {"/definitely-missing-exec-commit-test", NULL};
    assert(execv(failed_argv[0], failed_argv) == -1 && errno == ENOENT);
    assert(fcntl(cloexec, F_GETFD) >= 0);
    assert(sigaction(SIGUSR1, NULL, &action) == 0 && action.sa_handler == handler);
    assert(sigprocmask(SIG_SETMASK, NULL, &mask) == 0);
    assert(sigismember(&mask, SIGUSR1) == 1);
    assert(old_image_data == 123);

    char inherited_arg[16], cloexec_arg[16];
    snprintf(inherited_arg, sizeof(inherited_arg), "%d", inherited);
    snprintf(cloexec_arg, sizeof(cloexec_arg), "%d", cloexec);
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        execl(argv[0], argv[0], inherited_arg, cloexec_arg, NULL);
        perror("child exec");
        _exit(1);
    }
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    execl(argv[0], argv[0], inherited_arg, cloexec_arg, NULL);
    perror("exec");
    return 1;
}
