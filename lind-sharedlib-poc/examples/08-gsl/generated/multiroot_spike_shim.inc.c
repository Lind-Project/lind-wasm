// Phase 7 SPIKE (hand-written) — gsl_multiroot_fsolver with a gsl_vector callback.
// #included by gsl_lind_shim.c AFTER the callback shims. The guest carrier's f field is
// lind_multiroot_f (exported trampoline); sandboxed GSL calls it with the guest x/f
// gsl_vector pointers, and it upcalls slot 783 with those pointers + n (n is stashed in the
// carrier's params so the trampoline knows the dimension). The host handler does copy-in/out
// (multiroot_spike.rs). No engine change — rides the existing __lind_upcall channel.

struct gsl_vector;                              // incomplete; only pointers cross here
struct gsl_multiroot_fsolver_type;
struct gsl_multiroot_fsolver;
struct gsl_multiroot_function_s {
    int (*f)(const struct gsl_vector *x, void *params, struct gsl_vector *f);
    size_t n;
    void *params;
};
#define MULTIROOT_FN_SLOT 783

// Exported (not static) for the same fpcast reason as the other trampolines — sandboxed GSL
// invokes this through the gsl_multiroot_function.f pointer (an indirect call).
__attribute__((export_name("lind_multiroot_f")))
int lind_multiroot_f(const struct gsl_vector *x, void *params, struct gsl_vector *f) {
    size_t n = (size_t)(intptr_t)params;        // stashed at set
    return __lind_upcall(MULTIROOT_FN_SLOT, (int)(intptr_t)x, (int)(intptr_t)f, (int)n);
}

extern const struct gsl_multiroot_fsolver_type *gsl_multiroot_fsolver_dnewton;
extern const struct gsl_multiroot_fsolver_type *gsl_multiroot_fsolver_broyden;
extern const struct gsl_multiroot_fsolver_type *gsl_multiroot_fsolver_hybrid;
extern const struct gsl_multiroot_fsolver_type *gsl_multiroot_fsolver_hybrids;
extern struct gsl_multiroot_fsolver *gsl_multiroot_fsolver_alloc(const struct gsl_multiroot_fsolver_type *T, size_t n);
extern int  gsl_multiroot_fsolver_set(struct gsl_multiroot_fsolver *s, struct gsl_multiroot_function_s *f, struct gsl_vector *x);
extern int  gsl_multiroot_fsolver_iterate(struct gsl_multiroot_fsolver *s);
extern struct gsl_vector *gsl_multiroot_fsolver_root(struct gsl_multiroot_fsolver *s);
extern void gsl_multiroot_fsolver_free(struct gsl_multiroot_fsolver *s);

__attribute__((export_name("lind_gsl_multiroot_fsolver_alloc")))
struct gsl_multiroot_fsolver *lind_gsl_multiroot_fsolver_alloc(int type_idx, size_t n) {
    const struct gsl_multiroot_fsolver_type *tbl[] = { 0, gsl_multiroot_fsolver_dnewton,
        gsl_multiroot_fsolver_broyden, gsl_multiroot_fsolver_hybrid, gsl_multiroot_fsolver_hybrids };
    if (type_idx < 1 || type_idx > 4) return 0;
    return gsl_multiroot_fsolver_alloc(tbl[type_idx], n);
}

__attribute__((export_name("lind_gsl_multiroot_fsolver_set")))
int lind_gsl_multiroot_fsolver_set(struct gsl_multiroot_fsolver *s, size_t n, struct gsl_vector *x) {
    struct gsl_multiroot_function_s *F = malloc(sizeof *F);   // must outlive the solver
    if (!F) return -1;
    F->f = lind_multiroot_f;
    F->n = n;
    F->params = (void *)(intptr_t)n;                          // trampoline reads n from here
    return gsl_multiroot_fsolver_set(s, F, x);
}

__attribute__((export_name("lind_gsl_multiroot_fsolver_iterate")))
int lind_gsl_multiroot_fsolver_iterate(struct gsl_multiroot_fsolver *s) { return gsl_multiroot_fsolver_iterate(s); }

__attribute__((export_name("lind_gsl_multiroot_fsolver_root")))
struct gsl_vector *lind_gsl_multiroot_fsolver_root(struct gsl_multiroot_fsolver *s) { return gsl_multiroot_fsolver_root(s); }

__attribute__((export_name("lind_gsl_multiroot_fsolver_free")))
void lind_gsl_multiroot_fsolver_free(struct gsl_multiroot_fsolver *s) { gsl_multiroot_fsolver_free(s); }
