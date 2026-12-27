"""Adapt the pinned executable runtime in the *plugin build directory* only.

The two recursive worklists alone would use 3 KiB of initial-exec TLS,
more than glibc can reserve for a library loaded after thread creation.
Keep the runtime's queue algorithm, including its overflow path. The outer
synchronous drain owns the buffer; nested enqueues access it through one
TLS pointer while the corresponding busy bit is set. No lazy dynamic TLS
lookup, allocation, process-wide hooks or host termination on a trap.
"""
import re
import sys
from pathlib import Path


def require(ok, what):
    if not ok:
        raise SystemExit(f'unqualified Blood plugin runtime: {what}')


def function(ir, name):
    match = re.search(r'^define internal [^\n]* @' + name + r'\([^\n]*\) #\d+ \{\n', ir, re.M)
    require(match, name)
    return match.start(), ir.index('\n}', match.end()) + 2


def worklist(ir, which, fields, flag, operation):
    symbol = f'@__blood_{which}_inline'
    array = f'[64 x {{ {fields} }}]'
    decl = f'{symbol} = internal thread_local(initialexec) global '
    old = f'{decl}{array} zeroinitializer, align 8'
    require(ir.count(symbol) == 4 and ir.count(old) == 1, symbol)
    ir = ir.replace(old, f'{decl}ptr null, align 8')
    ref = f'  %tls_inline = call ptr @llvm.threadlocal.address.p0(ptr {symbol})'
    slot = ref.replace('%tls_inline', '%inline_slot')
    drain = f'__blood_{which}_drain'
    busy = f'  store i1 true, ptr %tls_{flag}, align 1'
    clear = f'  store i1 false, ptr %tls_{flag}, align 1\n  ret void'
    for name in (drain, f'__blood_{which}_push_slow', f'__blood_schedule_{operation}'):
        lo, hi = function(ir, name)
        body = ir[lo:hi]
        require(body.count(ref) == 1 and '%inline_slot' not in body, name)
        if name == drain:
            require(ref + '\n' + busy in body and body.count('ret void') == 1 and clear in body, name)
            body = body.replace(ref, f'{slot}\n  %tls_inline = alloca {array}, align 8\n'
                                     '  store ptr %tls_inline, ptr %inline_slot, align 8')
            body = body.replace(clear, '  store ptr null, ptr %inline_slot, align 8\n' + clear)
        else:
            if operation in name and 'schedule' in name:
                require(f'%busy = load i1, ptr %tls_{flag}' in body and
                        'br i1 %busy, label %enqueue, label %start_drain' in body, name)
            body = body.replace(ref, slot + '\n  %tls_inline = load ptr, ptr %inline_slot, align 8')
        ir = ir[:lo] + body + ir[hi:]
    return ir


ir = Path(sys.argv[1]).read_text()
ir = worklist(ir, 'dead', 'ptr, i64, i64, ptr', 'draining', 'drop')
ir = worklist(ir, 'clone', 'ptr, ptr', 'cloning', 'clone')

# Fail through the same checked C entry guard as a language trap if an
# executable-only service becomes reachable, rather than faking success.
failure = '  call void @__blood_trap_common(ptr null, ptr null, i64 0)\n  unreachable\n}'
for proto in ('void @_exit(i32)', 'i32 @atexit(ptr)', 'i32 @pthread_create(ptr, ptr, ptr, ptr)',
              'i32 @pthread_atfork(ptr, ptr, ptr)', 'i32 @pthread_key_create(ptr, ptr)'):
    ir, count = re.subn(r'^declare ' + re.escape(proto) + r' #\d+$',
                        'define internal ' + proto + ' {\n' + failure, ir, flags=re.M)
    require(count == 1, proto)
# Bounds errors otherwise write an executable backtrace before _exit.
lo, hi = function(ir, '__blood_trap_bounds')
header = ir[lo:ir.index('\n', lo)]
require('(ptr %site, i64 %index, i64 %len)' in header and 'call void @_exit(' in ir[lo:hi], header)
ir = ir[:lo] + header + '\n' + failure + ir[hi:]
sys.stdout.write(ir)
