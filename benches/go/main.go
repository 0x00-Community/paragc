// Go's runtime GC (concurrent tri-colour mark-sweep, non-moving, paced by GOGC), the same workloads as bench-common.
//
//	bench-go <workload> <threads>
//
// Threads = GOMAXPROCS: the collector takes 25 % of the Ps for background marking plus mutator assists, and in
// alloc-mt it is also the number of mutator goroutines.
//
//   - pause:     one forced cycle, runtime.GC() (marks concurrently, stops the world twice, sweeps everything before returning)
//   - pause-cms: the same cycle, timing only the stop-the-world pauses (MemStats.PauseNs); the CPU column is
//     /cpu/classes/gc/pause:cpu-seconds, the runtime's estimate (pause × GOMAXPROCS)
//   - gcbench / alloc-mt / frag: collections at the runtime's own pace (GOGC, default 100)
//
// Prints one line `go\tworkload\tthreads\twall ms\tCPU ms` (frag adds RSS after collection and peak RSS in MB).
package main

import (
	"fmt"
	"os"
	"runtime"
	"runtime/metrics"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

const (
	pauseDepth     = 20
	stretchDepth   = 18
	longLivedDepth = 16
	minDepth       = 4
	maxDepth       = 16
	depthStep      = 2
	mtDepth        = 10
	mtTrees        = 2048
	mtRounds       = 16
	fragSlots      = 200_000
	fragPerRound   = 2 * fragSlots
	fragRounds     = 30
)

type node struct {
	left, right *node
	value       uint64
}

func treeSize(depth int) int { return 1<<depth - 1 }

//go:noinline
func tree(depth int) *node {
	n := &node{value: uint64(depth)}
	if depth > 1 {
		n.left = tree(depth - 1)
		n.right = tree(depth - 1)
	}
	return n
}

func count(root *node) int {
	stack := []*node{root}
	n := 0
	for len(stack) > 0 {
		x := stack[len(stack)-1]
		stack = stack[:len(stack)-1]
		n++
		if x.left != nil {
			stack = append(stack, x.left)
		}
		if x.right != nil {
			stack = append(stack, x.right)
		}
	}
	return n
}

func check(root *node, depth int) {
	if got := count(root); got != treeSize(depth) {
		panic(fmt.Sprintf("live tree has %d nodes, expected %d", got, treeSize(depth)))
	}
}

// sink keeps garbage trees from being optimised away.
var sink *node

type took struct{ wall, cpu time.Duration }

type clock struct {
	wall time.Time
	cpu  time.Duration
}

func processCPU() time.Duration {
	var ru syscall.Rusage
	if err := syscall.Getrusage(syscall.RUSAGE_SELF, &ru); err != nil {
		panic(err)
	}
	return time.Duration(ru.Utime.Nano() + ru.Stime.Nano())
}

func start() clock         { return clock{time.Now(), processCPU()} }
func (c clock) stop() took { return took{time.Since(c.wall), processCPU() - c.cpu} }

func pause() took {
	live := tree(pauseDepth)
	sink = tree(pauseDepth)
	sink = nil
	c := start()
	runtime.GC()
	t := c.stop()
	check(live, pauseDepth)
	return t
}

func pauseCPU() time.Duration {
	s := []metrics.Sample{{Name: "/cpu/classes/gc/pause:cpu-seconds"}}
	metrics.Read(s)
	if s[0].Value.Kind() != metrics.KindFloat64 {
		return 0
	}
	return time.Duration(s[0].Value.Float64() * 1e9)
}

// pauseAllConcurrent: the same heap and cycle as pause, reporting only the stop-the-world part.
func pauseAllConcurrent() took {
	live := tree(pauseDepth)
	sink = tree(pauseDepth)
	sink = nil
	var before, after runtime.MemStats
	runtime.ReadMemStats(&before)
	cpu := pauseCPU()
	runtime.GC()
	cpu = pauseCPU() - cpu
	runtime.ReadMemStats(&after)
	var stopped time.Duration
	for i := before.NumGC + 1; i <= after.NumGC; i++ {
		stopped += time.Duration(after.PauseNs[(i+255)%256])
	}
	check(live, pauseDepth)
	return took{stopped, cpu}
}

func gcbench() took {
	c := start()
	sink = tree(stretchDepth)
	sink = nil
	long := tree(longLivedDepth)
	for d := minDepth; d <= maxDepth; d += depthStep {
		iters := 2 * treeSize(stretchDepth) / treeSize(d)
		for range iters {
			sink = tree(d)
		}
	}
	sink = nil
	t := c.stop()
	check(long, longLivedDepth)
	return t
}

func allocMT(threads int) took {
	long := tree(longLivedDepth)
	perThread := mtTrees / (mtRounds * threads)
	c := start()
	for range mtRounds {
		var wg sync.WaitGroup
		for range threads {
			wg.Add(1)
			go func() {
				defer wg.Done()
				var local *node
				for range perThread {
					local = tree(mtDepth)
				}
				runtime.KeepAlive(local)
			}()
		}
		wg.Wait()
	}
	t := c.stop()
	check(long, longLivedDepth)
	return t
}

// frag is bench_common's fragmentation load: the same xorshift64 sequence, sizes and slots.
type frag uint64

const (
	small = iota
	medium
	large
	huge
)

var slotCount = [4]int{fragSlots, fragSlots / 4, fragSlots / 16, fragSlots / 64}

func (f *frag) next() (size int, slot int) {
	x := uint64(*f)
	x ^= x << 13
	x ^= x >> 7
	x ^= x << 17
	*f = frag(x)
	var keep uint64
	switch r := x % 100; {
	case r < 70:
		size, keep = small, 7
	case r < 90:
		size, keep = medium, 5
	case r < 98:
		size, keep = large, 3
	default:
		size, keep = huge, 2
	}
	slot = -1
	if x%keep == 0 {
		slot = int((x / 100) % uint64(slotCount[size]))
	}
	return
}

type holder struct {
	small  []*[3]uint64
	medium []*[30]uint64
	large  []*[200]uint64
	huge   []*[1500]uint64
}

func rss() int {
	b, err := os.ReadFile("/proc/self/statm")
	if err != nil {
		return 0
	}
	f := strings.Fields(string(b))
	if len(f) < 2 {
		return 0
	}
	pages, _ := strconv.Atoi(f[1])
	return pages * 4096
}

var blobSink any

func fragLoad() (took, int, int) {
	base := rss()
	c := start()
	h := &holder{
		small:  make([]*[3]uint64, slotCount[small]),
		medium: make([]*[30]uint64, slotCount[medium]),
		large:  make([]*[200]uint64, slotCount[large]),
		huge:   make([]*[1500]uint64, slotCount[huge]),
	}
	f := frag(0x9e3779b97f4a7c15)
	peak := 0
	for range fragRounds {
		for range fragPerRound {
			size, slot := f.next()
			switch size {
			case small:
				b := new([3]uint64)
				if slot >= 0 {
					h.small[slot] = b
				} else {
					blobSink = b
				}
			case medium:
				b := new([30]uint64)
				if slot >= 0 {
					h.medium[slot] = b
				} else {
					blobSink = b
				}
			case large:
				b := new([200]uint64)
				if slot >= 0 {
					h.large[slot] = b
				} else {
					blobSink = b
				}
			case huge:
				b := new([1500]uint64)
				if slot >= 0 {
					h.huge[slot] = b
				} else {
					blobSink = b
				}
			}
		}
		peak = max(peak, rss()-base)
	}
	blobSink = nil
	runtime.GC()
	t := c.stop()
	after := max(rss()-base, 0)
	runtime.KeepAlive(h)
	return t, after, max(peak, after)
}

func ms(d time.Duration) float64 { return float64(d) / 1e6 }

func main() {
	usage := "usage: bench-go <pause|gcbench|alloc-mt|pause-cms|frag> <threads>"
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, usage)
		os.Exit(1)
	}
	workload := os.Args[1]
	threads, err := strconv.Atoi(os.Args[2])
	if err != nil || threads < 1 {
		fmt.Fprintln(os.Stderr, "the thread count is a positive integer")
		os.Exit(1)
	}
	runtime.GOMAXPROCS(threads)
	var t took
	switch workload {
	case "pause":
		t = pause()
	case "pause-cms":
		t = pauseAllConcurrent()
	case "gcbench":
		t = gcbench()
	case "alloc-mt":
		t = allocMT(threads)
	case "frag":
		t, after, peak := fragLoad()
		fmt.Printf("go\t%s\t%d\t%.2f\t%.2f\t%.1f\t%.1f\n", workload, threads, ms(t.wall), ms(t.cpu), float64(after)/1e6, float64(peak)/1e6)
		return
	default:
		fmt.Fprintf(os.Stderr, "go does not support %s\n", workload)
		os.Exit(2)
	}
	fmt.Printf("go\t%s\t%d\t%.4f\t%.4f\n", workload, threads, ms(t.wall), ms(t.cpu))
}
