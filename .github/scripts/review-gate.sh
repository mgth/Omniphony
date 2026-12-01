#!/usr/bin/env bash
# Review gate: a pull request into main merges only once the automated review
# has seen the change that lands and left nothing open. Green CI was never
# enough: on harlettizer#35 a P2 the follow-up review still reported merged
# with the rest. The verdict is published as the commit status `review-gate`
# on the pull request's head, which main requires. No job is named after it,
# so the status is the only `review-gate` a branch rule can match.
#
# Who may publish: only runs of review-gate.yml as it is on main
# (pull_request_target, workflow_run, workflow_dispatch), never a definition
# a pull request can change. This script only reads the pull request through
# the API and fetches its commits as objects to compare trees: no code of the
# pull request is ever run.
#
# The review follows the contract in AGENTS.md ("Review guidelines"); the
# gate reads that contract and nothing else, so it never guesses who wrote
# what (the reviewer and the author post from the same account):
#
#   - a review counts when it is submitted by an owner, member or
#     collaborator and the first line of its body is exactly
#       <!-- review-gate v1 sha=<40-hex head> verdict=<clean|blocking> scope=<full|delta> -->
#     (no scope means full). The gate passes only on a full review: after a
#     clean delta review it waits for the final, full one;
#     Any other review (the author's replies, a maintainer's remark) is not
#     a review event;
#   - its findings are its top-level inline comments starting with [P0]-[P3];
#     P0 and P1 block, P2 blocks only on the realtime render and output path
#     (listened-check.sh's HOT minus COLD), P3 never does. Other comments (a contributor's
#     "[P1] ..." discussion, a "[P4]") are not the gate's;
#   - in a finding's thread (replies linked to it, ordered by time then id),
#     the latest trusted reply starting with "Verified fixed on <40-hex>:",
#     "Accepted risk on <40-hex>:" (a risk listed under "Accepted risks" in
#     AGENTS.md), "Accepted risk by maintainer:" or "Still open on <40-hex>:"
#     decides it; no decision
#     leaves it open.
#
# One pull request's verdict:
#
#   - success when it carries the `review-waived` label (set by hand when no
#     review is wanted, such as a CI-only change) and the head is the commit
#     the waiver was granted on, or covered by it (below). The run of the
#     `labeled` event records the commit the label was added on (the event's
#     head) in a comment of its own ("<!-- review-gate waiver sha=... run=...
#     -->"; the record of the latest label event counts, by run id). A label without a record (the record failed,
#     or the label predates the gate) does not waive: re-add it. A push that
#     changes the tree needs the label again or a review. A waiver does not
#     stop the gate resolving its findings;
#   - pending when the review is to be written: no marked review yet, or the
#     head is not covered by the last one (below);
#   - failure when the last marked review covers the head and a blocking
#     finding is open or its verdict is `blocking`;
#   - success when it covers the head and nothing blocks;
#   - error when the reviews could not be read.
#
# The last review covers the head when the head is the commit it names, or
# when the head's tree is exactly what merging that commit with the main
# commit the head contains gives, without conflict, and that main commit
# descends from the one the reviewed commit was on. So the merge train's
# "merge main" commits keep the review; any other change, a moved edit, a
# changed binary or a hand-resolved conflict asks for a re-review.
#
# A status belongs to a commit, not to a pull request: when several open
# pull requests into main share a head, the status is the worst of their
# verdicts, so one pull request's waiver or clean review never passes
# another. Runs are serialised per commit (review-gate.yml), which also
# re-evaluates the commit a pull request leaves (push, close, retarget) and
# sweeps every open head on a schedule. A failure to list the pull requests
# publishes `error` on the commit, so no earlier success outlives it.
#
# When a pull request passes, the gate resolves the threads of its marked
# reviews' findings (and only those), so main can also require conversation
# resolution for every other thread.
#
# Inputs (environment): GITHUB_REPOSITORY, GH_TOKEN, and either SHA (one
# head commit to publish for, or `all`, which starts one run per open head
# into main) or PR (one pull request, DRY_RUN only: prints its verdict, as the
# local review queue reads it). RECORD_LABEL=<label> RECORD_PR=<number> with
# SHA, LABELED_AT (the event's time) and RECORD_BASE (the pull request's
# target then) only records that the label was just added to that pull
# request on SHA; only records with base main count. Run from a checkout of main with full
# history. DRY_RUN=1 prints the changes instead of making them, and may read
# REVIEWS_FILE and COMMENTS_FILE (one JSON object per line, as the API pages
# them) instead of the API, for tests on fixtures. There is no replay of a
# past state: labels, records and comment texts are only known as they are
# now.
#   PR=903 GITHUB_REPOSITORY=mgth/Omniphony DRY_RUN=1 .github/scripts/review-gate.sh
set -euo pipefail

repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY must name the repository}"
base="main"
context="review-gate"
waiver="review-waived"
dry="${DRY_RUN:-0}"
summary="${GITHUB_STEP_SUMMARY:-/dev/stdout}"
run_url="${GITHUB_SERVER_URL:-https://github.com}/$repo/actions/runs/${GITHUB_RUN_ID:-0}"
sha_re='^[0-9a-f]{40}$'
# The realtime render and output path, as the listened check defines it: P2
# findings there block. Without that file every P2 blocks (fail closed).
# Read from origin/main, the gate's own revision, never the working tree
# (the local queue runs the gate in a checkout of the pull request).
policy="$(git show "origin/main:.github/scripts/listened-check.sh" 2>/dev/null || true)"
hot_re="$(sed -n "s/^HOT='\(.*\)'$/\1/p" <<<"$policy")"
cold_re="$(sed -n "s/^COLD='\(.*\)'$/\1/p" <<<"$policy")"
[ -n "$hot_re" ] || hot_re='.'
[ -n "$cold_re" ] || cold_re='^$'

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

# Makes a commit available locally; it may be off every branch (force push)
# or in a fork (GitHub serves a pull request's commits from the base too).
have_commit() { # <sha>
  git cat-file -e "$1^{commit}" 2>/dev/null \
    || git fetch -q --no-tags origin "$1" 2>/dev/null
}

# Whether the head carries the change reviewed at <reviewed>: its tree is
# exactly the conflict-free merge of <reviewed> with the main commit the
# head contains.
covered() { # <reviewed> <head>
  local mb rmb merged
  have_commit "$1" && have_commit "$2" || return 1
  # One best common ancestor each, or no coverage: with several (criss-
  # cross merges), the tree computed from one of them need not be what the
  # merge into main gives.
  mb="$(git merge-base --all "origin/$base" "$2")" || return 1
  rmb="$(git merge-base --all "origin/$base" "$1")" || return 1
  [ "$(wc -l <<<"$mb")" = 1 ] && [ "$(wc -l <<<"$rmb")" = 1 ] || return 1
  # The head must not sit on an older main than the reviewed commit did: a
  # force-push onto an earlier base can rebuild the same tree while the
  # change against today's main grows (a feature main reverted since
  # comes back on merge).
  git merge-base --is-ancestor "$rmb" "$mb" || return 1
  merged="$(git merge-tree --write-tree --no-messages "$1" "$mb" 2>/dev/null)" || return 1
  [ "$merged" = "$(git rev-parse "$2^{tree}")" ]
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
# commit (the sha the latest marker names), open: [{id, url, title}] (the
# blocking ones), undecided: [{id, url, title, blocking}] (every finding
# without a settling decision, P3 included: the re-review answers them all),
# findings: [GraphQL node ids of every finding of a marked review]}.
judge_reviews() {
  jq -n --arg hot "$hot_re" --arg cold "$cold_re" \
    --slurpfile reviews "$tmp/reviews" --slurpfile comments "$tmp/comments" '
    def trusted: (.author_association // "") | IN("OWNER", "MEMBER", "COLLABORATOR");
    # Bodies can be empty or null (a thread reply files an empty review):
    # every match reads a string, never null.
    # Tags and decisions start the body, in column one: an indented line is
    # a Markdown code block (an example), not a decision.
    def tag: ((.body // "") | capture("^\\[P(?<p>[0-3])\\]") | .p | tonumber) // null;
    # scope is optional (reviews written before it existed were full ones).
    def marker: (.body // "") | (split("\n") | .[0] // "") | sub("\r$"; "")
      | capture("^<!-- review-gate v1 sha=(?<sha>[0-9a-f]{40}) verdict=(?<verdict>clean|blocking)( scope=(?<scope>full|delta))? -->$")
      | .scope //= "full";
    def decision: ((.body // "")
      | (capture("^(?<d>Verified fixed on|Still open on|Accepted risk on) [0-9a-f]{40}:")
         // capture("^(?<d>Accepted risk by maintainer):"))
      | .d) // null;
    # Blocking: P0 and P1; P2 only on the realtime render and output path.
    def blocks($p): $p <= 1 or ($p == 2 and ((.path // "") | test($hot)) and (((.path // "") | test($cold)) | not));
    [ $reviews[]
        | select(.state != "PENDING" and .state != "DISMISSED" and trusted)
        | . as $r
        | marker
        | {id: $r.id, at: $r.submitted_at, sha, verdict, scope,
           # Findings the queue could not place on a line (a binary-only
           # change) are listed in the body; their blockers have no thread
           # to settle, so they stay open until a new review.
           body_blocking: ([ ($r.body // "") | gsub("\r"; "")
             | (split("\nFindings outside any commentable line:\n")[1] // "")
             | split("\n")[]
             | capture("^- `(?<path>.*):[^:`]*` \\[P(?<p>[0-3])\\]")
             | select(blocks(.p | tonumber)) ] | length)} ]
    | sort_by(.at) as $marked
    | ($marked | map(.id)) as $ids
    | [ $comments[]
        | select(.in_reply_to_id == null and (.pull_request_review_id as $i | $ids | index($i)))
        | (tag) as $p
        | select($p != null)
        # A finding on a file with no commentable line is attached to another
        # file, with its own path in a note under the title: judge that path.
        | .path = ((.body // "" | gsub("\r"; "")
            | capture("^[^\n]*\n\n\\(About `(?<p>[^`]+)` line") | .p) // .path)
        | {id, node_id, at: .created_at, url: .html_url, blocking: blocks($p),
           title: (.body | split("\n")[0] | .[0:120])} ] as $findings
    | [ $comments[]
        | select(.in_reply_to_id != null and trusted)
        | (decision) as $d
        | select($d != null)
        | {thread: .in_reply_to_id, at: .created_at, id, fixed: ($d != "Still open on")} ] as $decisions
    | { reviewed: ($marked | length > 0),
        verdict: ($marked | last | .verdict),
        scope: ($marked | last | .scope),
        commit: ($marked | last | .sha),
        body_blocking: ($marked | last | .body_blocking),
        findings: ($findings | map(.node_id)),
        undecided: [ $findings[]
                | . as $f
                | ([ $decisions[] | select(.thread == $f.id) ]
                   | sort_by([.at, .id]) | last | .fixed // false) as $fixed
                | select($fixed | not)
                | {id, url, title, blocking} ] }
    | .open = [ .undecided[] | select(.blocking) | {id, url, title} ]'
}

# Resolves the open threads whose first comment is one of the given findings
# (GraphQL node ids: REST ids can exceed GraphQL's 32-bit databaseId).
resolve_findings() { # <number> <json array of node ids>
  local threads id root
  [ "$(jq 'length' <<<"$2")" != 0 ] || return 0
  threads="$(gh api graphql --paginate -F owner="${repo%/*}" -F name="${repo#*/}" -F n="$1" -f query='
    query($owner: String!, $name: String!, $n: Int!, $endCursor: String) {
      repository(owner: $owner, name: $name) { pullRequest(number: $n) {
        reviewThreads(first: 100, after: $endCursor) {
          pageInfo { hasNextPage endCursor }
          nodes { id isResolved comments(first: 1) { nodes { id } } } } } } }' \
    --jq '.data.repository.pullRequest.reviewThreads.nodes[]
          | select(.isResolved | not) | [.id, .comments.nodes[0].id] | @tsv')" || {
    log "::warning::#$1: could not list the review threads; nothing resolved"
    return 0
  }
  while IFS=$'\t' read -r id root; do
    [ -n "$id" ] || continue
    if jq -e --arg r "$root" 'index($r) != null' <<<"$2" >/dev/null; then
      log "#$1: resolving the thread of finding $root"
      act gh api graphql -F id="$id" -f query='
        mutation($id: ID!) { resolveReviewThread(input: {threadId: $id}) { thread { isResolved } } }' \
        >/dev/null || log "::warning::#$1: could not resolve thread $id"
    fi
  done <<<"$threads"
}

# Sets the status on a commit, unless it already says the same.
publish() { # <sha> <state> <description>
  local now
  now="$(gh api "repos/$repo/commits/$1/statuses?per_page=100" --paginate \
    --jq ".[] | select(.context == \"$context\") | \"\(.state) \(.description)\"" 2>/dev/null | head -n 1 || true)"
  if [ "$now" = "$2 ${3:0:140}" ]; then
    return 0
  fi
  act gh api -X POST "repos/$repo/statuses/$1" -f state="$2" -f context="$context" \
    -f description="${3:0:140}" -f target_url="$run_url" >/dev/null
}

# Label records: the run of a `labeled` event writes, in a comment of its
# own, the head the label was added on: "waiver" for `review-waived`,
# "review-request" for `review-requested` (a maintainer's go-ahead to review
# a fork's head on their machine, read by the local review queue).
#
# The commit the record of the current grant of <label> names (empty when
# there is none). Only the workflow's own comments count. A record carries
# the time of the label event that wrote it (`at`, the event payload's
# pull request `updated_at`, which the label change sets), and it only
# counts for the latest addition of the label (`labeled` events): within
# label_skew seconds of it, never before. A grant whose record failed has
# no record, and an older grant's record, even one written late, does not
# stand in for it. Among records of that grant, the latest run wins. When
# the label was added more than once within label_skew seconds of the
# latest addition, a record cannot be told apart from an earlier grant's:
# none counts (fail closed; add the label again later).
label_skew=10
label_sha() { # <kind> <label> <number>
  local comments added latest cut near
  comments="$(gh api "repos/$repo/issues/$3/comments" --paginate \
    --jq ".[] | select(.user.login == \"github-actions[bot]\") | .body | split(\"\\n\")[0]")" || return 1
  added="$(gh api "repos/$repo/issues/$3/events?per_page=100" --paginate \
    --jq ".[] | select(.event == \"labeled\" and .label.name == \"$2\") | .created_at")" || return 1
  latest="$(sort <<<"$added" | tail -n 1)"
  [ -n "$latest" ] || return 0
  # ISO 8601 UTC times compare as strings.
  cut="$(date -u -d "$latest - $((2 * label_skew)) seconds" +%Y-%m-%dT%H:%M:%SZ)"
  near="$(awk -v c="$cut" '$0 >= c' <<<"$added" | wc -l)"
  [ "$near" -le 1 ] || return 0
  cut="$(date -u -d "$latest - $label_skew seconds" +%Y-%m-%dT%H:%M:%SZ)"
  # Only a grant made while the pull request targeted main counts: a
  # waiver against another base covered a different change.
  { grep -E "^<!-- review-gate $1 sha=[0-9a-f]{40} run=[0-9]+ at=[0-9TZ:-]+ base=$base -->$" <<<"$comments" || true; } \
    | sed -E 's/.*sha=([0-9a-f]{40}) run=([0-9]+) at=([0-9TZ:-]+).*/\2 \3 \1/' \
    | while read -r run at sha; do
        [[ "$at" < "$cut" ]] || echo "$run $sha"
      done | sort -n | tail -n 1 | cut -d' ' -f2
}

waiver_sha() { label_sha waiver "$waiver" "$1"; }

# Records the commit a label was added on, with the run of that label event.
# Fails when the comment could not be posted: the label then does not count.
record_label() { # <label> <number> <sha>
  local kind text
  case "$1" in
    "$waiver") kind=waiver
      text="the \`$waiver\` label covers \`$3\`. A later push that changes the change needs a review, or the label again (remove and re-add it)." ;;
    review-requested) kind=review-request
      text="the \`review-requested\` label lets the automated reviewer build and review \`$3\` only. A later push needs the label again." ;;
    *) log "::error::no record for the label $1"; return 1 ;;
  esac
  log "#$2: recording the $1 label on ${3:0:8}"
  act gh api -X POST "repos/$repo/issues/$2/comments" \
    -f body="<!-- review-gate $kind sha=$3 run=${GITHUB_RUN_ID:-0} at=${LABELED_AT:?} base=${RECORD_BASE:?} -->
Review gate: $text" >/dev/null
}

# One pull request's verdict into v_state, v_desc and v_findings (node ids
# to resolve on success). <waived> is true when it carries the waiver label.
evaluate() { # <number> <head> <waived>
  local n="$1" head="$2" verdict="" open commit wsha="" note=""
  v_findings='[]'
  if [ "$3" = true ]; then
    if ! wsha="$(waiver_sha "$n")"; then
      wsha=""
      note="the waiver record could not be read; "
    elif [ -z "$wsha" ]; then
      note="the waiver label has no record (re-add it); "
    fi
    if [ -n "$wsha" ] && { [ "$wsha" = "$head" ] || covered "$wsha" "$head"; }; then
      v_state=success v_desc="Review waived by the $waiver label at ${wsha:0:8}"
      # Best effort: the threads of earlier findings still get resolved.
      if fetch_reviews "$n" && verdict="$(judge_reviews)"; then
        v_findings="$(jq -c .findings <<<"$verdict")"
      fi
      log "#$n ${head:0:8}: $v_state: $v_desc"
      printf '### #%s at `%s`: %s\n\n%s\n\n' "$n" "${head:0:8}" "$v_state" "$v_desc" >>"$summary"
      return
    fi
    [ -n "$note" ] || note="the waiver covers ${wsha:0:8} only; "
    verdict=""
  fi
  if ! fetch_reviews "$n" || ! verdict="$(judge_reviews)"; then
    v_state=error v_desc="Could not read the reviews; run the gate again"
    verdict=""
  else
    open="$(jq -r '.open | length' <<<"$verdict")"
    commit="$(jq -r '.commit // empty' <<<"$verdict")"
    if [ "$(jq -r .reviewed <<<"$verdict")" != true ]; then
      v_state=pending v_desc="Waiting for a review that follows the AGENTS.md contract"
    elif [ "$commit" != "$head" ] && ! covered "$commit" "$head"; then
      # A new push (a fix, most often) makes the last review stale, whatever
      # it found: the pull request waits for the re-review, which answers it.
      v_state=pending v_desc="The change moved since the review of ${commit:0:8}; waiting for a re-review"
    elif [ "$open" != 0 ]; then
      # The digest names which findings are open, so a change of thread
      # with the same count still refreshes the status and its link.
      v_state=failure v_desc="$open review finding(s) open, last review on ${commit:0:8} [$(jq -r '[.open[].id] | sort | map(tostring) | join(",")' <<<"$verdict" | sha256sum | cut -c1-8)]"
    elif [ "$(jq -r .body_blocking <<<"$verdict")" != 0 ]; then
      v_state=failure v_desc="$(jq -r .body_blocking <<<"$verdict") blocking finding(s) listed in the body of the review of ${commit:0:8}; waiting for a fix and a new review"
    elif [ "$(jq -r .verdict <<<"$verdict")" != clean ]; then
      # Blocking verdict, yet nothing blocking is open: decisions (a
      # maintainer's acceptance, a verification) settled it since. The gate
      # does not judge which decision accounts for which verdict: a new
      # review of the same commit confirms it (the local queue starts it).
      v_state=pending v_desc="Blocking findings of the review of ${commit:0:8} are settled; waiting for a new review to confirm"
    elif [ "$(jq -r .scope <<<"$verdict")" != full ]; then
      # Nothing blocks after a delta review: the final, full review is due.
      v_state=pending v_desc="Nothing blocking after the delta review of ${commit:0:8}; waiting for the final full review"
    elif [ "$commit" = "$head" ]; then
      v_state=success v_desc="Reviewed at the head, no finding open"
    else
      v_state=success v_desc="Reviewed at ${commit:0:8}; the head only merges $base"
    fi
    v_findings="$(jq -c .findings <<<"$verdict")"
  fi
  v_desc="$note$v_desc"

  log "#$n ${head:0:8}: $v_state: $v_desc"
  {
    echo "### #$n at \`${head:0:8}\`: $v_state"
    echo
    echo "$v_desc"
    # Every undecided finding, P3 included: the local review queue reads
    # these links to ask the re-review to answer each one.
    [ -z "$verdict" ] || jq -r '.undecided[] | "- [\(.title)](\(.url))\(if .blocking then "" else " (not blocking)" end)"' <<<"$verdict"
    echo
  } >>"$summary"
}

rank() { case "$1" in error) echo 4 ;; failure) echo 3 ;; pending) echo 2 ;; *) echo 1 ;; esac; }

# Open pull requests into main as "number<TAB>head<TAB>waived" lines.
open_heads() {
  gh api "repos/$repo/pulls?state=open&base=$base&per_page=100" --paginate \
    --jq ".[] | [.number, .head.sha, ([.labels[].name] | index(\"$waiver\") != null)] | @tsv"
}

# Publishes the status of one commit: the worst verdict of the open pull
# requests into main whose head it is.
publish_sha() { # <sha>
  local sha="$1" prs n head waived worst=success desc="" lines="" passed=()
  if ! prs="$(open_heads)"; then
    log "::error::could not list the open pull requests"
    publish "$sha" error "Could not list the open pull requests; run the gate again" \
      || log "::error::could not publish the error status of ${sha:0:8} either"
    return 1
  fi
  while IFS=$'\t' read -r n head waived; do
    [ "$head" = "$sha" ] || continue
    evaluate "$n" "$sha" "$waived"
    if [ "$(rank "$v_state")" -gt "$(rank "$worst")" ]; then
      worst="$v_state"
    fi
    lines+="$(rank "$v_state")"$'\t'"$n"$'\t'"#$n: $v_desc"$'\n'
    [ "$v_state" != success ] || passed+=("$n" "$v_findings")
  done <<<"$prs"
  # Worst verdicts first (then by number): the description is cut at 140
  # characters, so the pull requests that decide the state come first, and
  # a change of blocker changes the description, hence the status.
  desc="$(sed '/^$/d' <<<"$lines" | sort -t$'\t' -k1,1nr -k2,2n | cut -f3 | awk 'NR > 1 { printf "; " } { printf "%s", $0 }')"
  # A digest of the whole list ends the 140 characters, so a change past the
  # visible part (another blocker) still changes the status and its link.
  if [ "${#desc}" -gt 140 ]; then
    desc="${desc:0:128} [$(printf '%s' "$desc" | sha256sum | cut -c1-8)]"
  fi
  if [ -z "$desc" ]; then
    log "${sha:0:8} is not the head of an open pull request into $base; nothing to publish"
    return 0
  fi
  if ! publish "$sha" "$worst" "$desc"; then
    log "::error::could not publish the status of ${sha:0:8}; nothing resolved"
    return 1
  fi
  set -- ${passed[@]+"${passed[@]}"}
  while [ "$#" -ge 2 ]; do
    resolve_findings "$1" "$2"
    shift 2
  done
}

if [ -n "${SHA:-}" ]; then
  if [ "$SHA" = all ]; then
    heads="$(open_heads)" || { log "::error::could not list the open pull requests"; exit 1; }
    failed=0
    for sha in $(cut -f2 <<<"$heads" | sort -u); do
      if [ "$dry" = 1 ]; then
        publish_sha "$sha" || failed=1
      else
        # One writer per commit: its own run, in its concurrency group.
        gh workflow run review-gate.yml -R "$repo" --ref "$base" -f sha="$sha" || failed=1
      fi
    done
    exit "$failed"
  fi
  # One commit per publishing run: the run's concurrency group is that
  # commit, so no other run writes it meanwhile.
  [[ "$SHA" =~ $sha_re ]] || { log "::error::SHA must be one full commit id, or all"; exit 1; }
  if [ -n "${RECORD_LABEL:-}" ]; then
    # Record mode (its own job, outside the per-commit queue, so a sweep
    # coalescing the queue cannot drop it): RECORD_LABEL was just added to
    # pull request RECORD_PR on SHA, the event's head even if the pull
    # request has moved since.
    record_label "$RECORD_LABEL" "${RECORD_PR:?}" "$SHA" || {
      log "::error::#$RECORD_PR: could not record the $RECORD_LABEL label; it does not count until it is added again"
      exit 1
    }
    exit 0
  fi
  publish_sha "$SHA"
  exit
fi

# PR mode: one pull request's verdict, never published (the queue reads it).
[ "$dry" = 1 ] || { log "::error::PR mode is for dry runs; publish with SHA"; exit 1; }
n="${PR:?set SHA, or PR with DRY_RUN=1}"
pr="$(gh api "repos/$repo/pulls/$n")" || { log "::error::#$n: could not read the pull request"; exit 1; }
head="$(jq -r .head.sha <<<"$pr")"
waived="$(jq --arg w "$waiver" '[.labels[].name] | index($w) != null' <<<"$pr")"
evaluate "$n" "$head" "$waived"
if [ "$v_state" = success ]; then
  resolve_findings "$n" "$v_findings"
fi
