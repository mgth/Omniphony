#!/usr/bin/env bash
# Review gate: a pull request into main merges only once the automated review
# has seen the change that lands and left nothing open. Green CI was never
# enough: on harlettizer#35 a P2 the follow-up review still reported merged
# with the rest. The verdict is published as the commit status `review-gate`
# on the pull request's head, which main requires. No job is named after it,
# so the status is the only `review-gate` a branch rule can match.
#
# The review follows the contract in AGENTS.md ("Review guidelines"); the
# gate reads that contract and nothing else, so it never guesses who wrote
# what (the reviewer and the author post from the same account):
#
#   - a review counts when it is submitted by an owner, member or
#     collaborator and its body starts with
#       <!-- review-gate v1 sha=<40-hex head> verdict=<clean|blocking> -->
#     Any other review (the author's replies, a maintainer's remark) is not
#     a review event;
#   - its findings are its top-level inline comments starting with [P0]-[P3];
#     [P0]-[P2] block, [P3] never does. Findings of other comments (a
#     contributor's "[P1] ..." discussion) are not the gate's;
#   - a finding is settled by a later trusted reply in its thread starting
#     with "Verified fixed on"; "Still open on" or no reply keeps it open.
#
# `pending` means the review is to be written: no marked review yet, or the
# change moved since the last one (a re-review is due, whatever it found).
# `failure` means the review covers the head and still blocks. The gate
# passes when:
#
#   1. the pull request carries the `review-waived` label (set by hand when
#      no review is wanted, such as a CI-only change); or
#   2. the latest marked review says `verdict=clean`, no blocking finding of
#      any marked review is open, and the head is the commit the marker names
#      or differs from it only by merges of main that leave the change byte
#      for byte as it was (below).
#
# Carrying a review to a later head requires: the reviewed commit is an
# ancestor of the head; every commit in between that is not on main is a
# merge; and the pull request's diff against its merge base with main, with
# no context lines and the hunk positions dropped, is identical, whitespace
# included. The merge train's "merge main" commits pass; a conflict
# resolution that touches the change, a rebase or any new commit fails
# closed and waits for a re-review.
#
# When the gate passes, it resolves the threads of the marked reviews'
# findings (and only those), so main can also require conversation
# resolution for every other thread. A read of the reviews that fails
# publishes `error`.
#
# Inputs (environment): GITHUB_REPOSITORY, GH_TOKEN, PR (a number, or `all`,
# which starts one review-gate run per open pull request into main, so that
# every status is written by the per-pull-request run and its concurrency
# group). Run from a checkout of main with full history. DRY_RUN=1 prints the
# verdict and the changes instead of making them, evaluates `all` in place,
# and may replay a pull request as it stood at AS_OF (an ISO time) with head
# AS_HEAD, or read REVIEWS_FILE and COMMENTS_FILE (one JSON object per line,
# as the API pages them) instead of the API:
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

tmp="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/review-gate.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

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

# Digest of what a commit brings on top of main: the diff against the merge
# base without context, hunk positions dropped, whitespace kept.
change_digest() { # <sha>
  local mb
  mb="$(git merge-base "origin/$base" "$1")" || return 1
  git diff -U0 --no-color --no-ext-diff "$mb" "$1" \
    | sed -e '/^index /d' -e '/^@@ /d' \
    | sha256sum | cut -d' ' -f1
}

# Whether the head carries the change reviewed at <commit>: only merges of
# main in between, and the same change byte for byte.
same_change() { # <reviewed> <head>
  local own a b
  have_commit "$1" && have_commit "$2" || return 1
  git merge-base --is-ancestor "$1" "$2" || return 1
  own="$(git rev-list --no-merges "$1..$2" --not "origin/$base")" || return 1
  [ -z "$own" ] || return 1
  a="$(change_digest "$1")" && b="$(change_digest "$2")" || return 1
  [ "$a" = "$b" ]
}

# Reads the reviews and review comments of a pull request into $tmp. Fails
# if either read fails, so an incomplete page is never judged.
fetch_reviews() { # <number>
  if [ "$dry" = 1 ] && [ -n "${REVIEWS_FILE:-}" ]; then
    cp "$REVIEWS_FILE" "$tmp/reviews" && cp "${COMMENTS_FILE:?}" "$tmp/comments"
    return
  fi
  gh api "repos/$repo/pulls/$1/reviews" --paginate --jq '.[]' >"$tmp/reviews" || return 1
  gh api "repos/$repo/pulls/$1/comments" --paginate --jq '.[]' >"$tmp/comments" || return 1
}

# The verdict on what fetch_reviews read, as JSON: {reviewed, verdict,
# commit (the sha the latest marker names), open: [{id, url, title}],
# findings: [ids of every finding of a marked review]}.
judge_reviews() {
  # AS_OF (a dry run only) replays the reviews as they stood at that time.
  jq -n --arg asof "${AS_OF:-9999}" \
    --slurpfile reviews "$tmp/reviews" --slurpfile comments "$tmp/comments" '
    def trusted: (.author_association // "") | IN("OWNER", "MEMBER", "COLLABORATOR");
    def tag: (.body | capture("^\\s*\\[P(?<p>[0-9])\\]") | .p | tonumber) // null;
    def marker: (.body // "")
      | capture("^\\s*<!-- review-gate v1 sha=(?<sha>[0-9a-f]{40}) verdict=(?<verdict>clean|blocking) -->");
    ($comments | map(select(.created_at <= $asof))) as $comments
    | [ $reviews[]
        | select((.submitted_at // "") <= $asof
                 and .state != "PENDING" and .state != "DISMISSED" and trusted)
        | . as $r
        | marker
        | {id: $r.id, at: $r.submitted_at, sha, verdict} ]
    | sort_by(.at) as $marked
    | ($marked | map(.id)) as $ids
    | [ $comments[]
        | select(.in_reply_to_id == null and (.pull_request_review_id as $i | $ids | index($i)))
        | (tag) as $p
        | select($p != null)
        | {id, at: .created_at, url: .html_url, blocking: ($p <= 2),
           title: (.body | split("\n")[0] | .[0:120])} ] as $findings
    | [ $comments[]
        | select(.in_reply_to_id != null and trusted and (.body | test("^\\s*Verified fixed on"))) ] as $verified
    | { reviewed: ($marked | length > 0),
        verdict: ($marked | last | .verdict),
        commit: ($marked | last | .sha),
        findings: ($findings | map(.id)),
        open: [ $findings[]
                | select(.blocking)
                | . as $f
                | select(any($verified[]; .in_reply_to_id == $f.id and .created_at > $f.at) | not)
                | {id, url, title} ] }'
}

# Resolves the open threads whose first comment is one of the given findings.
resolve_findings() { # <number> <json array of comment ids>
  local threads id root
  threads="$(gh api graphql --paginate -F owner="${repo%/*}" -F name="${repo#*/}" -F n="$1" -f query='
    query($owner: String!, $name: String!, $n: Int!, $endCursor: String) {
      repository(owner: $owner, name: $name) { pullRequest(number: $n) {
        reviewThreads(first: 100, after: $endCursor) {
          pageInfo { hasNextPage endCursor }
          nodes { id isResolved comments(first: 1) { nodes { databaseId } } } } } } }' \
    --jq '.data.repository.pullRequest.reviewThreads.nodes[]
          | select(.isResolved | not) | [.id, .comments.nodes[0].databaseId] | @tsv')" || {
    log "::warning::#$1: could not list the review threads; nothing resolved"
    return 0
  }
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
  local n="$1" pr head verdict open commit state desc
  pr="$(gh pr view "$n" -R "$repo" --json headRefOid,baseRefName,state,labels)" || return 1
  head="$(jq -r .headRefOid <<<"$pr")"
  [ "$dry" = 1 ] && head="$(git rev-parse "${AS_HEAD:-$head}" 2>/dev/null || echo "${AS_HEAD:-$head}")"
  # A dry run may replay a merged pull request, to try the rules on history.
  if [ "$(jq -r '.baseRefName' <<<"$pr")" != "$base" ] \
     || { [ "$dry" != 1 ] && [ "$(jq -r .state <<<"$pr")" != OPEN ]; }; then
    log "#$n: not an open pull request into $base; nothing to check"
    return 0
  fi

  if ! fetch_reviews "$n" || ! verdict="$(judge_reviews)"; then
    log "::error::#$n: could not read the reviews"
    publish "$head" error "Could not read the reviews; run the gate again"
    return 1
  fi
  open="$(jq -r '.open | length' <<<"$verdict")"
  commit="$(jq -r '.commit // empty' <<<"$verdict")"

  if jq -e --arg w "$waiver" 'any(.labels[]; .name == $w)' <<<"$pr" >/dev/null; then
    state=success desc="Review waived by the $waiver label"
  elif [ "$(jq -r .reviewed <<<"$verdict")" != true ]; then
    state=pending desc="Waiting for a review that follows the AGENTS.md contract"
  elif [ "$commit" != "$head" ] && ! same_change "$commit" "$head"; then
    # A new push (a fix, most often) makes the last review stale, whatever it
    # found: the pull request waits for the re-review, which answers it.
    state=pending desc="The change moved since the review of ${commit:0:8}; waiting for a re-review"
  elif [ "$open" != 0 ]; then
    state=failure desc="$open review finding(s) open, last review on ${commit:0:8}"
  elif [ "$(jq -r .verdict <<<"$verdict")" != clean ]; then
    state=failure desc="The review of ${commit:0:8} says blocking"
  elif [ "$commit" = "$head" ]; then
    state=success desc="Reviewed at the head, no finding open"
  else
    state=success desc="Reviewed at ${commit:0:8}; the head only merges $base"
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

if [ "$target" != all ]; then
  check "$target"
  exit
fi
failed=0
for n in $(gh pr list -R "$repo" --base "$base" --state open --limit 200 --json number --jq '.[].number'); do
  if [ "$dry" = 1 ]; then
    check "$n" || failed=1
  else
    # One writer per pull request: its own run, in its concurrency group.
    gh workflow run review-gate.yml -R "$repo" --ref "$base" -f pr="$n" || failed=1
  fi
done
exit "$failed"
