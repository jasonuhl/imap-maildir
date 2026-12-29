#!/bin/bash
# End-to-end test against a real Dovecot server and a real mbsync, in throwaway containers.
# Usage: cargo build --release && tests/e2e.sh
set -euo pipefail
cd "$(dirname "$0")/.."
podman build -q -t imap-maildir-e2e tests >/dev/null

run() {
    timeout 120 podman run --rm --hostname localhost -e COUNT=3000 \
        -v "$PWD/target/release/imap-maildir:/usr/local/bin/imap-maildir:ro" \
        -v "$PWD/tests/e2e_in_container.sh:/test.sh:ro" \
        imap-maildir-e2e bash /test.sh "$1" 2>&1 | sed "s/^/[$1] /"
}

pids=()
for part in basics resume mbsync faulty watch watch_faulty; do
    run "$part" &
    pids+=($!)
done
for pid in "${pids[@]}"; do wait "$pid"; done
echo "ALL PASSED"
