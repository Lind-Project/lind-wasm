#include <lind_debug.h>
#include <stdarg.h>
#include <unistd.h>
#include <syscall-template.h>
#include <addr_translation.h>

#define IO_URING_SETUP_SYSCALL 425
#define IO_URING_ENTER_SYSCALL 426
#define IO_URING_REGISTER_SYSCALL 427

/* Do system call CALLNO, passing it the remaining arguments.
   Only the io_uring calls, which have no libc wrapper, are implemented;
   any other call number is fatal.  */

long int
syscall (long int callno, ...)
{
  va_list ap;
  long int ret;

  va_start (ap, callno);
  switch (callno)
    {
    case IO_URING_SETUP_SYSCALL:
      {
	unsigned int entries = va_arg (ap, unsigned int);
	uint64_t params
	  = TRANSLATE_GUEST_POINTER_TO_HOST (va_arg (ap, void *));
	ret = MAKE_LEGACY_SYSCALL (callno, "syscall|io_uring_setup", entries,
				   params, NOTUSED, NOTUSED, NOTUSED, NOTUSED,
				   TRANSLATE_ERRNO_ON);
	break;
      }
    case IO_URING_ENTER_SYSCALL:
      {
	int fd = va_arg (ap, int);
	unsigned int to_submit = va_arg (ap, unsigned int);
	unsigned int min_complete = va_arg (ap, unsigned int);
	unsigned int flags = va_arg (ap, unsigned int);
	uint64_t sig = TRANSLATE_GUEST_POINTER_TO_HOST (va_arg (ap, void *));
	size_t sigsz = va_arg (ap, size_t);
	ret = MAKE_LEGACY_SYSCALL (callno, "syscall|io_uring_enter", fd,
				   to_submit, min_complete, flags, sig, sigsz,
				   TRANSLATE_ERRNO_ON);
	break;
      }
    case IO_URING_REGISTER_SYSCALL:
      {
	int fd = va_arg (ap, int);
	unsigned int opcode = va_arg (ap, unsigned int);
	uint64_t arg = TRANSLATE_GUEST_POINTER_TO_HOST (va_arg (ap, void *));
	unsigned int nr_args = va_arg (ap, unsigned int);
	ret = MAKE_LEGACY_SYSCALL (callno, "syscall|io_uring_register", fd,
				   opcode, arg, nr_args, NOTUSED, NOTUSED,
				   TRANSLATE_ERRNO_ON);
	break;
      }
    default:
      lind_debug_panic ("syscall function invoked but not supported!");
      ret = -1;
      break;
    }
  va_end (ap);
  return ret;
}
