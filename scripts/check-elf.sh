#!/usr/bin/env bash
# Inspect a trusted native build artifact (ldd can invoke its loader).
set -euo pipefail
export LC_ALL=C

fail() {
    echo "ELF gate: $*" >&2
    exit 1
}

usage() {
    echo "Usage: $0 [--max-glibc MAJOR.MINOR] <path-to-elf-binary>" >&2
    exit 2
}

limit=
if [[ ${1:-} == --max-glibc ]]; then
    [[ ${2:-} =~ ^[0-9]+\.[0-9]+$ ]] || usage
    limit=$2
    shift 2
fi
[[ $# == 1 && $1 != -* ]] || usage
binary=$1
[[ -f $binary ]] || fail "file not found: $binary"
for tool in readelf ldd awk; do
    command -v "$tool" >/dev/null || fail "missing required tool: $tool"
done

baseline() {
    case "$1" in
        libgcc_s.so.1|libm.so.6|libc.so.6|ld-linux-x86-64.so.2|ld-linux-aarch64.so.2) return 0 ;;
        *) return 1 ;;
    esac
}

dynamic=$(readelf -d "$binary") || fail "readelf -d failed for $binary"
needed=()
unexpected=()
while IFS= read -r line; do
    [[ $line == *'(NEEDED)'* ]] || continue
    [[ $line =~ \[(.+)\] ]] || fail "invalid DT_NEEDED: $line"
    name=${BASH_REMATCH[1]}
    needed+=("$name")
    baseline "$name" || unexpected+=("$name")
done <<< "$dynamic"
(( ${#unexpected[@]} == 0 )) || fail "unexpected DT_NEEDED: ${unexpected[*]}"

resolved=$(ldd "$binary" 2>&1) || fail "ldd failed for $binary: $resolved"
count=0
while read -r name arrow path rest; do
    [[ -n $name ]] || continue
    [[ "$arrow $path $rest" != *"not found"* ]] || fail "ldd: $name not found"
    case "$name" in
        statically) [[ $arrow == linked && -z $path ]] || fail "invalid ldd output"
            continue ;;
        linux-vdso.so.1|linux-gate.so.1) ;;
        *) baseline "${name##*/}" || fail "unexpected ldd entry: $name" ;;
    esac
    if [[ $arrow == '=>' ]]; then
        baseline "${path##*/}" || fail "unexpected ldd resolution: $name => $path"
    fi
    ((count += 1))
done <<< "$resolved"
(( count <= 5 )) || fail "ldd resolved $count shared objects (maximum 5)"
(( count > 0 || ${#needed[@]} == 0 )) || fail "ldd returned no libraries for dynamic binary"

versions=$(readelf --version-info "$binary") || fail "readelf --version-info failed for $binary"
awk -v limit="$limit" '
    function newer(a, b,    x, y, i) {
        split(a, x, /[.]/)
        split(b, y, /[.]/)
        for (i = 1; i <= 3; i++)
            if (x[i]+0 != y[i]+0) return x[i]+0 > y[i]+0
        return 0
    }
    {
        while (match($0, /GLIBC_[0-9]+[.][0-9]+([.][0-9]+)?/)) {
            version = substr($0, RSTART+6, RLENGTH-6)
            if (!maximum || newer(version, maximum)) maximum = version
            $0 = substr($0, RSTART+RLENGTH)
        }
    }
    END {
        print "Max GLIBC symbol version:", (maximum ? maximum : "none")
        if (limit && newer(maximum, limit)) {
            print "ELF gate: GLIBC " maximum " exceeds " limit > "/dev/stderr"
            exit 1
        }
    }
' <<< "$versions"
echo "PASS: DT_NEEDED: ${needed[*]:-none} | ldd: $count/5"
