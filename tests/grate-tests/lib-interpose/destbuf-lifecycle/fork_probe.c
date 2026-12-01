// Destination-buffer-allocation Stage 4: a dedicated, statically-compiled
// probe for fork's effect on a cage's OWN destination arena.
//
// reserve_destination_buffer, like register_lib_handler, only resolves in
// a STATICALLY-compiled module; a plain static application with no grate
// or callback transport involved can call it directly, self-targeting its
// own cage id, to exercise that the arena's CURSOR and CAPACITY -- not
// just its bytes -- are inherited across fork, and that the parent and
// child each advance independently afterward.
//
// run_tests.sh sets LIND_DESTINATION_ARENA_CAPACITY=12 (three
// sizeof(int32_t) slots) so a fourth reservation on either side is a
// decisive, deterministic exhaustion check.
#include <lind_syscall.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

#define TAG "[Cage|destbuf-lifecycle-fork-probe]"

static uint32_t reserve_self(void) {
    return reserve_destination_buffer((uint64_t)getpid(), sizeof(int32_t), sizeof(int32_t));
}

// Reserves two more slots (expected to succeed, landing after `first`) and
// a fourth (expected to fail: three sizeof(int32_t) slots exactly fill a
// 12-byte arena). Writes a distinct marker into each of the first three
// addresses and confirms all three still read back correctly at the end,
// proving disjointness as well as correct cursor/capacity inheritance.
static int exercise(const char *who, uint32_t first, int32_t first_marker) {
    uint32_t second = reserve_self();
    if (second == 0) {
        fprintf(stderr, TAG " FAIL: %s: second reservation failed\n", who);
        return 1;
    }
    if (second == first) {
        fprintf(stderr,
                TAG " FAIL: %s: second reservation reused the first address -- "
                "the inherited cursor was not advanced\n",
                who);
        return 1;
    }
    uint32_t third = reserve_self();
    if (third == 0) {
        fprintf(stderr, TAG " FAIL: %s: third reservation failed\n", who);
        return 1;
    }
    if (third == first || third == second) {
        fprintf(stderr, TAG " FAIL: %s: third reservation collided with an earlier one\n", who);
        return 1;
    }

    uint32_t fourth = reserve_self();
    if (fourth != 0) {
        fprintf(stderr,
                TAG " FAIL: %s: fourth reservation succeeded at %u -- the inherited "
                "capacity was not enforced (expected exhaustion after three slots)\n",
                who, fourth);
        return 1;
    }

    *(int32_t *)(uintptr_t)second = first_marker + 1;
    *(int32_t *)(uintptr_t)third = first_marker + 2;

    if (*(int32_t *)(uintptr_t)first != first_marker) {
        fprintf(stderr, TAG " FAIL: %s: first address corrupted after later reservations\n", who);
        return 1;
    }
    if (*(int32_t *)(uintptr_t)second != first_marker + 1) {
        fprintf(stderr, TAG " FAIL: %s: second address corrupted\n", who);
        return 1;
    }
    if (*(int32_t *)(uintptr_t)third != first_marker + 2) {
        fprintf(stderr, TAG " FAIL: %s: third address corrupted\n", who);
        return 1;
    }
    return 0;
}

int main(void) {
    uint32_t addr_a = reserve_self();
    if (addr_a == 0) {
        fprintf(stderr, TAG " FAIL: setup reservation failed\n");
        return 1;
    }
    *(int32_t *)(uintptr_t)addr_a = 101;

    pid_t pid = fork();
    if (pid < 0) {
        perror("fork");
        return 1;
    }

    if (pid == 0) {
        if (*(int32_t *)(uintptr_t)addr_a != 101) {
            fprintf(stderr, TAG " FAIL: child: inherited byte is wrong\n");
            return 1;
        }
        // Mutate the inherited cell itself, not just read it: if the
        // child's "independent" copy actually aliased the parent's real
        // backing, this write would be visible through the parent's own
        // address too, which the parent's check below would catch.
        *(int32_t *)(uintptr_t)addr_a = 201;
        if (*(int32_t *)(uintptr_t)addr_a != 201) {
            fprintf(stderr, TAG " FAIL: child: write to inherited cell did not take\n");
            return 1;
        }
        // Three more slots, continuing from the inherited used=4/12
        // cursor: a bug that reset the cursor (rather than preserving it)
        // would let this child reuse addr_a instead of advancing past it.
        if (exercise("child", addr_a, 201) != 0) return 1;
        printf(TAG " PASS: child\n");
        return 0;
    }

    int status = 0;
    waitpid(pid, &status, 0);
    int child_rc = WIFEXITED(status) ? WEXITSTATUS(status) : 1;
    if (child_rc != 0) {
        fprintf(stderr, TAG " FAIL: child exited %d\n", child_rc);
        return 1;
    }

    // The child changed this same address to 201 and exited; if the two
    // copies shared real backing rather than being independent, that
    // write would be visible here too -- this is the decisive check for
    // aliased, rather than merely copied, memory.
    if (*(int32_t *)(uintptr_t)addr_a != 101) {
        fprintf(stderr,
                TAG " FAIL: parent: byte reads %d after the child exited, expected 101 "
                "(the child's write to its own copy must not be visible here)\n",
                *(int32_t *)(uintptr_t)addr_a);
        return 1;
    }
    // The parent's own cursor must be exactly where it left it before
    // fork -- unaffected by whatever the child independently consumed in
    // its own, separate copy of the same arena.
    if (exercise("parent", addr_a, 101) != 0) return 1;

    printf(TAG " PASS: fork\n");
    return 0;
}
