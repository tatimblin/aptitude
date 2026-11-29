#!/usr/bin/env bash
# A/B a test's steering: run it N times as-is and N times with --without-context,
# then print the pass count for each arm.
#
#   scripts/ab.sh examples/pnpm/test.aptitude.yaml 3
#
# A discriminating test passes with context and fails without it. A test whose
# YAML contains `# expect: no-discrimination` (a negative control or a
# redundant-rule example) is expected to pass in both arms; it reports
# "OK (control)" when it does.
set -u

if [ $# -lt 1 ]; then
  echo "usage: $0 <test.yaml> [N=3] [extra aptitude run args...]" >&2
  exit 2
fi
test_file=$1
n=${2:-3}
shift; [ $# -gt 0 ] && shift

root=$(cd "$(dirname "$0")/.." && pwd)
if [ -x "$root/target/release/aptitude" ]; then
  bin="$root/target/release/aptitude"
else
  bin=aptitude
fi

run_arm() { # $1 = label, rest = extra flags
  local label=$1; shift
  local pass=0 i
  for ((i = 1; i <= n; i++)); do
    if "$bin" run "$test_file" "$@" >/dev/null 2>&1; then
      pass=$((pass + 1)); echo "  $label run $i: pass" >&2
    else
      echo "  $label run $i: FAIL" >&2
    fi
  done
  echo "$pass"
}

echo "$test_file  (N=$n, $bin)" >&2
with=$(run_arm with "$@")
without=$(run_arm without --without-context "$@")
echo "with context:    $with/$n pass"
echo "without context: $without/$n pass"

if grep -q '^[[:space:]]*#[[:space:]]*expect:[[:space:]]*no-discrimination' "$test_file"; then
  if [ "$with" -eq "$n" ] && [ "$without" -eq "$n" ]; then
    echo "OK (control): passes in both arms, as expected"
  else
    echo "FAIL (control): expected to pass in both arms"
    exit 1
  fi
elif [ "$with" -eq "$n" ] && [ "$without" -lt "$n" ]; then
  echo "OK: the steering discriminates"
else
  echo "FAIL: the steering does not discriminate"
  exit 1
fi
