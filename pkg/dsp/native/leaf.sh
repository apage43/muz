#!/usr/bin/env bash
# Accept only the numeric leaf emitted by Blood 0.0.23 for Linux x86-64.
# No IR rewriting: use LLVM's own symbol selection and dead-code elimination.
set -euo pipefail
source_dir=$(cd "$(dirname "$0")" && pwd)
cd "$1"
export LC_ALL=C
fail() { echo "unqualified Blood leaf: $*" >&2; exit 1; }
exports=bmz_voice_block,bmz_voice_note,bmz_voice_prepare
source "$source_dir/isolate.sh"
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
