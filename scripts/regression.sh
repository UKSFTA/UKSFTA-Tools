#!/usr/bin/env bash
# Regression gate for the defects that reached a release on 2026-11-29 and
# 2026-11-30. None of them failed a unit test: each one needs the real
# binary, a real terminal and a real server. Pull-request CI runs this
# script against the fixture in tools/sftp-test-server.
#
#   scripts/regression.sh <path to uksfta> [host] [port]
#
# The fixture must already listen on host:port, and its keys must exist in
# tools/sftp-test-server/keys (run setup.sh first). Exit status is the
# number of failed checks.
set -u

BIN=${1:?usage: regression.sh <binary> [host] [port]}
HOST=${2:-127.0.0.1}
PORT=${3:-2222}
ROOT=/home/uksfta/upload

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
FIXTURE=$(cd "$SCRIPT_DIR/../tools/sftp-test-server" && pwd)
KEY=$FIXTURE/keys/id_ed25519
HOST_KEY=$FIXTURE/keys/id_ed25519_host.pub

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

FAILED=0

pass() { printf 'PASS  %s\n' "$1"; }
fail() {
	printf 'FAIL  %s\n' "$1"
	FAILED=$((FAILED + 1))
}
show() { tail -6 "$1" 2>/dev/null | sed 's/^/      /'; }

if [ ! -x "$BIN" ]; then
	printf 'FAIL  binary runs: %s is not executable\n' "$BIN"
	exit 1
fi
# Every check runs in a pack directory, so the path must survive the cd.
BIN=$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")
if ! (exec 3<>"/dev/tcp/$HOST/$PORT") 2>/dev/null; then
	printf 'FAIL  fixture reachable: nothing listens on %s:%s\n' "$HOST" "$PORT"
	exit 1
fi
pass "fixture reachable: $HOST:$PORT"

if [ ! -f "$KEY" ] || [ ! -f "$HOST_KEY" ]; then
	printf 'FAIL  fixture keys present: run %s/setup.sh\n' "$FIXTURE"
	exit 1
fi

KNOWN_HOSTS=$WORK/known_hosts
printf '[%s]:%s %s\n' "$HOST" "$PORT" "$(cat "$HOST_KEY")" >"$KNOWN_HOSTS"

DRY_ID=3662499431
UP_ID=3662499432

# A pack with one file above the probe floor, so --probe has a file to
# measure. The file is sparse: nothing reads its bytes in a dry run.
DRY=$WORK/dry
mkdir -p "$DRY/.hemttout/release/addons" "$DRY/.uksfta"
printf 'protocol = 1;\npublishedid = %s;\nname = "Dry Run Fixture";\n' "$DRY_ID" >"$DRY/meta.cpp"
truncate -s 268435456 "$DRY/.hemttout/release/addons/big_plan.pbo"
head -c 4096 /dev/urandom >"$DRY/.hemttout/release/addons/small_plan.pbo"

# A pack of the size the docs promise a rate for, with a zero-byte file in
# it. Every file is sent on the first run, so the upload records its rate.
UP=$WORK/upload
mkdir -p "$UP/.hemttout/release/addons" "$UP/.uksfta"
printf 'protocol = 1;\npublishedid = %s;\nname = "Upload Fixture";\n' "$UP_ID" >"$UP/meta.cpp"
: >"$UP/.hemttout/release/addons/zero_byte.pbo"
head -c 1000 /dev/urandom >"$UP/.hemttout/release/addons/tiny_file.pbo"
head -c 4096 /dev/urandom >"$UP/.hemttout/release/addons/small_file.pbo"
head -c 4194304 /dev/urandom >"$UP/.hemttout/release/addons/four_mib.pbo"
head -c 8388608 /dev/urandom >"$UP/.hemttout/release/addons/eight_mib.pbo"

# $1 file, $2 identity or empty.
write_config() {
	{
		printf 'destination = "uksfta@%s"\n' "$HOST"
		printf 'port = %s\n' "$PORT"
		printf 'root = "%s"\n' "$ROOT"
		printf 'known_hosts = "%s"\n' "$KNOWN_HOSTS"
		if [ -n "${2:-}" ]; then
			printf 'identity = "%s"\n' "$2"
		fi
	} >"$1"
}
write_config "$DRY/.uksfta/server.toml" "$KEY"
write_config "$DRY/.uksfta/no-identity.toml" ""
write_config "$UP/.uksfta/server.toml" "$KEY"

# Both packs must start from an empty remote folder, or the plan this
# script expects is not the plan the command prints.
for id in "$DRY_ID" "$UP_ID"; do
	if ! ssh -p "$PORT" -i "$KEY" \
		-o StrictHostKeyChecking=yes -o UserKnownHostsFile="$KNOWN_HOSTS" \
		-o BatchMode=yes "uksfta@$HOST" "rm -rf '$ROOT/@$id'" 2>"$WORK/ssh.log"; then
		printf 'FAIL  fixture clean: cannot remove %s/@%s\n' "$ROOT" "$id"
		show "$WORK/ssh.log"
		exit 1
	fi
done
pass "fixture clean: both pack folders removed"

# (a) A check that finds differences plans and estimates, and says so with a
# status line rather than an error.
LOG=$WORK/a.log
(cd "$DRY" && env UKSFTA_NO_UPDATE_CHECK=1 "$BIN" server --dry-run) >"$LOG" 2>&1
rc=$?
if [ "$rc" -le 1 ]; then
	pass "dry run exits 0 or 1 (exit $rc)"
else
	fail "dry run exits 0 or 1 (exit $rc)"
	show "$LOG"
fi
if grep -qE '^change:' "$LOG"; then
	pass "dry run prints change:"
else
	fail "dry run prints change:"
	show "$LOG"
fi
if grep -qE '^estimate:' "$LOG"; then
	pass "dry run prints estimate:"
else
	fail "dry run prints estimate:"
	show "$LOG"
fi
if grep -qE '^Error:' "$LOG"; then
	fail "dry run prints no Error: line"
	show "$LOG"
else
	pass "dry run prints no Error: line"
fi

# (b) The probe cannot authenticate here: the config names no identity and
# the agent is empty. The tool's own sftp path still reaches the server,
# because the wrapper stands in for an ssh profile that the tool does not
# read. A probe failure must warn once and leave the run alive.
LOG=$WORK/b.log
WRAPPER=$WORK/sftp-with-key
printf '#!/bin/sh\nexec %s -i %s "$@"\n' "$(command -v sftp)" "$KEY" >"$WRAPPER"
chmod 755 "$WRAPPER"
(cd "$DRY" && env -u SSH_AUTH_SOCK UKSFTA_NO_UPDATE_CHECK=1 \
	UKSFTA_SFTP_BIN="$WRAPPER" \
	"$BIN" server --dry-run --probe --config .uksfta/no-identity.toml) >"$LOG" 2>&1
rc=$?
if [ "$rc" -le 1 ]; then
	pass "probe without credentials exits 0 or 1 (exit $rc)"
else
	fail "probe without credentials exits 0 or 1 (exit $rc)"
	show "$LOG"
fi
probe_warnings=$(grep -cE '^Warning: probe:' "$LOG")
if [ "$probe_warnings" -eq 1 ]; then
	pass "probe without credentials prints one warning"
elif [ "$probe_warnings" -eq 0 ]; then
	fail "probe without credentials prints one warning (none)"
	show "$LOG"
else
	fail "probe without credentials prints one warning ($probe_warnings)"
	show "$LOG"
fi
if grep -qiE '^Warning: probe:.*(identity|no key)' "$LOG"; then
	pass "the probe warning names the missing identity"
else
	fail "the probe warning names the missing identity"
	show "$LOG"
fi
if grep -qE '^estimate:' "$LOG"; then
	pass "a failed probe still prints estimate:"
else
	fail "a failed probe still prints estimate:"
	show "$LOG"
fi

# (c) and (d) The view, under a real terminal. The system batch reports a
# file only when its put returns, so the zero-byte row must say so and
# carry no numbers the sender never gave.
#
# TERM is set explicitly: a runner starts with TERM=dumb, which tells the
# view there is no terminal to draw on. A real terminal always names one.
LOG=$WORK/upload.log
(cd "$UP" && env TERM=xterm-256color UKSFTA_NO_UPDATE_CHECK=1 \
	script -qec "$BIN server --upload --progress --retries 0" /dev/null) >"$LOG" 2>&1
rc=$?
if [ "$rc" -eq 0 ]; then
	pass "upload exits 0"
else
	fail "upload exits 0 (exit $rc)"
	show "$LOG"
fi

# Plan order: smallest first, then the remote path. This is the order the
# upload sends and the order the view must hold for the whole run.
ORDER=$WORK/order.txt
{
	printf '%s %s\n' "$(wc -c <"$UP/meta.cpp")" "meta.cpp"
	for file in "$UP"/.hemttout/release/addons/*.pbo; do
		printf '%s %s\n' "$(wc -c <"$file")" "addons/$(basename "$file")"
	done
} | sort -k1,1n -k2,2 | awk '{print $2, $1}' >"$ORDER"

if python3 "$SCRIPT_DIR/progress-rows.py" "$LOG" "$ORDER" >"$WORK/rows.log" 2>&1; then
	pass "the progress view matches the plan"
	sed 's/^/      /' "$WORK/rows.log"
else
	fail "the progress view matches the plan"
	sed 's/^/      /' "$WORK/rows.log"
fi

# (e) The upload recorded its rate, so the next dry run estimates from it
# instead of asking for a probe.
if grep -q '"rate_source"' "$UP/.uksfta/link-rates.json" 2>/dev/null; then
	pass "the upload recorded a rate in .uksfta/link-rates.json"
else
	fail "the upload recorded a rate in .uksfta/link-rates.json"
	show "$LOG"
fi

# One pending file, so the estimate has a change to describe.
head -c 2048 /dev/urandom >"$UP/.hemttout/release/addons/late_file.pbo"
LOG=$WORK/e.log
(cd "$UP" && env UKSFTA_NO_UPDATE_CHECK=1 "$BIN" server --dry-run) >"$LOG" 2>&1
rc=$?
if [ "$rc" -le 1 ]; then
	pass "a later dry run exits 0 or 1 (exit $rc)"
else
	fail "a later dry run exits 0 or 1 (exit $rc)"
	show "$LOG"
fi
if grep -qE '^estimate:.*MB/s' "$LOG" && ! grep -q 'no rate is known' "$LOG"; then
	pass "a later dry run estimates from the recorded rate"
	grep -E '^estimate:' "$LOG" | sed 's/^/      /'
else
	fail "a later dry run estimates from the recorded rate"
	show "$LOG"
fi

printf '\n%d check(s) failed\n' "$FAILED"
exit "$FAILED"
