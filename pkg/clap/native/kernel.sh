#!/usr/bin/env bash
# Linux x86-64 / pinned Blood toolchain. The control side needs the allocator,
# asset readers and shared boxes. Unlike the numeric proof this is not a leaf.
set -euo pipefail
export LC_ALL=C
source_dir=$(cd "$(dirname "$0")/../../dsp/native" && pwd)
native=$(cd "$(dirname "$0")" && pwd)
cd "$1"
fail() { echo "unqualified Blood plugin: $*" >&2; exit 1; }
exports=bmz_kernel_block,bmz_kernel_close,bmz_kernel_event,bmz_kernel_open,bmz_kernel_reset
source "$source_dir/isolate.sh"
# The pinned runtime tests its disabled crash/trace flags even in a library.
# Check after optimization that none of the executable state survived.
grep -Fq '@__blood_rt_tls = internal thread_local(initialexec) global [512 x i8] zeroinitializer, align 16' reachable.ll || fail 'unexpected TLS'
python3 "$native/host_ir.py" reachable.ll | opt -passes='default<O3>,globaldce,verify' -o plugin.bc
llvm-dis plugin.bc -o plugin.ll
if grep -Ff <(printf '%s\n' "$ctor_state") plugin.ll >/dev/null; then fail 'kernel uses executable state'; fi
clang -O3 -fPIC -Wno-override-module -c plugin.bc -o plugin.o
[[ $(nm -g --defined-only plugin.o | awk '{print $NF}' | sort | paste -sd,) == "$exports" ]] || fail 'export set'
imports=$(nm -u plugin.o | awk '{print $NF}')
grep -Fxq __blood_trap_common <<<"$imports" || fail 'lost trap reporter'
if grep -Eq '^(signal|sigaction|sigaltstack|__tls_get_addr|pthread_create|pthread_atfork|pthread_key_create|exit|_exit|atexit|fork)$' <<<"$imports"; then fail 'host process or dynamic TLS dependency'; fi
readelf -rW plugin.o | grep 'R_X86_64_GOTTPOFF.*__blood_rt_tls' >/dev/null || fail 'requires x86-64 initial-exec TLS'
mv plugin.o kernel.o
