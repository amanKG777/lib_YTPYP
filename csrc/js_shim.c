/* Minimal C interface to QuickJS for js.rs. Keeping JSValue on this side means no
   architecture-specific Rust bindings are needed (JSValue's layout differs on 32-bit).
   The engine gets no file, network or OS access: quickjs-libc is not compiled in. */
#include "quickjs.h"
#include <stdlib.h>
#include <string.h>
#include <windows.h>

typedef struct {
    JSRuntime *rt;
    JSContext *ctx;
    ULONGLONG deadline;
} ytjs_engine;

static int on_interrupt(JSRuntime *rt, void *opaque) {
    (void)rt;
    return GetTickCount64() > ((ytjs_engine *)opaque)->deadline;
}

void ytjs_free(ytjs_engine *e) {
    if (!e) return;
    if (e->ctx) JS_FreeContext(e->ctx);
    if (e->rt) JS_FreeRuntime(e->rt);
    free(e);
}

/* The engine must only be used on the thread that created it. */
ytjs_engine *ytjs_new(size_t stack_size, size_t memory_limit) {
    ytjs_engine *e = calloc(1, sizeof(*e));
    if (!e) return NULL;
    e->rt = JS_NewRuntime();
    if (e->rt) {
        JS_SetMaxStackSize(e->rt, stack_size);
        JS_SetMemoryLimit(e->rt, memory_limit);
        JS_SetInterruptHandler(e->rt, on_interrupt, e);
        e->ctx = JS_NewContext(e->rt);
    }
    if (!e->ctx) {
        ytjs_free(e);
        return NULL;
    }
    return e;
}

static char *copy_text(JSContext *ctx, JSValue v, size_t *out_len) {
    size_t n = 0;
    const char *s = JS_ToCStringLen(ctx, &n, v);
    char *out = NULL;
    if (s) {
        out = malloc(n + 1);
        if (out) {
            memcpy(out, s, n + 1);
            *out_len = n;
        }
        JS_FreeCString(ctx, s);
    }
    return out;
}

/* Evaluates `code` (NUL-terminated). With `input`, the result must be a function, which is
   then called with that string. Returns the result (or the error, with *ok = 0) as text to be
   released with ytjs_free_text, or NULL. */
char *ytjs_run(ytjs_engine *e, const char *code, size_t code_len, const char *input, size_t input_len,
               unsigned timeout_ms, size_t *out_len, int *ok) {
    JSContext *ctx = e->ctx;
    JSValue result, fn;
    char *out;
    *ok = 0;
    *out_len = 0;
    e->deadline = GetTickCount64() + timeout_ms;

    result = JS_Eval(ctx, code, code_len, "solver.js", JS_EVAL_TYPE_GLOBAL);
    if (!JS_IsException(result) && input) {
        JSValue arg = JS_NewStringLen(ctx, input, input_len);
        fn = result;
        result = JS_Call(ctx, fn, JS_UNDEFINED, 1, &arg);
        JS_FreeValue(ctx, arg);
        JS_FreeValue(ctx, fn);
    }
    if (JS_IsException(result)) {
        result = JS_GetException(ctx);
    } else {
        *ok = 1;
    }
    out = copy_text(ctx, result, out_len);
    JS_FreeValue(ctx, result);
    return out;
}

void ytjs_free_text(char *p) {
    free(p);
}
