#include <llvm-c/Analysis.h>
#include <llvm-c/Core.h>
#include <llvm-c/IRReader.h>
#include <llvm-c/LLJIT.h>
#include <llvm-c/Target.h>
#include <llvm-c/Transforms/PassBuilder.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "jit_kernels.h"

// Set only the current thread's subnormal controls. A render quantum
// borrows its caller's thread, including its rounding and exception modes.
#if defined(__x86_64__)
#include <xmmintrin.h>
#define AUDIO_FLUSH 0x8040u  // MXCSR: FTZ and DAZ
static uint64_t fp_mode(void) { return _mm_getcsr(); }
static void set_fp_mode(uint64_t mode) { _mm_setcsr((unsigned)mode); }
#elif defined(__aarch64__)
#define AUDIO_FLUSH (1ull << 24)  // FPCR: FZ
static uint64_t fp_mode(void) {
    uint64_t mode;
    __asm__ volatile("mrs %0, fpcr" : "=r"(mode));
    return mode;
}
static void set_fp_mode(uint64_t mode) {
    __asm__ volatile("msr fpcr, %0" : : "r"(mode));
}
#endif

uint64_t bmz_patch_audio_begin(void) {
#ifdef AUDIO_FLUSH
    uint64_t mode = fp_mode();
    uint64_t missing = AUDIO_FLUSH & ~mode;
    if (missing) set_fp_mode(mode | missing);
    return missing;
#else
    return 0;
#endif
}

void bmz_patch_audio_end(uint64_t changed) {
#ifdef AUDIO_FLUSH
    if (changed) set_fp_mode(fp_mode() & ~(changed & AUDIO_FLUSH));
#else
    (void)changed;
#endif
}

// No Blood storage is retained. Only process-local, statically known leaf
// functions are bound; signal, parameter and state arrays are call borrows.
typedef uint64_t (*Step)(float *, const double *, const float *, float *,
                         uint64_t, float, uint64_t);
typedef struct Code {
    LLVMOrcLLJITRef jit;
    Step step;
    uint64_t expr_mask;
    atomic_size_t refs;
    struct Code *next;
    size_t len;
    char ir[];
} Code;

// Entries exist only as long as a State uses them. Compare the emitted code,
// not a public digest: scope, revision and default knobs need not match, but
// every embedded constant and arena offset must. Unrelated compiles can run
// concurrently. A null step denotes a compile in progress.
static Code *cache;
static pthread_mutex_t cache_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t published = PTHREAD_COND_INITIALIZER;

static void unlink_code(Code *code) {
    Code **entry = &cache;
    while (*entry != code) entry = &(*entry)->next;
    *entry = code->next;
}

static pthread_once_t once = PTHREAD_ONCE_INIT;
static int unavailable;
static void initialize(void) {
    unavailable = LLVMInitializeNativeTarget() || LLVMInitializeNativeAsmPrinter();
}

static size_t diagnostic(uint8_t *dst, size_t cap, const char *msg) {
    size_t n = strlen(msg);
    if (n > cap) n = cap;
    memcpy(dst, msg, n);
    return n;
}

static void dispose(Code *code) {
    if (code->jit) {
        LLVMErrorRef err = LLVMOrcDisposeLLJIT(code->jit);
        if (err) LLVMConsumeError(err);
    }
    free(code);
}

// The allocation carrying the token is owned by one State. A structural
// clone copies its numeric cookie, not ownership of the executable mapping.
static void bind_owner(uint64_t *token, Code *code) {
    token[0] = (uintptr_t)token;
    token[1] = (uintptr_t)code;
    token[2] = code->expr_mask;
}
static Code *owner(const uint64_t *token, size_t count) {
    if (count != 3 || token[0] != (uintptr_t)token || !token[1]) abort();
    return (Code *)(uintptr_t)token[1];
}

// Resolve calls before materialization without exporting the host's symbol
// table to the JIT or depending on executable linker visibility.
static void bind_kernels(LLVMContextRef context, LLVMModuleRef module) {
    LLVMTypeRef word = LLVMInt64TypeInContext(context);
#define BIND(fn) do {                                                           \
    LLVMValueRef decl = LLVMGetNamedFunction(module, #fn);                        \
    if (decl) {                                                                 \
        LLVMValueRef address = LLVMConstInt(word, (uintptr_t)&fn, 0);            \
        LLVMReplaceAllUsesWith(decl, LLVMConstIntToPtr(address, LLVMTypeOf(decl))); \
        LLVMDeleteFunction(decl);                                               \
    }                                                                           \
} while (0)
    BIND(bmz_patch_tanh);
    BIND(bmz_patch_tan);
    BIND(jit_recip);
    BIND(jit_pow);
    BIND(jit_exp2);
    BIND(jit_log2);
    BIND(jit_sqrt);
    BIND(jit_phase_sine);
    BIND(jit_lfo);
    BIND(bmz_patch_sin);
    BIND(phase_mod);
    BIND(jit_saw);
    BIND(jit_square);
    BIND(jit_white);
    BIND(jit_pole);
    BIND(jit_resonator);
    BIND(jit_slew);
    BIND(jit_adsr);
#undef BIND
}

static size_t materialize(Code *code, Step *step, uint8_t *message, size_t cap) {
    LLVMErrorRef err = LLVMOrcCreateLLJIT(&code->jit, NULL);
    if (err) goto failed;

    LLVMContextRef context = LLVMContextCreate();
    LLVMMemoryBufferRef buffer = LLVMCreateMemoryBufferWithMemoryRange(
        code->ir, code->len, "patch", 1);
    LLVMModuleRef module = NULL;
    char *why = NULL;
    int invalid = LLVMParseIRInContext2(context, buffer, &module, &why);
    LLVMDisposeMemoryBuffer(buffer);
    if (invalid || LLVMVerifyModule(module, LLVMReturnStatusAction, &why)) {
        size_t n = diagnostic(message, cap, why);
        LLVMDisposeMessage(why);
        if (module) LLVMDisposeModule(module);
        LLVMContextDispose(context);
        return n;
    }
    LLVMDisposeMessage(why);
    LLVMValueRef mask = LLVMGetNamedGlobal(module, "patch_expr");
    if (mask) {
        code->expr_mask = LLVMConstIntGetZExtValue(LLVMGetInitializer(mask));
        LLVMDeleteGlobal(mask);
    }
    // LLJIT's instruction selector alone does not run the IR optimizer.
    // Merge identical inputs and coefficient calculations before replacing
    // declarations (which carry the pure scalar call attributes).
    LLVMPassBuilderOptionsRef passes = LLVMCreatePassBuilderOptions();
    err = LLVMRunPasses(module, "function(early-cse,dce)", NULL, passes);
    LLVMDisposePassBuilderOptions(passes);
    if (err) {
        LLVMDisposeModule(module);
        LLVMContextDispose(context);
        goto failed;
    }
    bind_kernels(context, module);
    LLVMSetTarget(module, LLVMOrcLLJITGetTripleString(code->jit));
    LLVMSetDataLayout(module, LLVMOrcLLJITGetDataLayoutStr(code->jit));
    LLVMOrcThreadSafeContextRef shared = LLVMOrcCreateNewThreadSafeContextFromLLVMContext(context);
    LLVMOrcThreadSafeModuleRef unit = LLVMOrcCreateNewThreadSafeModule(module, shared);
    LLVMOrcDisposeThreadSafeContext(shared);
    err = LLVMOrcLLJITAddLLVMIRModule(code->jit, LLVMOrcLLJITGetMainJITDylib(code->jit), unit);
    if (err) goto failed;
    // Lookup materializes the whole function now, not on the first frame.
    LLVMOrcExecutorAddress address;
    err = LLVMOrcLLJITLookup(code->jit, &address, "patch_step");
    if (err) goto failed;
    *step = (Step)(uintptr_t)address;
    return 0;

failed: {
        char *text = LLVMGetErrorMessage(err);
        size_t n = diagnostic(message, cap, text);
        LLVMDisposeErrorMessage(text);
        return n;
    }
}

size_t bmz_patch_compile(const uint8_t *ir, size_t len, uint64_t *token, size_t count,
                         uint8_t *message, size_t cap) {
    if (count != 3 || !cap) abort();
    pthread_once(&once, initialize);
    if (unavailable) return diagnostic(message, cap, "LLVM native target unavailable");
    if (len > SIZE_MAX - sizeof(Code) - 1)
        return diagnostic(message, cap, "native patch module too large");

    pthread_mutex_lock(&cache_lock);
    Code *code;
    for (;;) {
        for (code = cache; code; code = code->next) {
            if (len == code->len && !memcmp(ir, code->ir, len)) break;
        }
        if (!code) break;
        if (code->step) {
            atomic_fetch_add_explicit(&code->refs, 1, memory_order_relaxed);
            pthread_mutex_unlock(&cache_lock);
            bind_owner(token, code);
            return 0;
        }
        pthread_cond_wait(&published, &cache_lock);
    }
    code = calloc(1, sizeof *code + len + 1);
    if (!code) {
        pthread_mutex_unlock(&cache_lock);
        return diagnostic(message, cap, "out of memory allocating native patch");
    }
    memcpy(code->ir, ir, len);
    code->len = len;
    atomic_init(&code->refs, 1);
    code->next = cache;
    cache = code;
    pthread_mutex_unlock(&cache_lock);

    Step step = NULL;
    size_t n = materialize(code, &step, message, cap);
    pthread_mutex_lock(&cache_lock);
    if (n) unlink_code(code);
    else code->step = step;
    pthread_cond_broadcast(&published);
    pthread_mutex_unlock(&cache_lock);
    if (n) dispose(code);
    else bind_owner(token, code);
    return n;
}

void bmz_patch_retain(const uint64_t *from, size_t count, uint64_t *to, size_t size) {
    if (size != 3) abort();
    Code *code = owner(from, count);
    atomic_fetch_add_explicit(&code->refs, 1, memory_order_relaxed);
    bind_owner(to, code);
}
void bmz_patch_release(uint64_t *token, size_t count) {
    Code *code = owner(token, count);
    token[1] = 0;
    pthread_mutex_lock(&cache_lock);
    int last = atomic_fetch_sub_explicit(&code->refs, 1, memory_order_acq_rel) == 1;
    if (last) unlink_code(code);
    pthread_mutex_unlock(&cache_lock);
    if (last) dispose(code);
}
uint64_t bmz_patch_step(const uint64_t *token, size_t count, float *regs,
                        const double *params, const float *in, float *fast,
                        uint64_t voice, float age, uint64_t resume) {
    return owner(token, count)->step(regs, params, in, fast, voice, age, resume);
}
