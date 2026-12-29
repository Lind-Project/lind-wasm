/* End-to-end io_uring test: write and read files through the rings, using the
 * raw system calls the way liburing would. */
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/io_uring.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#define ENTRIES 8

struct ring {
	int fd;
	unsigned *sq_head, *sq_tail, *sq_mask, *sq_array;
	unsigned *cq_head, *cq_tail, *cq_mask;
	struct io_uring_sqe *sqes;
	struct io_uring_cqe *cqes;
};

static void *map_ring(int fd, size_t len, off_t off)
{
	void *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
		       MAP_SHARED | MAP_POPULATE, fd, off);
	assert(p != MAP_FAILED);
	return p;
}

static void ring_init(struct ring *r)
{
	struct io_uring_params p;
	memset(&p, 0, sizeof(p));
	r->fd = syscall(__NR_io_uring_setup, ENTRIES, &p);
	assert(r->fd >= 0);
	assert(p.sq_entries == ENTRIES && p.cq_entries == 2 * ENTRIES);

	char *sq = map_ring(r->fd, p.sq_off.array + p.sq_entries * 4,
			    IORING_OFF_SQ_RING);
	char *cq = map_ring(r->fd,
			    p.cq_off.cqes + p.cq_entries * sizeof(*r->cqes),
			    IORING_OFF_CQ_RING);
	r->sqes = map_ring(r->fd, p.sq_entries * sizeof(*r->sqes),
			   IORING_OFF_SQES);

	r->sq_head = (unsigned *)(sq + p.sq_off.head);
	r->sq_tail = (unsigned *)(sq + p.sq_off.tail);
	r->sq_mask = (unsigned *)(sq + p.sq_off.ring_mask);
	r->sq_array = (unsigned *)(sq + p.sq_off.array);
	r->cq_head = (unsigned *)(cq + p.cq_off.head);
	r->cq_tail = (unsigned *)(cq + p.cq_off.tail);
	r->cq_mask = (unsigned *)(cq + p.cq_off.ring_mask);
	r->cqes = (struct io_uring_cqe *)(cq + p.cq_off.cqes);
}

static void queue(struct ring *r, int opcode, int fd, const void *addr,
		  unsigned len, uint64_t off, unsigned flags, uint64_t id)
{
	unsigned tail = *r->sq_tail;
	unsigned slot = tail & *r->sq_mask;
	struct io_uring_sqe *sqe = &r->sqes[slot];

	memset(sqe, 0, sizeof(*sqe));
	sqe->opcode = opcode;
	sqe->flags = flags;
	sqe->fd = fd;
	sqe->addr = (uintptr_t)addr;
	sqe->len = len;
	sqe->off = off;
	sqe->user_data = id;
	r->sq_array[slot] = slot;
	__atomic_store_n(r->sq_tail, tail + 1, __ATOMIC_RELEASE);
}

static int enter(struct ring *r, unsigned submit, unsigned wait)
{
	return syscall(__NR_io_uring_enter, r->fd, submit, wait,
		       IORING_ENTER_GETEVENTS, NULL, 0);
}

/* Waits for one completion and returns its result. */
static int reap(struct ring *r, uint64_t *id)
{
	unsigned head = *r->cq_head;
	while (head == __atomic_load_n(r->cq_tail, __ATOMIC_ACQUIRE))
		assert(enter(r, 0, 1) == 0);

	struct io_uring_cqe *cqe = &r->cqes[head & *r->cq_mask];
	int res = cqe->res;
	*id = cqe->user_data;
	__atomic_store_n(r->cq_head, head + 1, __ATOMIC_RELEASE);
	return res;
}

/* Submits `n` queued requests with ids 0..n-1 and collects their results. */
static void run(struct ring *r, unsigned n, int *res)
{
	assert(enter(r, n, n) == (int)n);
	for (unsigned i = 0; i < n; i++) {
		uint64_t id;
		int result = reap(r, &id);
		assert(id < n);
		res[id] = result;
	}
}

static int run_one(struct ring *r, int opcode, int fd, const void *addr,
		   unsigned len, uint64_t off)
{
	int res;
	queue(r, opcode, fd, addr, len, off, 0, 0);
	run(r, 1, &res);
	return res;
}

static char static_buf[64];

static void test_file_io(struct ring *r, int fd)
{
	char stack_buf[64];
	char *heap_buf = malloc(64);
	assert(heap_buf);
	int res[4];

	/* Stack, static and heap memory are all valid I/O buffers. */
	strcpy(stack_buf, "stack ");
	strcpy(static_buf, "static ");
	strcpy(heap_buf, "heap");
	queue(r, IORING_OP_WRITE, fd, stack_buf, 6, 0, 0, 0);
	queue(r, IORING_OP_WRITE, fd, static_buf, 7, 6, 0, 1);
	queue(r, IORING_OP_WRITE, fd, heap_buf, 4, 13, 0, 2);
	queue(r, IORING_OP_FSYNC, fd, NULL, 0, 0, IOSQE_IO_DRAIN, 3);
	run(r, 4, res);
	assert(res[0] == 6 && res[1] == 7 && res[2] == 4 && res[3] == 0);

	char check[64] = { 0 };
	assert(pread(fd, check, sizeof(check), 0) == 17);
	assert(strcmp(check, "stack static heap") == 0);

	memset(static_buf, 0, sizeof(static_buf));
	assert(run_one(r, IORING_OP_READ, fd, static_buf, sizeof(static_buf),
		       0) == 17);
	assert(strcmp(static_buf, "stack static heap") == 0);
	free(heap_buf);
}

static void test_vectored_io(struct ring *r, int fd)
{
	/* Lind's struct iovec has padding members, so name the fields. */
	struct iovec out[2] = { { .iov_base = "vector", .iov_len = 6 },
				{ .iov_base = "ed", .iov_len = 2 } };
	assert(run_one(r, IORING_OP_WRITEV, fd, out, 2, 0) == 8);

	char a[3] = { 0 }, b[7] = { 0 };
	struct iovec in[2] = { { .iov_base = a, .iov_len = 2 },
			       { .iov_base = b, .iov_len = 6 } };
	assert(run_one(r, IORING_OP_READV, fd, in, 2, 0) == 8);
	assert(strcmp(a, "ve") == 0 && strcmp(b, "ctored") == 0);
}

/* Offset -1 uses and advances the file position. */
static void test_file_position(struct ring *r, int fd)
{
	assert(lseek(fd, 0, SEEK_SET) == 0);
	assert(run_one(r, IORING_OP_WRITE, fd, "abc", 3, -1) == 3);
	assert(run_one(r, IORING_OP_WRITE, fd, "def", 3, -1) == 3);
	assert(lseek(fd, 0, SEEK_CUR) == 6);
}

/* Many more requests than the ring holds. */
static void test_large_file(struct ring *r, int fd)
{
	enum { BLOCK = 512, BLOCKS = 64 };
	static unsigned char data[BLOCKS * BLOCK], back[BLOCKS * BLOCK];
	int res[ENTRIES];

	for (int i = 0; i < BLOCKS * BLOCK; i++)
		data[i] = i * 31 + i / BLOCK;

	for (int pass = 0; pass < 2; pass++) {
		for (int first = 0; first < BLOCKS; first += ENTRIES) {
			for (int i = 0; i < ENTRIES; i++) {
				int off = (first + i) * BLOCK;
				queue(r,
				      pass ? IORING_OP_READ : IORING_OP_WRITE,
				      fd, (pass ? back : data) + off, BLOCK,
				      off, 0, i);
			}
			run(r, ENTRIES, res);
			for (int i = 0; i < ENTRIES; i++)
				assert(res[i] == BLOCK);
		}
	}
	assert(memcmp(data, back, sizeof(data)) == 0);
}

static void test_errors(struct ring *r, int fd)
{
	char buf[8] = { 0 };
	assert(run_one(r, IORING_OP_READ, 999, buf, 8, 0) == -EBADF);
	assert(run_one(r, IORING_OP_READ, fd, NULL, 8, 0) == -EFAULT);
	assert(run_one(r, IORING_OP_READ, fd, (void *)0xf0000000u, 8, 0) ==
	       -EFAULT);
	assert(run_one(r, 200, fd, buf, 8, 0) == -EINVAL);

	/* A failed member cancels the rest of its chain. */
	int res[2];
	queue(r, IORING_OP_READ, 999, buf, 8, 0, IOSQE_IO_LINK, 0);
	queue(r, IORING_OP_WRITE, fd, "no", 2, 0, 0, 1);
	run(r, 2, res);
	assert(res[0] == -EBADF && res[1] == -ECANCELED);

	errno = 0;
	assert(syscall(__NR_io_uring_enter, fd, 0, 0, 0, NULL, 0) == -1);
	assert(errno == EOPNOTSUPP);
	errno = 0;
	assert(syscall(__NR_io_uring_register, r->fd, 0xffff, NULL, 0) == -1);
	assert(errno == EINVAL);
}

static void test_pipe_and_cancel(struct ring *r)
{
	int p[2], res[2];
	char buf[5] = { 0 };
	assert(pipe(p) == 0);

	queue(r, IORING_OP_READ, p[0], buf, 4, -1, 0, 0);
	assert(enter(r, 1, 0) == 1);
	assert(*r->cq_head == __atomic_load_n(r->cq_tail, __ATOMIC_ACQUIRE));
	assert(write(p[1], "ping", 4) == 4);
	uint64_t id;
	assert(reap(r, &id) == 4 && id == 0);
	assert(strcmp(buf, "ping") == 0);

	queue(r, IORING_OP_READ, p[0], buf, 4, -1, 0, 0);
	assert(enter(r, 1, 0) == 1);
	/* ASYNC_CANCEL names its target by user_data, passed in addr. */
	queue(r, IORING_OP_ASYNC_CANCEL, -1, (void *)0, 0, 0, 0, 1);
	assert(enter(r, 1, 2) == 1);
	for (int i = 0; i < 2; i++) {
		int result = reap(r, &id);
		assert(id < 2);
		res[id] = result;
	}
	assert(res[0] == -ECANCELED && res[1] == 0);
	close(p[0]);
	close(p[1]);
}

/* A forked child uses its own ring and exits with a read still in flight. */
static void test_fork(struct ring *parent, int fd)
{
	pid_t pid = fork();
	assert(pid >= 0);
	if (pid == 0) {
		struct ring child;
		ring_init(&child);
		char buf[3];
		assert(run_one(&child, IORING_OP_READ, fd, buf, 3, 0) == 3);

		int p[2];
		assert(pipe(p) == 0);
		queue(&child, IORING_OP_READ, p[0], buf, 3, -1, 0, 0);
		assert(enter(&child, 1, 0) == 1);
		_exit(0);
	}
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	assert(run_one(parent, IORING_OP_NOP, -1, NULL, 0, 0) == 0);
}

int main(void)
{
	const char *path = "io_uring_file_rw.tmp";
	int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0644);
	assert(fd >= 0);

	struct ring r;
	ring_init(&r);

	test_file_io(&r, fd);
	test_vectored_io(&r, fd);
	test_file_position(&r, fd);
	test_large_file(&r, fd);
	test_errors(&r, fd);
	test_pipe_and_cancel(&r);
	test_fork(&r, fd);

	assert(close(r.fd) == 0);
	assert(close(fd) == 0);
	assert(unlink(path) == 0);
	printf("io_uring_file_rw: all tests passed\n");
	return 0;
}
