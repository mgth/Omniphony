# Agent instructions

## Review guidelines

Every review posted on a pull request into `main` follows this contract. The
`review-gate` status (`.github/scripts/review-gate.sh`), which `main` requires,
reads it and nothing else, so the format is not optional: a review that does
not follow it does not count, and the pull request waits.

1. **One review per head commit.** The first line of the review body is
   exactly this, and nothing else (an HTML comment, invisible on GitHub):

   ```
   <!-- review-gate v1 sha=<full 40-character head SHA> verdict=<clean|blocking> -->
   ```

   `sha` is the commit you reviewed. `blocking` means at least one P0-P2
   finding is open after this review, yours or an earlier one. Then, in
   prose: what you checked, how (tests run, with counts), and the limits of
   the review (what was not run or not covered).

2. **Each new finding is one top-level inline comment** on the line it is
   about, submitted with the review. First line, in column one:
   `[P<n>] <imperative title>`.
   Then the triggering scenario (inputs and state, observed against
   expected), why it matters, and a suggested fix.
   - **P0**: crash, data loss, security, corrupted audio output.
   - **P1**: wrong behaviour on a reachable path; a realtime-path regression
     (allocation, lock or unbounded work per sample or per frame).
   - **P2**: an edge-case bug, or changed behaviour without a test.
   - **P3**: style, documentation, naming. Never blocking.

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

4. If the head differs from your last reviewed commit only by merges of
   `main`, post nothing: the gate carries the review forward when the head's
   tree is exactly the conflict-free merge of the reviewed commit with that
   `main`.

5. Never resolve threads (the gate resolves its findings' threads once it
   passes), never merge, never push. Write in English.

### For pull request authors

- Answer a finding in its thread with `Fixed in <sha>: ...` (or explain why
  not). Never start a reply with `Verified fixed on`, `Still open on` or
  `Accepted risk on`, or put a `<!-- review-gate` line in a review: those
  are the reviewer's, and the gate counts them.
- A risk is accepted only by a maintainer, by adding it to "Accepted risks"
  in a reviewed change; an author never adds one to settle their own finding.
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
  label. The label stays; to ask for another review (after a push), add it
  again.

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
- **Studio command in flight across a profile or session change** (accepted
  2026-12-04, mgth/Omniphony#916). The Studio validates an edit against
  the renderer session and profile it was made for when it queues the
  command. A command already queued, sent, or waiting in the renderer's
  input when the renderer changes profile, restarts, or is replaced by
  another instance is still applied by whichever renderer and profile
  receives it; this includes the second command of a switch-and-delete or
  create-and-switch pair, and an edit addressed by a speaker's index when
  the layout is replaced meanwhile. It was already so before #916, which
  narrows the window and cannot close it: only the receiver knows what is
  current when the command is applied. Accepted because it needs a profile
  or session change within the delivery of one command, usually made by a
  second client. Closed by a check in the engine: a profile generation
  published with the profiles' state, and a guard opening a bundle that
  makes the engine refuse the bundle's commands when the epoch or the
  generation they were validated for is no longer current.
- **Studio edit over renderer state not yet confirmed** (accepted
  2026-12-04, mgth/Omniphony#916). The Studio lets an edit through on the
  state it holds, which can be behind the renderer's: the values of a
  profile just announced and not yet received, a snapshot older than one
  already applied, a save flag or speaker permissions not yet published
  for the new profile, a registration that ended without the Studio having
  re-registered, a profile operation asked and not yet answered. #916
  binds drafts and choices to the session and profile shown and does not
  wait for the renderer's state. Accepted because the windows are those of
  a profile change in progress and the edit is visible and undoable from
  the Studio, save for a switch that discards unsaved edits it did not
  know of. Closed by mgth/Omniphony#922 (state synchronisation in the
  Studio: waits settled by confirmed state, older snapshots rejected, a
  three-state save flag) and by the engine check above, which makes an
  edit validated for another generation harmless.
- **Tracker helper: Windows non-byte stdio pipes** (accepted 2026-12-04,
  mgth/Omniphony#915). If a supervisor gives `omniphony-tracker` a stdin or
  stdout that is a `PIPE_NOWAIT` or message-mode named pipe, the helper can
  misjudge it: an empty nonblocking stdin can look like EOF or be spun on,
  and message-mode framing is not honoured on stdout. Accepted because the
  contract (omniphony-tracker README, "stdio protocol") is the anonymous
  byte-mode pipes a supervisor creates for its child, which is what the
  engine's supervisor does; Microsoft keeps `PIPE_NOWAIT` for LAN Manager
  compatibility only. Closed by detecting the pipe mode with
  `GetNamedPipeHandleState` at start and either switching it to wait/byte
  mode or refusing it with a clear error.
- **Tracker helper: half-closed socket stdout** (accepted 2026-12-04,
  mgth/Omniphony#915). When stdout is a TCP socket whose peer only
  half-closes it, an idle helper does not notice until its next write
  fails, and keeps its device or port meanwhile. Accepted because a socket
  stdout is outside the supervisor contract and stdin EOF is the lifetime
  signal the helper guarantees (README, "Lifetime"); a half-close is not an
  end for every peer. Closed by treating a socket stdout's readable EOF as
  the end, behind an explicit option.
- **Tracker helper: stale boundary judged at read time** (accepted
  2026-12-04, mgth/Omniphony#915). A helper that was not scheduled for a
  while can read a backlog from both sides of a silence as one stream: no
  `stale` in between, no recenter boundary. Accepted because it needs the
  process to be suspended past the stale timeout while datagrams queue, and
  the next real silence recovers it; documented in the README. Closed by
  mgth/Omniphony#924 (arrival timestamps).
- **Tracker diagnostics: link loss seen through the adapter's events**
  (accepted 2026-12-04, mgth/Omniphony#921). The diagnostic commands follow
  the link through the adapter's whole event stream. If that stream is
  delayed (by another device's signal-strength updates, for example), a
  tracker that drops and reconnects between two checks can go unseen, and
  one measurement is printed across the gap. Accepted because this is
  diagnostic tooling run by hand, never called by the engine or the Studio;
  sustained losses are still caught and the measurement can be rerun.
  Closed by a link watch per device.
- **Tracker diagnostics: `probe --stop` verdict** (accepted 2026-12-04,
  mgth/Omniphony#921). A stop obeyed more than `--secs` + 0.5 s after its
  acknowledgement is reported as not honoured, and a tracker that ignores
  the stop but sends less than one frame every 0.5 s is reported as
  stopped. Accepted because it is hand-run tooling used to work out a
  device's command format, and a longer `--secs` settles the doubt. Closed
  by a verdict based on the measured cadence, saying "inconclusive" when
  the observation is too short.
- **Embedded host: decoder-less fallback after a yield** (accepted
  2026-12-07, mgth/Omniphony#914). When an embedded host makes a standalone
  engine yield from profile A and its decoder or bridge then fails to load,
  the decoder-less fallback advertises A but runs the settings it read
  before the yield (those of the file's active profile), and a Save then
  writes them into A. Accepted because it needs a handoff with unsaved
  state, a file whose active profile differs, and a decoder that fails to
  load in the same start; the fallback takes its inputs outside what #914
  changes, and the mix-up is visible in the Studio before a Save. Closed by
  mgth/Omniphony#945 (the fallback takes the profile name, the settings and
  the unsaved mark from one configuration), stacked on #914.
- **Decoder-less runtime: the diagnostic layout can be saved** (accepted
  2026-12-07, mgth/Omniphony#914). When the configured speaker-layout file
  cannot be loaded at an embedded start, the decoder-less runtime shows a
  7.1.4 layout to report the error; a Save, a save-and-switch, a profile
  creation or a handoff from that runtime then stores those twelve speakers
  in place of the configured link. Accepted because it predates #914 (on
  main the decoder-less runtime already played 7.1.4 and Save embedded it),
  needs a layout file missing at start and a save before the next restart,
  and is repaired by restoring the link. Closed by mgth/Omniphony#949,
  stacked on #914: a substituted layout is marked as such and is kept out
  of saves, profile copies and handoffs until the configured layout loads
  or one is chosen explicitly.
- **Embedded host: room scale lost with a non-unit width ratio** (accepted
  2026-12-07, mgth/Omniphony#914). A configuration saved from the command
  line with a non-unit room ratio (`--room-ratio 2,3,1` for an 8 m room)
  does not carry the physical scale: an embedded host that restarts from it
  with an implicit layout, a restored layout link or an explicit host
  layout comes back at a 1 m radius, and the next live Save writes the
  shrunken dimensions (a 4 m width and a 3 m front distance where 16 m and
  12 m were expected). An embedded layout or a working link keeps the
  scale. Accepted because it needs a non-unit width ratio, a command-line
  save and an embedded restart before the next live Save, a unit ratio
  loses nothing, it predates #914 (on main every command-line save drops
  the metres, whatever the ratio), and keeping the scale takes a stored
  value of its own for every layout source, which is a new mechanism
  rather than a fix to what #914 changes. Closed by mgth/Omniphony#955
  (the scale is stored next to a room kept in ratios and read by every
  layout source), stacked on #914.
