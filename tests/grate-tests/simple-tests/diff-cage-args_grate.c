#include <errno.h>
#include <lind_syscall.h>

#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int redirected_fd = -1;
static int redirected_read = 0;

// Dispatcher function
long long pass_fptr_to_wt(uint64_t fn_ptr_uint, uint64_t cageid, uint64_t arg1,
		    uint64_t arg1cage, uint64_t arg2, uint64_t arg2cage,
		    uint64_t arg3, uint64_t arg3cage, uint64_t arg4,
		    uint64_t arg4cage, uint64_t arg5, uint64_t arg5cage,
		    uint64_t arg6, uint64_t arg6cage) {
	if (fn_ptr_uint == 0) {
		fprintf(stderr,
			"[Grate|diff-cage-args] Invalid function ptr\n");
		assert(0);
	}

	printf("[Grate|diff-cage-args] Handling function ptr: %llu from cage: "
	       "%llu\n",
	       fn_ptr_uint, cageid);

	int64_t (*fn)(uint64_t, uint64_t, uint64_t, uint64_t, uint64_t, uint64_t,
		  uint64_t, uint64_t, uint64_t, uint64_t, uint64_t, uint64_t,
		  uint64_t) =
	    (int64_t (*)(uint64_t, uint64_t, uint64_t, uint64_t, uint64_t, uint64_t,
		     uint64_t, uint64_t, uint64_t, uint64_t, uint64_t, uint64_t,
		     uint64_t))(uintptr_t)fn_ptr_uint;

	return fn(cageid, arg1, arg1cage, arg2, arg2cage, arg3, arg3cage, arg4,
		  arg4cage, arg5, arg5cage, arg6, arg6cage);
}

int64_t read_grate(uint64_t grateid, uint64_t arg1, uint64_t arg1cage,
	       uint64_t arg2, uint64_t arg2cage, uint64_t arg3,
	       uint64_t arg3cage, uint64_t arg4, uint64_t arg4cage,
	       uint64_t arg5, uint64_t arg5cage, uint64_t arg6,
	       uint64_t arg6cage) {
	int thiscage = getpid();
	if ((int)arg1 != redirected_fd || redirected_fd < 0) {
		return make_threei_call(0, 0, thiscage, arg1cage,
			arg1, arg1cage, arg2, arg2cage, arg3, arg3cage,
			arg4, arg4cage, arg5, arg5cage, arg6, arg6cage, 0);
	}

	char buf[11] = "helloworld";
	size_t count = arg3 < 10 ? (size_t)arg3 : 10;

	copy_data_between_cages(thiscage, arg2cage, (uint64_t)buf, thiscage,
				arg2, arg2cage, count,
				0 // Use copytype 0 so read exactly count
				  // bytes instead of stopping at '\0'
	);

	redirected_read = 1;
	return (int64_t)count;
}

int64_t openat_grate(uint64_t cageid, uint64_t arg1, uint64_t arg1cage, uint64_t arg2,
	       uint64_t arg2cage, uint64_t arg3, uint64_t arg3cage,
	       uint64_t arg4, uint64_t arg4cage, uint64_t arg5,
	       uint64_t arg5cage, uint64_t arg6, uint64_t arg6cage) {
	int self_grate_id = getpid();
	char pathname[256] = {0};
	copy_data_between_cages(self_grate_id, arg2cage, arg2, arg2cage,
				(uint64_t)pathname, self_grate_id, sizeof(pathname), 1);
	char new_path[] = "/dev/null";
	int redirect = strcmp(pathname, "redirected.txt") == 0;
	int64_t ret = make_threei_call(
	    257, 0, self_grate_id, arg1cage,
	    arg1, arg1cage,
	    redirect ? (uint64_t)new_path : arg2,
	    redirect ? self_grate_id | GRATE_MEMORY_FLAG : arg2cage,
	    arg3, arg3cage, arg4, arg4cage, arg5, arg5cage, arg6, arg6cage, 0);
	if (redirect && ret >= 0)
		redirected_fd = (int)ret;
	return ret;
}

int64_t open_grate(uint64_t cageid, uint64_t arg1, uint64_t arg1cage, uint64_t arg2,
	       uint64_t arg2cage, uint64_t arg3, uint64_t arg3cage,
	       uint64_t arg4, uint64_t arg4cage, uint64_t arg5,
	       uint64_t arg5cage, uint64_t arg6, uint64_t arg6cage) {
	printf(
	    "[Grate|diff-cage-args] In open_grate %d handler for cage: %llu\n",
	    getpid(), cageid);

	int self_grate_id = getpid();

	char pathname[256] = {0};
	copy_data_between_cages(self_grate_id, arg1cage, arg1, arg1cage,
				(uint64_t)pathname, self_grate_id, sizeof(pathname), 1);
	if (strcmp(pathname, "redirected.txt") != 0) {
		return make_threei_call(2, 0, self_grate_id, arg1cage,
			arg1, arg1cage, arg2, arg2cage, arg3, arg3cage,
			arg4, arg4cage, arg5, arg5cage, arg6, arg6cage, 0);
	}

	char new_path[] = "/dev/null";

	int64_t ret = make_threei_call(
	    2, 0, self_grate_id, arg1cage,
	    // We need to modify the cageid here to indicate that we want the
	    // address translated.
	    (uint64_t)&new_path, self_grate_id | GRATE_MEMORY_FLAG, arg2, arg2cage,
	    arg3, arg3cage, arg4, arg4cage, arg5, arg5cage, arg6, arg6cage,
	    0 // we will handle the errno in this grate instead of translating
	      // it to
	);

	if (ret >= 0)
		redirected_fd = (int)ret;
	return ret;
}

// Main function will always be same in all grates
int main(int argc, char *argv[]) {
	// Should be at least one input (at least one grate file and one cage
	// file)
	if (argc < 2) {
		fprintf(stderr, "Usage: %s <cage_file> <grate_file>\n",
			argv[0]);
		assert(0);
	}

	int grateid = getpid();

	pid_t pid = fork();
	if (pid < 0) {
		perror("fork failed");
		assert(0);
	} else if (pid == 0) {
		int cageid = getpid();

		// This is to test whether we can use arg, argcage from
		// different cages.
		uint64_t fn_ptr_addr = (uint64_t)(uintptr_t)&open_grate;
		int ret = register_handler(cageid, 2, grateid, fn_ptr_addr);
		assert(ret == 0);

		fn_ptr_addr = (uint64_t)(uintptr_t)&openat_grate;
		ret = register_handler(cageid, 257, grateid, fn_ptr_addr);
		assert(ret == 0);

		// This is to check copy_data for regression.
		fn_ptr_addr = (uint64_t)(uintptr_t)&read_grate;
		ret = register_handler(cageid, 0, grateid, fn_ptr_addr);
		assert(ret == 0);

		if (execv(argv[1], &argv[1]) == -1) {
			perror("execv failed");
			assert(0);
		}
	}

	int status;
	int failed = 0;
	while (wait(&status) > 0) {
		if (status != 0) {
			fprintf(stderr,
				"[Grate|diff-cage-args] FAIL: child exited "
				"with status %d\n",
				status);
			assert(0);
		}
	}

	assert(redirected_fd >= 0 && redirected_read);
	printf("[Grate|diff-cage-args] PASS\n");
	return 0;
}
