#include <assert.h>
#include <sys/wait.h>
#include <unistd.h>

/* Pass an argument when the host process limit prevents the child worker starting. */
int main(int argc, char **argv)
{
    (void) argv;
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0)
        _exit(0);
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFEXITED(status));
    assert(WEXITSTATUS(status) == (argc > 1 ? 1 : 0));
    return 0;
}
