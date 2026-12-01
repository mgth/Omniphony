# Agent instructions

## Review guidelines

Every review posted on a pull request into `main` follows this contract. The
`review-gate` status (`.github/scripts/review-gate.sh`), which `main` requires,
reads it and nothing else, so the format is not optional: a review that does
not follow it does not count, and the pull request waits.

1. **One review per head commit.** The review body starts with this line,
   exactly (an HTML comment, invisible on GitHub):

   ```
   <!-- review-gate v1 sha=<full 40-character head SHA> verdict=<clean|blocking> -->
   ```

   `sha` is the commit you reviewed. `blocking` means at least one P0-P2
   finding is open after this review, yours or an earlier one. Then, in
   prose: what you checked, how (tests run, with counts), and the limits of
   the review (what was not run or not covered).

2. **Each new finding is one top-level inline comment** on the line it is
   about, submitted with the review. First line: `[P<n>] <imperative title>`.
   Then the triggering scenario (inputs and state, observed against
   expected), why it matters, and a suggested fix.
   - **P0**: crash, data loss, security, corrupted audio output.
   - **P1**: wrong behaviour on a reachable path; a realtime-path regression
     (allocation, lock or unbounded work per sample or per frame).
   - **P2**: an edge-case bug, or changed behaviour without a test.
   - **P3**: style, documentation, naming. Never blocking.

3. **On a re-review** (the head moved), answer every finding still open, in
   its own thread, starting with exactly one of (`<sha>` is the full
   40-character head SHA, followed by a colon):
   - `Verified fixed on <sha>:` then how you verified it;
   - `Still open on <sha>:` then what remains.

   The latest such reply in a thread decides it, so a later `Still open on`
   reopens a finding. Then post the new review with its marker for the new
   head.

4. If the head differs from your last reviewed commit only by merges of
   `main`, post nothing: the gate carries the review forward when the head's
   tree is exactly the conflict-free merge of the reviewed commit with that
   `main`.

5. Never resolve threads (the gate resolves its findings' threads once it
   passes), never merge, never push. Write in English.

### For pull request authors

- Answer a finding in its thread with `Fixed in <sha>: ...` (or explain why
  not). Never start a reply with `Verified fixed on` or `Still open on`, or
  put a `<!-- review-gate` line in a review: those are the reviewer's, and
  the gate counts them.
- A change that needs no review (CI configuration only, for instance) can
  carry the `review-waived` label, set by a maintainer.
