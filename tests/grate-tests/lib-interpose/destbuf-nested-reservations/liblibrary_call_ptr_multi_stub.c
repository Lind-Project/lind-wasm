// Dummy backing implementations, staged as the preloaded "env=/lib/..."
// module so dylink import resolution has something to resolve against.
// Never actually executes under strict interposition -- the grate's
// registered V2 handlers intercept every call before either body would
// run; a non-trivial body here would make a silent fallback-to-real-
// library bug look identical to a correct interposed call.
#include <stdint.h>

int32_t library_call_ptr_callback(void (*callback)(int *)) {
    (void)callback;
    return 0;
}

int32_t library_call_ptr_callback_second(void (*callback)(int *)) {
    (void)callback;
    return 0;
}
