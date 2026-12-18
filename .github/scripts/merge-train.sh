#!/usr/bin/env bash
# Merge train: brings one pull request at a time up to date with main and
# runs CI on it, instead of every open pull request rerunning CI each time
# main moves.
#
# main requires a branch to be up to date before it merges, so each merge
# left every other open pull request behind, and bringing them all up to date
# reran the whole CI on each: 119 of the 222 pull request heads CI tested
# from 2026-10-05 to 10-06 were "merge main" commits. The train keeps the
# guarantee (what reaches main was tested exactly as it lands) and spends one
# CI run per merge on it.
#
# The queue is the open pull requests into main with auto-merge enabled,
# oldest enablement first. A pull request boards only when the latest CI run
# on its head passed and its review-gate status (review-gate.sh) is green:
# one that is red, still running or still under review has no chance yet and
# keeps its place. The pull request on board carries the `merge-train` label.
# Each tick, run on every push to main, every finished CI run, every
# auto-merge enablement, every review-gate run on a head the train waits for
# (the gate starts it) and on a schedule as a backstop, does at most one of:
#
#   - on board and behind main: update it again (main moved under it);
#   - on board, CI held for approval: approve it;
#   - on board, CI running: wait;
#   - on board, CI green: wait for auto-merge, which GitHub does itself;
#   - on board, CI green but the review gate no longer green (the update
#     changed the reviewed change): take it off the train, auto-merge left
#     on, until a new review turns the gate green again;
#   - on board, CI red, conflicting, or stuck: put it off the train,
#     disable its auto-merge and say why in a comment; re-enabling auto-merge
#     puts it back in the queue;
#   - nobody on board: board the next candidate, merging main into it if it
#     is behind, and start CI on it.
#
# The update is pushed with the workflow's GITHUB_TOKEN. GitHub does not run
# CI for that push on its own: it creates the pull_request run but holds it
# for a maintainer's approval ("Approve workflows to run" on the pull
# request), and the train approves it. Only that run counts: the pull
# request's required checks are read from its pull_request runs, and a CI run
# started by dispatch on the same commit, green, left it blocked (tried on
# 2026-10-06).
#
# DRY_RUN=1 prints what a tick would change instead of changing it, for a
# run by hand: GITHUB_REPOSITORY=mgth/Omniphony DRY_RUN=1 .github/scripts/merge-train.sh
set -euo pipefail

repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY must name the repository}"
base="main"
label="merge-train"
ci_workflow="ci.yml"
# CI takes about 15 minutes plus queueing; past this the pull request on
# board is taken off rather than holding the train forever.
stall_minutes="${MERGE_TRAIN_STALL_MINUTES:-120}"
dry="${DRY_RUN:-0}"

log() { echo "merge-train: $*" >&2; }

act() {
  if [ "$dry" = 1 ]; then
    echo "DRY RUN: $*" >&2
  else
    "$@"
  fi
}

# Open same-repository pull requests into main, as one JSON array.
open_prs() {
  gh pr list -R "$repo" --base "$base" --state open --limit 200 \
    --json number,headRefName,headRefOid,isDraft,isCrossRepository,mergeable,autoMergeRequest,labels
}

pr_field() { # <json> <number> <jq filter on the pull request>
  jq -r --argjson n "$2" ".[] | select(.number == \$n) | $3" <<<"$1"
}

# State of the latest pull_request CI run on a commit, the kind the required
# checks are read from: success, failure, pending or none. Runs that never ran
# are left out: cancelled ones (superseded by a newer push), skipped ones, and
# a run still held for approval (see the header). On 2026-10-06 a held run
# was read as a failure and threw the first pull request off the train.
ci_state() {
  gh run list -R "$repo" --workflow "$ci_workflow" --commit "$1" --event pull_request --limit 20 \
    --json status,conclusion,createdAt \
    --jq '[.[] | select(.conclusion as $c
                        | ["cancelled", "skipped", "action_required", "stale"]
                        | index($c) | not)]
          | sort_by(.createdAt) | last
          | if . == null then "none"
            elif .status != "completed" then "pending"
            elif .conclusion == "success" then "success"
            else "failure" end'
}

# The review-gate status on a commit (review-gate.sh): success, pending,
# failure, error, or none when no run has looked at that commit yet. Fails
# (no output) when the status cannot be read, which callers must not take
# for "none".
gate_state() { # <sha>
  # Every page of the commit's statuses (newest first): the combined-status
  # endpoint pages its contexts, and the gate can sit past the first page.
  local states
  states="$(gh api "repos/$repo/commits/$1/statuses?per_page=100" --paginate \
    --jq '.[] | select(.context == "review-gate") | .state')" || return 1
  if [ -n "$states" ]; then
    head -n 1 <<<"$states"
  else
    echo none
  fi
}

# Starts a review-gate run for a head the train pushed: a push with the
# workflow's token starts no pull_request_target event. Only review-gate.yml
# writes the status, one run per commit at a time; once it has, it starts a
# tick (the head is on board).
#
# At most one dispatch per head every gate_cooldown_minutes: a gate that keeps
# exiting without a verdict would otherwise wake the train and be dispatched
# again, forever. Runs carry their head in their name.
gate_cooldown_minutes=30
dispatch_gate() { # <number> <sha>
  local found since count last
  # Every run created in the cooldown window, not the latest N: many heads
  # can have newer runs than this one. A listing that hits its limit may
  # hide a match, so a full listing without one counts as unknown.
  since="$(date -u -d "-${gate_cooldown_minutes} min" +%Y-%m-%dT%H:%M:%SZ)"
  if ! found="$(gh run list -R "$repo" --workflow review-gate.yml --created ">=$since" --limit 1000 \
    --json displayTitle,createdAt \
    --jq "\"\(length) \([.[] | select(.displayTitle | contains(\"$2\")) | .createdAt] | max // \"\")\"")"; then
    found=""
  fi
  read -r count last <<<"$found"
  if [ -z "$count" ] || { [ -z "$last" ] && [ "$count" -ge 1000 ]; }; then
    # Unknown history: do not dispatch (each completion would start another
    # one); the scheduled tick tries again.
    log "::warning::#$1: could not read all of the review gate's recent runs; not dispatching this tick"
    return 0
  fi
  if [ -n "$last" ] && [ $(( ($(date -u +%s) - $(date -u -d "$last" +%s)) / 60 )) -lt "$gate_cooldown_minutes" ]; then
    log "#$1: the review gate ran on ${2:0:8} less than ${gate_cooldown_minutes} min ago; not dispatching again"
    return 0
  fi
  log "#$1: asking the review gate to look at ${2:0:8}"
  act gh workflow run review-gate.yml -R "$repo" --ref "$base" -f sha="$2" \
    || log "::warning::#$1: could not start the review gate"
}

behind_by() { gh api "repos/$repo/compare/$base...$1" --jq .behind_by; }

ensure_label() {
  act gh label create "$label" -R "$repo" --color FBCA04 \
    --description "On the merge train: being brought up to date with main and tested" \
    --force >/dev/null
}

# Removes the train's label. Fails (and says so) when the edit fails: the
# pull request then still rides, and the caller keeps the train occupied
# for this tick rather than boarding a second one (tend_on_board runs in an
# `if`, where set -e does not stop it).
unboard() { # <number>
  act gh pr edit "$1" -R "$repo" --remove-label "$label" >/dev/null && return 0
  log "::error::#$1: could not remove the $label label; the train stays occupied this tick"
  return 1
}

# Takes a pull request off the train: label off, auto-merge off, and a
# comment saying why and how to get back on. Fails, changing nothing else,
# when the label cannot be removed.
eject() { # <number> <reason>
  log "#$1 off the train: $2"
  unboard "$1" || return 1
  act gh pr merge "$1" -R "$repo" --disable-auto || true
  # The comment only explains: once the label is off, the ejection holds
  # even if it fails.
  act gh pr comment "$1" -R "$repo" --body "Merge train: $2

Auto-merge has been disabled. Re-enable it to put this pull request back in the queue." >/dev/null \
    || log "::warning::#$1: could not comment on the ejection"
  return 0
}

# Id of the pull_request CI run held for approval on a commit, if any.
held_run() { # <sha>
  gh run list -R "$repo" --workflow "$ci_workflow" --commit "$1" --event pull_request --limit 20 \
    --json databaseId,conclusion,createdAt \
    --jq '[.[] | select(.conclusion == "action_required")] | sort_by(.createdAt) | last | .databaseId // empty'
}

# Approves the CI run GitHub holds for the train's update (see the header).
# The run appears a few seconds after the push; waits for it up to a minute.
# Returns 1 when there is none yet or the approval is refused.
approve_ci() { # <number> <sha>
  local id=""
  for _ in $(seq 1 12); do
    id="$(held_run "$2")"
    [ -n "$id" ] && break
    [ "$dry" = 1 ] && break
    sleep 5
  done
  if [ -z "$id" ]; then
    log "#$1: no CI run held for approval on ${2:0:8} yet; the next tick looks again"
    return 1
  fi
  log "#$1: approving CI run $id on ${2:0:8}"
  if ! act gh api -X POST "repos/$repo/actions/runs/$id/approve" >/dev/null; then
    log "::error::#$1: approving CI run $id was refused; approve it on the pull request by hand"
    return 1
  fi
}

# Merges main into a pull request and waits for its new head. Returns 2 on a
# conflict, after taking the pull request off the train, and 1 when the head
# has not moved yet (the next tick looks again).
update_branch() { # <number> <head sha>
  log "#$1: merging $base into it"
  if [ "$dry" = 1 ]; then
    act gh api -X PUT "repos/$repo/pulls/$1/update-branch" -f "expected_head_sha=$2"
    return 0
  fi
  if ! gh api -X PUT "repos/$repo/pulls/$1/update-branch" -f "expected_head_sha=$2" >/dev/null; then
    # A failed eject leaves the pull request on board (1: try again next tick).
    eject "$1" "merging \`$base\` into this branch failed (most likely a conflict). Merge \`$base\` and resolve it by hand." || return 1
    return 2
  fi
  # The update is asynchronous: the run to approve is on the new head.
  for _ in $(seq 1 24); do
    if [ "$(gh pr view "$1" -R "$repo" --json headRefOid --jq .headRefOid)" != "$2" ]; then
      return 0
    fi
    sleep 5
  done
  log "#$1: the head did not move within two minutes; the next tick retries"
  return 1
}

# Minutes since the label was last put on a pull request.
minutes_on_board() { # <number>
  local at
  at="$(gh api "repos/$repo/issues/$1/events" --paginate \
    --jq "[.[] | select(.event == \"labeled\" and .label.name == \"$label\")] | last | .created_at // empty" \
    | tail -n 1)"
  [ -n "$at" ] || { echo 0; return; }
  echo $(( ($(date -u +%s) - $(date -u -d "$at" +%s)) / 60 ))
}

# Handles the pull request on board. Returns 0 when the train must wait for
# it, 1 when the train is free for the next one.
tend_on_board() { # <prs json> <number>
  local prs="$1" n="$2" head state
  head="$(pr_field "$prs" "$n" .headRefOid)"

  if [ "$(pr_field "$prs" "$n" '.autoMergeRequest != null')" != true ]; then
    log "#$n: auto-merge was disabled; taking it off the train"
    unboard "$n" || return 0
    return 1
  fi
  if [ "$(pr_field "$prs" "$n" .mergeable)" = CONFLICTING ]; then
    eject "$n" "this branch conflicts with \`$base\`." || return 0
    return 1
  fi
  if [ "$(behind_by "$head")" -gt 0 ]; then
    # main moved under it (a merge outside the train): update again.
    local rc=0
    update_branch "$n" "$head" || rc=$?
    case "$rc" in
      0) approve_ci "$n" "$(gh pr view "$n" -R "$repo" --json headRefOid --jq .headRefOid)" || true; return 0 ;;
      1) return 0 ;;
      *) return 1 ;;
    esac
  fi

  state="$(ci_state "$head")"
  case "$state" in
    pending)
      log "#$n: CI running on ${head:0:8}; waiting"
      return 0 ;;
    none)
      # Nothing ran yet: the run held for the update still needs approving
      # (an earlier tick may not have seen it appear).
      approve_ci "$n" "$head" || true
      return 0 ;;
    failure)
      eject "$n" "CI failed on ${head:0:8}, this branch brought up to date with \`$base\`." || return 0
      return 1 ;;
    success)
      # The stall deadline comes first: a gate that never publishes must not
      # hold the train either.
      if [ "$(minutes_on_board "$n")" -ge "$stall_minutes" ]; then
        eject "$n" "the pull request has not merged after ${stall_minutes} minutes on the train, CI having passed on ${head:0:8} (a required check or review is missing?)." || return 0
        return 1
      fi
      local gate
      if ! gate="$(gate_state "$head")"; then
        log "::error::#$n: could not read the review-gate status of ${head:0:8}; waiting"
        return 0
      fi
      case "$gate" in
        none)
          log "#$n: CI passed on ${head:0:8}; the review gate has not looked at it yet"
          dispatch_gate "$n" "$head"
          return 0 ;;
        success) ;;
        *)
          log "#$n off the train: the review gate is $gate on ${head:0:8}"
          unboard "$n" || return 0
          act gh pr comment "$n" -R "$repo" --body "Merge train: CI passed on ${head:0:8}, but the review gate is $gate on it (see its status). Auto-merge stays on: the pull request boards again once the gate turns green." >/dev/null
          return 1 ;;
      esac
      log "#$n: CI passed on ${head:0:8}; waiting for auto-merge"
      return 0 ;;
  esac
}

# Boards the next candidate. Returns 0 when one boarded.
board_next() { # <prs json>
  local prs="$1" n head rc
  # Queue order: oldest auto-merge enablement first.
  for n in $(jq -r '[.[] | select(.autoMergeRequest != null and (.isDraft | not) and (.isCrossRepository | not))]
                    | sort_by(.autoMergeRequest.enabledAt) | .[].number' <<<"$prs"); do
    head="$(pr_field "$prs" "$n" .headRefOid)"
    if [ "$(pr_field "$prs" "$n" .mergeable)" = CONFLICTING ]; then
      eject "$n" "this branch conflicts with \`$base\`."
      continue
    fi
    if [ "$(ci_state "$head")" != success ]; then
      continue  # no chance yet: keeps its place
    fi
    local gate
    if ! gate="$(gate_state "$head")"; then
      log "::error::#$n: could not read the review-gate status of ${head:0:8}; skipped this tick"
      continue
    fi
    case "$gate" in
      success) ;;
      none) dispatch_gate "$n" "$head"; continue ;;
      *) continue ;;  # under review: keeps its place
    esac
    log "#$n boards the train"
    ensure_label
    act gh pr edit "$n" -R "$repo" --add-label "$label" >/dev/null
    if [ "$(behind_by "$head")" -gt 0 ]; then
      rc=0
      update_branch "$n" "$head" || rc=$?
      case "$rc" in
        0) approve_ci "$n" "$(gh pr view "$n" -R "$repo" --json headRefOid --jq .headRefOid)" || true ;;
        2) continue ;;  # conflict: off the train, try the next one
      esac
    else
      log "#$n: already up to date and green; waiting for auto-merge"
    fi
    return 0
  done
  log "no candidate: nothing with auto-merge enabled, a green CI and a green review gate"
  return 1
}

prs="$(open_prs)"
on_board="$(jq -r --arg l "$label" '[.[] | select(any(.labels[]; .name == $l))] | .[].number' <<<"$prs")"

first=""
for n in $on_board; do
  if [ -z "$first" ]; then
    first="$n"
  else
    log "#$n also carries the label; only one rides at a time"
    act gh pr edit "$n" -R "$repo" --remove-label "$label" >/dev/null
  fi
done

if [ -n "$first" ] && tend_on_board "$prs" "$first"; then
  exit 0
fi
# The train is free: refresh (an ejection changed labels) and board the next.
board_next "$(open_prs)" || true
