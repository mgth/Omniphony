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
- **Command-line head-tracking source is not unsaved state** (accepted
  2026-12-04, mgth/Omniphony#914, thread 4799929073). A source given with
  `--head-tracking-source` drives the run but does not mark the config
  unsaved at startup: the Studio shows "saved" while the engine uses
  another source than `config.yaml`, and the next host starts from the
  file. Accepted because every registry flag (`--head-tracking-sony-port`,
  `--head-tracking-osc-address`, ...) behaves this way: a command-line
  override is for that run, and a rule for the source alone would be the
  one flag persisted differently. Closed by a change of
  `docs/persistence-policy.md` making command-line overrides unsaved state,
  for every flag, in its own pull request.
- **One head-tracking sensor per source in the config** (accepted
  2026-12-04, mgth/Omniphony#914, thread 4796822302). Live, recenter and
  calibration frames are kept per sensor (source plus OSC address or Sony
  port), but `config.yaml` stores one sensor per source: a frame learnt in
  the session for another OSC address than the saved one is lost at the
  next start, and that sensor starts from a neutral frame. Accepted because
  a source uses one sensor at a time, the saved sensor's frame is kept, and
  an unknown sensor never inherits a wrong frame. Closed by storing a table
  of frames per sensor in `config.yaml`.
- **Unknown YAML keys: integers beyond 64 bits, and tagged or mapping keys
  of single-entry mappings** (accepted 2026-12-05, mgth/Omniphony#914,
  thread 4798376930). Covers exactly two shapes, under any key of
  `config.yaml` this build does not model (`sensors` entries included): an
  integer that does not fit in 64 bits fails the load of the whole file;
  and a mapping with a single entry, nested in a value (in a sequence
  too), whose key is tagged (`{!tag key: ...}`, `{? !tag [1] : x}`) or is
  itself a single-entry mapping, tagged or not (`{? {a: 1} : x}`), fails
  every save. Both fail loudly: the load falls back with
  `config_status = parse_error` and refuses a Save, a save reports its
  error; neither loses data silently. Not covered: any shape that loads or
  saves wrongly without an error, any other YAML shape (the same keys in a
  mapping with more entries, an untagged sequence or an untagged
  multi-entry mapping used as a key all save), or a modelled key. Accepted
  because both come from the serde `flatten` mechanism and the YAML
  emitter, on `main` for the whole config, not from head tracking, and no
  file Omniphony writes contains them. Closed by mgth/Omniphony#932,
  replacing that mechanism.
- **Live writes target the profile active on disk, not the running one**
  (accepted 2026-12-05, mgth/Omniphony#914, thread 4796822313). When an
  instance runs profile A while `config.yaml` names another profile B as
  active (the file switched under it, or a handoff for A restored over a
  file now on B), its live writes go to B: Save (`/control/save_config`,
  Studio's Save) writes the running state into B's `render`, overwriting
  B's values, leaves A's entry as it was, and marks the state saved; the
  handoff (at quit or on yielding to another instance) labels A's unsaved
  state as B; and a recenter or calibration step, written at once, writes
  A's frame into B's slot for that source. Covers only that mismatch
  between the running profile and the file's active one. Not covered: any
  write while the two match, a profile switch or profile operation, or
  `--save-config` with no handoff pending (it writes the profile its loaded
  config names active). Accepted because Save and the handoff behave so on
  `main`, the mismatch needs the file's active profile to change under a
  running instance, and binding live writes to the running profile is a
  persistence-policy change of its own. Closed by the pull request fixing
  mgth/Omniphony#935, stacked on mgth/Omniphony#914.
- **A handoff's copy of unmodelled entries wins over later file edits**
  (accepted 2026-12-05, mgth/Omniphony#914, thread 4798376930). A
  `--save-config` that consumes a pending live-handoff sidecar writes the
  sidecar's copy of the entries this build does not model (seen with opaque
  `head_tracking.sensors` entries and a port-only save): an entry added to
  `config.yaml` between the handoff and that save is deleted, one removed
  is restored, and one edited is reverted, without an error. Covers only
  entries this build does not model, edited in the file between a handoff
  and the `--save-config` that consumes its sidecar (at most the sidecar's
  10-minute lifetime). Not covered: a modelled key, a save with no handoff
  in between, or a save that starts from the current file (Studio's Save,
  a profile operation, a capture write). Accepted because the sidecar is a
  whole snapshot of the state that ran on `main`, and the window is short.
  Closed by mgth/Omniphony#936, merging unmodelled entries from the current
  file.
- **Head-tracking OSC address changes the resident BRIR set unadvertised**
  (accepted 2026-12-05, mgth/Omniphony#914, thread 4806991950). With
  `brir_head_tracking` on `auto`, setting or clearing
  `/control/head/tracking/address` loads or drops every measured
  orientation but the front one (1 ↔ all, hundreds of MB for a large set)
  under any source, a helper source whose helper has sent no pose
  included, while the registry declares the `head_tracking` group's effect,
  `none`. Covers only that option and that residency change, as documented
  in `docs/osc-control-contract.md` and `BINAURAL.md`. Not covered: a
  change of source reloading the set (it must not), or any other option
  advertising less than it does. Accepted because the behaviour is
  documented and keeps a source switch free of reloads; the registry
  effect stays `none` until the follow-up. Closed by mgth/Omniphony#933,
  a per-option conditional effect, to land before the embedded target.
