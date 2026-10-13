// Dummy backing implementations, staged as the preloaded "env=/lib/..."
// module so dylink import resolution has something to resolve against.
// Never actually executes under strict interposition -- the grate's
// registered V2 handler intercepts every call before either body would
// run; a non-trivial body here would make a silent fallback-to-real-
// library bug look identical to a correct interposed call.
#include <stdint.h>

int32_t library_call(void (*callback)(int)) {
    (void)callback;
    return 0;
}

int32_t library_call_two(void (*cb1)(int), void (*cb2)(int)) {
    (void)cb1;
    (void)cb2;
    return 0;
}

int32_t library_call_scalar_result(int32_t (*cb)(int32_t)) {
    (void)cb;
    return 0;
}
