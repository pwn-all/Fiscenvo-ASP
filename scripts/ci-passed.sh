#!/usr/bin/env bash
# Succeeds once the ci workflow has passed for a commit: release.yml publishes nothing before that. Waits for those of
# the commit's runs that are still going, an hour at most, and then lets the newest decide.
#   GITHUB_REPOSITORY=owner/name scripts/ci-passed.sh COMMIT     (needs gh, with a token that may read Actions)
set -euo pipefail
stop() { echo "::error::$1 Nothing is published: run this job again once ci has passed for the commit."; exit 1; }
for i in $(seq 120); do
  # "open URL", or "success URL", "failure URL", ... or nothing: no run. When GitHub does not answer, it is asked again.
  if run=$(gh run list -R "$GITHUB_REPOSITORY" -w ci.yml -e push -c "$1" --json number,status,conclusion,url --jq '
      map(select(.status != "completed"))[0] // max_by(.number) // empty
      | (if .status == "completed" then .conclusion else "open" end) + " " + .url'); then
    case $run in
      "success "*) echo "ci has passed for $1: ${run#* }"; exit ;;
      "open "*) echo "waiting for ${run#* }" ;;
      "") [ "$i" -lt 10 ] || stop "There is no run of the ci workflow for commit $1." ;;
      *) stop "The ci workflow ended with '${run%% *}' for commit $1: ${run#* }." ;;
    esac
  fi
  sleep 30
done
stop "The ci workflow has not ended within an hour for commit $1."
