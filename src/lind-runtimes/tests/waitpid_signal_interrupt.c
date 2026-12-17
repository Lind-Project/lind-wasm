#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t signals_received;

static void handle_signal(int signo)
{
    (void)signo;
    signals_received++;
}

int main(void)
{
    struct sigaction action = {0};
    action.sa_handler = handle_signal;
    sigemptyset(&action.sa_mask);
    assert(sigaction(SIGUSR1, &action, NULL) == 0);

    for (int wait_any = 0; wait_any < 2; wait_any++) {
        pid_t child = fork();
        assert(child >= 0);
        if (child == 0) {
            sleep(1);
            assert(kill(getppid(), SIGUSR1) == 0);
            sleep(1);
            _exit(0);
        }

        int status;
        pid_t target = wait_any ? -1 : child;
        errno = 0;
        assert(waitpid(target, &status, 0) == -1);
        assert(errno == EINTR);
        assert(signals_received == wait_any + 1);
        assert(waitpid(target, &status, 0) == child);
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    }

    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    assert(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    assert(kill(getpid(), SIGUSR1) == 0);
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        sleep(1);
        _exit(0);
    }
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(signals_received == 2);
    assert(sigprocmask(SIG_UNBLOCK, &mask, NULL) == 0);
    assert(signals_received == 3);
    return 0;
}
