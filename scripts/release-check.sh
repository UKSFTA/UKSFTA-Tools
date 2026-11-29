#!/usr/bin/env bash
# Release gate. Every check here has failed on a shipped build before, so
# each one runs against the binary that is about to be tagged, not a fixture
# in isolation.
#
#   scripts/release-check.sh <path to uksfta> [pack repository ...]
#
# Exit status is the number of failed checks.
set -u
BIN=${1:?usage: release-check.sh <binary> [repo ...]}
shift
REPOS=("$@")
FAILED=0
LOG=/tmp/release-check.log

pass() { printf 'PASS  %s\n' "$1"; }
fail() { printf 'FAIL  %s\n' "$1"; FAILED=$((FAILED + 1)); }
show() { tail -4 "$LOG" | sed 's/^/      /'; }

if ! "$BIN" --version >/dev/null 2>&1; then
  fail "binary runs"
  exit 1
fi
pass "binary runs: $("$BIN" --version)"

for repo in "${REPOS[@]:-}"; do
  if [ ! -f "$repo/.uksfta/server.toml" ]; then
    continue
  fi

  # A dry run may exit 1: server is also a verifier, and differences are a
  # failed check. Anything above that is an input or environment failure.
  ( cd "$repo" && timeout 180 "$BIN" server --config .uksfta/server.toml --dry-run ) >"$LOG" 2>&1
  rc=$?
  if [ "$rc" -le 1 ]; then
    pass "dry run exits 0 or 1: $repo (exit $rc)"
  else
    fail "dry run exits 0 or 1: $repo (exit $rc)"
    show
  fi
  if grep -qE '^change:' "$LOG"; then pass "dry run plans: $repo"; else fail "dry run plans: $repo"; show; fi
  if grep -qE '^estimate:' "$LOG"; then pass "dry run estimates: $repo"; else fail "dry run estimates: $repo"; show; fi
  if grep -qE '^dry run: no changes made' "$LOG"; then
    pass "dry run states it changed nothing: $repo"
  else
    fail "dry run states it changed nothing: $repo"
    show
  fi
  if grep -qE '^Error:' "$LOG"; then
    fail "dry run reports no error line: $repo"
    show
  else
    pass "dry run reports no error line: $repo"
  fi

  # No key and no agent here. The probe must warn and leave the run alone.
  ( cd "$repo" && timeout 180 "$BIN" server --config .uksfta/server.toml --dry-run --probe ) >"$LOG" 2>&1
  rc=$?
  if [ "$rc" -le 1 ]; then
    pass "probe without credentials does not fail the run: $repo (exit $rc)"
  else
    fail "probe without credentials does not fail the run: $repo (exit $rc)"
    show
  fi
  if grep -qiE 'probe.*(warning|no key|identity|cannot|unavailable)' "$LOG"; then
    pass "probe without credentials warns: $repo"
  else
    fail "probe without credentials warns: $repo"
    show
  fi
  if grep -qE '^(change|estimate):' "$LOG"; then
    pass "probe failure still plans and estimates: $repo"
  else
    fail "probe failure still plans and estimates: $repo"
    show
  fi
done

for repo in "${REPOS[@]:-}"; do
  if [ ! -f "$repo/mods.lock" ]; then
    continue
  fi
  ( cd "$repo" && "$BIN" investigate --all ) >"$LOG" 2>&1
  if grep -qE '^  \[UNKNOWN\]' "$LOG"; then
    fail "investigate resolves every file: $repo"
    show
  else
    pass "investigate resolves every file: $repo"
  fi
  ( cd "$repo" && "$BIN" investigate --all --report ) >"$LOG" 2>&1
  if grep -qE '^\[unresolved\].*- not resolved yet' "$LOG"; then
    fail "report matches investigate: $repo"
    show
  else
    pass "report matches investigate: $repo"
  fi
done

printf '\n%d check(s) failed\n' "$FAILED"
exit "$FAILED"
