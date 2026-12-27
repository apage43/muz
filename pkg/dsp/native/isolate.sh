#!/usr/bin/env bash
# Shared by both the numeric proof and the product. Called in a build
# directory with ir/*.ll, fail() and the explicit C export set supplied.
llvm-link ir/*.ll -o all.bc
llvm-dis all.bc -o all.ll

# The executable constructor owns crash handlers and an alternate signal
# stack. It must not run inside a DAW. Reject drift in its ABI or state.
grep -Fxq '@llvm.global_ctors = appending global [1 x { i32, ptr, ptr }] [{ i32, ptr, ptr } { i32 65535, ptr @__blood_rt_init, ptr null }]' all.ll || fail constructors
grep -Eq '^define private void @__blood_trap_common\(ptr %site, ptr %msg, i64 %fpi\) #[0-9]+ \{$' all.ll || fail 'trap hook ABI'
llvm-extract --recursive --func=__blood_rt_init -S all.bc -o ctor.ll
if grep -q '@__blood_rt_tls' ctor.ll; then fail 'constructor touches kernel TLS'; fi
ctor_state=$(awk '/^@.* = .*global / {print $1}' ctor.ll | sort)
[[ $ctor_state == $'@__blood_altstack_key\n@__blood_altstack_key_ok\n@__blood_altstack_ready\n@__blood_crash_enabled\n@__blood_no_backtrace' ]] || fail 'constructor state'

# Keep native input/alias checks and sites. Only the non-returning trap
# reporter is externalized to the library's checked ABI boundary.
llvm-extract --delete --glob=llvm.global_ctors --func=__blood_trap_common all.bc -o library.bc
opt -passes='internalize,globaldce' -internalize-public-api-list="$exports" library.bc -o reachable.bc
llvm-dis reachable.bc -o reachable.ll
