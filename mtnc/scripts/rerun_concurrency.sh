#!/usr/bin/env bash
# Phase 14 M7: run every program of examples/concurrency/ and the package example concurrent_pipeline N times
# (default 20) at MTN_WORKERS=1 and MTN_WORKERS=4, in a debug and a release build, and check that every run gives
# the same stdout and the same exit code as the first run of that program.  Usage:
#   scripts/rerun_concurrency.sh [path/to/mtnc] [runs]
set -u
MTNC="${1:-target/debug/mtnc}"
RUNS="${2:-20}"
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT
total=0; bad=0; programs=0
run_set() { # <label> <exe>
  local label="$1" exe="$2" ref="" refcode="" w i out code
  programs=$((programs + 1))
  for w in 1 4; do
    for i in $(seq 1 "$RUNS"); do
      out="$(MTN_WORKERS=$w "$exe" 2>/dev/null)"; code=$?
      total=$((total + 1))
      if [ -z "$ref" ] && [ -z "$refcode" ]; then ref="$out"; refcode="$code"; fi
      if [ "$out" != "$ref" ] || [ "$code" -ne "$refcode" ]; then
        echo "DIFFERENT: $label workers=$w run=$i (exit $code, first exit $refcode)"; bad=$((bad + 1))
      fi
    done
  done
}
for mode in debug release; do
  flag=""; [ "$mode" = release ] && flag="--release"
  for src in examples/concurrency/*.mtn; do
    name="$(basename "$src" .mtn)"
    if ! "$MTNC" build "$src" -o "$OUT/$name.$mode" $flag > "$OUT/b.log" 2>&1; then echo "BUILD FAILED: $src"; cat "$OUT/b.log"; bad=$((bad + 1)); continue; fi
    run_set "$mode $src" "$OUT/$name.$mode"
  done
  if ! "$MTNC" build examples/packages/concurrent_pipeline -o "$OUT/pipeline.$mode" --locked $flag > "$OUT/b.log" 2>&1; then echo "BUILD FAILED: concurrent_pipeline"; cat "$OUT/b.log"; bad=$((bad + 1)); else run_set "$mode concurrent_pipeline" "$OUT/pipeline.$mode"; fi
done
echo "programs: $programs, runs: $total, runs that differ: $bad"
[ "$bad" -eq 0 ]
