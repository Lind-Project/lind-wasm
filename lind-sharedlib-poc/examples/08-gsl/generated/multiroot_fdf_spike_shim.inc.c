// Phase 7 SPIKE #2 (hand-written) — gsl_multiroot_fdfsolver with f/df/fdf callbacks (df/fdf write a
// gsl_matrix Jacobian). #included by gsl_lind_shim.c AFTER the callback shims. Three exported
// trampolines upcall the guest x/f/J pointers; the host handlers (multiroot_fdf_spike.rs) copy-in/out.
// n comes from the host-side active binding (the handler reads it), so the trampolines forward only
// pointers. carrier.n must equal n (GSL reads it); carrier.params is unused (0).

struct gsl_vector;
struct gsl_matrix;
struct gsl_multiroot_fdfsolver_type;
struct gsl_multiroot_fdfsolver;
struct gsl_multiroot_function_fdf_s {
    int (*f)(const struct gsl_vector *x, void *params, struct gsl_vector *f);
    int (*df)(const struct gsl_vector *x, void *params, struct gsl_matrix *J);
    int (*fdf)(const struct gsl_vector *x, void *params, struct gsl_vector *f, struct gsl_matrix *J);
    size_t n;
    void *params;
};

__attribute__((export_name("lind_mrfdf_f")))
int lind_mrfdf_f(const struct gsl_vector *x, void *params, struct gsl_vector *f) {
    (void)params;
    return __lind_upcall(784, (int)(intptr_t)x, (int)(intptr_t)f, 0);
}
__attribute__((export_name("lind_mrfdf_df")))
int lind_mrfdf_df(const struct gsl_vector *x, void *params, struct gsl_matrix *J) {
    (void)params;
    return __lind_upcall(785, (int)(intptr_t)x, (int)(intptr_t)J, 0);
}
__attribute__((export_name("lind_mrfdf_fdf")))
int lind_mrfdf_fdf(const struct gsl_vector *x, void *params, struct gsl_vector *f, struct gsl_matrix *J) {
    (void)params;
    return __lind_upcall(786, (int)(intptr_t)x, (int)(intptr_t)f, (int)(intptr_t)J);
}

extern const struct gsl_multiroot_fdfsolver_type *gsl_multiroot_fdfsolver_hybridsj;
extern const struct gsl_multiroot_fdfsolver_type *gsl_multiroot_fdfsolver_hybridj;
extern const struct gsl_multiroot_fdfsolver_type *gsl_multiroot_fdfsolver_newton;
extern const struct gsl_multiroot_fdfsolver_type *gsl_multiroot_fdfsolver_gnewton;
extern struct gsl_multiroot_fdfsolver *gsl_multiroot_fdfsolver_alloc(const struct gsl_multiroot_fdfsolver_type *T, size_t n);
extern int  gsl_multiroot_fdfsolver_set(struct gsl_multiroot_fdfsolver *s, struct gsl_multiroot_function_fdf_s *fdf, struct gsl_vector *x);
extern int  gsl_multiroot_fdfsolver_iterate(struct gsl_multiroot_fdfsolver *s);
extern struct gsl_vector *gsl_multiroot_fdfsolver_root(struct gsl_multiroot_fdfsolver *s);
extern void gsl_multiroot_fdfsolver_free(struct gsl_multiroot_fdfsolver *s);

__attribute__((export_name("lind_gsl_multiroot_fdfsolver_alloc")))
struct gsl_multiroot_fdfsolver *lind_gsl_multiroot_fdfsolver_alloc(int type_idx, size_t n) {
    const struct gsl_multiroot_fdfsolver_type *tbl[] = { 0, gsl_multiroot_fdfsolver_hybridsj,
        gsl_multiroot_fdfsolver_hybridj, gsl_multiroot_fdfsolver_newton, gsl_multiroot_fdfsolver_gnewton };
    if (type_idx < 1 || type_idx > 4) return 0;
    return gsl_multiroot_fdfsolver_alloc(tbl[type_idx], n);
}
__attribute__((export_name("lind_gsl_multiroot_fdfsolver_set")))
int lind_gsl_multiroot_fdfsolver_set(struct gsl_multiroot_fdfsolver *s, size_t n, struct gsl_vector *x) {
    struct gsl_multiroot_function_fdf_s *F = malloc(sizeof *F);   // must outlive the solver
    if (!F) return -1;
    F->f = lind_mrfdf_f;
    F->df = lind_mrfdf_df;
    F->fdf = lind_mrfdf_fdf;
    F->n = n;
    F->params = 0;
    return gsl_multiroot_fdfsolver_set(s, F, x);
}
__attribute__((export_name("lind_gsl_multiroot_fdfsolver_iterate")))
int lind_gsl_multiroot_fdfsolver_iterate(struct gsl_multiroot_fdfsolver *s) { return gsl_multiroot_fdfsolver_iterate(s); }
__attribute__((export_name("lind_gsl_multiroot_fdfsolver_root")))
struct gsl_vector *lind_gsl_multiroot_fdfsolver_root(struct gsl_multiroot_fdfsolver *s) { return gsl_multiroot_fdfsolver_root(s); }
__attribute__((export_name("lind_gsl_multiroot_fdfsolver_free")))
void lind_gsl_multiroot_fdfsolver_free(struct gsl_multiroot_fdfsolver *s) { gsl_multiroot_fdfsolver_free(s); }
