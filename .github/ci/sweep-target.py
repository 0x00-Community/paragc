#!/usr/bin/env python3
# Shared CI. Keeps a Cargo target directory under a size cap by removing the compilation units that went unused.
#   sweep-target.py TARGET_DIR [--max-gb N] [--days D] [--fallback-days D] [--sibling-days D] [--dry-run]
# A unit is build/<package>/<hash>/ (Cargo's build-dir layout). Cargo reads the files under its fingerprint/ whenever
# it checks the unit, so their newest atime (relatime: within a day) is when the unit was last used; stat only, no
# reads, so this script does not refresh it. Under the cap (--max-gb, default 60) nothing is touched. Over it, units
# unused for --days (7) are removed, then, if still over, those unused for --fallback-days (3); units used since then
# stay, so a build never starts cold for a line in use. --sibling-days (30, 0 = off) also removes the sibling
# directories target-*/ of TARGET_DIR none of whose units were used for that long (a profile no workflow builds any
# more). Without --max-gb (--max-gb 0) it removes the units unused for --days whatever the size. Run it where no
# build uses TARGET_DIR: a runner runs one job at a time, so at the start of a job on that runner's own directory.
import argparse, os, shutil, sys, time

GIB = 1 << 30
HEX = set("0123456789abcdef")


def size(path):
    total = 0
    for dirpath, _, files in os.walk(path):
        for name in files:
            try:
                total += os.lstat(os.path.join(dirpath, name)).st_blocks * 512
            except OSError:
                pass
    return total


def units(target):
    """(unit dir, last use) for every build/<package>/<hash>/fingerprint under target."""
    found = []
    for dirpath, dirs, files in os.walk(target):
        parent, name = os.path.split(dirpath)
        if name == "fingerprint" and os.path.basename(os.path.dirname(os.path.dirname(parent))) == "build":
            last = 0.0
            for f in files:
                try:
                    st = os.lstat(os.path.join(dirpath, f))
                    last = max(last, st.st_atime, st.st_mtime)
                except OSError:
                    pass
            unit = parent
            if len(os.path.basename(unit)) == 16 and set(os.path.basename(unit)) <= HEX:
                found.append((unit, last))
            dirs[:] = []
        elif name in ("out", "run", "deps", "incremental", ".fingerprint"):
            dirs[:] = []
    return found


def remove(paths, dry_run):
    freed = 0
    for path in paths:
        freed += size(path)
        if not dry_run:
            shutil.rmtree(path, ignore_errors=True)
            try:
                os.rmdir(os.path.dirname(path))  # the package directory, once empty
            except OSError:
                pass
    return freed


def main():
    p = argparse.ArgumentParser()
    p.add_argument("target")
    p.add_argument("--max-gb", type=float, default=60)
    p.add_argument("--days", type=float, default=7)
    p.add_argument("--fallback-days", type=float, default=3)
    p.add_argument("--sibling-days", type=float, default=30)
    p.add_argument("--dry-run", action="store_true")
    a = p.parse_args()
    target = os.path.abspath(a.target)
    built = os.path.isdir(target) and bool(os.listdir(target))
    if built and not os.path.isfile(os.path.join(target, ".rustc_info.json")):
        sys.exit(f"sweep-target: {target} has no .rustc_info.json, so it is not a Cargo target directory")
    now = time.time()
    verb = "would free" if a.dry_run else "freed"

    if a.sibling_days > 0:
        parent = os.path.dirname(target)
        for name in sorted(os.listdir(parent)) if os.path.isdir(parent) else []:
            sibling = os.path.join(parent, name)
            if sibling == target or not name.startswith("target-"):
                continue
            if os.path.islink(sibling) or not os.path.isdir(sibling):
                continue
            if not os.path.isfile(os.path.join(sibling, ".rustc_info.json")):
                continue
            last = max([t for _, t in units(sibling)] or [os.lstat(sibling).st_mtime])
            if now - last > a.sibling_days * 86400:
                print(f"sweep-target: {name} unused for {(now - last) / 86400:.0f} days: "
                      f"{verb} {remove([sibling], a.dry_run) / GIB:.1f} GiB")

    if not built:
        print(f"sweep-target: nothing built in {target} yet")
        return
    total = size(target)
    if a.max_gb > 0 and total <= a.max_gb * GIB:
        print(f"sweep-target: {target} is {total / GIB:.1f} GiB, under {a.max_gb:g} GiB: nothing to do")
        return
    found = units(target)
    for days in [a.days] + ([a.fallback_days] if a.max_gb > 0 and a.fallback_days < a.days else []):
        stale = [u for u, t in found if now - t > days * 86400]
        found = [(u, t) for u, t in found if now - t <= days * 86400]
        freed = remove(stale, a.dry_run)
        total -= freed
        print(f"sweep-target: {len(stale)} units unused for {days:g} days: {verb} {freed / GIB:.1f} GiB, "
              f"{total / GIB:.1f} GiB left")
        if a.max_gb > 0 and total <= a.max_gb * GIB:
            break


if __name__ == "__main__":
    main()
