#!/usr/bin/env sh
# Live smoke test against the real providers. Creates throwaway inboxes in an
# isolated state dir, then deletes them. Sends no mail: GitHub's runners (and
# many home networks) can't send on port 25, so a provider that makes inboxes
# but loses incoming mail (e.g. empty bodies) can't be caught here;
# `tmpmail providers` can mark such a provider degraded instead.
# A provider counts as working only when `new` and `ls` work: `providers
# --check` only tells whether its API answers.
# Exits non-zero only when every provider fails: tmpmail falls back to the next
# provider, so one being down still leaves it working.
set -eu

cargo build --release -q
bin="$(pwd)/target/release/tmpmail"
state="$(mktemp -d)"
trap 'rm -rf "$state"' EXIT
dir="$state"
# Git Bash on Windows: the binary has .exe, and tmpmail wants a Windows path.
if [ -f "$bin.exe" ]; then
    bin="$bin.exe"
    dir="$(cygpath -w "$state")"
fi
export TMPMAIL_STATE_DIR="$dir" TMPMAIL_CONFIG="$dir/no-config.toml"

"$bin" providers --check
ok=0
# mail.gw is left out of the fallback and of this check: it has been down since
# November 2026, which would hide a new failure in an issue that never closes.
# Maildrop is public and not in `new`'s fallback: checked (its `new` sends no
# request, so its listing is the check) but not counted as a working provider.
for p in mailtm dropmail duckmail guerrilla tempmailkey tempmail_lol maildrop; do
    key="$(printf %s "${TMPMAIL_TEMPMAIL_LOL_KEY:-}" | tr -d '[:space:]')"
    if [ "$p" = tempmail_lol ] && [ -z "$key" ]; then
        echo "skip  $p  no API key (TMPMAIL_TEMPMAIL_LOL_KEY) set"
        continue
    fi
    # Errors apart from the address: Maildrop's public-inbox warning
    # must not end up in it.
    if addr=$("$bin" new -q -p "$p" 2>"$state/err"); then
        if "$bin" -q -i "$addr" ls >/dev/null; then
            echo "ok    $p  $addr"
            [ "$p" = maildrop ] || ok=$((ok + 1))
        else
            echo "FAIL  $p  list"
        fi
        "$bin" -q drop "$addr" 2>/dev/null || true
    else
        echo "FAIL  $p  $(cat "$state/err")"
    fi
done
echo "$ok provider(s) in the fallback working"
[ "$ok" -gt 0 ]
