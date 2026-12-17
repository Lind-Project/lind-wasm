#include <errno.h>
#include <stdio.h>
#include <sys/resource.h>

/* setrlimit must either apply the new limit or report failure. Returning 0
   while the limit stays unchanged is the bug from #1377. Native Linux
   applies a lowered soft limit; Lind refuses with EPERM. Both pass. */
static int check(int resource, const char *name) {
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

    printf("setrlimit(%s): ok\n", name);
    return 0;
}

int main(void) {
    int failed = 0;

    failed |= check(RLIMIT_NOFILE, "RLIMIT_NOFILE");
    failed |= check(RLIMIT_STACK, "RLIMIT_STACK");

    if (failed) {
        return 1;
    }
    printf("All setrlimit tests passed\n");
    return 0;
}
