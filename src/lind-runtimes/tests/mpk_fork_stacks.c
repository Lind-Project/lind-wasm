#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

static _Atomic(uintptr_t) sibling_stack;
static atomic_int stop_sibling;
static atomic_int sibling_ready;

static void wait_success(pid_t child);

static void *sibling(void *unused)
{
    (void) unused;
    volatile int value = 42;
    void *page = (void *) ((uintptr_t) &value & ~(uintptr_t) 4095);
    errno = 0;
    assert(mprotect(page, 4096, PROT_READ) == -1 && errno == EINVAL);
    errno = 0;
    assert(munmap(page, 4096) == -1 && errno == EINVAL);
    errno = 0;
    assert(mmap(page, 4096, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED
           && errno == EINVAL);
    atomic_store(&sibling_stack, (uintptr_t) &value);
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        assert(value == 42);
        value = 77;
        _exit(0);
    }
    wait_success(child);
    assert(value == 42);
    atomic_store(&sibling_ready, 1);
    while (!atomic_load(&stop_sibling))
        sched_yield();
    assert(value == 42);
    return NULL;
}

static void wait_success(pid_t child)
{
    int status;
    assert(child > 0);
    assert(waitpid(child, &status, 0) == child);
    assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(int argc, char **argv)
{
    int *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                       MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    assert(shared != MAP_FAILED);
    *shared = 1;
    pid_t first = fork();
    assert(first >= 0);
    if (first == 0) {
        pthread_t thread;
        int error = pthread_create(&thread, NULL, sibling, NULL);
        if (error != 0) {
            fprintf(stderr, "pthread_create: %d\n", error);
            _exit(1);
        }
        while (!atomic_load(&sibling_ready))
            sched_yield();
        pid_t second = fork();
        assert(second >= 0);
        if (second == 0) {
            volatile int *value = (volatile int *) atomic_load(&sibling_stack);
            assert(*value == 42);
            *value = 43;
            *shared = 2;
            pid_t third = fork();
            assert(third >= 0);
            if (third == 0) {
                assert(*value == 43);
                *value = 44;
                *shared = 3;
                _exit(0);
            }
            wait_success(third);
            assert(*value == 43);
            assert(*shared == 3);
            _exit(0);
        }
        wait_success(second);
        assert(*shared == 3);
        atomic_store(&stop_sibling, 1);
        assert(pthread_join(thread, NULL) == 0);
        _exit(0);
    }
    wait_success(first);
    assert(*shared == 3);
    assert(munmap(shared, 4096) == 0);
    if (argc == 1) {
        pid_t exec_child = fork();
        assert(exec_child >= 0);
        if (exec_child == 0) {
            execl(argv[0], argv[0], "after-child-exec", (char *) NULL);
            perror("child execl");
            _exit(1);
        }
        wait_success(exec_child);
        execl(argv[0], argv[0], "after-exec", (char *) NULL);
        perror("execl");
        return 1;
    }
    return 0;
}
