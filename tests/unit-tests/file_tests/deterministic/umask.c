#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

/* umask returns the mask that the call before it set, keeps only the nine
   permission bits, and a forked child starts with the mask of its parent.
   The mask the process starts with is checked for sanity but not printed:
   it belongs to whoever started the test. */

static void fail(const char *what, mode_t got) {
  printf("FAIL %s: got %04o\n", what, (unsigned)got);
  exit(EXIT_FAILURE);
}

int main(void) {
  mode_t start = umask(027);
  if ((start & ~(mode_t)0777) != 0)
    fail("mask at start", start);

  mode_t old = umask(077);
  if (old != 027)
    fail("second call", old);

  old = umask(07022);
  if (old != 077)
    fail("third call", old);

  old = umask(0);
  if (old != 022)
    fail("bits above 0777 are dropped", old);

  old = umask(026);
  if (old != 0)
    fail("mask of zero", old);

  pid_t pid = fork();
  if (pid < 0) {
    perror("fork");
    exit(EXIT_FAILURE);
  }
  if (pid == 0) {
    /* The child's own change must not reach the parent. */
    mode_t inherited = umask(0111);
    _exit(inherited == 026 ? 0 : 1);
  }

  int status;
  if (waitpid(pid, &status, 0) != pid) {
    perror("waitpid");
    exit(EXIT_FAILURE);
  }
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
    printf("FAIL child did not start with the mask of its parent\n");
    exit(EXIT_FAILURE);
  }

  old = umask(start);
  if (old != 026)
    fail("after the child changed its own mask", old);

  printf("umask ok\n");
  fflush(stdout);
  return 0;
}
