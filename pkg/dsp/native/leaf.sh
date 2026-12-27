#!/usr/bin/env bash
# Accept only the numeric leaf emitted by Blood 0.0.23 for Linux x86-64.
# No IR rewriting: use LLVM's own symbol selection and dead-code elimination.
set -euo pipefail
cd "$1"
export LC_ALL=C
fail() { echo "unqualified Blood leaf: $*" >&2; exit 1; }
exports=bmz_voice_block,bmz_voice_note,bmz_voice_prepare
llvm-link ir/*.ll -o all.bc
llvm-dis all.bc -o all.ll

# The program constructor owns the executable's crash handlers and signal
# stack. It must never install signal handlers in the DAW. Prove it doesn't
# initialize anything the leaf needs, before excluding it. Reject ABI drift.
grep -Fxq '@llvm.global_ctors = appending global [1 x { i32, ptr, ptr }] [{ i32, ptr, ptr } { i32 65535, ptr @__blood_rt_init, ptr null }]' all.ll || fail constructors
grep -Eq '^define private void @__blood_trap_common\(ptr %site, ptr %msg, i64 %fpi\) #[0-9]+ \{$' all.ll || fail 'trap hook ABI'
llvm-extract --recursive --func=__blood_rt_init -S all.bc -o ctor.ll
if grep -q '@__blood_rt_tls' ctor.ll; then fail 'constructor touches kernel TLS'; fi
ctor_state=$(awk '/^@.* = .*global / {print $1}' ctor.ll | sort)
[[ $ctor_state == $'@__blood_altstack_key\n@__blood_altstack_key_ok\n@__blood_altstack_ready\n@__blood_crash_enabled\n@__blood_no_backtrace' ]] || fail 'constructor state'

# Keep all native input/alias checks and error sites. Only the terminal,
# non-returning trap handler is externalized to the checked ABI boundary.
llvm-extract --delete --glob=llvm.global_ctors --func=__blood_trap_common all.bc -o library.bc
opt -passes='internalize,globaldce' -internalize-public-api-list="$exports" library.bc -o reachable.bc
llvm-dis reachable.bc -o reachable.ll
# Check before constant propagation too: a table populated by an excluded
# constructor must not be mistaken for its static initializer and folded.
state=$(awk '/^@.* = / && !/ constant / {print}' reachable.ll)
[[ $state == '@__blood_rt_tls = internal thread_local(initialexec) global [512 x i8] zeroinitializer, align 16' ]] || fail 'reachable non-leaf state'
opt -passes='default<O3>,globaldce,verify' reachable.bc -o leaf.bc
llvm-dis leaf.bc -o leaf.ll
state=$(awk '/^@.* = / && !/ constant / {print}' leaf.ll)
[[ $state == '@__blood_rt_tls = internal thread_local(initialexec) unnamed_addr global [512 x i8] zeroinitializer, align 16' ]] || fail 'unexpected writable or aliased state'
grep -q '^declare hidden void @__blood_trap_common(ptr, ptr, i64)' leaf.ll || fail 'lost trap path'
clang -O3 -fPIC -Wno-override-module -c leaf.bc -o kernel.o
[[ $(nm -u kernel.o | awk '{print $NF}') == __blood_trap_common ]] || fail 'runtime dependencies'
[[ $(nm -g --defined-only kernel.o | awk '{print $NF}' | sort | paste -sd,) == "$exports" ]] || fail 'export set'
readelf -rW kernel.o | grep 'R_X86_64_GOTTPOFF.*__blood_rt_tls' >/dev/null || fail 'requires x86-64 initial-exec TLS'
echo 'leaf: only 3 checked exports, no ctor-dependent state, 512 B static TLS, only import __blood_trap_common'
mv kernel.o leaf.o
