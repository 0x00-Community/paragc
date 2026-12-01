#!/bin/bash
# HotSpot launcher: bench-hotspot <workload> <threads>, with the classes next to this script (built by build.sh).
# Environment: HOTSPOT_GC = g1 (default) | parallel | zgc | shenandoah; JAVA (default: java on PATH); JAVA_OPTS for extra JVM options.
# Threads = ParallelGCThreads = ConcGCThreads (and the mutator threads of alloc-mt).
set -euo pipefail
dir=$(cd "$(dirname "$0")" && pwd)
threads=${2:?usage: bench-hotspot <workload> <threads>}
gc=${HOTSPOT_GC:-g1}
case $gc in
    g1) flags=(-XX:+UseG1GC) ;;
    parallel) flags=(-XX:+UseParallelGC) ;;
    zgc) flags=(-XX:+UseZGC -XX:+ZGenerational) ;;
    shenandoah) flags=(-XX:+UseShenandoahGC) ;;
    *) echo "unknown HOTSPOT_GC $gc (g1 / parallel / zgc / shenandoah)" >&2; exit 1 ;;
esac
# pause-cms: a concurrent cycle; only G1 needs to be told that System.gc() should start one. Parallel has none
if [ "$1" = pause-cms ]; then
    case $gc in
        g1) flags+=(-XX:+ExplicitGCInvokesConcurrent) ;;
        parallel) echo "hotspot-parallel does not support pause-cms" >&2; exit 2 ;;
    esac
fi
# shellcheck disable=SC2086
exec "${JAVA:-java}" "${flags[@]}" -XX:ParallelGCThreads="$threads" -XX:ConcGCThreads="$threads" \
    -Dbench.name="hotspot-$gc" ${JAVA_OPTS:-} -cp "$dir/hotspot-classes" Bench "$@"
