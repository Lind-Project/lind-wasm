#include <sys/stat.h>
#include <sys/types.h>

/* The file mode creation mask of the process.

   lind has no umask system call, so the mask is kept here, in the C library:
   umask stores the new mask and returns the one before it, starting from
   022.  A forked child has the mask of its parent, because fork copies the
   memory of the process.  A program started by exec begins at 022 again.

   The mask is not applied here to the modes that open and mkdir pass on.
   That is left to whoever serves the file system: the host kernel applies
   the mask of the lind runtime itself, a grate applies what it chooses.

   This function used to answer -1 to every call.  A caller that reads the
   mask with umask (0) took that for a mask with every bit set: mkdir -p of
   coreutils left the directory it created without any permission bit, and
   GNU ld left the programs it linked without execute bits.  */

static mode_t lind_umask = S_IWGRP | S_IWOTH;

/* Set the file creation mask to MASK, returning the old mask.  */
mode_t
__umask (mode_t mask)
{
  return __atomic_exchange_n (&lind_umask,
			      mask & (S_IRWXU | S_IRWXG | S_IRWXO),
			      __ATOMIC_SEQ_CST);
}
weak_alias (__umask, umask)
