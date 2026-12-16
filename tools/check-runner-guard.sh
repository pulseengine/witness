#!/usr/bin/env bash
# Every self-hosted runs-on in the workflows must carry the event allowlist:
# self-hosted only for push, or for a pull_request whose head repo is this
# repository; every other event gets a GitHub-hosted runner. A line that
# names self-hosted without the exact allowlist expression fails, and so
# does finding no self-hosted line at all (the check would be vacuous).
# Plant control: runner-guard-denylist (ci-controls.toml).
set -euo pipefail

dir="${1:-.github/workflows}"
allow="(github.event_name == 'push' || (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == github.repository)) && fromJSON('[\"self-hosted\","

checked=0
bad=0
while IFS=: read -r file line text; do
  checked=$((checked + 1))
  if [[ "$text" != *"$allow"* ]]; then
    echo "FAIL $file:$line: self-hosted runs-on without the push / same-repo PR allowlist"
    bad=$((bad + 1))
  fi
done < <(grep -nH 'runs-on:.*self-hosted' "$dir"/*.yml "$dir"/*.yaml 2>/dev/null || true)

if [ "$checked" -eq 0 ]; then
  echo "FAIL no self-hosted runs-on found under $dir"
  exit 1
fi
echo "checked $checked self-hosted runs-on line(s), $bad without the allowlist"
[ "$bad" -eq 0 ]
