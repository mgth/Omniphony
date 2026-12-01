#!/usr/bin/env bash
# Review gate: a pull request into main merges only once the automated review
# has seen the change that lands and left nothing open. Green CI was never
# enough: on harlettizer#35 a P2 the follow-up review still reported merged
# with the rest. The verdict is published as the commit status `review-gate`
# on the pull request's head, which main requires.
#
# How the review reads on a pull request (all of it is posted from the
# owner's account, so the shape tells the reviewer apart, not the login):
#
#   - a reviewer review is a submitted review with a body, or one that
#     carries a top-level inline comment starting with a priority tag
#     ("[P1] ..."); its findings are its top-level comments tagged [P0]-[P2]
#     ([P3] and untagged remarks do not block);
#   - a verification is a reply in a finding's thread that starts with
#     "Verified" ("Verified fixed on the current head ...");
#   - anything else (the author's "Fixed in <sha>" replies, which GitHub also
#     files as empty reviews) is not the reviewer's.
#
# Walking these in order, each reviewer review replaces the open findings
# with its own (a re-review reports again whatever is still wrong) and each
# verification closes the thread it answers. The gate passes when:
#
#   1. the pull request carries the `review-waived` label (set by hand when
#      no review is wanted, such as a CI-only change); or
#   2. there is a reviewer review, no finding is open after the last reviewer
#      event, and the change at that event's commit is the change at the head.
#
# "The same change" is compared as a patch id of the pull request's diff
# against its merge base with main, without context lines, so the merge train's "merge main" commits
# do not ask for a new review, while any commit that changes the diff does.
# A merge whose conflict resolution touches the change also changes the id
# and asks for one: that fails closed. When the gate passes, it resolves the
# reviewer's finding threads, so main can also require conversation
# resolution for every other thread.
#
# Inputs (environment): GITHUB_REPOSITORY, GH_TOKEN, PR (a number, or `all`
# for every open pull request into main). Run from a checkout of main with
# full history. DRY_RUN=1 prints the verdict and the changes instead of
# making them, for a run by hand; it may also replay a merged pull request
# as it stood at AS_OF (an ISO time) with head AS_HEAD:
#   PR=903 GITHUB_REPOSITORY=mgth/Omniphony DRY_RUN=1 .github/scripts/review-gate.sh
#   PR=901 AS_OF=2026-11-30T18:20:00Z AS_HEAD=f9477007 DRY_RUN=1 ...
set -euo pipefail

repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY must name the repository}"
target="${PR:?PR must be a pull request number or all}"
base="main"
context="review-gate"
waiver="review-waived"
dry="${DRY_RUN:-0}"
summary="${GITHUB_STEP_SUMMARY:-/dev/stdout}"
run_url="${GITHUB_SERVER_URL:-https://github.com}/$repo/actions/runs/${GITHUB_RUN_ID:-0}"

log() { echo "review-gate: $*" >&2; }

act() {
  if [ "$dry" = 1 ]; then
    echo "DRY RUN: $*" >&2
  else
    "$@"
  fi
}

# Makes a commit available locally; it may be off every branch (force push).
have_commit() { # <sha>
  git cat-file -e "$1^{commit}" 2>/dev/null \
    || git fetch -q --no-tags origin "$1" 2>/dev/null
}

# Patch id of what a commit brings on top of main. Without context lines
# (-U0): a merge of main that edits lines next to the change shifts the
# context but not the change (seen on #897).
change_id() { # <sha>
  local mb
  mb="$(git merge-base "origin/$base" "$1")"
  git diff -U0 "$mb" "$1" | git patch-id --stable | cut -d' ' -f1
}

# The verdict on the reviews, as JSON: {events, open: [{id, url, title}],
# commit, findings: [ids of every tagged finding]}.
read_reviews() { # <number>
  # AS_OF (a dry run only) replays the reviews as they stood at that time.
  jq -n --arg asof "${AS_OF:-9999}" \
    --slurpfile reviews <(gh api "repos/$repo/pulls/$1/reviews" --paginate --jq '.[]') \
    --slurpfile comments <(gh api "repos/$repo/pulls/$1/comments" --paginate --jq '.[]') '
    ($reviews | map(select((.submitted_at // "") <= $asof))) as $reviews
    | ($comments | map(select(.created_at <= $asof))) as $comments
    | def trusted: (.author_association // "") | IN("OWNER", "MEMBER", "COLLABORATOR");
    def tagged($re): .in_reply_to_id == null and (.body | test($re));
    ($comments | map(select(tagged("^\\s*\\[P[0-9]\\]")))) as $tagged
    | [ $reviews[]
        | select(.state != "PENDING" and .state != "DISMISSED" and trusted)
        | . as $r
        | [ $comments[] | select(.pull_request_review_id == $r.id) ] as $mine
        | ($mine | map(select(tagged("^\\s*\\[P[0-2]\\]")))) as $blocking
        | ($mine | map(select(.in_reply_to_id != null and (.body | test("^\\s*Verified"; "i"))))) as $verified
        | if (($r.body // "") | test("\\S")) or ($mine | any(tagged("^\\s*\\[P[0-9]\\]")))
          then {kind: "review", at: $r.submitted_at, commit: $r.commit_id, findings: $blocking}
          elif ($verified | length) > 0
          then {kind: "verify", at: $r.submitted_at, commit: $r.commit_id,
                threads: ($verified | map(.in_reply_to_id))}
          else empty end ]
    | sort_by(.at) as $events
    | reduce $events[] as $e ([];
        if $e.kind == "review" then
          $e.findings | map({id, url: .html_url, title: (.body | split("\n")[0] | .[0:120])})
        else map(select(.id as $i | $e.threads | index($i) | not)) end) as $open
    | {events: ($events | length), open: $open, commit: ($events | last | .commit),
       findings: ($tagged | map(.id))}'
}

# Resolves the threads of the reviewer's findings that are still open.
resolve_findings() { # <number> <json array of comment ids>
  local threads id
  threads="$(gh api graphql -F owner="${repo%/*}" -F name="${repo#*/}" -F n="$1" -f query='
    query($owner: String!, $name: String!, $n: Int!) {
      repository(owner: $owner, name: $name) { pullRequest(number: $n) {
        reviewThreads(first: 100) { nodes { id isResolved
          comments(first: 1) { nodes { databaseId } } } } } } }' \
    --jq '.data.repository.pullRequest.reviewThreads.nodes[]
          | select(.isResolved | not) | [.id, .comments.nodes[0].databaseId] | @tsv')"
  while IFS=$'\t' read -r id root; do
    [ -n "$id" ] || continue
    if jq -e --argjson r "$root" 'index($r) != null' <<<"$2" >/dev/null; then
      log "#$1: resolving the thread of finding $root"
      act gh api graphql -F id="$id" -f query='
        mutation($id: ID!) { resolveReviewThread(input: {threadId: $id}) { thread { isResolved } } }' \
        >/dev/null || log "::warning::#$1: could not resolve thread $id"
    fi
  done <<<"$threads"
}

# Sets the status on the head, unless it already says the same.
publish() { # <sha> <state> <description>
  local now
  now="$(gh api "repos/$repo/commits/$1/statuses" \
    --jq "[.[] | select(.context == \"$context\")] | first | \"\(.state) \(.description)\"" 2>/dev/null || true)"
  if [ "$now" = "$2 $3" ]; then
    return 0
  fi
  act gh api -X POST "repos/$repo/statuses/$1" -f state="$2" -f context="$context" \
    -f description="${3:0:140}" -f target_url="$run_url" >/dev/null
}

check() { # <number>
  local n="$1" pr head labels verdict events open commit state desc
  pr="$(gh pr view "$n" -R "$repo" --json headRefOid,baseRefName,state,labels)"
  head="$(jq -r .headRefOid <<<"$pr")"
  [ "$dry" = 1 ] && head="${AS_HEAD:-$head}"
  # A dry run may replay a merged pull request, to try the rules on history.
  if [ "$(jq -r '.baseRefName' <<<"$pr")" != "$base" ] \
     || { [ "$dry" != 1 ] && [ "$(jq -r .state <<<"$pr")" != OPEN ]; }; then
    log "#$n: not an open pull request into $base; nothing to check"
    return 0
  fi

  verdict="$(read_reviews "$n")"
  events="$(jq -r .events <<<"$verdict")"
  open="$(jq -r '.open | length' <<<"$verdict")"
  commit="$(jq -r '.commit // empty' <<<"$verdict")"

  labels="$(jq -r '.labels[].name' <<<"$pr")"
  if grep -qx "$waiver" <<<"$labels"; then
    state=success desc="Review waived by the $waiver label"
  elif [ "$events" = 0 ]; then
    state=pending desc="Waiting for the automated review"
  elif [ "$open" != 0 ]; then
    state=failure desc="$open review finding(s) open on ${commit:0:8}"
  elif [ "$commit" = "$head" ]; then
    state=success desc="Reviewed at the head, no finding open"
  elif have_commit "$commit" && have_commit "$head" \
       && [ "$(change_id "$commit")" = "$(change_id "$head")" ]; then
    state=success desc="Reviewed at ${commit:0:8}; the head only merges $base"
  else
    state=pending desc="The change moved since the review of ${commit:0:8}; waiting for a re-review"
  fi

  log "#$n ${head:0:8}: $state: $desc"
  {
    echo "### #$n at \`${head:0:8}\`: $state"
    echo
    echo "$desc"
    jq -r '.open[] | "- [\(.title)](\(.url))"' <<<"$verdict"
    echo
  } >>"$summary"

  publish "$head" "$state" "$desc"
  if [ "$state" = success ]; then
    resolve_findings "$n" "$(jq -c .findings <<<"$verdict")"
  fi
}

if [ "$target" = all ]; then
  for n in $(gh pr list -R "$repo" --base "$base" --state open --limit 200 --json number --jq '.[].number'); do
    check "$n" || log "::warning::#$n: the check failed to run"
  done
else
  check "$target"
fi
