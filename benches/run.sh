#!/bin/bash
# Run the comparison benchmarks: each configuration runs REPS times, keeping the minimum, and prints a Markdown table.
#   ./run.sh                       every library
#   ./run.sh paragc cppgc          only these
# Environment: REPS (default 5), THREADS (thread count of the parallel runs, default nproc), RUSTY_V8_ARCHIVE (the V8 static library for cppgc; downloaded when unset),
#              JAVA / JAVAC / JAVA_OPTS for the HotSpot runs (see hotspot/bench-hotspot.sh), GOGC for the Go runs
set -euo pipefail
cd "$(dirname "$0")"
REPS=${REPS:-5}
THREADS=${THREADS:-$(nproc)}
LIBS=("$@")
[ ${#LIBS[@]} -eq 0 ] && LIBS=(paragc paragc-public cppgc cppgc-par cppgc-detached gc-arena rust-gc dumpster go hotspot-g1 hotspot-parallel hotspot-zgc hotspot-shenandoah)
# cppgc-par / cppgc-detached are both bench-cppgc: the former turns on every parallel / concurrent marking option, the latter does not attach an isolate (CPPGC_HEAP=detached)
CPPGC_PAR="--parallel-marking --concurrent-marking --cppheap-concurrent-marking --cppheap-incremental-marking --concurrent-marking-max-worker-num=$THREADS"
# go / hotspot-* are not Rust: Go builds bench-go, hotspot/build.sh the classes and the bench-hotspot launcher (HOTSPOT_GC picks the collector)
RUST_LIBS=()
for lib in "${LIBS[@]}"; do
    case $lib in
        cppgc-par | cppgc-detached) ;;
        go) (cd go && go build -o ../target/release/bench-go .) ;;
        hotspot-*) [ -n "${HOTSPOT_BUILT:-}" ] || { ./hotspot/build.sh; HOTSPOT_BUILT=1; } ;;
        *) RUST_LIBS+=("$lib") ;;
    esac
done
[ ${#RUST_LIBS[@]} -gt 0 ] && cargo build --release -q $(printf -- '-p bench-%s ' "${RUST_LIBS[@]}")

# One run of a library: bench <lib> <workload> <threads>
bench() {
    case $1 in
        cppgc-par) V8_FLAGS="$CPPGC_PAR" timeout 300 ./target/release/bench-cppgc "$2" "$3" 2>/dev/null ;;
        cppgc-detached) CPPGC_HEAP=detached timeout 300 ./target/release/bench-cppgc "$2" "$3" 2>/dev/null ;;
        hotspot-*) HOTSPOT_GC=${1#hotspot-} timeout 300 ./target/release/bench-hotspot "$2" "$3" 2>/dev/null ;;
        *) timeout 300 "./target/release/bench-$1" "$2" "$3" 2>/dev/null ;;
    esac
}

# (workload, threads) supported by each library
configs() {
    case $1 in
        paragc) echo "pause 1" "pause 4" "pause $THREADS" "pause-cm 1" "pause-cm 4" "pause-cm $THREADS" "pause-cs 1" "pause-cs 4" "pause-cs $THREADS" "pause-cms 1" "pause-cms 4" "pause-cms $THREADS" "gcbench 1" "gcbench 4" "gcbench $THREADS" "alloc-mt 1" "alloc-mt 4" "alloc-mt $THREADS" ;;
        paragc-public) echo "pause 1" "pause 4" "pause $THREADS" "gcbench 1" "gcbench 4" "gcbench $THREADS" ;;
        cppgc | cppgc-par | cppgc-detached) echo "pause 1" "pause 4" "pause $THREADS" "gcbench 1" "gcbench 4" "gcbench $THREADS" ;;
        go | hotspot-g1 | hotspot-zgc | hotspot-shenandoah) echo "pause 1" "pause 4" "pause $THREADS" "pause-cms 1" "pause-cms 4" "pause-cms $THREADS" "gcbench 1" "gcbench 4" "gcbench $THREADS" "alloc-mt 1" "alloc-mt 4" "alloc-mt $THREADS" ;;
        hotspot-parallel) echo "pause 1" "pause 4" "pause $THREADS" "gcbench 1" "gcbench 4" "gcbench $THREADS" "alloc-mt 1" "alloc-mt 4" "alloc-mt $THREADS" ;;
        dumpster) echo "pause 1" "gcbench 1" "alloc-mt 1" "alloc-mt 4" "alloc-mt $THREADS" ;;
        *) echo "pause 1" "gcbench 1" ;;
    esac
}

echo "| Library | Workload | Threads | Wall ms (min of $REPS) | CPU ms of that run | CPU ÷ wall |"
echo "|---|---|---:|---:|---:|---:|"
for lib in "${LIBS[@]}"; do
    while read -r workload threads; do
        best=""
        for _ in $(seq "$REPS"); do
            line=$(bench "$lib" "$workload" "$threads")
            best=$(printf '%s\n%s\n' "$best" "$line" | grep . | sort -t$'\t' -k4 -g | head -1)
        done
        echo "$best" | awk -F'\t' -v lib="$lib" '{
            wall = ($4 < 0.1 ? sprintf("%.3f", $4) : sprintf("%.2f", $4))   # sub-0.1 ms pauses (Go, ZGC, paragc pause-cms) need the third digit
            if ($4 == 0 || $5 == 0) printf "| %s | %s | %s | %s | %s | – |\n", lib, $2, $3, wall, ($5 == 0 ? "–" : sprintf("%.2f", $5))
            else printf "| %s | %s | %s | %s | %.2f | %.1f |\n", lib, $2, $3, wall, $5, $5 / $4
        }'
    done < <(configs "$lib" | tr ' ' '\n' | paste - -)
done

# Fragmentation load (four sizes, random lifetimes, about 80 MB live): time and RSS after collection / at peak, in a table of its own
FRAG_LIBS=()
for lib in "${LIBS[@]}"; do
    case $lib in paragc | cppgc | cppgc-detached | go | hotspot-*) FRAG_LIBS+=("$lib") ;; esac
done
if [ ${#FRAG_LIBS[@]} -gt 0 ]; then
    echo
    echo "| Library | Threads | Wall ms (min of $REPS) | RSS after collection MB | Peak RSS MB |"
    echo "|---|---:|---:|---:|---:|"
    for lib in "${FRAG_LIBS[@]}"; do
        for threads in 1 "$THREADS"; do
            best=""
            for _ in $(seq "$REPS"); do
                line=$(bench "$lib" frag "$threads")
                best=$(printf '%s\n%s\n' "$best" "$line" | grep . | sort -t$'\t' -k4 -g | head -1)
            done
            echo "$best" | awk -F'\t' -v lib="$lib" '{printf "| %s | %s | %.2f | %.1f | %.1f |\n", lib, $3, $4, $6, $7}'
        done
    done
fi
