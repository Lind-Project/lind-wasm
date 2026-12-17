#include <signal.h>
#include <unistd.h>

static volatile sig_atomic_t seen;

static void handle_second(int signo)
{
    if (signo == SIGUSR2)
        seen = seen * 10 + 2;
}

static void handle_first(int signo)
{
    if (signo != SIGUSR1)
        _exit(10);
    seen = seen * 10 + 1;
    if (kill(getpid(), SIGUSR2) != 0)
        _exit(11);
    seen = seen * 10 + 3;
}

int main(void)
{
    struct sigaction action = {0};
    struct sigaction old = {0};
    action.sa_handler = handle_second;
    if (sigaction(SIGUSR2, &action, 0) != 0)
        return 1;
    action.sa_handler = handle_first;
    if (sigaction(SIGUSR1, &action, 0) != 0 ||
        sigaction(SIGUSR1, 0, &old) != 0 ||
        old.sa_handler != handle_first)
        return 2;
    if (kill(getpid(), SIGUSR1) != 0 || seen != 123)
        return 3;
    return 0;
}
