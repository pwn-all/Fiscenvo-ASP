#!/usr/bin/env bash
# Succeeds once the ci workflow has passed for a commit: release.yml publishes nothing before that. Waits for those of
# the commit's runs that are still going, an hour at most, and then lets the newest decide.
#   GITHUB_REPOSITORY=owner/name scripts/ci-passed.sh COMMIT     (needs gh, with a token that may read Actions)
set -euo pipefail
stop() { echo "::error::$1 Nothing is published: run this job again once ci has passed for the commit."; exit 1; }
for i in $(seq 120); do
  # A line for each run, the newest first: "in_progress URL", "completed URL success", "completed URL failure", ...
  # When GitHub does not answer, it is asked again.
  if runs=$(gh run list -R "$GITHUB_REPOSITORY" -w ci.yml -e push -c "$1" --json number,status,conclusion,url \
      --jq 'sort_by(-.number)[] | "\(.status) \(.url) \(.conclusion)"'); then
    read -r status url conclusion <<< "$(grep -v '^completed ' <<< "$runs" || echo "$runs")"
    case "$status $conclusion" in
      "completed success") echo "ci has passed for $1: $url"; exit ;;
      "completed "*) stop "The ci workflow ended with '$conclusion' for commit $1: $url." ;;
      " ") [ "$i" -lt 10 ] || stop "There is no run of the ci workflow for commit $1." ;;
      *) echo "waiting for $url" ;;
    esac
  fi
  sleep 30
done
stop "The ci workflow has not ended within an hour for commit $1."
