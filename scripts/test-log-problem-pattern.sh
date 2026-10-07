#!/usr/bin/env bash
#
# Fixture test for the shared WARN/ERROR/panic matcher.
#
# After PR #34 the production format changed, and `^\[(WARN|ERROR)\]` started
# undercounting. This script feeds both old and new lines (plain and journal
# prefixed) through the shared matcher and asserts the count. It also refuses
# the old start-anchored ALL-CAPS pattern in operational scripts.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=log-problem-pattern.sh
. "$root/scripts/log-problem-pattern.sh"

fixture="$root/scripts/fixtures/log-problem-lines.txt"
# 11 problem lines in the fixture: 2 leftover ALL-CAPS, 2 Kovi title-case,
# 4 journal-prefixed warn/error (old+new), 1 panic, 2 lowercase tags.
# Info / Debug / Trace / prose "warning" must not count.
want=11

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

[ -f "$fixture" ] || fail "missing fixture $fixture"
[ -n "${LOG_PROBLEM_GREP:-}" ] || fail "LOG_PROBLEM_GREP was not set by log-problem-pattern.sh"

got="$(count_log_problems <"$fixture")"
[ "$got" = "$want" ] || fail "count_log_problems expected $want, got $got"

got_script="$("$root/scripts/log-problem-pattern.sh" <"$fixture")"
[ "$got_script" = "$want" ] || fail "log-problem-pattern.sh stdin expected $want, got $got_script"

# The pre-PR-34 matcher: start-anchored, ALL-CAPS only. It must keep
# undercounting this fixture, or the fixture no longer documents the bug.
old="$(grep -cE '^\[(WARN|ERROR)\]' "$fixture" || true)"
if [ "$old" -ge "$want" ]; then
  fail "fixture no longer shows the old matcher bug (old=$old, want=$want)"
fi
if [ "$old" -eq 0 ]; then
  fail "fixture should still contain leftover [WARN]/[ERROR] println lines (old=0)"
fi

# Operational counters must not keep the broken start-anchored matcher.
consumers=(
  "$root/scripts/deploy-local.sh"
  "$root/scripts/verify-chat-shape.sh"
  "$root/scripts/verify-mind-observation.sh"
  "$root/.github/workflows/deploy.yml"
)
for file in "${consumers[@]}"; do
  [ -f "$file" ] || fail "missing consumer $file"
  if grep -nF '^\[(WARN|ERROR)\]' "$file"; then
    fail "$file still has the old start-anchored ^[(WARN|ERROR)] matcher"
  fi
done

echo "OK: counted $got problem lines (old matcher would have counted $old)"
