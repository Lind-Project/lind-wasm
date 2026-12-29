# io_uring

Cages use io_uring through `syscall(__NR_io_uring_setup, ...)`,
`syscall(__NR_io_uring_enter, ...)` and the usual `mmap` of the ring fd. The
implementation is in `src/rawposix/src/io_uring/`.

## Queues and the mediator

Every ring has two sets of submission and completion queues, and one host thread
that moves entries between them:

```text
cage  <-- SQ/CQ (memfd, Linux ABI) -->  mediator  <-- SQ/CQ (kernel io_uring) -->  kernel
```

A cage can only reach the first pair. The kernel ring stays private to the
mediator, so a cage cannot give the kernel a descriptor or address that has not
been checked. For each SQE the mediator:

- copies it out of shared memory,
- translates the virtual fd through `fdtables`,
- translates guest addresses (including each `iovec`) and checks them against
  the cage's `vmmap`, and
- assigns its own `user_data`, restoring the cage's value in the completion.

Operations using cage memory are cancelled before a cage exits or execs.

## Supported features

| Area | Supported |
| --- | --- |
| Opcodes | `NOP`, `READ`, `WRITE`, `READV`, `WRITEV`, `FSYNC`, `ASYNC_CANCEL` (by `user_data`) |
| SQE flags | `IO_DRAIN`, `IO_LINK`, `IO_HARDLINK`, `ASYNC` |
| Setup flags | `CQSIZE`, `CLAMP` |
| Enter flags | `GETEVENTS` (no signal mask) |

Anything else fails with `EINVAL`, either from the system call or in the CQE.

## Limitations

- No `io_uring_register` (registered files or buffers), SQPOLL or IOPOLL.
- Targets must be kernel-backed fds.
- Submission always needs `io_uring_enter`; liburing has not been ported or tested.
- A ring belongs to the process running RawPOSIX. It is not expected to work in
  an MPK forked cage that runs as a separate host process; MPK is untested.
- Changing a mapping (`munmap`, `mprotect`) while an operation is using it is not
  synchronised with that operation.
- Wasm glibc's `struct iovec` has padding members, so initialize it by field
  name (`.iov_base`, `.iov_len`).

## Tests

- `tests/unit-tests/file_tests/deterministic/io_uring_file_rw.c`: end-to-end file
  writes and reads from a cage.
- `src/rawposix/tests/io_uring.rs`: validation, cancellation, CQ overflow and
  ring lifetime (`cargo test --features fdtables-dashmaparray --test io_uring`).
