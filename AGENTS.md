# Agent instructions

## Review guidelines

Every review posted on a pull request into `main` follows this contract. The
`review-gate` status (`.github/scripts/review-gate.sh`), which `main` requires,
reads it and nothing else, so the format is not optional: a review that does
not follow it does not count, and the pull request waits.

1. **One review per head commit**, except the final review, which may
   follow another review of the same commit in the cases rule 4 lists. The
   first line of the review body is exactly this, and nothing else (an HTML
   comment, invisible on GitHub):

   ```
   <!-- review-gate v1 sha=<full 40-character head SHA> verdict=<clean|blocking> scope=<full|delta> -->
   ```

   `sha` is the commit you reviewed, `scope` what you reviewed (rule 4).
   `blocking` means at least one blocking finding (rule 2) is open after
   this review, yours or an earlier one. Then, in prose: what you checked,
   how (tests run, with counts), and the limits of the review (what was not
   run or not covered).

2. **Each new finding is one top-level inline comment** on the line it is
   about, submitted with the review. First line, in column one:
   `[P<n>] <imperative title>`.
   Then the triggering scenario (inputs and state, observed against
   expected), why it matters, and a suggested fix.
   - **P0**: crash, data loss, security, corrupted audio output.
   - **P1**: wrong behaviour on a reachable path; a realtime-path regression
     (allocation, lock or unbounded work per sample or per frame).
   - **P2**: an edge-case bug, or changed behaviour without a test.
   - **P3**: style, documentation, naming.

   **Blocking**: P0 and P1 always; P2 only on the realtime render and output
   path (the files `.github/scripts/listened-check.sh` calls HOT, outside its
   COLD exclusions); P3 never. Non-blocking findings are follow-ups: they
   stay visible, become issues after the final review (rule 4), and do not
   hold the merge.

   **Severity bar**: a scenario that needs two or more independent failures,
   races or unusual maintainer actions to happen together is at most P2,
   unless it is a security issue. Report what a user or the maintainer can
   reach, not every interleaving of events.

3. **On a re-review** (the head moved), answer every finding still open, in
   its own thread, starting the reply, in column one, with exactly one of
   (`<sha>` is the full 40-character head SHA, followed by a colon):
   - `Verified fixed on <sha>:` then how you verified it;
   - `Still open on <sha>:` then what remains;
   - `Accepted risk on <sha>:` only when the remaining risk is listed under
     "Accepted risks" below; name the entry. Do not use it for anything
     else, and do not raise a new finding for a listed risk unless the
     change makes it worse.

   The latest such reply in a thread decides it, so a later `Still open on`
   reopens a finding. Then post the new review with its marker for the new
   head.

4. **Rounds.** The first review of a pull request, and the last one, cover
   the whole change (`scope=full`); the rounds in between cover the delta
   (`scope=delta`).
   - A **delta review** reads `git diff <last reviewed sha>..HEAD` and the
     code it touches, answers the open findings, and reports new findings
     only in that delta or regressions it causes. A defect it notices
     elsewhere that the pull request did not introduce is a P3 follow-up,
     unless it is P0. At most five new findings per review: the most
     severe.
   - Once a delta review leaves nothing blocking, the **final review**
     covers the whole change again (`scope=full`). The gate only passes on a
     full review. Its non-blocking findings (P3, and P2 outside the
     realtime path) are follow-ups: the review queue opens an issue for
     each, and the gate resolves their threads. A P2 on the realtime path
     still blocks there.
   - When a blocking review has no blocking finding left open (decisions
     settled them, or they no longer block under the current rules), the
     gate waits for a new review of the same commit; the review queue runs
     it as the final, full review, which confirms or blocks again. A
     blocking review never passes without that new review.
   - After **three blocking reviews in a row**, the review queue stops
     re-reviewing that pull request and asks the maintainer to decide:
     accept the remaining risk (rule 6), split the pull request, or waive it.
     Once the maintainer's decisions leave nothing blocking, the confirming
     review runs despite that budget.

5. If the head differs from your last reviewed commit only by merges of
   `main`, post nothing: the gate carries the review forward when the head's
   tree is exactly the conflict-free merge of the reviewed commit with that
   `main`.

6. **Maintainer decisions.** A maintainer may settle a finding by replying,
   in its thread and in column one, `Accepted risk by maintainer:` and the
   reason. It counts like `Accepted risk on`. Lasting risks belong under
   "Accepted risks" below.

7. Never resolve threads (the gate resolves its findings' threads once it
   passes), never merge, never push. Write in English.

### For pull request authors

- Answer a finding in its thread with `Fixed in <sha>: ...` (or explain why
  not). Never start a reply with `Verified fixed on`, `Still open on`,
  `Accepted risk on` or `Accepted risk by maintainer:`, or put a
  `<!-- review-gate` line in a review: those are the reviewer's or the
  maintainer's, and the gate counts them.
- Fix what a finding reports, not more: a finding that would need a new
  mechanism (a new label, record, mode or workflow) is answered with
  `Deferred: needs its own pull request` and raised with the maintainer,
  not built into the pull request under review.
- Before pushing a fix, look for the same class of bug elsewhere in the
  change, and run the gate on the pull request's real reviews
  (`PR=<n> GITHUB_REPOSITORY=mgth/Omniphony DRY_RUN=1 .github/scripts/review-gate.sh`).
- A risk is accepted only by a maintainer: for this pull request, by a
  reply in the finding's thread (rule 6), which needs no commit; for a
  lasting risk, by adding it to "Accepted risks" in a reviewed change. An
  author never does either to settle their own finding.
- A change that needs no review (CI configuration only, for instance) can
  carry the `review-waived` label, set by a maintainer. It covers the commit
  it was added on; after a push that changes the change, add it again.
  A label (`review-waived` or `review-requested`) added twice within 20
  seconds counts for neither addition; add it once more after that.
- A pull request from a fork is not reviewed automatically: the automated
  reviewer builds and runs the code it reviews. A maintainer who has read
  the change adds the `review-requested` label. The review gate workflow
  records the head the label was added on; the reviewer only builds and
  reviews that recorded head, never a later push, once per addition of the
  label. The label stays; to ask for another review (after a push, or for
  the final full review of the same head after a clean delta review, rule
  4), remove it and add it again.

### Accepted risks

Residual risks the maintainer has accepted. Each names what remains, why it
is accepted, and what would close it.

- **review-gate status publisher** (accepted 2026-12-01, mgth/Omniphony#905).
  Any workflow run with a write token, on any branch a collaborator pushes,
  can set a `review-gate` commit status: branch protection can bind a
  required context to an app, not to one workflow file. review-gate.yml
  only runs from main and never runs pull request code, but a collaborator
  with write access could still publish a status from another branch.
  Accepted because only the maintainer has write access to this
  repository. Closed by a dedicated GitHub App whose key only main's runs
  can reach (an environment limited to main), bound to the required check.
- **Shared-head window** (accepted 2026-12-01, mgth/Omniphony#905). A status
  belongs to a commit: a pull request that appears on a head already green
  for another pull request inherits that status until its own
  `pull_request_target` run re-evaluates the commit, a matter of seconds
  (auto-merge also waits for that head's CI). Every transition and a
  15-minute sweep re-evaluate shared heads. Closed by a
  pull-request-scoped check, which needs the same GitHub App.
- **Review edits between evaluations** (accepted 2026-12-01,
  mgth/Omniphony#905). A pull request can remove the review-events.yml
  relay, the only trigger that runs on review edits and dismissals. A review
  edited from clean to blocking on such a pull request then keeps its earlier
  success until the local review queue notices the divergence (each 5
  minutes while the maintainer's machine is on, at most one re-run per
  commit every 15 minutes) or the 15-minute sweep runs; removing the relay
  is also a visible change the review would report. Closed by the same
  GitHub App, receiving review events directly.
