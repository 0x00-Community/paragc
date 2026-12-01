// HotSpot (OpenJDK's JVM) collectors on the same workloads as bench-common. Run through bench-hotspot.sh, which picks the
// collector (HOTSPOT_GC = g1 | parallel | zgc | shenandoah) and sets the GC thread counts:
//
//   java -XX:+Use<GC> -XX:ParallelGCThreads=n -XX:ConcGCThreads=n -Dbench.name=hotspot-<gc> Bench <workload> <threads>
//
// - pause:     System.gc() wall time. G1 and Parallel: a stop-the-world parallel full collection; ZGC / Shenandoah: one
//              concurrent cycle that System.gc() waits for
// - pause-cms: the same heap and one concurrent cycle (G1 with -XX:+ExplicitGCInvokesConcurrent), timing only the
//              stop-the-world pauses, read from JFR's jdk.GCPhasePause events. The CPU column is not measured (0)
// - gcbench / alloc-mt / frag: collections at the collector's own pace
//
// Prints one line `name\tworkload\tthreads\twall ms\tCPU ms` (frag adds RSS after collection and peak RSS in MB).
// Timed regions include JIT compilation: that is part of what running on HotSpot costs.
import java.lang.management.ManagementFactory;
import java.nio.file.Files;
import java.nio.file.Path;
import jdk.jfr.Recording;
import jdk.jfr.consumer.RecordedEvent;
import jdk.jfr.consumer.RecordingFile;

public final class Bench {
    static final int PAUSE_DEPTH = 20;
    static final int STRETCH_DEPTH = 18;
    static final int LONG_LIVED_DEPTH = 16;
    static final int MIN_DEPTH = 4;
    static final int MAX_DEPTH = 16;
    static final int DEPTH_STEP = 2;
    static final int MT_DEPTH = 10;
    static final int MT_TREES = 2048;
    static final int MT_ROUNDS = 16;
    static final int FRAG_SLOTS = 200_000;
    static final int FRAG_PER_ROUND = 2 * FRAG_SLOTS;
    static final int FRAG_ROUNDS = 30;

    static final class Node {
        Node left, right;
        long value;

        Node(Node left, Node right, long value) {
            this.left = left;
            this.right = right;
            this.value = value;
        }
    }

    /** Keeps garbage from being optimised away. */
    static volatile Object sink;

    static int treeSize(int depth) {
        return (1 << depth) - 1;
    }

    static Node tree(int depth) {
        return depth > 1 ? new Node(tree(depth - 1), tree(depth - 1), depth) : new Node(null, null, depth);
    }

    static void check(Node root, int depth) {
        var stack = new java.util.ArrayDeque<Node>();
        stack.push(root);
        int n = 0;
        while (!stack.isEmpty()) {
            Node x = stack.pop();
            n++;
            if (x.left != null) stack.push(x.left);
            if (x.right != null) stack.push(x.right);
        }
        if (n != treeSize(depth)) throw new AssertionError("live tree has " + n + " nodes, expected " + treeSize(depth));
    }

    record Took(long wallNs, long cpuNs) {}

    static final com.sun.management.OperatingSystemMXBean OS =
            (com.sun.management.OperatingSystemMXBean) ManagementFactory.getOperatingSystemMXBean();

    static final class Clock {
        final long wall = System.nanoTime();
        final long cpu = OS.getProcessCpuTime();

        Took stop() {
            return new Took(System.nanoTime() - wall, OS.getProcessCpuTime() - cpu);
        }
    }

    static Took pause() {
        Node live = tree(PAUSE_DEPTH);
        sink = tree(PAUSE_DEPTH);
        sink = null;
        var c = new Clock();
        System.gc();
        Took t = c.stop();
        check(live, PAUSE_DEPTH);
        return t;
    }

    static Took pauseAllConcurrent() throws Exception {
        Node live = tree(PAUSE_DEPTH);
        sink = tree(PAUSE_DEPTH);
        sink = null;
        Path file = Files.createTempFile("bench-hotspot", ".jfr");
        try (var r = new Recording()) {
            r.enable("jdk.GCPhasePause");
            r.enable("jdk.GarbageCollection");
            r.start();
            System.gc();
            r.stop();
            r.dump(file);
        }
        // The recording spans only System.gc(): every pause in it belongs to that cycle (G1's remark and cleanup carry the
        // concurrent mark's gcId, not the System.gc() young pause's, so all of them are summed)
        boolean explicit = false;
        long stopped = 0;
        for (RecordedEvent e : RecordingFile.readAllEvents(file)) {
            switch (e.getEventType().getName()) {
                case "jdk.GarbageCollection" -> explicit |= e.getString("cause").equals("System.gc()");
                case "jdk.GCPhasePause" -> stopped += e.getDuration().toNanos();
                default -> {}
            }
        }
        Files.delete(file);
        if (!explicit) throw new AssertionError("no System.gc() cycle recorded");
        check(live, PAUSE_DEPTH);
        return new Took(stopped, 0);
    }

    static Took gcbench() {
        var c = new Clock();
        sink = tree(STRETCH_DEPTH);
        sink = null;
        Node long_ = tree(LONG_LIVED_DEPTH);
        for (int d = MIN_DEPTH; d <= MAX_DEPTH; d += DEPTH_STEP) {
            int iters = 2 * treeSize(STRETCH_DEPTH) / treeSize(d);
            for (int i = 0; i < iters; i++) sink = tree(d);
        }
        sink = null;
        Took t = c.stop();
        check(long_, LONG_LIVED_DEPTH);
        return t;
    }

    static Took allocMt(int threads) throws InterruptedException {
        Node long_ = tree(LONG_LIVED_DEPTH);
        int perThread = MT_TREES / (MT_ROUNDS * threads);
        var c = new Clock();
        for (int round = 0; round < MT_ROUNDS; round++) {
            var ts = new Thread[threads];
            for (int i = 0; i < threads; i++) {
                ts[i] = new Thread(() -> {
                    for (int j = 0; j < perThread; j++) sink = tree(MT_DEPTH);
                });
                ts[i].start();
            }
            for (Thread t : ts) t.join();
        }
        Took t = c.stop();
        check(long_, LONG_LIVED_DEPTH);
        return t;
    }

    // bench_common's fragmentation load: the same xorshift64 sequence, sizes and slots
    static final int SMALL = 0, MEDIUM = 1, LARGE = 2, HUGE = 3;
    static final int[] SLOTS = {FRAG_SLOTS, FRAG_SLOTS / 4, FRAG_SLOTS / 16, FRAG_SLOTS / 64};
    static final int[] LONGS = {3, 30, 200, 1500};
    static final int[] KEEP_ONE_IN = {7, 5, 3, 2};

    static long rss() {
        try {
            String[] f = Files.readString(Path.of("/proc/self/statm")).trim().split("\\s+");
            return Long.parseLong(f[1]) * 4096;
        } catch (Exception e) {
            return 0;
        }
    }

    static long[] fragLoad() {
        long base = rss();
        var c = new Clock();
        long[][][] holder = new long[4][][];
        for (int s = 0; s < 4; s++) holder[s] = new long[SLOTS[s]][];
        long x = 0x9e3779b97f4a7c15L;
        long peak = 0;
        for (int round = 0; round < FRAG_ROUNDS; round++) {
            for (int i = 0; i < FRAG_PER_ROUND; i++) {
                x ^= x << 13;
                x ^= x >>> 7;
                x ^= x << 17;
                long r = Long.remainderUnsigned(x, 100);
                int size = r < 70 ? SMALL : r < 90 ? MEDIUM : r < 98 ? LARGE : HUGE;
                long[] blob = new long[LONGS[size]];
                if (Long.remainderUnsigned(x, KEEP_ONE_IN[size]) == 0) {
                    holder[size][(int) (Long.divideUnsigned(x, 100) % SLOTS[size])] = blob;
                } else {
                    sink = blob;
                }
            }
            peak = Math.max(peak, rss() - base);
        }
        sink = null;
        System.gc();
        Took t = c.stop();
        long after = Math.max(rss() - base, 0);
        java.lang.ref.Reference.reachabilityFence(holder);
        return new long[] {t.wallNs, t.cpuNs, after, Math.max(peak, after)};
    }

    static double ms(long ns) {
        return ns / 1e6;
    }

    public static void main(String[] args) throws Exception {
        if (args.length != 2) {
            System.err.println("usage: bench-hotspot <pause|gcbench|alloc-mt|pause-cms|frag> <threads>");
            System.exit(1);
        }
        String name = System.getProperty("bench.name", "hotspot");
        String workload = args[0];
        int threads = Integer.parseInt(args[1]);
        Took t;
        switch (workload) {
            case "pause" -> t = pause();
            case "pause-cms" -> t = pauseAllConcurrent();
            case "gcbench" -> t = gcbench();
            case "alloc-mt" -> t = allocMt(threads);
            case "frag" -> {
                long[] f = fragLoad();
                System.out.printf(java.util.Locale.ROOT, "%s\t%s\t%d\t%.2f\t%.2f\t%.1f\t%.1f%n", name, workload, threads, ms(f[0]), ms(f[1]), f[2] / 1e6, f[3] / 1e6);
                return;
            }
            default -> {
                System.err.println(name + " does not support " + workload);
                System.exit(2);
                return;
            }
        }
        System.out.printf(java.util.Locale.ROOT, "%s\t%s\t%d\t%.4f\t%.4f%n", name, workload, threads, ms(t.wallNs), ms(t.cpuNs));
    }
}
