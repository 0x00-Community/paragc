#!/bin/bash
# Build the HotSpot benchmark into ../target/release: the classes and the bench-hotspot launcher.
set -euo pipefail
cd "$(dirname "$0")"
out=../target/release
mkdir -p "$out"
"${JAVAC:-javac}" -d "$out/hotspot-classes" src/Bench.java
install -m 755 bench-hotspot.sh "$out/bench-hotspot"
