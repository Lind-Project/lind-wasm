#include <errno.h>
#include <stdio.h>
#include <sys/resource.h>

/* Lower the soft limit by one. setrlimit must either apply it or return -1
   with errno set. The original limit is restored afterwards. */
static int check_setrlimit(int resource, const char *name) {
    struct rlimit before, req, after;

    if (getrlimit(resource, &before) != 0) {
        printf("FAIL: getrlimit(%s)\n", name);
        return 1;
    }
    if (before.rlim_cur < 2) {
        printf("FAIL: %s soft limit too small to lower\n", name);
        return 1;
    }

    req.rlim_cur = before.rlim_cur - 1;
    req.rlim_max = before.rlim_max;

    errno = 0;
    int ret = setrlimit(resource, &req);
    if (ret == -1) {
        if (errno == 0) {
            printf("FAIL: setrlimit(%s) returned -1 without errno\n", name);
            return 1;
        }
        printf("setrlimit(%s): ok\n", name);
        return 0;
    }
    if (ret != 0) {
        printf("FAIL: setrlimit(%s) returned %d\n", name, ret);
        return 1;
    }

    if (getrlimit(resource, &after) != 0) {
        printf("FAIL: getrlimit(%s) after set\n", name);
        return 1;
    }
    if (after.rlim_cur != req.rlim_cur) {
        printf("FAIL: setrlimit(%s) returned 0 but the limit did not change\n",
               name);
        return 1;
    }

    if (setrlimit(resource, &before) != 0) {
        printf("FAIL: setrlimit(%s) could not restore the limit\n", name);
        return 1;
    }

    printf("setrlimit(%s): ok\n", name);
    return 0;
}

int main(void) {
    struct rlimit rl;

    int ret = getrlimit(RLIMIT_NOFILE, &rl);
    if (ret != 0 || rl.rlim_cur == 0 || rl.rlim_max == 0) {
        printf("FAIL\n");
        return 1;
    }

    ret = getrlimit(RLIMIT_STACK, &rl);
    if (ret != 0 || rl.rlim_cur == 0) {
        printf("FAIL\n");
        return 1;
    }

    ret = getrlimit(RLIMIT_AS, &rl);
    if (ret != 0 || rl.rlim_cur == 0) {
        printf("FAIL\n");
        return 1;
    }

    ret = getrlimit(RLIMIT_DATA, &rl);
    if (ret != 0 || rl.rlim_cur == 0) {
        printf("FAIL\n");
        return 1;
    }

    ret = getrlimit(RLIMIT_NPROC, &rl);
    if (ret != 0 || rl.rlim_cur == 0) {
        printf("FAIL\n");
        return 1;
    }

    if (check_setrlimit(RLIMIT_NOFILE, "RLIMIT_NOFILE") != 0) {
        return 1;
    }

    if (check_setrlimit(RLIMIT_STACK, "RLIMIT_STACK") != 0) {
        return 1;
    }

    printf("All prlimit64 tests passed\n");
    return 0;
}
