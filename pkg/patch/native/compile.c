#define _GNU_SOURCE
#include <dlfcn.h>
#include <llvm-c/Analysis.h>
#include <llvm-c/Core.h>
#include <llvm-c/IRReader.h>
#include <llvm-c/LLJIT.h>
#include <llvm-c/Target.h>
#include <llvm-c/TargetMachine.h>
#include <llvm-c/Transforms/PassBuilder.h>
#include <openssl/evp.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#include "jit_kernels.h"
#include "object_store.h"

#define PASSES "function(early-cse,dce)"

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
    void *pending;
    size_t pending_size;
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

// Only an application host opts in, before any preparation threads start.
// Library users and plugin callbacks never acquire filesystem authority.
static unsigned char build[64];
static int requested, tracing, persistent, config_frozen;
static unsigned char target_key[32];

void bmz_patch_enable_cache(const uint8_t *identity, size_t n, uint64_t trace) {
    if (n != sizeof build) return;
    pthread_mutex_lock(&cache_lock);
    if (!config_frozen) {
        memcpy(build, identity, n);
        requested = 1;
        tracing = trace != 0;
    }
    pthread_mutex_unlock(&cache_lock);
}

// The same LLVM version can be rebuilt with different target defaults.
// Include the actual loaded library's identity as well as the runtime version.
static int target_identity(void) {
    Dl_info info;
    struct stat st;
    if (!dladdr((void *)&LLVMOrcCreateLLJIT, &info) || stat(info.dli_fname, &st)) return 0;
    unsigned version[3];
    LLVMGetVersion(&version[0], &version[1], &version[2]);
    const uint64_t library[] = {st.st_dev, st.st_ino, st.st_size, st.st_ctim.tv_sec, st.st_ctim.tv_nsec};
    char *cpu = LLVMGetHostCPUName(), *features = LLVMGetHostCPUFeatures();
    // The audio fingerprint covers the helper implementations, their ABI,
    // register layout, code generator and DSP rounding/denormal policy.
    static const char domain[] = "bmz/patch-object/1\0" PASSES "\0" __VERSION__;
    EVP_MD_CTX *h = EVP_MD_CTX_new();
    int ok = h && cpu && features && EVP_DigestInit_ex(h, EVP_sha256(), NULL) &&
        EVP_DigestUpdate(h, domain, sizeof domain) && EVP_DigestUpdate(h, build, sizeof build) &&
        EVP_DigestUpdate(h, version, sizeof version) && EVP_DigestUpdate(h, library, sizeof library) &&
        EVP_DigestUpdate(h, cpu, strlen(cpu) + 1) && EVP_DigestUpdate(h, features, strlen(features) + 1) &&
        EVP_DigestFinal_ex(h, target_key, NULL);
    EVP_MD_CTX_free(h);
    LLVMDisposeMessage(cpu);
    LLVMDisposeMessage(features);
    return ok;
}

static int object_key(const Code *code, unsigned char key[32]) {
    if (!persistent) return 0;
    const char *triple = LLVMOrcLLJITGetTripleString(code->jit);
    const char *layout = LLVMOrcLLJITGetDataLayoutStr(code->jit);
    EVP_MD_CTX *h = EVP_MD_CTX_new();
    int ok = h && EVP_DigestInit_ex(h, EVP_sha256(), NULL) &&
        EVP_DigestUpdate(h, target_key, sizeof target_key) &&
        EVP_DigestUpdate(h, triple, strlen(triple) + 1) &&
        EVP_DigestUpdate(h, layout, strlen(layout) + 1) &&
        EVP_DigestUpdate(h, code->ir, code->len) && EVP_DigestFinal_ex(h, key, NULL);
    EVP_MD_CTX_free(h);
    return ok;
}

static pthread_once_t once = PTHREAD_ONCE_INIT;
static int unavailable;
static void initialize(void) {
    // NativeCode is shareable. Freeze its policy at the first compile, even
    // if a host incorrectly tries to configure it after starting workers.
    pthread_mutex_lock(&cache_lock);
    config_frozen = 1;
    pthread_mutex_unlock(&cache_lock);
    unavailable = LLVMInitializeNativeTarget() || LLVMInitializeNativeAsmPrinter();
    persistent = !unavailable && requested && target_identity() && jit_store_init();
}

static size_t diagnostic(uint8_t *dst, size_t cap, const char *msg) {
    size_t n = strlen(msg);
    if (n > cap) n = cap;
    memcpy(dst, msg, n);
    return n;
}

static void close_jit(LLVMOrcLLJITRef jit) {
    LLVMErrorRef err = LLVMOrcDisposeLLJIT(jit);
    if (err) LLVMConsumeError(err);
}

static void dispose(Code *code) {
    if (code->jit) close_jit(code->jit);
    free(code->pending);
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

// Keep calls relocatable. The JIT, not the cached object, owns the current
// process's addresses. Do not expose the host symbol table to patch code.
static LLVMErrorRef open_jit(Code *code) {
    LLVMErrorRef err = LLVMOrcCreateLLJIT(&code->jit, NULL);
    if (err) return err;
#define BIND(fn) { LLVMOrcLLJITMangleAndIntern(code->jit, #fn), \
    { (uintptr_t)&fn, { LLVMJITSymbolGenericFlagsCallable | LLVMJITSymbolGenericFlagsExported, 0 } } }
    LLVMOrcCSymbolMapPair helpers[] = {
        BIND(bmz_patch_tanh), BIND(bmz_patch_tan), BIND(bmz_patch_sin),
        BIND(jit_recip), BIND(jit_pow), BIND(jit_exp2), BIND(jit_log2), BIND(jit_sqrt),
        BIND(jit_phase_sine), BIND(jit_lfo), BIND(phase_mod), BIND(jit_saw), BIND(jit_square),
        BIND(jit_white), BIND(jit_pole), BIND(jit_resonator), BIND(jit_slew), BIND(jit_adsr)
    };
#undef BIND
    LLVMOrcMaterializationUnitRef symbols = LLVMOrcAbsoluteSymbols(helpers, sizeof helpers / sizeof *helpers);
    err = LLVMOrcJITDylibDefine(LLVMOrcLLJITGetMainJITDylib(code->jit), symbols);
    if (err) LLVMOrcDisposeMaterializationUnit(symbols);
    return err;
}

// ORC owns the unrelocated buffer and may consume it during lookup. Do not
// publish an object until the entire module has linked successfully.
static LLVMErrorRef capture_object(void *opaque, LLVMMemoryBufferRef *buffer) {
    Code *code = opaque;
    size_t size = LLVMGetBufferSize(*buffer);
    if (size && size <= JIT_OBJECT_LIMIT && !code->pending) {
        code->pending = malloc(size);
        if (code->pending) {
            memcpy(code->pending, LLVMGetBufferStart(*buffer), size);
            code->pending_size = size;
        }
    }
    return NULL;
}

static size_t materialize(Code *code, Step *step, uint8_t *message, size_t cap) {
    LLVMErrorRef err = open_jit(code);
    if (err) goto failed;
    unsigned char key[32];
    LLVMOrcExecutorAddress address;
    int cacheable = object_key(code, key);
    if (cacheable) {
        LLVMMemoryBufferRef object = jit_store_get(key, &code->expr_mask);
        if (object) {
            err = LLVMOrcLLJITAddObjectFile(code->jit, LLVMOrcLLJITGetMainJITDylib(code->jit), object);
            if (!err) err = LLVMOrcLLJITLookup(code->jit, &address, "patch_step");
            if (!err) {
                if (tracing) fputs("bmz-jit: hit\n", stderr);
                *step = (Step)(uintptr_t)address;
                return 0;
            }
            // A rejected object can leave definitions in the failed dylib.
            LLVMConsumeError(err);
            close_jit(code->jit);
            code->jit = NULL;
            err = open_jit(code);
            if (err) goto failed;
        }
        LLVMOrcObjectTransformLayerSetTransform(LLVMOrcLLJITGetObjTransformLayer(code->jit), capture_object, code);
    }
    code->expr_mask = 0;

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
    // Fold duplicate inputs and calls using the declaration attributes.
    LLVMPassBuilderOptionsRef passes = LLVMCreatePassBuilderOptions();
    err = LLVMRunPasses(module, PASSES, NULL, passes);
    LLVMDisposePassBuilderOptions(passes);
    if (err) {
        LLVMDisposeModule(module);
        LLVMContextDispose(context);
        goto failed;
    }
    LLVMSetTarget(module, LLVMOrcLLJITGetTripleString(code->jit));
    LLVMSetDataLayout(module, LLVMOrcLLJITGetDataLayoutStr(code->jit));
    LLVMOrcThreadSafeContextRef shared = LLVMOrcCreateNewThreadSafeContextFromLLVMContext(context);
    LLVMOrcThreadSafeModuleRef unit = LLVMOrcCreateNewThreadSafeModule(module, shared);
    LLVMOrcDisposeThreadSafeContext(shared);
    err = LLVMOrcLLJITAddLLVMIRModule(code->jit, LLVMOrcLLJITGetMainJITDylib(code->jit), unit);
    if (err) goto failed;
    // Lookup materializes the whole function now, not on the first frame.
    err = LLVMOrcLLJITLookup(code->jit, &address, "patch_step");
    if (err) goto failed;
    if (code->pending) {
        jit_store_put(key, code->expr_mask, code->pending, code->pending_size);
        free(code->pending);
        code->pending = NULL;
    }
    if (tracing) fputs("bmz-jit: compiled\n", stderr);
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
