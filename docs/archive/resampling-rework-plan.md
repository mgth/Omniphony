# Adaptive resampling — rework plan

Companion to [resampling-audit-2026-10.md](resampling-audit-2026-10.md). This is
a clean-slate redesign: the current regulation (PI + far mode + low/high
recover + IIR + pacer + pre-bridge clock + trigger feedback) is **replaced, not
refactored**. No compatibility with its tunables is kept beyond reading old
config keys without failing.

## 1. Requirements

1. **Fixed, exact end-to-end latency `L`.** The time from a source sample
   reaching `orender` to the same sample leaving the DAC is held at `L`. `L` is
   set by the user, and `orender` reports it as a constant.
2. **The source runs on its own clock.** `orender` never re-times the source
   to the DAC. mpv must be free to sync on video/display.
3. **Drift is compensated by resampling.** Correction stays within a few
   hundred ppm in steady state, never percent, with no audible frequency
   modulation.
4. **One code path for every backend** (PipeWire, ASIO, CoreAudio). Backends
   only translate device APIs.
5. **Realtime discipline.** No allocation, lock or blocking call in the
   output callback, and no per-sample atomics. CPU must scale to 24 channels on
   modest hardware.
6. **Few, physical parameters**: latency (ms), loop bandwidth (Hz) and the
   realign threshold (ms). Everything else is derived.
7. **A closed-loop simulator in the test suite** gates every change.

## 2. Clock model

Three clocks exist:

- **S** — the source.
- **D** — the DAC.
- **M** — `CLOCK_MONOTONIC`, the common reference against which everything
  is timestamped.

### 2.1 Source clock modes (replace `dac` / `pipewire` / `upstream`)

| Mode | Used for | What S is | How `orender` learns S |
|---|---|---|---|
| `own` | live input through the `omniphony` PipeWire sink | `orender` is the sink's **driver**, clocked on M with **absolute deadlines**. S ≡ M by construction | Known exactly: no estimation |
| `follow` | pipe from mpv (`--ao=pcm`, untimed → mpv paces audio on its video/system clock), network, any self-paced writer | Whatever the writer uses | 2nd-order DLL on arrival timestamps `(t_M, frames_received)` |
| `none` | files, `cat`, anything faster than real time | Does not exist | Not needed: D is master and back-pressure paces the producer at `L`. The ratio stays nominal |

`own` gives mpv a stable clock that is not the DAC. With `--ao=pipewire` into
the sink and `--video-sync=display-resample`, mpv adapts audio to the display
against M, which is the same time base its vsync timestamps use, and sees a
constant latency `L`. This is the recommended configuration for video
playback.

`follow` exists because the pipe is used in practice. With mpv `--ao=pcm`,
mpv does not adapt to anything downstream: `ao_pcm` is untimed, so mpv times
video on the system/display clock and throttles audio to follow it
(`player/audio.c` `update_throttle`). The pipe is a clocked source delivered in
bursts of about one video frame.

**Back-pressure is never engaged in `own` or `follow`.** Blocking the writer
there would substitute D for S. mpv does not drop or duplicate audio when
blocked, but its audio would fall progressively behind its video by the S/D
drift (e.g. 50 ppm ≈ 180 ms per hour), uncorrected. The ring is sized so that a
full ring is a fault (→ realign), not a pacing mechanism.

### 2.2 Measurements (all timestamped in M)

- **Input counter** `N_in(t)`: source frames received, in source nominal
  frames, counted before decoding. Stamped at the capture callback (`own`) or
  at the pipe read (`follow`). The reader must never block in steady state, so
  arrival time is the writer's time.
- **Played counter** `N_play(t)`: source frames that have left the resampler
  toward the device. It is the resampler's exact fractional input position
  minus its group delay, minus nothing else.
- **Device delay** `D_dev(t)`: from the backend (`pw_time.delay` +
  `buffered`; ASIO/CoreAudio output timestamps).
- **End-to-end latency** at output callback time `t_c`:

  ```
  L_e2e = (N_in(t_c) − N_play(t_c)) / f_s + D_dev(t_c)
  ```

  This includes the decoder's look-ahead and its bursts. It is constant while
  the decoder batches, because samples only move between stages. **No
  low-pass, pacer or calibration is needed.** In `follow` mode, `N_in(t_c)` is
  read from the DLL (interpolated), not the last burst.

**Accounting invariant:** every frame dropped or inserted anywhere between
capture and DAC is reported as a discontinuity event `(position, ±frames)`.
Today's silent `try_send` drops on the live path must become counted events,
or disappear.

### 2.3 Control law

```
ratio_total = r_ff · (1 + u)
r_ff        = rate(S) / rate(D)          feed-forward
u           = Kp·e + Ki·∫e dt            e = L_e2e − L, in seconds
```

- **Feed-forward `r_ff`.**
  - Rate of D against M: our own 2nd-order DLL on the device position
    against M. On PipeWire that is `(pw_time.now, pw_time.ticks)`, never raw
    `rate_diff` (S2). On ASIO and CoreAudio it is the sample position against
    host time.
  - Rate of S against M: 1 in `own`, the arrival DLL in `follow`.
  - This carries the actual drift (tens of ppm) with almost no noise.
- **PI on phase.** The plant is `de/dt = −u + (residual rate error)`. The
  closed loop is `s² + Kp·s + Ki`, so:

  ```
  ω  = 2π·B          (B = loop bandwidth, default 0.02 Hz)
  Kp = 2ζω           (ζ = 1)
  Ki = ω²
  ```

  - Per **second**, integrated with the measured `dt`, so it does not depend
    on the quantum or the backend.
  - Anti-windup by clamping `u` to ±500 ppm.
  - No deadband, no discharge, no smoothing filter.
- **Sanity bounds.** If `|r_ff − 1| > 1000 ppm`, it is a configuration error
  (wrong nominal rate, broken clock) and is surfaced as such. It is never
  silently resampled.

### 2.4 Startup and realign — one rule

- **Start.** Output silence until `L_e2e` would equal `L`, then start on the
  exact frame: drop or insert silence to the frame. The first audible sample
  lands at `L`.
- **Realign** when `|e| > E_max` (default 20 ms), on an underrun, or on a ring
  overflow:
  1. fade out over 5 ms;
  2. drop or insert to put `e` back at 0, exactly;
  3. fade in over 5 ms;
  4. keep `r_ff` and the integrator (they encode drift, not phase);
  5. count the event.
- **Source pause / discontinuity.** Same path. A source silence longer than
  the ring is an underrun.

Nothing else is kept: no near/far bands, low/high recover, settling dwell,
predictive refill, trim plans or mute-on-far.

## 3. Components

| Component | Content | Notes |
|---|---|---|
| `sync` core (pure, no I/O) | DLL, `LatencyServo` (feed-forward + PI), `Realigner`, discontinuity accounting | Deterministic, unit- and simulation-tested |
| Plant simulator (tests) | Configurable S/D ppm, D quantum and jitter, decoder bursts (TrueHD 20 ms MAT batches ±1 AU, E-AC-3/AC-3 32 ms AUs, DTS-HD MA start-up backlog), PipeWire graph-clock excursions (−66 ppm for ~100 s, S2), mpv video-frame throttle, pipe buffering, drops, pauses | Gates every PR |
| Frame ring | SPSC, interleaved `f32`, bulk `memcpy`, fixed capacity from max `L` | Replaces per-sample `ArrayQueue` |
| Resampler | Variable ratio, produces exactly N output frames per callback, exposes its fractional input position | Choice made in spike S3 |
| Output core | One callback body for every backend: pull N frames, feed the servo `(t_M, device position, D_dev)`, apply fades | `pipewire.rs` / `cpal_output.rs` become thin adapters |
| Source adapters | `own` driver sink, `follow` reader + arrival DLL, `none` back-pressure at `L` (condvar wake, not 10 ms sleeps) | |

## 4. Phases

Work happens in workflow `resampling-rework` on `feat/resampling-rework`. The
new engine is built alongside the old one and switched over in one cutover PR
that deletes the old code. `main` stays buildable throughout.

### Phase 0 — Spikes (decisions before code) — DONE 2026-10-01, see §6

- **S1 — `own` mode mechanics.** Can a PipeWire DRIVER stream triggered from
  a `timerfd` (`CLOCK_MONOTONIC`, `TFD_TIMER_ABSTIME`) present mpv with a clean
  clock and a correct delay? Alternative: let PipeWire's own timer driver
  (`support.null-audio-sink`, `node.driver=true`) clock the sink and capture
  its monitor. Check IEC958 passthrough negotiation in both. Measure the clock
  (`nsec`, `rate_diff`) and the latency as mpv sees them.
- **S2 — Output timestamps per backend.** `pw_stream_get_time_n` (`now`,
  `ticks`, `rate_diff`, `delay`, `buffered`), cpal ASIO and CoreAudio
  `OutputCallbackInfo` timestamps. Measure the jitter of the derived D rate on
  real hardware.
- **S3 — Resampler.**
  - Candidates: rubato `SincFixedOut`; an in-house polyphase/Farrow
    fractional-delay FIR (32–64 taps, SIMD-friendly).
  - Criteria: THD+N and passband at ratio 1 ± 500 ppm, CPU at 16/24 ch,
    exact position reporting, no allocation.
  - Real SRC (44.1 → 48 kHz) may stay a separate fixed stage.
- **S4 — Sample accounting through the decoder bridge.** Confirm each
  codec's constant decode delay. List every drop/insert point on the live and
  pipe paths.

### Phase 1 — `sync` core + simulator

- DLL, servo, realigner and accounting, as pure code.
- The simulator, with these acceptance thresholds:
  - steady state `|e|` p99 < 0.5 ms;
  - ratio modulation < 5 ppm p-p once locked;
  - lock within 30 s of start;
  - no realign over 10 simulated hours with ±100 ppm drift, TrueHD bursts and
    mpv-like 41.7 ms throttling;
  - correct recovery from a 2 s source pause and from a 1-frame drop.

### Phase 2 — Ring + resampler

- SPSC frame ring and the chosen resampler (S3), with benches and quality tests.

### Phase 3 — Output core + backends

- The shared callback body. PipeWire adapter, then cpal (ASIO / CoreAudio).
- `D_dev` and timestamps per S2.

### Phase 4 — Source modes

- `own` (per S1), `follow`, `none`.
- Ring-full and underrun → realign.
- Explicit config; a warning when a `follow` source behaves clockless
  (sustained faster than real time).

### Phase 5 — Latency contract — DONE 2026-10-11, see §16

- The sink advertises the constant `L` (plus the device delay as reported),
  never the instantaneous value.
- Pipe: publish `L` over OSC and document the matching mpv `--audio-delay`.
- Drop `$TMPDIR/omniphony_delay`.

### Phase 6 — Surface and cutover — sliced in §17

- **Options.** Keep `latency_target_ms`, `source_clock` (`own` / `follow` /
  `none`), and advanced `loop_bandwidth_hz` and `realign_threshold_ms`.
  - All of them change the render, so per `docs/persistence-policy.md` they
    persist through Save only.
  - Old `adaptive_resampling_*`, `clock_mode`, `use_output_pacing` etc. are
    read, ignored with a one-line warning, and preserved on write (unknown-key
    passthrough).
- **Studio** (both front ends). Remove the auto-tune wizard and the PI/margin
  controls. The plot shows `e`, `r_ff`, `u` (ppm), the realign count and
  underruns. Respect the `omniphony-studio-egui` architecture ratchet.
- **Delete:**
  - `adaptive_runtime.rs`, `iir.rs`, `pacer.rs`, `callback_state.rs` and the
    far-mode logic;
  - the Bresenham trigger path, `PwClientNode`, `PI_TUNING_PROCEDURE.md`;
  - the old `latency-regulation*.md` (rewritten for the new design).
- One cutover PR into `main`.

### Phase 7 — Hardware validation — in progress, see §29

- TrueHD, E-AC-3 and PCM through the sink (`own`) and the pipe (`follow`).
- Two hours of mpv with video: measure A/V offset drift (start vs end), the
  realign count, and the ratio trace.
- ASIO and CoreAudio smoke tests.
- CPU at 24 ch on the target box.
- Listening by the user before cutover.

## 5. Open questions

- **A DAC-locked mode for bit-transparent playback?** In this mode the
  source follows D and there is no resampling. It is the only mode with zero
  resampling, but it is not the goal here. It would sit behind `none`-like
  pacing of a clocked source and needs PipeWire driver-group membership (the
  `node.group` attempt ran at 25 % speed). Deferred.
- **Default `L` per codec.** It must exceed the decoder's maximum burst plus a
  quantum plus margin. The worst steady-state hold is E-AC-3/AC-3 (one 32 ms
  AU plus one transport burst); TrueHD batches 20 ms (S4). Validate at configuration time
  and surface the minimum.
- **`follow` jitter.** mpv's throttle plus the pipe buffer may give tens of ms
  of arrival jitter. The DLL bandwidth (≈0.01 Hz) must keep the phase error
  well under 1 ms; the simulator decides.

## 6. Phase 0 outcome (2026-10-01)

Reports are in [`docs/resampling-rework/`](../resampling-rework/). Throwaway code
is in `spikes/`, standalone and outside the cargo workspace.

### 6.1 S1 — `own` clock: PipeWire timer driver + follower sink ([report](../resampling-rework/spike-s1-own-clock.md))

**Decision.** orender creates its own timer driver: `spa-node-factory` →
`support.node.driver`, `clock.id = monotonic`, `priority.driver = 0`, and a
unique `node.group`. The IEC958 `pw_stream` sink joins that group as a plain
follower: `RT_PROCESS`, `node.always-process = true`, no `DRIVER` flag.

- **Latency:** advertised once as `SPA_PARAM_Latency` (INPUT, `min = max = L`).
  `ProcessLatency` on a `pw_stream` is never propagated.
- **Clock the player sees:** exact, `nsec = position·10⁹/rate` with residual
  ≤ 1 ns and `rate_diff = 1`. mpv's `audio-pts` drift was −0.008 ppm.
- **Jitter:** driver p99 17 µs; when orender stalls, the player is still woken
  on time.
- **IEC958:** passthrough works. It needs `node.force-rate` set to the
  negotiated carrier rate in `param_changed` (otherwise 192 kHz runs at ¼
  speed), and Buffers sized for a full quantum.
- **Source time** of a frame `p` is `clock.nsec + (p − clock.position)/rate`,
  not orender's wall time. A Format change, `DISCONT` or `XRUN_RECOVER` is a
  realign event.
- **Driver merge:** detect it every cycle (`clock.id`, `clock.name`,
  `rate_diff`). If the group gets merged onto a hardware driver, fall back to
  `follow`-style estimation and surface a warning.
- **Rejected options:** null-audio-sink (cannot carry IEC958). The app-filled
  driver (option a) works but is fragile; it is kept as a fallback.

### 6.2 S2 — output timestamps and D-rate estimation ([report](../resampling-rework/spike-s2-output-timestamps.md))

**PipeWire.**
- `pw_stream_get_time_n` per callback gives `now`, `ticks`, `delay`,
  `queued` and `buffered`.
- The frame queued now is heard at `now + (buffered + N + delay)/fs`. The
  USB/DAC-internal 1–3 ms is not reported anywhere.

**Estimator: our own 2nd-order DLL.**
- Fast start from 1 Hz, narrowing to **B = 0.01 Hz**. It locks within 2 ppm
  in 12–16 s, with 0.2–0.8 ppm rms steady noise.
- Reset on a clock-id change or a discontinuity.
- Raw `rate_diff` is far too noisy to use (7–39 ppm rms per cycle, thousands
  of ppm at start).

**Measured on this machine.**
- DAC −17 ppm vs `CLOCK_MONOTONIC` (−6 ppm vs RAW; NTP slews MONOTONIC by
  ~+11 ppm). Using MONOTONIC on both sides cancels the slew.
- The graph clock made a −66 ppm excursion for ~100 s (PipeWire's ALSA DLL
  re-centring). The simulator must include it.

**cpal (ASIO / CoreAudio).** cpal discards the sample position and the
latencies, and ASIO timestamps are 1 ms coarse. Phase 3 needs a small
cpal/asio-sys patch or thin native adapters. Hardware verification on
Windows and macOS is still to do.

### 6.3 S3 — in-house polyphase resampler ([report](../resampling-rework/spike-s3-resampler.md))

**Decision.** Replace rubato.

**Design (drift-only, ≤ 48 kHz).**
- 64-tap windowed sinc, Kaiser β 14, cutoff at the input Nyquist.
- 32-segment Hermite-interpolated phase table (32 KiB, built once).
- Q32.32 position. `position()` is `N_play` directly; the look-ahead into the
  ring is 32 frames.
- 44.1 ↔ 48 kHz folds into the same engine with 96 taps.

**Measured, and re-run during this review.**

| | Polyphase (64 taps) | rubato 5 `Async` | rubato 0.14 (today) |
|---|---|---|---|
| THD+N at 1 kHz | −139 dB | — | — |
| THD+N at 20 kHz | −134.7 dB | −108 dB | — |
| Passband to 20 kHz | ±0.00001 dB | — | — |
| CPU at 24 ch / 48 kHz | 0.29 % of a core | 1.25 % | 2.61 % |
| Fractional position | exact (2.6·10⁻⁵ frame) | not exposed | not exposed |
| Steady-state allocations | none | — | — |

- Results do not change at ±2000 ppm.
- In the 20–24 kHz transition band a 22 kHz tone loses 0.085 dB and shows
  −40 dB THD+N. This is inaudible, and the alias lands within a few Hz of the
  tone.
- The aarch64 build was checked in the asm but never run.

### 6.4 S4 — sample accounting ([report](../resampling-rework/spike-s4-sample-accounting.md))

**No path conserves the frame count today**: silent `try_send` drops, the
bootstrap gate, stream-not-ready, partial-frame pushes that rotate the
channels, pacer zero-fills.

**Decision.**
- Count `N_in` in transport time at the capture point.
- Make ingest time-conserving: pause bursts, stuffing and sync loss become
  silence of the same duration.
- Audit decoder output per burst against its nominal length; this catches
  silent bridge drops (TrueHD resync up to ~107 ms, DTS error frames).
- Per-epoch `inserted`/`dropped` counters per stage, so
  `N_in_eff = N_in + Σinserted − Σdropped`, plus a non-RT
  `DiscontinuityEvent` queue.
- Format, rate, source or writer changes start a new epoch.
- Replace the drop points with SPSC rings sized from `L_max`, and push only
  whole frames.

**Codec constants.**
- Transport↔PCM ratio is fixed for every codec.
- Constant hold: AC-3 and plain E-AC-3 1536 samples, DTS core 512, Auro 1000.
  TrueHD, JOC and HRA/DTS:X hold 0.
- DTS-HD MA holds up to 16384 samples at start.

**Prerequisites found.**
- Per-source pipelines: live and pipe frames share a tag today.
- Expose the generators' 1024-sample latency (phantom extraction, DirAC).
- The pipe carrier's bytes-per-frame must be learned from burst spacing.
- mpv `--ao-pcm-waveheader` must be skipped at epoch start.

### 6.5 Defects in today's code found by the spikes

- **S1:** today's DRIVER sink never fills `spa_io_position.clock`. Players
  see a frozen clock, mpv treats the sink's delay as zero, and mpv's
  `audio-pts` shows a 21 ms sawtooth. This is independent of the rewrite and
  is a quick-fix candidate for `main`.
- **S4:** partial-frame back-pressure pushes can rotate the channel order for
  the rest of a stream (`ring_buffer_io.rs`). The decoder tail is lost at EOF
  (no bridge flush).

### 6.6 Plan adjustments

- **Phase 1 simulator:** model 20 ms TrueHD batches, 32 ms E-AC-3 AUs, the
  DTS-HD MA start backlog, graph-clock excursions, mpv untimed throttling plus
  pipe buffering, and pause semantics (silence vs no data).
- **Phase 2:** adopt the S3 design and API sketch.
- **Phase 3:** add the cpal timestamp/position/latency patch as a sub-task,
  with Windows/macOS hardware verification.
- **Phase 4:** implement S1 option (c) for `own`. Add an ingest deframer that
  turns every IEC 61937 span into exact duration. Introduce per-source
  pipelines first.


## 7. Phase 1 outcome (2026-10-01)

The crate `omniphony-renderer/audio_sync` is pure, with no I/O and no
dependencies:

- `dll`: 2nd-order DLL with a narrowing bandwidth;
- `servo`: feed-forward + phase PI + the single start/realign rule;
- `accounting`: per-epoch counters and discontinuity events;
- `sim`: the closed-loop plant. It runs under `cfg(test)` or the `sim`
  feature. It records the **true** source-to-ear latency, which the servo
  never sees.

A trace tool:
`cargo run -p audio_sync --release --features sim --example sim -- <scenario> <seconds> <every> [target_ms] [bandwidth_hz]`.

Acceptance runs (all in `cargo test -p audio_sync`; 0.15 s in release, 1.4 s
in debug):

| Scenario | Median true latency | \|dev\| p99 / max | Ratio p-p (10 s) | Realigns | Floor |
|---|---|---|---|---|---|
| `own`, TrueHD, +100 ppm, **10 h** | 102.000 ms (target + 2 ms unreported device delay) | 0.1 / 1.7 µs | 0.54 ppm | 0 | 94.0 ms |
| `own`, TrueHD, −100 ppm, 1 h | 102.000 ms | 0.1 / 1.6 µs | 0.54 ppm | 0 | 94.0 ms |
| `own`, E-AC-3, target 150 ms | 152.000 ms | 0.1 / 0.3 µs | 0.53 ppm | 0 | 128.7 ms |
| `own`, −66 ppm graph excursion (S2) | 102.000 ms | 117 / 127 µs | 12.5 ppm (tracking lag) | 0 | 94.0 ms |
| `own`, 2 s source pause | 102.000 ms after | 0.2 µs | 0.52 ppm | 1 | — |
| `own`, reported 1-frame loss | 102.000 ms | 0.9 µs | 0.54 ppm | 0 | — |
| `own`, reported 107 ms resync loss | 102.000 ms after | 0.1 µs | 0.53 ppm | 1 | — |
| `follow` (mpv pipe, 23.976 fps bursts, 50 ms ahead, 5 ms jitter, +80 ppm), target 150 ms | 104.55 ms vs mpv's clock (constant) | 224 / 443 µs | 26 ppm | 0 | 117.5 ms |

### What the simulation settled

- **Phase-loop bandwidth depends on the mode.**
  - `own` (exact source): 0.02 Hz.
  - `follow`: 0.005 Hz (`ServoConfig::follow()`). Bursty arrivals leave the
    source DLL with about 70 µs of phase noise; a faster loop turns that into
    ratio wander. Sweep: 0.02 Hz → 64 ppm p-p, 0.01 → 37, 0.005 → 25 (p99
    0.25 ms), 0.003 → 19 (p99 0.38 ms).
  - 25 ppm is 0.04 cent; the `follow` criterion is set at 30 ppm.
- **Ratio criterion.** The 5 ppm p-p criterion holds on steady clocks. During
  a clock *change* (the −66 ppm excursion) the ratio lags by up to ~12 ppm
  while the latency stays within 0.13 ms. That is tracking, not modulation.
- **Minimum latency.**
  - `own` TrueHD at a 1024 quantum: about 94 ms (heard delay 32 + one
    callback 21 + capture quantum 21 + 20 ms batch). **The 100 ms used here is
    tight; default to ≥ 120 ms.**
  - E-AC-3: about 129 ms.
  - `follow`: about 118 ms (one video frame of audio arrives at once).
  - The servo publishes this as `Telemetry::latency_floor_s`, so a target
    below it can be reported instead of underrunning.

### Decisions (before Phase 4) — settled 2026-10-01

Both recommendations below were accepted: (1) refuse an unreachable target at
configuration time from per-codec floors, and fall back to playing at the
measured floor (reported) at runtime; (2) make unreported losses impossible
with the S4 per-burst decoder audit, plus the runtime guard that adopts a
persistent ring deficit as an unaccounted loss and flags it.

1. **Starvation when the target is unreachable.** Today the servo keeps
   underrunning and realigning; `an_infeasible_target_shows_in_the_floor`
   documents it. Options:
   - (a) raise the effective target to the floor and report it;
   - (b) stay silent and report;
   - (c) refuse the target at configuration time from per-codec floors.

   Recommended: (c), with (a) as the runtime fallback.
2. **Unreported losses.** A loss nobody reports leaves the servo blind. At a
   300 ms target the latency is off by the loss for good
   (`an_unreported_loss_shifts_the_latency_unseen`). At 100 ms, playback
   starves, because the ring no longer holds what the servo expects. The S4
   per-burst decoder audit must make this impossible. A runtime guard is
   also possible: adopt a persistent ring deficit as an unaccounted loss
   after ~0.5 s of a flowing source, and flag it.

## 8. Phase 2 outcome (2026-10-01)

The crate `omniphony-renderer/audio_rt` holds the two realtime primitives.

### `ring`: SPSC ring of interleaved `f32` frames

- Bulk two-segment copies, whole frames only. A push that does not fit is cut
  at a frame boundary and reports what went in, so the channel interleaving
  cannot rotate.
- Absolute `written`/`read` frame counters, published Release/Acquire. The
  servo reads `written()` as `available` and the resampler's read front as
  its consumption.
- Replaces the per-sample `ArrayQueue<f32>`, which cost one atomic CAS per
  sample.

### `resampler`: `DriftResampler`

The S3 design, hardened for production:

- `Design::for_rates`: 64 taps / β 14 for drift at ≤ 48 kHz; 32 taps at
  ≥ 88.2 kHz; 96 taps for conversions.
- Exact Q32.32 position (`position()` is `N_play`); `reset(at)` at an
  absolute ring frame.
- `skip(frames)` for the servo's start/realign. Fractional skips are
  allowed, and the frames passed over go straight to `Consumer::discard`
  without entering the history.
- No panics on the realtime path: `n_out`, ratio and destination size are
  clamped, not asserted.

### Measured (tests and `examples/bench.rs`)

**THD+N.** Every output sample is compared with the sine at the exact
reported position, so this bounds the filter error and the position error
together:

| Ratio | 1 kHz | 10 kHz | 20 kHz |
|---|---|---|---|
| 1.0 | −153.8 dB | −157.2 dB | −157.9 dB |
| 1 ± 100 / 500 / 2000 ppm | −139.4 dB | −139.4 dB | −133.9 dB |

**Other results:**
- Passband 100 Hz–20 kHz: within ±0.000001 dB.
- Ratio 1 at phase 0 is bit-exact.
- The position matches the Q32.32 closed form over mixed N and ratios.
- No allocation in a 24-channel steady-state loop with pushes, mixed N,
  ratio ramps and skips (counting allocator).
- The ring is lossless and ordered under a two-thread stress with odd chunk
  sizes.

**CPU** (x86-64 baseline build, one core):

| Channels | % of a core at 48 kHz |
|---|---|
| 2 | 0.14 % |
| 8 | 0.13 % |
| 16 | 0.19 % |
| 24 | 0.28 % |

Today's rubato path costs 2.6 % at 24 channels.

**Not done here:** the aarch64 codegen check from S3 §3.3. It moves to
Phase 7 hardware validation. The quality tests take 12 s in debug builds (CI).

## 9. Phase 3 outcome (2026-10-01)

The new output stage is the module `audio_output::sync_output`. It lives
beside the legacy regulation until the cutover.

### What was built

- **`core::OutputCore`**: the callback body shared by every backend.
  - It asks the `Servo`, then executes the plan: leading silence, a skip whose
    passed-over frames are `Consumer::discard`ed, then exactly the planned
    frames through the `DriftResampler`.
  - It applies the fade-in and fade-out and maps ring channels onto device
    channels.
  - A short ring read (a producer bug) restarts the resampler at the read
    front, which the servo sees as a latency jump and realigns.
  - It neither allocates nor blocks.
- **`source_tap::SourceTap`**: the capture side's `(t, received)` as a
  seqlock with a bounded read (the reader never waits), plus the accounting
  offset.
- **`telemetry::SyncTelemetry`**: relaxed atomics carrying phase, latency,
  error, floor, source/device/feed-forward/correction ppm, realigns,
  underruns and short reads.
- **`clock::reference_now_s`**: `CLOCK_MONOTONIC` on Unix, the same axis as
  `pw_time.now`.
- **`pipewire::PipewireSyncOutput`**: a playback stream with `RT_PROCESS`.
  Timing comes from one `pw_stream_get_time_n` per cycle: `now`, `ticks`, and
  heard delay `(buffered + N)/fs + delay·rate`.
- **`cpal_adapter::CpalSyncOutput`** (ASIO/CoreAudio): the time is the
  reference clock at callback entry, the position is the frames delivered,
  and the delay is cpal's `playback − callback`. Native sample formats are
  converted from a scratch buffer sized once. It is type-checked on Linux
  through the `cpal-check` feature (ALSA host); a Windows cross-check is
  impossible here because `asio-sys` bindgen fails for `x86_64-pc-windows-gnu`.

### Verified

1. **The real core in closed loop** (`tests/sync_output_closed_loop.rs`). The
   source pushes a ramp whose value is its own frame index, so the audio the
   device plays gives the true latency through the real resampler:

   | Device | Decoder bursts | Target | Worst \|latency − target\| over 90 s | Realigns / underruns / short reads |
   |---|---|---|---|---|
   | +100 ppm | TrueHD | 120 ms | 51 µs | 0 / 0 / 0 |
   | −100 ppm | E-AC-3 | 150 ms | 40 µs | 0 / 0 / 0 |

   About 10 µs of that is the f32 ramp's resolution.

2. **Live on PipeWire** (`examples/sync_pw_live.rs`). The stream played into
   a private `support.null-audio-sink` linked to no hardware, with the
   session-default sink unchanged and no node left behind. The source was
   synthetic, +100 ppm, in 960-frame bursts; target 150 ms; 120 s:

   | Measure | Result |
   |---|---|
   | Source rate measured | +100.00 ppm |
   | Device rate measured | +0.02 ppm |
   | Latency held | 150.000 ms (worst \|error\| 0.001 ms after 40 s) |
   | Correction | settled to 0.00 ppm |
   | Realigns / underruns / short reads | 0 / 0 / 0 |

   The published latency floor is a peak-hold: it rose with the synthetic
   producer's scheduling stalls (it is not an RT thread). Received-minus-pushed
   stayed bounded below one batch.

### Still open in Phase 3

- **The cpal patch.** cpal drops ASIO's `samplePosition`/`systemTime`,
  CoreAudio's `mSampleTime`/`mHostTime`/`mRateScalar`, and both hosts'
  latencies. With the patch, the adapter can use device positions instead of
  callback-entry time.
- **Hardware runs.** None of the following has run yet: ASIO, CoreAudio,
  PipeWire on a real DAC with real input. Real DAC and real input belong to
  Phase 4, with the source modes.

## 10. Phase 4 — host decision and slices (2026-10-01)

**Decision: the new sync host is built on `orender_engine::Engine`**, the
decode-and-render pipeline that liborender/mpv already use. It will replace
`src/cli/decode/*` at the cutover, so mpv and the CLI end up with **one**
render host. The two-host divergence (e.g. #250) disappears with it, and the
legacy handler's drop points E1–E9 (S4) are not ported at all.

What the Engine gives:
- bytes in;
- rendered blocks out, carrying their absolute `sample_pos`;
- OSC/Studio already wired.

What the host adds:
- the capture side (reader, deframer, clock tap);
- the ring and the sync output;
- the CLI-only features: device choice, latency target, test idle feed, file
  output.

Slices, each testable end to end:

- **4a — `follow` for the mpv pipe.**
  - A reader thread that never blocks on downstream, timestamps every arrival
    on the reference clock, and hands chunks to an engine thread.
  - The engine thread parses IEC 61937, decodes and renders through the
    Engine, pushes blocks into the ring, and publishes
    `(arrival time, frames available)` to the `SourceTap`.
  - `N_in` at this slice is the decoded position at the arrival of the bytes
    that completed it, plus the codec's constant hold (S4 table). It is exact
    in rate; in absolute latency it is exact up to that table. 4d replaces it
    with transport-time counting.
  - An epoch per stream (pipe open → EOF).
- **4b — `none` for files and faster-than-real-time writers.** Back-pressure
  at `L`, the ratio stays nominal.
- **4c — `own` for the PipeWire sink.** S1 recipe: a timer driver plus a
  follower sink, Latency param, `node.force-rate`, full-quantum Buffers.
- **4d — accounting.** A time-conserving IEC 61937 deframer (pause and
  stuffing become silence), a per-burst decoder audit, and
  `DiscontinuityEvent`s.

## 11. Phase 4a status (2026-10-01) — pipe `follow` slice, end to end

`orender sync-play <fifo>` is a hidden command, Linux only.

### What is built

```
reader thread ─► engine thread: IEC 61937 deframe ─► Engine ─► ring ─► OutputCore ─► PipeWire
```

- **Reader thread.** It opens the FIFO read-write, so the pipe always has a
  writer: reads never return end-of-file between streams, and mpv never gets
  `SIGPIPE`. It polls, stamps every chunk on the reference clock, and never
  waits on downstream: a full queue counts a dropped chunk. A stream starts
  with its first byte and ends after 0.5 s of silence.
- **Engine thread.** It deframes IEC 61937 (`SpdifParser`), then decodes and
  renders through `orender_engine::Engine`.
- **Ring.** Blocks are pushed into the SPSC ring.
- **Clock tap.** `(arrival time, frames pushed + codec hold)` goes to the
  `SourceTap`.
- **Epochs.** One epoch per stream: its own ring, servo and PipeWire stream.
  An end of stream is a deadline, never a wait.
- **Diagnostics.** `ORENDER_SYNC_TRACE=1` prints one line per chunk.

### Live, real mpv

`mpv --no-config --vo=null --audio-spdif=eac3 --ao=pcm` → FIFO, E-AC-3 5.1 at
23.976 fps, into a private null sink (nothing audible):

| Duration | Result |
|---|---|
| 180 s | 8 552 448 frames pushed (= 178.2 s), no chunk or ring drop |
| After 30 s | latency 200 ± 0.4 ms; correction within ±30 ppm |
| Start-up | 1 realign; correction saturated at +500 ppm around 15 s |

### Finding: the follow source's jitter is one-sided

Measured arrival pattern from mpv: no start-up burst (mpv stays 50–90 ms
ahead), but **±20 ms of arrival jitter**, always late. The consequences, in
the closed-loop simulation reproducing it:

1. **A DLL on raw arrivals is the wrong estimator.** It gave ±5 ms and
   545 ppm, and a true latency that drifted by 6 ms as the mean-lateness bias
   settled.
2. **The fit that works.** The source's line is fitted to the **earliest
   arrivals**: the upper convex hull over 30 s, picking the edge at the mean
   time (Moon/Skelly/Towsley LP). A DLL at 0.01 Hz tracks that line. This
   removes the bias at any drift, including 1000 ppm (display-resample).
3. **Latency is now measured against the source's true clock.** The buffer
   must therefore also cover the lateness: the latency floor for mpv E-AC-3
   through the pipe rises from ~123 ms to ~155 ms. Default the `follow`
   target to 200 ms.
4. **Tried and rejected,** each measured:
   - a nominal-rate min-filter fed to a slow DLL (fine at 0 ppm, minutes to
     learn 80–1000 ppm);
   - an envelope drawn at the DLL's own rate (runs away: it hands the DLL its
     own slope);
   - rate reseeding (steps);
   - a low-passed hull rate without the DLL (rate and phase disagree).

### Open item (blocks the 4a acceptance)

At the measured jitter, the simulation gives a p99 latency deviation of
0.75 ms and ~85 ppm peak-to-peak ratio wander. The criteria are 0.5 ms and
30 ppm. The test `follow_mpv_pipe_with_measured_jitter` is `#[ignore]`d with
these numbers.

The wander is slow (0.08 cent at most, far below audibility), but the
criteria were set on purpose and are not relaxed here. The start-up transient
(first ~30 s) is part of the same item.

Two leads:
- (a) a joint position/rate estimator built for one-sided noise (a Kalman
  filter with a censored-noise update, or an LP fit with explicit rate
  continuity);
- (b) for video playback, steer users to the `own` mode (4c). Through the
  PipeWire sink, mpv's AO is timed by orender's own clock: no lateness, an
  exact clock (S1).

## 12. Windows constraint (2026-10-01)

On Windows there is no PipeWire: a standalone orender fed by mpv can only
take its input from a **pipe**. So the `follow` open item of §11 is not
optional, and two tracks follow from it.

- **Track 1 — a `follow` estimator that meets the criteria** under one-sided
  jitter: a joint position/rate estimator for censored noise (Kalman or LP
  with rate continuity). It serves any untimed writer (mpv `--ao=pcm`, VLC,
  ffmpeg).
- **Track 2 — "own over a pipe".** The ±20 ms comes from `ao_pcm` being
  untimed: mpv throttles audio per video frame. A **timed** pipe AO in
  mpv-omniphony (patch-based, see the release model) would write on the
  system clock in small periods and report a fixed delay `L`. mpv's audio
  clock would then be the system clock, display-resample would work against
  it, and orender would receive near-jitter-free arrivals on a known clock:
  the S1 result, through a pipe.
- **Windows specifics, not yet done:**
  - the reference clock (QPC) for the sync host;
  - the named-pipe reader (`sys::input` has an overlapped server);
  - the cpal/ASIO adapter with the timestamp patch (§9);
  - measuring the Windows pipe's own arrival pattern. The legacy decoder
    thread already logs "below real-time delivery (mpv ao=pcm on Windows)".

Order: 4c (PipeWire `own`) now, then Track 1, which is needed on every
platform. Track 2 is worth doing as soon as mpv-omniphony is touched for
Windows.

## 13. Phase 4c status (2026-10-01) — `own` sink on PipeWire

`orender sync-play --source own [--sink-name N]` publishes orender's own sink,
clocked by orender's own timer driver (S1 option c).

### What is built

- **Driver.** A `support.node.driver` node on `CLOCK_MONOTONIC` in a private
  `node.group`.
- **Sink.** The IEC 958 sink stream follows it: `RT_PROCESS` and
  `node.always-process`, no `DRIVER` flag.
  - It advertises `SPA_PARAM_Latency = L` once.
  - It sets `node.force-rate` to the carrier rate, written only when the value
    changes: writing it renegotiates, and rewriting it on every
    `param_changed` looped 400 times.
- **Realtime callback.** It drains **every** queued buffer of the cycle and
  only copies:
  - the bytes into an SPSC byte ring (`audio_rt` ring, now generic);
  - one stamp per cycle (`clock.nsec`, bytes so far, format, epoch);
  - DISCONT/XRUN_RECOVER and real format changes start a new epoch.
- **Pump thread.** It turns stamps and bytes into the same messages the pipe
  reader produces, with the exact transport position attached.
- **Engine thread.** In `own` mode, `N_in` is **transport time**: bytes on
  the carrier converted to PCM frames, counted from the first burst's
  preamble. The parser now reports each burst's absolute `start_byte`. The
  decoder's hold and batching are inside the measurement, as they are inside
  the latency.

### Two traps found on the way

1. **One Buffers param with ranges, not one per format.** S1 recipe:
   buffers 2–16, size up to 8192×16 B, stride 1–16. With one fixed-stride
   param per format, PipeWire paired a format with another one's stride: mpv
   was asked for 2048 frames of a 4096-frame cycle and delivered half real
   time (`src = −500 000 ppm`, realigns every 70 ms).
2. **A player may queue several buffers per cycle.** The callback drains them
   all.

### Live, real mpv

`--ao=pipewire --audio-device=pipewire/<sink> --audio-spdif=eac3`, E-AC-3 5.1
on a 192 kHz carrier, into a private null sink:

| Duration | Latency | Source | Correction | Realigns / underruns / drops | Frames | Floor |
|---|---|---|---|---|---|---|
| 180 s | **150.000 ms, max \|error\| 0.001 ms** | 0.00 ppm | 0.00 ppm | 0 / 0 / 0 | 8 640 000 (= 180.0 s exactly) | 65 ms |

- The source's clock is orender's own, so there is nothing to estimate and
  the loop does nothing.
- The latency floor is 65 ms: `own` can run far lower than the pipe.

### Not yet

- **PCM** (desktop audio): the raw format is not offered by the `own` sink
  yet.
- **AC-3/DTS at 48 kHz, TrueHD/DTS-HD at 192 kHz × 8**: offered, not exercised
  live yet.
- **mpv's own view of the latency** (`audio-pts` over IPC, as in S1): not
  re-measured with the full host.
- **The real DAC** as output (only the null sink so far).

## 14. Track 1 — the `follow` estimator (2026-10-01)

### Method

The estimator was redesigned **open-loop first**, then validated in closed
loop. A Python harness reproduces the measured mpv arrival model:
- 23.976 fps bursts, 50 ms ahead, 0–40 ms one-sided lateness;
- drift at 0, ±80, +300 and ±1000 ppm, and a 0→500 ppm ramp.

It scores each candidate's position error and rate noise against the truth.

### Why the hull edge was wrong

The previous estimator fitted the upper convex hull and extrapolated its
mean-time edge to the present. Two flaws:
- the edge's slope rests on two points;
- the extrapolation spans half the window, so the slope error is amplified.

Open-loop it gave 0.5–1.9 ms p99 and 27–86 ppm.

### What replaced it (`audio_sync::source::FollowEstimator`)

Each quantity is estimated over the span suited to it:

- **Rate**: the hull's slope over **120 s**, low-passed (τ grows with the
  fit's span, up to 10 s).
- **Offset**: the earliest arrival of the **last 30 s** against a line at that
  rate. No extrapolation. Its error is the window's smallest lateness, whose
  p99 is ≈ jitter·ln(100)/N. It rises at once and relaxes down over 15 s: a
  1 s relax let an expiring earliest reading step the phase.

Open-loop, after 100 s: position p99 0.33–0.47 ms, rate within 7 ppm p-p, at
every drift tested.

### Servo changes

- **The phase loop narrows** for `follow`: 0.02 Hz at start, halving every
  15 s, down to 0.005 Hz.
- **The integral now accumulates `∫Ki·e dt`**, so narrowing gains do not
  rescale what was integrated.
- **The example's `mpv` scenario now takes the full `follow` config.** Before,
  it silently missed the new fields.

### Closed loop (steady state from 60 s, 900 s runs, measured jitter, 200 ms target)

| Source drift | Latency p99 / max | Ratio p-p (10 s) | Realigns |
|---|---|---|---|
| 0 ppm | 0.84 / 0.98 ms | 19.7 ppm | 0 |
| +80 ppm | 1.01 / 1.16 ms | 19.8 ppm | 0 |
| +1000 ppm | 0.82 / 0.98 ms | 19.9 ppm | 0 |
| −1000 ppm | 1.11 / 1.15 ms | 19.6 ppm | 0 |

Before: 0.75 ms p99 and 85 ppm, at 80 ppm only.

- **The ratio criterion (30 ppm) is met at every drift.**
- **The latency deviation is ~1 ms.** It comes from the minimum-lateness
  statistics: the earliest reading of a 30 s window entering and leaving, and
  the slope settling over the first minutes. A longer offset window did not
  help (0.83–0.95 ms at 45–60 s).
- **The first minute is convergence:** up to ~1.5 ms and a few hundred ppm in
  the first 30 s at ±1000 ppm.

### Live (real mpv `--ao=pcm` → pipe, E-AC-3, 200 ms target, 180 s)

- The source rate estimate is steady at **−6.2 to −6.6 ppm**. Before it
  wandered between −11 and −30 ppm.
- The latency error converges from −0.9 ms to −0.1 ms over the run.
- No drops.
- Start-up: 2 realigns and 1 underrun in the first 15 s.

### Decision (2026-10-01): `follow` p99 criterion = 1 ms

For reference, lip-sync detectability is about ±15 ms, and ITU-R BT.1359
tolerates +45/−125 ms.

Measured over a steady state starting at **2 min** (where the test now
starts), the p99 is **0.45–0.47 ms** at every drift (max 0.48 ms). The ~1 ms
quoted above was the 60–120 s convergence. The first minute is convergence:
- up to ~1.2 ms from 60 s;
- ~1.5 ms and a few hundred ppm in the first 30 s at ±1000 ppm.

Track 2 (a timed pipe AO) is meant to shorten that convergence and remove
the start-up realigns.

## 15. Track 2 — a timed pipe writer (2026-10-01)

### What is built

- **mpv: `--ao-pcm-timed=yes`** (mgth/mpv, branch `feat/timed-pcm-ao` off
  `orender`). `ao_pcm` behaves as an audio device playing at the nominal rate
  on mpv's clock:
  - a virtual buffer of `--ao-pcm-buffer` (default 40 ms) drains on `mp_time`;
  - mpv's AO thread refills it every quarter of it (10 ms), and each write is
    flushed to the pipe at once;
  - the reported delay is `--ao-pcm-latency` (the sink's target latency),
    counting down between writes. mpv's A/V sync therefore matches what is
    heard.

  Audio is paced like a sound card output and video syncs to it. The
  untimed writer, by contrast, runs as fast as the player's throttle lets it.
- **orender: a pipe counts in transport time.** The sync host now counts a
  pipe's `N_in` in carrier bytes from the first burst, as the `own` sink
  does. The carrier comes from the IEC 61937 data type, as mpv's spdif
  wrapper sets it:
  - AC-3 and DTS core: 48 kHz × 2;
  - E-AC-3: 192 kHz × 2;
  - TrueHD/MAT: 192 kHz × 8.

  DTS-HD (2 or 8 channels) and raw PCM keep the decoded-frame count.

### Why the transport count was needed

With timed arrivals the remaining start-up error was the decoder's burst
granularity. Decoded frames grow in 32 ms E-AC-3 steps, but chunks arrive
every 10 ms. Until a chunk boundary happened to fall on a burst boundary,
the follow offset sat up to a chunk below the true line. It then rose
(+8 to +12 ms) just after `establish`, and the loop took ~40 s at its
500 ppm clamp to remove it. Counting bytes makes every reading exact.

### Live (real mpv → FIFO, E-AC-3, private null sink, 180 s)

| | untimed `ao_pcm` | timed `ao_pcm` |
|---|---|---|
| Writes | 32 ms, every 42 ms | 10 ms, every 10.06 ms (p99 10.09) |
| Arrival lateness p99 (after 5 s) | 66.8 ms | **0.03 ms** |
| Arrival lateness p99 (first 5 s) | 329 ms | **0.03 ms** |
| Latency error, 5 s → 180 s | +5.7 → −0.9 → −0.1 ms | **within ±0.03 ms** |
| Phase correction | +500 ppm (clamped) for 10 s | ≤ 6 ppm |
| Realigns | 1 | **0** |
| Latency floor | ~140 ms | **~86 ms** |

- **At a 100 ms target** (60 s, timed), the error stays within ±0.03 ms,
  with 0 realigns and an 80 ms floor. Untimed cannot run there: its floor
  is above 100 ms during start-up.
- **Start-up convergence is gone.** The latency is exact from the first
  callback; only the source rate estimate settles, over ~15 s, and it does
  not move the latency.
- **The source reads −8.7 ppm, not 0.** mpv's timer is `CLOCK_MONOTONIC_RAW`
  (`osdep/timer-linux.c`), while orender's reference is `CLOCK_MONOTONIC`,
  which NTP slews. That is a genuine foreign clock, and `follow` tracks it.
  The same holds for untimed mpv (−6 to −9 ppm).
- The single underrun in each run is the end of the stream.

### Open items

- **Release (2026-10-01).** The timed `ao_pcm` is in place everywhere except
  FEL:
  - **mpv fork:** merged into `orender` (mgth/mpv#20) and ported to
    `orender-master` (mgth/mpv#21), with the other pending integration
    commits.
  - **mpv-omniphony:** both patch sets are regenerated in
    mgth/mpv-omniphony#79. This also repairs the live-master build: the
    manual `9001-f_swresample` was obsolete upstream.
  - **FEL beta:** covered by the same `patches-master/`. FEL has been native
    in mpv master since mpv-omniphony #53, so the beta is "mpv master +
    `patches-master/`". A local FEL build against libplacebo and ffmpeg
    master builds and plays timed. (`feat/dv-fel` is a stale branch,
    already contained in `main`.)
  - **Dev launchers:** `mpvo` and `mpvo-fel` take
    `--orender-pipe[=PATH] [--orender-latency=MS]`. This swaps in-process
    decoding for passthrough to a FIFO, through the timed `ao_pcm`.
    - PATH defaults to `$XDG_RUNTIME_DIR/orender-sync.pipe` (never the
      production `/tmp/orender.pipe`), and MS to 150.
    - A missing FIFO is created; a path that exists and is not a FIFO is
      refused.
    - A build without the timed mode is refused.
    - Checked live through `mpvo`, with the user's `mpv.conf` (`ad=orender`)
      in force: passthrough is still chosen, and the latency holds at
      200 ms ±0.02 ms with 0 realigns.
  - No product launcher uses the pipe path yet. The Studio launches mpv with
    the in-process engine, and `sync-play` is still hidden.
- **Windows.** The writer side carries over unchanged (mpv's timer is QPC).
  The orender side still needs the QPC reference clock and the named-pipe
  reader (§12).
- **DTS-HD over a pipe** keeps the decoded-frame count. Telling HRA (2 ch)
  from MA (8 ch) needs the burst's repetition period read against the core
  frame size, or a WAV header from the writer (`--ao-pcm-waveheader=yes`
  carries the carrier format exactly, raw PCM included).

### Pause and seek (2026-10-01)

Scripted over mpv's IPC: pauses of 0.2, 0.4 and 3 s, then seeks of +60, −30
and +2 s, with timed mpv against `sync-play` at 200 ms.

**Before the fixes, both broke `follow`.**
- **A 0.2 s pause deadlocked the servo.** That gap is under the 0.25 s stall
  threshold, so it was taken for jitter, and the line kept extrapolating
  past data that had stopped. The ring ran dry. The realign then had to skip
  to frames that would never come, and stayed silent for 18 s: latency grew
  1 s per second and the ring overflowed. It only ended with the next epoch.
- **Seeks drove the source rate to +1350 ppm.** Each seek was a clean
  +19.5 ms step ahead, because `ao_pcm`'s `reset()` emptied the virtual
  buffer. The step sat just under any jitter threshold, so the young slope
  fit (14 s of span) spanned it.

**Fixes.**
- **`FollowEstimator` detects phase breaks** and keeps the rate through them:
  - a reading more than **20 ms ahead** of the line restarts the slope fit
    (the offset already rises at once);
  - readings more than 20 ms behind for **0.5 s** start a new phase from the
    first of them;
  - **the reading after an underrun** starts a new phase at once.

  Untimed mpv never stays more than 20 ms late for longer than 84 ms in
  steady state, so neither condition fires on it (checked live: no spurious
  rephase, same start-up as before). The count is reported as `rephases`.

  The ahead threshold is deliberately not lower. While the slope fit is
  young, a 1000 ppm source drifts several ms off the line within seconds, so
  a few-ms threshold would keep restarting the fit.
- **mpv: `reset()` keeps the virtual buffer**, and its clock runs whether or
  not the player counts the AO as playing. What was written cannot be taken
  back: the reader plays it out. A seek is then continuous for the reader,
  and mpv's delay accounts for the old audio still ahead of the new.

**After (live, same script):**

| Event | orender | mpv `avsync` |
|---|---|---|
| Pause 0.2 s / 0.4 s | 1 underrun, 1 rephase, 1 realign each; then 200.005–200.010 ms | 0 |
| Pause 3 s | epoch ends; resume opens a new one at 200.007 ms | 0 |
| Seek +60 / −30 / +2 s | **seamless**: 0 realigns, 0 rephases, error < 0.015 ms throughout | −8 / +3 / −8 ms, settled in ~2 s |

**What a pipe cannot avoid.** orender cannot see the player's pause or
seek, only the bytes. So:
- the last `L` of audio already sent still plays after the user pauses or
  seeks (200 ms at a 200 ms target);
- after a short pause the realign leads with silence.

A/V stays right, because mpv's delay is defined from the write. Removing the
tail needs a side channel (a flush command), which is out of scope for a
plain pipe.

Tests:
- `a_short_pause_of_a_follow_source_realigns_and_resumes` (servo): fails
  without the phase-break handling, stuck at 31.2 s as live;
- `a_source_that_loses_time_starts_a_new_phase`,
  `a_step_ahead_moves_the_offset_and_spares_the_rate`,
  `jitter_is_not_a_phase_break`,
  `the_reading_after_an_underrun_starts_a_new_phase` (estimator).

### Audio track switch (2026-10-01)

Test file: three audio tracks: E-AC-3 "A", AC-3 (re-encoded from it), and
E-AC-3 "B" (a copy of A). Played with `--audio-spdif=ac3,eac3`, switching
A → B → AC-3 → A → AC-3 → B every 15 s over IPC.

**Same codec (A → B): seamless.** mpv keeps its AO, so the reader sees the
same as a seek: no realign, no error.

**Codec change: three defects, fixed one after the other.**

1. **The pipe's carrier was learned once.** AC-3 rides a 48 kHz carrier,
   E-AC-3 a 192 kHz one, and AC-3 bytes were counted as E-AC-3, at a quarter
   of their rate. The latency slid away, the estimator rephased every 0.5 s,
   and 900 k frames were dropped. **Fix:** the carrier follows each burst's
   data type.
2. **A sub-threshold step corrupted the rate.** For a codec change mpv
   rebuilds its AO: a new `ao_pcm` with an empty virtual buffer, so the
   arrivals step by a few ms (+7 ms here). That is under the 20 ms
   threshold, so the slope fit spanned it and the source rate went to
   +230 ppm. **Fix:** orender knows a new stream started (the IEC 61937 data
   type changed).
   - The sync host marks a **source break** on the `SourceTap`.
   - The servo fades out and restarts the phase on the next fresh reading
     (the `follow` fit or the `own` DLL alike).
   - It stays silent until that reading has come, then sets the latency
     exactly.

   The content is discontinuous there anyway, so a realign costs nothing
   audible that the track change did not already cost.
3. **The floor crept up at each change** (+40 to 80 ms), until a 200 ms
   target underran in a loop. The old stream's last frames were counted on
   the transport but never came out of the decoder. **Fix:** at a break the
   transport count restarts from the frames actually pushed into the ring,
   as at the start of an epoch.

The servo now owns "restart the phase on the next reading" for every cause:
- a gap (the stall gap, as before);
- a `follow` underrun;
- a reported break.

The estimator counts only the breaks it detects itself. `rephases` reports
the sum.

**After (live, 4 codec changes + 1 same-codec switch):**
- each codec change costs 1 realign and 1 rephase, with the error at most
  0.02 ms throughout;
- the source rate stays at −8.5 ppm;
- the floor holds per codec (~80 ms E-AC-3, ~54 ms AC-3);
- no mid-stream underrun, no drops.

mpv's own `avsync` reads −9 to −41 ms right after a switch and settles under
1 ms in ~1.5 s. With mpv's ideal `ao_null` the same switches read −19 to
−27 ms with the same decay, so this is mpv's track-switch resync, not the
pipe.

The pause/seek script gives the same results after this change.

Test: `a_reported_break_restarts_the_phase_and_realigns` (servo). Without the
break handling, a 7.2 ms error persists.


## 16. Phase 5 — latency contract (2026-10-11)

Work continues in workflow `resampling-cutover` on `feat/resampling-cutover`.

### The contract

The latency the host tells the outside world is the **target `L`**, a
setpoint: it does not move with the measurement.

| Source | How the player learns `L` |
|---|---|
| `own` sink | `SPA_PARAM_Latency`, advertised once (in place since 4c, §13) |
| Pipe, timed writer | The launcher passes the same value to both sides: `--ao-pcm-timed=yes --ao-pcm-latency=<L in s>` (§15) |
| Pipe, untimed writer (`--ao=pcm`) | `--audio-delay=-<L in s>`: mpv believes the audio is heard as it is written |

`L` is the flag `--target-latency-ms`, else the config's
`render.latency_target`, else 150 ms.

### What is built

- **The sync host runs the OSC server.** `--osc` / `--no-osc`, `--osc-host`,
  `--osc-port`, `--osc-rx-port`, resolved like every host
  (`OscSettings::resolve`: flag, then `render.osc*`, then the workflow port).
- **`L` and the measurement over OSC**, on addresses that exist already:
  - the meter bundle carries `/state/latency_target` (the constant `L`),
    `/state/latency_instant` (the latency measured) and
    `/state/resample_ratio` (feed-forward × phase correction). The engine
    takes them from its host: `Engine::set_output_timings`;
  - the diag channels carry the servo's quantities, which the Studio's diag
    plot discovers from the schema: `latency_ms`, `latency_target_ms`,
    `latency_error_ms`, `feedforward_ppm`, `correction_ppm` (base tab), and
    `latency_floor_ms`, `source_ppm`, `device_ppm`, `realigns`, `underruns`,
    `source_rephases`. The counts run for the life of the host, across
    streams. `Engine::publish_diag` sends them at the diag cadence, and only
    to a client that asked.

  This is the plot Phase 6 asks for (`e`, `r_ff`, `u`, realigns, underruns),
  with no new address and no new panel.
- **`$TMPDIR/omniphony_delay` is gone.** The legacy host wrote the
  instantaneous delay there every 20 ms of change. Nothing reads it: not the
  mpv fork, its launchers, nor mpv-omniphony.

### Live (reference bridge on a paced 12-channel WAV → FIFO, private null sink, OSC on the workflow port, 55 s)

| Measure | Result |
|---|---|
| `/state/latency_target` | 180.0 throughout (`render.latency_target: 180`), 503 bundles |
| `/state/latency_instant` | 179.97–180.02 ms |
| Diag `latency_error_ms` | within ±0.03 ms |
| Diag `correction_ppm` / `feedforward_ppm` | ≤ 5 ppm / ≤ 2.3 ppm, settling to 0 |
| Realigns / underruns / rephases | 0 / 0 / 0 while the stream runs |

### Not changed here

- The legacy live sink still republishes its Latency param from the
  instantaneous value at 1 Hz. It goes with the legacy host at the cutover.
- The Studio's latency section stays hidden on this host: it is gated on the
  audio-output capability, which arrives with the host options (§17, 6a).
- `set_heard_us` (the listener's position, so a client shows each block when
  it is heard) is not reported yet: it needs the played position, which
  comes with the accounting slice (§17, 6g).

## 17. Phase 6 — what the cutover needs (2026-10-11)

Phase 4 delivered 4a (pipe `follow`) and 4c (`own` sink) with tracks 1 and 2.
Slices 4b (`none`) and 4d (accounting) were not built, and the sync host is
still a test command: it shares nothing of `orender render`'s surface. An
inventory of the legacy host against it gives the list below. The cutover is
therefore a series of pull requests, each leaving `main` playable, and the
deletion comes last.

### What `orender render` does that the sync host does not

| Area | Missing |
|---|---|
| Control | Host options (`latency_target`, output device/backend/rate, input mode) and their OSC handlers; the audio-output and input capabilities; `--save-config`; restart from config; `--osc-yield` standby; no-bridge idle runtime |
| Process | Shutdown handler, systemd/SCM notify, Windows service mode, SIGHUP reload |
| Inputs | Regular file, stdin, exit at end of file; `--continuous` and `render.input_pipe`; the Windows named pipe |
| Outputs | The `file` backend (raw / CAF, stdout, FIFO) and offline rendering; ASIO, WASAPI, CoreAudio; device listing; hot switch of device, backend, rate and latency |
| Formats | Rates other than 48 kHz, `output_sample_rate`, a rate change mid-stream; output width changes (binaural, passthrough, bed-conform); `output_channel_mapping` |
| Live sink | PCM (desktop audio); `live_input.*` (node, description, channels, map, LFE mode) and their hot apply; refusal to play into its own sink |
| Tests | The idle feed for speaker and object tests (an output only exists during a stream) |
| Telemetry | The listener's position (`send_heard`) |
| Flags | Every `render` flag and generated option flag |

### Slices

Each is one pull request, stacked in this order.

- **6a — `orender render` on the new host, opt-in.** DONE, see §18.
  `render` takes its arguments and config as today and hands the run to the
  sync host behind a temporary switch. Process plumbing with it: shutdown,
  notify, restart from config, standby, no-bridge idle. From here the Studio
  can launch the new engine, and it can be listened to on the real setup.
- **6b — an unreachable target.** DONE, see §19. The decision of §7 was
  not built: the servo published its floor but kept a target below it, and
  underran in a loop. `latency_target` meant the output buffer for the
  legacy engine, and a value like 50 ms is below every floor here.
- **6c — control surface.** DONE, see §20: the latency target, the output
  device and the loop's two settings as host options on the new host, with
  capabilities that name the sync engine, the Studio's latency section for
  it, and the flags of `render` reaching the engine. The `source_clock` row
  waits for the mode that gives it a second value (`none`, 6d); the rows of
  the backend, the file sink and the rate, and those of the live input, join
  with the slices that make the engine act on them (6d to 6f).
- **6d — `none` and files (4b).** DONE, see §22: files, standard input
  and writers faster than real time, held back by the ring; the `file`
  output backend and offline rendering; the `source_clock` option.
- **6e — formats.** DONE, see §23: the output opened for what is rendered
  (stream rate, width) and reopened when that changes, `output_sample_rate`,
  `output_channel_mapping`.
- **6f — the live sink.** DONE. PCM on the `own` sink: §21. The input
  chosen and reconfigured live (mode, the sink's node and description):
  §24.
- **6g — accounting (4d).** DONE, see §25: gaps in the source played as
  silence of their length, the decoder audit, discontinuity events, the
  render's own delay inside the latency, and the listener's position.
- **6h — runtime switches.** DONE. Device and latency: §20. The idle
  feed: §21. The rate: §23. The backend (device or file): §26.
- **6i — Windows and macOS.** DONE as far as it goes without the hardware,
  see §27: the host builds on the three platforms, the output goes through
  one facade (PipeWire, or cpal), the pipe is a served named pipe on
  Windows. Type-checked for Windows and its unit tests run under Wine; the
  cpal output run for real on Linux through ALSA; macOS compiled nowhere
  yet. Not run on Windows or macOS hardware before the flip (decided below).
- **6j — the flip.** DONE, see §28: the new host is `render`, on every
  platform. Studio: the auto-tune wizard and the PI controls are gone, the
  plot is the diag channels of §16. The regulation it replaced, the trigger
  path, `PwClientNode` and their documents are deleted;
  `adaptive_resampling_*`, `clock_mode` and `use_output_pacing` are read,
  ignored with one warning, and kept on write.

### Decided 2026-10-11: one flip, every platform

The flip (6j) deletes the legacy regulation on Windows and macOS too; the
legacy output is not kept compiled anywhere. Standalone `orender` on those
platforms is rare (their users play through mpv, whose engine does not
resample), and the few who run it are known and will be told at the release.
So 6i does not wait for hardware: it ships with the flip, verified as far as
the Linux workflow allows.

## 18. Phase 6a — `orender render` on the sync host, opt-in (2026-10-11)

`orender render --sync-engine` (hidden), or `ORENDER_SYNC_ENGINE=1` in the
environment (what reaches a renderer the Studio launches), plays the run
through the sync host instead of the legacy one. Linux, PipeWire output.

### What the run is given

`render` resolves its arguments and config as it always did; the sync host
gets from that:

| | From |
|---|---|
| Source | `render.input_mode`: `pipewire` is the `own` sink, under `live_input.node` / `description` (default `omniphony`), a carrier sink with `live_input.carrier_channels` (§30); otherwise the input pipe (`render.input_pipe` in continuous mode, else INPUT), followed on its writer's clock |
| Latency target | `render.latency_target`, else 150 ms |
| Output | `render.output_device`; `--pw-quantum` |
| OSC | As resolved for `render`: `--osc`, host and ports, `--osc-yield` |
| Bridges | `--bridge-path`, else the config's |

The engine reads the config file itself: layout, presentation and live
options given as **flags** do not reach it yet (6c). A backend other than
PipeWire is refused with a message.

### Process plumbing

- **Stop.** The shutdown handler is installed; SIGTERM ends the run and the
  process exits cleanly.
- **Restart from the config** (`/control/reload_config`). The run ends, and
  `render`'s loop builds the next one.
- **Standby** (`--osc-yield`). The OSC port and the audio output are
  released, what the capture delivers is discarded, and the host resumes
  when the port is handed back. A resume that cannot take the port stands by
  again, as the legacy host does.
- **No bridge.** A bridge that cannot be loaded, with OSC on, falls to the
  idle runtime `render` already has, with the error published.
- **Ready / stopping** notifications are sent.

### The capture outlives a run

A restart from the config used to close the pipe and open it again. In
between the pipe had no reader, and its writer got `EPIPE` (seen live). The
capture now belongs to a `HostSession` that `render` keeps across runs: it is
reopened only when the config asks for another one (another pipe, another
sink name, or, for the sink, another advertised latency or quantum).
Dropping a capture stops and joins its threads, so the sink is gone from the
graph before a successor could publish the same name.

A run that takes over a capture, or that comes back from a standby, finds
its stream already running: no `Start` will come for it. The first chunk
opens the epoch, and the transport count starts from that chunk.

### Fixed on the way: a 48 kHz carrier on the `own` sink

AC-3 through the sink played four times too fast (source read at
+3 000 000 ppm, 157 realigns in 10 s). The sink asks for 192 kHz by default
and `node.force-rate` was only set for the other carrier rates, so the
group stayed at 192 kHz under a 48 kHz carrier. It is now set to the
negotiated rate for every IEC 958 format. (§13 listed "AC-3/DTS at 48 kHz"
as offered, not exercised.)

### Live (isolated: private sinks, private config, the workflow's OSC port)

`orender render <pipe> --continuous --enable-vbap --osc … --osc-yield`, as
the Studio launches it, with `ORENDER_SYNC_ENGINE=1`:

| Run | Result |
|---|---|
| Pipe, AC-3 (IEC 61937, 10 ms writes), integration's bridge, target 180 ms | 180.00 ms, error within ±0.05 ms, 0 realigns, 0 underruns |
| … `reload_config` mid-stream | Capture kept, the writer undisturbed (3600 writes, no `EPIPE`); new epoch on the running stream, 180.03 ms at once |
| … a second instance takes the OSC port for 6 s | Standby, then resume; new epoch on the running stream, 180.006 ms |
| … SIGTERM | Exit code 0 |
| `own` sink, mpv `--audio-spdif=ac3 --ao=pipewire` into it, target 150 ms, 22 s | 150.000 ms ± 0.005, source 0.00 ppm, 0 realigns |
| … `reload_config` | The sink stays in the graph (one node before and after); gone after exit |

### Not covered

- TrueHD, E-AC-3 and DTS through `render` (E-AC-3 was run through
  `sync-play` in §13 and §15).
- The real DAC as output, and the Studio as client: the runs above used a
  null sink and a script as OSC client.
- A target below the floor: with the legacy engine's usual
  `latency_target: 50`, the new one underran in a loop. Fixed in §19.

## 19. Phase 6b — a target the pipeline cannot sustain (2026-10-11)

§7 decided: refuse an unreachable target at configuration time, and play at
the floor at runtime. The runtime half is built here. The configuration
half is not: the floor depends on the codec, the quantum and the device
delay, which a host only knows once a stream plays, so there is nothing
sound to refuse a number against beforehand.

### Why the published floor could not be used as it was

It was a peak-hold of a value read at every callback, and that value is
wrong whenever the source stops: the source's line keeps running for up to
`source_gap_s` (0.25 s) while nothing reaches the ring. A pause or the end
of a stream showed as a 290 ms floor. Raising the target to it would have
turned every pause into 250 ms of latency.

### The floor, read per burst cycle

The ring lags the capture point along a sawtooth: up until the decoder
delivers, then down. The floor is now read **once per cycle, when audio
reaches the ring**: the highest value since the previous delivery is what
that wait needed. A wait that ends in a stall, a break or a new source phase
is not counted.

What a callback reads is only a lower bound of the cycle's peak: the peak
came up to one callback period later, and where depends on how the
deliveries fall against the callbacks. That offset drifts with the two
clocks (a full turn takes about 20 min at 17 ppm), so the true floor of a
stream only shows over tens of minutes.

### The rule

- A cycle whose floor is above the target underruns there, or keeps the
  servo from starting. **Three of them within 10 s raise the target** to
  their level, plus one callback period (the part of the peak the servo
  cannot see), plus `floor_margin_s` (5 ms). The servo realigns there.
- The level is the highest of the three, or their median when the highest
  stands more than a callback period above it: one long cycle does not set
  the latency.
- For 2 s after a raise, a cycle up to one callback period above the level
  lifts it, and the target with it, **without a realign** (the servo steers
  to the few ms): the three cycles that triggered the raise were only part
  of the decoder's delivery pattern.
- The target is never lowered within an epoch. The sync host keeps it for
  the streams that follow, so a pause does not cost the learning again.
- The price is up to one callback period more than the lowest latency that
  would do. A tighter figure needs the time of each delivery into the ring,
  which the servo is not given (a possible refinement).

### Fixed on the way: a source that loses time

A source that stopped for less than `source_gap_s` left its line ahead of
what had arrived, and an `own` source never recovered: one 150 ms stop cost
46 realigns in simulation, on the code as it was. After an underrun the next
reading now starts a new source phase for every source, unless it shows an
exact (`own`) source still on its line (within 2 ms), which lost nothing:
the decoder simply held more than the target leaves room for.

### Simulation (one hour each unless noted; "before" is the code of §18)

| Scenario | Before | Now |
|---|---|---|
| `own`, TrueHD, target 60 ms (true floor 94 ms) | 1102 realigns in 10 min | 99.0 ms held from 0.3 s; 1 realign in the hour; deviation p99 0.02 ms |
| `own`, E-AC-3, target 100 ms (true floor 128.7 ms) | Underruns throughout | 133.7 ms; 3 realigns, all in the first 0.3 s |
| `follow`, mpv pipe with the measured jitter, target 120 ms (15 min) | 3983 realigns | 156.5 ms; last underrun at 1.0 s; p99 0.45 ms |
| `own`, E-AC-3 at 150 ms, source stops 150 ms twice in 3 s | 33 realigns | 2 realigns, target unchanged |
| Every scenario with a reachable target | — | Target never raised (now asserted by the shared check) |

### What the host does with it

- `/state/latency_target` and the `latency_target_ms` channel carry the
  latency held; `latency_target_configured_ms` keeps the configured one, so
  the plot shows the raise.
- One warning in the log per raise, with the floor and the value to set.
- Live, the `own` sink with AC-3 and `latency_target: 30`: held 93.8 ms from
  the first callback (floor read 67.4 ms), no realign, error 0.000 ms.

### Not done

- **The player is not told.** The `own` sink advertised the configured
  latency once; with a raised target, audio was late on the picture by the
  difference. Done in §20: the sink advertises the latency held, and the
  Studio shows the raise.
- **The configuration-time refusal** (first half of the §7 decision), for
  the reason above.

## 20. Phase 6c — the control surface (2026-10-11)

### The host options

The sync host registers the same control handler as the legacy host
(`host_audio::HostAudio`) with the OSC server, on its own rows. Until the
flip the option table holds the rows of both engines, and a host declares
its engine's (`HostEngine::rows`):

| Row | Legacy host | Sync host |
|---|---|---|
| `output_device`, `latency_target` | yes | yes |
| `loop_bandwidth_hz`, `realign_threshold_ms` (group `sync`) | no | yes |
| `output_sample_rate` | yes | yes, since §23 |
| `output_backend`, `output_file`, `output_file_format` | yes | yes, since §26 |
| `enable_adaptive_resampling`, `adaptive_resampling_*` | yes | no |
| `input_mode`, `live_input_node`, `live_input_description` | yes | yes, since §24 |
| the other `live_input_*` | yes | no (§24: legacy-only, or read by no host) |

A row the host does not declare is not in its schema, is refused when
written, and is left as the file has it on Save. So nothing is offered that
the running output would ignore, and a Save from the sync host keeps the
legacy tuning and the live input of a config untouched.

- **`loop_bandwidth_hz`** (0 to 1, default 0): bandwidth of the latency
  loop; 0 is the source's own default (0.02 Hz `own`, 0.005 Hz `follow`).
- **`realign_threshold_ms`** (1 to 1000, default 20).
- Both are config keys of the same name, command-line flags of `render`
  (generated from the rows), and reach `config.yaml` through Save only.

### Capabilities

`HostControlHandler::capabilities` says what the handshake advertises. The
sync host: the `audio` domain, `controlConfig: [.., "audio", "sync"]`, no
`adaptive_resampling`, and no `input` domain until it can reconfigure one.

### Taking a write

The host reads the requested settings on every turn of its loop. When they
differ from what plays, the stream's epoch is closed, and its next chunk
opens one with the new settings (the mechanism of a restart from the
config, §18): a new target or device costs one realign.

- **The latency the player is told follows.** The `own` sink advertises
  the latency held again whenever it moves: a new target, or one the servo
  had to raise (§19). The sink is no longer reopened for it.
- **An output that does not play is said.** A device that is not there
  leaves the stream waiting; after 2 s the audio state carries the error
  (`<device> is not playing: is the device there?`), and clears when it
  plays. An output that cannot be opened at all no longer ends the renderer.
- **A raised target is in the audio state**: `latencyTargetHeldMs` beside
  `latencyTargetMs` in `/state/audio`, null while the target holds.

### The flags of `render`

The engine is built on the config as the run resolved it
(`Engine::from_config`), not on a second reading of the file: the registered
options given as flags, the renderer flags, `--presentation`,
`--speaker-layout` and `--channel-render-mode` now reach it as they reach the
legacy host. Left out: `--vbap-table` and `--log-object-positions`.

### Studio

With these capabilities the Studio already hid the adaptive controller. On
top of that, on a renderer that says `sync`:

- the latency section shows the meter against the latency held, the target,
  and in the advanced view the two loop settings; the adaptive resampler's
  readouts, band indicator and long explanation are left out;
- a warning under the target when the renderer holds more than it
  (`Holding 96 ms instead of 40 ms`), with the value to set;
- the audio output section leaves out the backend and the rate, which the
  renderer does not declare;
- the input summary says `renderer's clock` instead of a clock mode.

Eight catalogues carry the new strings.

### Live (isolated as before; mpv AC-3 into the `own` sink)

| Step | Result |
|---|---|
| Capabilities | `variant=standalone`, `domains` with `audio`, `controlConfig` with `sync` |
| `/control/latency_target 120` while playing | Sink: `now advertising 120.0 ms`; 120.00 ms held, error within ±0.01 ms |
| `/control/option realign_threshold_ms 35` | Output reopened on the running stream |
| Output device set to a sink that does not exist | After 2 s: the error in `/state/audio`, no effective device |
| ... and back | Error cleared, playing again |
| Launched at `latency_target: 40` | `holding 96.9 ms`, sink `now advertising 96.9 ms` |
| The Studio on that renderer (window capture) | Latency 95 ms against the held target, the warning, the two loop rows, no adaptive controller |

### Not done

- The Studio was captured, not operated: its rows were not clicked from
  this workflow (their commands are covered by the core's tests).
- The pipe has nobody to tell a raised latency to: with the timed writer
  the launcher gave the player the configured value (§15).

## 21. Test tones with nothing playing, and PCM on the sink (2026-10-11)

Done ahead of 6d: both stood in the way of listening to the new engine. A
speaker or object test started from the Studio was silent unless a film was
playing, and the sink took passthrough only, so nothing of the desktop
reached it.

### Test tones: the idle feed

The render injects a test into what it renders, and the sync host opened its
output only while a stream played. With no stream there was nothing to
inject into.

- While a client's test pane is armed (or a test runs) and no stream plays,
  the host opens an **idle epoch**: its ring and output, fed with silence the
  engine renders (`Engine::render_silence`), paced on the host's own clock.
  That clock is the epoch's source, read exactly, so the servo holds the
  latency on it as on any `own` source.
- The pacing and the arm's keepalive are the legacy host's `IdleFeeder`,
  reused as it is.
- A stream that starts takes the output over; when it ends and the pane is
  still armed, the idle epoch comes back. Disarmed, it plays out and closes.

### PCM on the `own` sink

- The sink offers **linear PCM beside the IEC 958 formats**: 32-bit float,
  8 channels on the fixed 7.1 map (L R C LFE Ls Rs Lb Rb), at 48 kHz only.
  The sink does not resample; a player at another rate converts on its side.
- The capture marks each cycle's format. A PCM chunk becomes a frame the
  engine renders by its labels, with no bridge (`Engine::render_host_pcm`);
  the stream is declared as PCM. Its count on the transport is the bytes
  themselves, so the latency is exact from the first cycle.
- `node.force-rate` is set for every format now: the group runs at the rate
  of what it carries.
- **The sink idles on PCM.** With nothing linked to it, PipeWire settles the
  sink on the PCM format and hands it a cycle of silence every cycle: the
  host sees one long silent stream, and its output stays open. Desktop sounds
  and tests then start without the wait for an output to open. After a
  passthrough session the sink stays on the IEC 958 format with nothing
  flowing, and the idle feed is what carries a test.

### Verified

Engine tests: rendered silence is silent and carries a speaker test on the
speaker under test only; host PCM is rendered by its labels without the
bridge being asked.

Live, isolated, with what leaves the renderer **recorded from the output
sink's monitor** and measured per channel:

| Run | Heard at the output |
|---|---|
| Sink input, nothing playing: speaker test on speaker 2 at peak 0.05 for 4 s | Pink noise on FC only, -39 dBFS RMS, for those 4 s; every other channel digital silence |
| Then an 8-channel WAV into the sink: -40 dBFS tones on FL and RL | FL and RL at -43.0 dBFS RMS (a sine's RMS), the six others silent; 150.000 ms held, 0 realigns |
| Pipe input, no writer: armed, same speaker test | Idle epoch opens; FC only; 180.00 ms held |
| ... an AC-3 stream starts on the pipe, still armed | The stream takes over; after it ends the idle epoch returns; disarmed, it closes |
| Sink idling on PCM, then mpv AC-3 passthrough into it | Format switches to IEC 958, new epoch, 150.00 ms held |

### Found on the way: a resumed standby could come back deaf

A test of mine ran on the OSC port of a renderer the user's Studio had
launched. That renderer stood by, as it should, and resumed deaf. The host
that takes the port tells the standby to resume before letting go of it; the
standby's re-bind then took the same-process fast path and raised the stop
flag of "the local listener", which was its own, left registered from before
the standby; the listener it then started ended at once. Fixed in
`OscSender::start_listener` (a sender takes its own flag out of the registry
before it binds), with a test that fails on the old code. The legacy host's
standby goes through the same code.

### Not done

- `live_input.lfe_mode` and the other live-input options are not applied to
  the sink's PCM: LFE goes to the LFE speaker.
- A PCM stream on another channel count than 8 is dropped with a warning
  (the format offered is 8 channels; a player maps to it).
- The cost of the idle PCM stream (a render of silence around the clock)
  was not measured on the target box.

## 22. Phase 6d — sources with no clock, and files (2026-10-11)

### `none`: the device is the master

A file, standard input or a writer faster than real time has no clock to
measure a latency against. The servo gets a second pacing
(`audio_sync::Pacing::Device`): playback runs at the nominal ratio, takes
what the ring holds, and a dry ring is a silent callback and a counted
underrun, with a fade-in when it resumes. Nothing is read from the source
and nothing is steered. What is published as the latency is the audio
buffered ahead plus the device delay.

The source is held back, not dropped:

- Rendered blocks wait in a queue and go into the ring only while it holds
  less than the latency target, here a buffer level. While blocks wait, the
  host takes nothing more from the capture.
- A paced reader reads no further than two chunks ahead of what the host
  took, so the writer of a pipe is held back by the pipe itself.
- The host's loop never blocks on this: it sleeps 2 ms and comes back, so
  telemetry, the controls and a shutdown are served as usual. (Not the
  condition variable §3 had in mind; the producer thread is not the realtime
  one.)

### Inputs

| INPUT | Source | Clock |
|---|---|---|
| A regular file, or `-` (standard input) | Read to its end in the 64 KiB chunks the legacy host reads, one stream | `none`, always |
| A pipe (created when missing) | As before | `follow`, or `none` when `source_clock` says so |
| The PipeWire sink (`input_mode: pipewire`) | As before | `own` |

- **`source_clock`** (`auto` / `own` / `follow` / `none`): a host option, a
  config key and a `render` flag, in the Studio's latency section (advanced
  view). The input decides what is possible, and a clock it cannot have is
  its own instead; in practice the option chooses between `follow` and
  `none` for a pipe.
- **End of stream.** The decoder is drained, and for a device a cycle of
  silence follows, so the last frames are not left in the ring for want of a
  whole cycle. The host no longer sleeps the stream out: the epoch closes
  when what it queued has played.
- **End of run.** Without `--continuous` the run ends with its first stream,
  played out. With it the host stays up, for the pipe's next writer or the
  sink's next player; a regular file is played once.

### The `file` output backend

`--output-backend file`: the samples are written as they are rendered (raw
`f32` or CAF, to a file, a FIFO or standard output), with no ring and no
clock. One writer for the run, so a capture holds every stream of it. A CAF
capture of a speaker-array render carries where its speakers are. A file
out without `--continuous` is an offline render: it reads INPUT whatever the
config's input mode says, and the binaural stages build on the render path,
so two renders of a file are the same.

### Verified

- **Offline renders are the legacy host's, bit for bit**
  (`tests/host_parity.rs`): the demo on speakers, with the object synthesis
  stages, and in binaural, rendered by `orender render` with and without
  `--sync-engine`.
- Unit tests: the device-paced servo; the paced push (to the limit, in order,
  by parts, nothing lost); the file reader (one stream, the legacy chunks, an
  empty file is no stream, a paced reader waits for the host).
- Live, isolated, output recorded at the sink's monitor:

| Run | Result |
|---|---|
| An 8 s AC-3 file to the device | The run lasts 8.4 s and exits 0; 8 s of audio at the output, no gap |
| A pipe written at once by `cat`, `--source-clock none` | Played at the device's pace: 8 s of audio, nothing dropped; exits with its stream |
| Standard input to a file | 0.55 s; 382 464 frames |
| The runs of §18, §20 and §21 again | Unchanged |

### Not done

- **The last access unit of a stream stays in the decoder** (AC-3: 249 of
  250 frames written): the bridge has no flush, as the audit noted (§6.5).
  The legacy host loses the same frame.
- The CAF speaker description was not compared with the legacy host's.
- The output's width is fixed for a run: a change of output mode while a
  file is being written (speakers to binaural) drops the blocks of the other
  width instead of starting another capture (done in §23).

## 23. Phase 6e — formats (2026-10-11)

The engine already rendered at the stream's rate; the host assumed 48 kHz
and the layout's width everywhere, and tagged its channels by position
whatever `output_channel_mapping` said.

### The output is opened by what is rendered

An epoch no longer opens its device when the stream starts. The first
rendered block says what to open it for (`BlockFormat`: the block's rate and
width, which `RenderedAudio` now carries), and a block in another format
opens it again:

- **Another width**: the output switched between speakers and headphones
  while a stream plays. The device is reopened on 2 or N channels.
- **Another rate** with no new stream announced (rare: a new stream is a new
  epoch anyway).
- **Another channel mapping** (`output_channel_mapping` is a live option,
  read at every turn of the loop).

A reopening keeps the epoch: the parser, the decoder and the capture go on.
The new device starts with an empty ring, a new servo and a new clock tap,
and the source's count is moved by what went to the old ring, so the frame
the new ring starts on is the stream's frame that follows, and the decoder's
hold stays inside the measured latency. The servo's counts on the closed
device are added to the host's totals. Measured gap at the output: 84 to
96 ms per reopening.

The quantum is asked for as a duration (1024 frames at 48 kHz: 940 at
44.1 kHz, 2048 at 96 kHz). The idle feed renders at the rate the engine was
last run at.

### Rates

- **The device is opened at the stream's rate**; PipeWire converts when the
  device runs at another. `output_sample_rate` (now one of this host's rows)
  opens it at a rate of its own instead, the output core's resampler doing
  both the conversion and the drift correction. A change of it reopens the
  output like any other output setting. It does not apply to a file, which
  is written at the stream's rate.
- **The transport is counted in the stream's frames** by what the IEC 61937
  framing fixes, not by the rate the player declares for the carrier (mpv
  declares 192 kHz for every E-AC-3 and TrueHD stream): one carrier frame
  per sample for AC-3 and the DTS core, four per sample for E-AC-3, a MAT
  frame for 1/200 s of the top rate of the content's family; DTS-HD and
  linear PCM by their duration. TrueHD and DTS-HD need the stream's rate,
  so their clock is published from the first rendered block.
- **The `own` sink takes AC-3 and DTS carriers at 44.1 and 32 kHz.** It
  stated 48 kHz only, as the legacy sink does, and a player passing a
  44.1 kHz stream through found "no target node available".

### Channel mapping

`by_index` (the default) names the channels `AUX0…`, `by_name` by the
layout's speakers, as the legacy host does.

**Observed, both engines, PipeWire 1.6.9:** neither names the ports. The
stream states its positions as the `audio.position` property and not in its
format, and its ports come out as `output_1…N` either way (`FL`/`FR` for two
channels), linked to the sink in order. `by_name` is therefore `by_index` on
PipeWire today. Stating the positions in the format would make it real, and
would also make PipeWire remix a stream whose layout is not the sink's: a
change of behaviour to decide, not made here.

**Decided and done since (branch `feat/output-sink-channel-map`):** the
positions are stated in the format. `by_index` reads the target sink's own
map (`audio.position`, in port order) and tags the channels with it, so port
N carries speaker N on a sink that routes by position too; a sink with a map
PipeWire cannot route by (a null sink's `1 2 3 …`) is linked in order as
before, and a sink with fewer channels than the stream is refused with a
message. `by_name` tags each speaker with the position its channel label
gives (`TBL` is `TRL`, `FWL` is `FLW`). The reason: WirePlumber links an
untagged port to whatever port of the sink scores best, a MIDI port
included, and a sink with one (`module-netjack2-driver`) then refused the
whole stream ("no more output formats"). No remix follows: the stream's
ports are DSP ports linked one to one, tags route them, they do not mix.

### The `file` output

The writer is opened by the first block too, at its rate and width. A block
in another format starts the file over, with a warning, as the legacy host
does (the samples are written as they come: they cannot sit under a header
that describes others). A file that cannot be opened or written now ends
the run with the error; it was logged and the run went on.

### Fixed on the way: the device's clock was read in the graph's frames

`pw_time.ticks` counts in the graph's rate. The adapter read it as the
device's position in the stream's frames, which holds only when the two
rates are the same, so every run so far (48 kHz streams on a 48 kHz graph)
was right and any other was not: a 44.1 kHz stream saw a device 8.8 % fast,
a 48 kHz stream on a 96 kHz device rate one twice too slow, the feed-forward
and the correction both hit their limits and the latency drifted by 1.5 ms
per second until it was realigned. The position is now scaled to the
stream's frames (and is exactly the ticks when the rates are equal).

### Verified

- Unit tests: the carrier count per data type and rate; a reopened output
  keeps the stream's count; a file starts over on another format; the
  device position in the stream's frames; the codec format pod at one rate
  or several.
- Offline, a 44.1 kHz AC-3 file to CAF: the same bytes as the legacy host
  (12 channels, 44.1 kHz in the header).
- Live, isolated (private sinks, private config, OSC on a free port), the
  output recorded at the sink's monitor, a 1 kHz tone at 44.1 kHz:

| Run | Result |
|---|---|
| The file to the device (`none`) | 8.5 s for 8 s of audio; 1000 Hz at the output |
| A timed pipe (`follow`), target 180 ms | 180.00 ±0.05 ms from 8 s on (the first opening starts 0.8 ms short and converges), no realign, no underrun |
| …output switched to binaural and back | Reopened on 2 then 12 channels, 88 and 96 ms of silence, latency within ±0.05 ms at the next reading (one every 2 s) |
| …`output_channel_mapping by_name` | Reopened, 84 ms |
| …`output_sample_rate 96000` | Device at 96 kHz; 180.00 ±0.03 ms |
| mpv AC-3 passthrough into the `own` sink, 44.1 kHz then 48 kHz | Group forced to 44.1 kHz then 48 kHz, output at each rate; 150.0 ±0.2 ms from 6 s on (0.75 ms short at first), then 150.000 ms |

### Not done

- E-AC-3, TrueHD and DTS-HD at other rates than 48 kHz were not played: no
  such material here. Their count is unit-tested only.
- A 44.1 kHz-family E-AC-3 or TrueHD stream from mpv is written on a carrier
  declared at 192 kHz, so the player paces it 8.8 % fast: nothing the
  renderer can hold a latency against. Not tried.
- The rate the device was opened at is not in the audio state: the Studio
  shows the rate asked for, as it does on the legacy engine.
- A 32 kHz stream was not played.

## 24. Phase 6f — the input, chosen live (2026-10-11)

### What the legacy host does with the `live_input` options

Read before deciding which of them the sync host takes:

| Option | Legacy host |
|---|---|
| `input_mode` | pipe or PipeWire sink |
| `live_input.node`, `.description` | the sink's name and description |
| `live_input.channels` | 2 or 8: the sink's IEC 958 mode |
| `live_input.clock_mode` | `dac` / `pipewire` / `upstream`: who drives the sink |
| `live_input.backend` | one value (`pipewire`) |
| `live_input.sample_rate`, `.layout` (and the imported layout), `.map`, `.lfe_mode` | **stored, published and saved; read by nothing** |

The sync host declares the first two lines: `input_mode`,
`live_input_node`, `live_input_description`, and says so in its capabilities
(the `input` domain). The others have nothing to act on here: the sink
states every format at once, and it runs on the renderer's clock
(`source_clock`). They are not in its schema, are refused when written, and
are left in the file as they were read on Save. The four that no host reads
are for the flip (6j) to drop.

### Apply, in place

The input is staged, as on the legacy host: writes change what is asked
for, and `/control/input/apply` (or the group apply) applies them. The host
then names the source asked for (`InputRequest::source`: the sink under its
name, or what the input path is) and, if it is not the one running, opens
its capture in place of it. The engine, the output settings and the OSC
server stay; the stream playing ends with its capture.

- A pipe or a file is opened before the capture running is closed, so one
  that cannot be opened leaves the stream playing untouched.
- A sink is opened once the one running is closed (it must leave the graph
  before one of the same name joins it). If it cannot be, the old capture
  is opened again.
- Either way the client is told what runs (`/state/input`: active mode,
  applied node and description) and why what it asked for does not
  (`applied.error`, which names the pipe or the sink).
- The path a switch to `pipe_bridge` reads is the renderer's input path:
  the INPUT the run was given, or what `/control/render/input_pipe` set
  since.

The controls start from the input as the config states it, not from what
the run resolved it to (an offline render reads its file whatever the
config's mode), so a Save writes back what was read. A restart
(`/control/restart`, `reload_config`) carries a staged input over through
the live handoff, as it does on the legacy host.

### Studio

On the sync engine the input section shows the mode, the node and the
description; the clock mode row is hidden. Apply sends the input document
and its apply, whatever changed: no pipeline restart (the legacy engine
needs one to open a pipe or to start the sink).

### Verified

- Unit tests: an input request names its source; the staged input is taken
  on apply, once, and what runs is published with the error beside it; Save
  writes the three rows and keeps the rest of `live_input`; the Studio's
  apply on the sync engine sends the document and its apply only.
- Live, isolated (private sinks, private config, OSC on a free port), a run
  launched on a pipe:

| Step | Result |
|---|---|
| Stage `pipewire` + a node + a description | Nothing changes; the state shows the request beside what runs |
| Apply | The sink appears under that name; mpv AC-3 passthrough into it holds 180.00 ±0.03 ms |
| Rename the node, apply | The old node is gone, the new one is there; plays as before |
| `pipe_bridge` with a pipe in a directory that does not exist, apply | Refused: the error names the pipe, the sink and its stream are untouched |
| The pipe's path back, apply | The sink leaves the graph, the pipe is read; 180.00 ±0.03 ms |
| Stage `pipewire`, then `/control/restart` | The next run starts on the sink |

### Not done

- The Studio rows on the sync engine were not captured or clicked.
- The negotiated format of the sink is not in `/state/input` (`applied`
  carries the mode, the node and the description).
- A switch away from a pipe closes it under its writer, which gets `EPIPE`,
  as with any reader that goes away.

## 25. Phase 6g — accounting, and where the listener is (2026-10-11)

The latency the servo holds is `(N_in − N_play)/fs + D`. It is a frame's
real latency only while the frame the ring holds at index `n` is the
source's frame `n`. Whatever breaks that (a gap in the source with nothing
put in its place, a burst a decoder skips, frames a full ring refuses) moves
every later frame by as much, for good, without the servo seeing it: a
restart after an underrun re-anchors on the same wrong count. This slice
keeps the two counts in step, and says each time it had to.

### Gaps and overlaps: the deframer conserves time

The host follows how far the stream is covered on its transport
(`Coverage`): each audio burst covers from its start to the next one's
nominal start, the spacing being the step several bursts in a row agree on.

- **A gap** (the next burst starts later: pause bursts, stuffing, bursts
  that never reached the deframer) is played as silence of exactly its
  length, pushed into the ring as the gap is found, so a long pause is
  silence as it goes and not an underrun. A gap longer than 1 s, or one
  with nothing rendered yet to fill it in, is a new phase instead: the
  count starts at the burst that follows.
- **An overlap** (the next burst starts before the last one was through): a
  player that resumes or seeks starts a new burst at once and cuts the
  stuffing of the one it was in. The decoder delivers all of the cut burst
  all the same, more than the time it was given; that many frames are
  dropped from what it delivers next. Only when the cut burst's payload was
  whole: what a decoder makes of a truncated one is left to the audit.
- **Pause and null bursts** (IEC 61937 data types 3 and 0) are not fed to
  the decoder, and are no longer taken for a change of track (each one
  restarted the phase). The parser read their length as bytes; it is bits.
- **Bytes that never reached the deframer** (a pipe's reader that could not
  hand a chunk over now says how many bytes it skipped; the sink's count
  shows it by itself) keep their place on the transport: the deframer
  starts again after them, and the time they spanned is a gap like another.

### The audit: what a decoder loses or makes up

What is in flight between the capture point and the ring (frames received
up to the start of a burst, less frames delivered) is the decoder's hold
plus what it batches: its low points are one constant. `InFlightAudit`
takes the low point over 0.2 s windows; a step of more than 8 frames that
a second window confirms is frames lost (or made up), accounted to the
source's count through the clock tap (`N_in + inserted − dropped`, which
the servo has read since phase 3 and nothing fed). The servo then sees the
latency error it really has: it corrects it by rate under the realign
threshold, and realigns once above.

Frames a full ring refuses are accounted the same way, at once.

What the pipeline holds when the audit starts is taken as its hold: frames
a decoder discards while it finds its first sync point are not seen (the
count cannot tell a hold from a loss; the decoder would have to say).

### The render's own delay

A linear-phase crossover delays the content inside the blocks by
`Engine::output_latency_samples`. The source's count allows for it (as
frames inserted at the renderer), so the latency held is the content's and
not the blocks'. It was outside the measurement.

### Where the listener is

The output core publishes, each cycle, the ring frame being heard (one
number: the frame heard at time 0 of the reference clock, so a reader never
pairs one cycle's time with another's position). The host keeps one ring
frame and the engine's sample that sits there, and tells the engine where
the listener is on its timeline (`Engine::set_heard_at`, sent as
`/playout/heard` at the rate the OSC layer already limits it to), less the
render's own delay. Never past the last sample rendered: silence that fills
a gap is not on the timeline.

### Telemetry

Two diag channels, for the life of the host: `frames_lost` and
`frames_filled`. Each loss is a warning in the log, with its stage and its
place in the stream; gap fills and overlaps are debug lines (a source that
pauses does so burst after burst).

### Fixed on the way

- On the `own` sink, an epoch whose first chunk held no burst (it starts in
  a burst's stuffing: about one AC-3 stream in three at a 1024 quantum)
  counted the transport from the wrong origin: the bytes before the first
  burst were in the capture's count and not in the deframer's. The latency
  held was short by their duration (up to a quantum). Found by reading; the
  servo's own figure cannot show it.
- The first attempt took the smallest step between bursts for the spacing:
  one burst cut short by a seek then made a gap of every burst after it,
  and the audit and the gap filler fought (15 realigns in 8 s). The spacing
  is now the step three bursts in a row agree on.

### Verified

- Unit tests: the audit (a steady hold, a loss reported once, a passing
  rise, a reset); the coverage (even bursts, pause bursts of any spacing
  adding up to the pause, a missing burst, a few bytes late, a burst cut
  short, another stream's spacing); what moves the count and what does not;
  a reopened output keeps what was lost; the listener's place; the parser's
  pause burst; the telemetry counts.
- Live, isolated (private sinks, private config, OSC on a free port), the
  output recorded at the sink's monitor; a 440 Hz tone, on a timed pipe
  unless said:

| Stream | Result |
|---|---|
| AC-3 with 0.8 s of pause bursts | 799.8 ms of silence where the pause is; 38 400 frames filled (25 bursts); latency within ±0.05 ms, no realign |
| …one burst gone, zeros in its place | 31.7 ms of silence; 1 536 frames filled; no realign |
| …one corrupt burst | The decoder conceals it (34.5 ms of silence, its 1 536 frames delivered): nothing to account |
| …the whole 40 s | 39.952 s from the tone's first cycle to its last: time is conserved |
| DTS with three corrupt bursts in a row | The decoder drops them: 1 536 frames said lost at the decoder 0.3 to 0.6 s later (in one step or two); one realign |
| …then one corrupt burst | 512 frames lost (10.7 ms, under the threshold): corrected by rate, no realign |
| …the whole 40 s | 39.945 s from the tone's first cycle to its last, and 9.987 to 9.993 s between the two losses for 9.995 s in the stream: the frames after a loss keep their time |
| mpv into the `own` sink, paused 0.4 s, paused 3 s, sought | At the seek, 1 024 frames of the cut burst dropped, no realign, 150.000 ms; before, the audio played 21 ms late from there on |
| The listener's position | Advances at the stream's rate, about 6 000 frames (125 ms) behind the block being rendered at a 180 ms target |
| The runs of §21, §23 and §24 again | No loss reported, latencies as before |

### Not done

- Frames a decoder discards before its first sync point (see the audit).
- A decoder audit per burst against its nominal length (S4's wording): the
  bridge does not say what a burst holds, so the audit works on the count,
  0.4 s late. A loss that empties the ring before that is an underrun
  first.
- The render's own delay was not exercised live (no linear-phase crossover
  in the test config).
- E-AC-3, TrueHD and DTS-HD streams with gaps were not played: the coverage
  is the same code, their spacing is learned as AC-3's is.
- The Studio does nothing new with `/playout/heard` here: it follows the
  sound when asked to, as it did with the legacy host's.

## 26. Phase 6h — the output backend, switched live (2026-10-11)

Where the rendered audio goes was fixed for a run (§22). It is now one of
the output settings, read at every turn of the loop like the device and the
latency: `output_backend`, `output_file` and `output_file_format` are this
host's rows, and a change closes the stream's epoch, which its next chunk
opens again on the new output.

The rule is the legacy host's:

- A backend named replaces the run's: `file`, or `device` (and `pipewire`)
  for this platform's device. An unknown one changes nothing.
- A file and a format named apply while the output is a file, and wait for
  the backend otherwise.
- Nothing named keeps what the run was launched on. The values a flag gave
  the run are not written back by Save: only what a client asked for is.

Two differences, both on a live run only:

- **A file output with no file named writes nowhere**, and says so
  (`/state/audio.error`), until one is named. The legacy host falls back on
  standard output: a renderer the Studio launched would pour raw samples
  into its log the moment "File" is picked, before a path can be typed.
  Standard output is still `-`, and has to be asked for.
- **A file that cannot be opened or written does not end a live run**: the
  error is published and the run goes on, to be given another file or the
  device back. An offline render (a file out, once) still ends on it, as
  §23 has it.

The file state is the run's while its output is one (a capture holds every
stream), and is flushed and replaced when the output changes. The idle feed
plays on the device only.

### Verified

- Unit test: the resolution of the output from the launch and from what is
  asked for, and through the controls.
- Live, isolated, a timed pipe at 180 ms, the sink's monitor recorded:

| Step | Result |
|---|---|
| `output_backend file`, no file named | The device goes silent; the error says no file is named |
| `output_file …/out-live.f32` | 6.94 s of 12-channel raw samples for the 7 s it was the output; the error clears |
| `output_file_format caf` + another file | A CAF file: 12 channels, 48 kHz, 5.95 s for 6 s |
| A file in a directory that does not exist | The error names it; the run goes on |
| `output_backend device` | The tone is back at the sink after 19.1 s of silence; 180.00 ±0.002 ms, no realign |

### Not done

- The Studio's backend and file rows on the sync engine were not captured
  or clicked (they appear from the schema, as the rate row does).
- The backend the run was launched on is not in the audio state: a run
  started with `--output-backend file` shows "device" in a client until one
  is asked for, as on the legacy host.

## 27. Phase 6i — Windows and macOS (2026-10-11)

The sync host was Linux only: its output was PipeWire's, its reader a FIFO's
descriptor, its flag hidden behind `cfg(linux)`. It now builds everywhere
the renderer does, and `--sync-engine` / `ORENDER_SYNC_ENGINE` select it on
the three platforms.

### One output device, whatever the platform

`audio_output::sync_output::device` is what the host opens: PipeWire on
Linux, cpal on Windows (ASIO, or WASAPI in shared mode by the legacy
output's rule) and macOS (CoreAudio). It opens in two steps, because the two
worlds differ on who converts a rate the device does not run at:

- `negotiate` finds the device and says the rate it will run at. PipeWire
  takes any rate (the graph converts). A cpal device plays the rates it
  lists: the one asked for when it has it, else its own, else the nearest
  it has, on the narrowest format wide enough, in `f32` when there is a
  choice. A device with fewer channels than the output is refused, never
  played with channels dropped.
- The host builds its output core for that rate, and `start` plays. The
  core's drift resampler does the conversion, as it does for
  `output_sample_rate`.

So a 44.1 kHz stream plays on the Windows mixer at 48 kHz, where the legacy
output refused it ("does not support … at 44100 Hz") unless a rate was
forced by hand. The host's label (`ASIO`, `WASAPI (fallback: …)`,
`CoreAudio`) is published as before (`/state/audio.outputHost`), and a
stream error (a device that went away) is the output not playing.

The cpal adapter itself is phase 3's: the callback's time is the reference
clock read at its entry, its position the frames handed over, the delay to
the ear what cpal reports. The patch that would forward the driver's own
position and latencies (§9) is still not made: the device DLL filters the
callback's jitter instead.

### The reference clock

`reference_now_s` is `CLOCK_MONOTONIC` on Unix and `Instant` elsewhere,
which is `QueryPerformanceCounter` on Windows: one clock for the reader's
stamps and the callback's, which is all the servo needs.

### The pipe

The read loop reads from a byte source with a wait that ends:

- Unix (Linux, macOS): the FIFO's descriptor, polled, as before.
- Windows: a named pipe (`\\.\pipe\…`) the reader serves
  (`sys::input::NamedPipeSource`): one instance for one writer after
  another, one overlapped operation pending at a time (the connect, or a
  read), waited for with a timeout so the reader stays stoppable. The
  legacy reader blocks until a writer connects.
- A file or standard input: polled on Unix; a blocking read on Windows,
  whose thread is not waited for when the capture is dropped (a read of
  standard input cannot be woken).

The PipeWire sink is Linux's: asked for elsewhere, the input says so and
what runs stays.

### Fixed on the way: a long device cycle could underrun for ever

Found by running the cpal output (below): a device with a long cycle (the
ALSA plugin's 43 ms; a 2048-frame ASIO buffer is the same) under a `follow`
source, with a target a little short of what the pipeline needs. A burst
cycle's wait is read at the callbacks, up to one period before its peak:
with a long period the reading stands below the target while the peak
underruns. And after an underrun a `follow` source restarts its phase (one
late reading cannot say whether it stopped), which discarded the cycle. So
nothing ever raised the target: 851 underruns in two simulated minutes at
190 ms for a pipeline that needs 195 to 240.

An underrun whose next reading is within 20 ms of the source's line (the
estimator's own measure of a phase break) is now a cycle above the target
like another. Three of them raise it. A source that really stops (the
150 ms stops of §19) is far off its line and still raises nothing.

### How it was checked, without the hardware

| What | How | Result |
|---|---|---|
| The whole workspace for Windows | `cargo check --workspace --all-targets --target x86_64-pc-windows-gnu` (asio-sys's generated layout assertions, written for MSVC, deleted from the scratch build: nothing is linked or run there) | Clean. It found one Linux-only flag the host read |
| The named-pipe source | Its tests, built for Windows and run under Wine: reads time out with no writer, two writers in turn are read in order, a pending operation is cancelled on drop | Pass |
| The host's unit tests on Windows | The renderer's test binary built for Windows and run under Wine (31 tests: readers, controls with cpal's device list, coverage, accounting) | Pass |
| The cpal output, for real | A renderer built with `--features cpal-check` plays through cpal's ALSA host, which PipeWire's ALSA plugin carries to the test sink | Below |
| The simulator | The long-cycle scenario above, and the 48 others | Pass |
| The Linux scenarios of §21 to §26 | Again | As before; no target raised that was not |

The cpal run (a timed pipe, 180 ms asked for, a 43 ms device cycle):

| Stream | Result |
|---|---|
| AC-3 at 48 kHz, 12 channels | 180.0 ms, within 0.2 ms at first and 0.01 ms from 10 s on; no realign, no underrun; 26.95 s of tone unbroken |
| AC-3 at 44.1 kHz, output switched to binaural | The 2-channel device needs more than 180 ms: three underruns in 0.7 s, the target raised to 235 ms and held, none after |
| …back to speakers, then `output_sample_rate 96000` | Reopened each time (187 and 269 ms of silence: the ALSA plugin's reopening), the raised target kept, the device at 96 kHz |

### Not done

- **Nothing ran on Windows or macOS hardware**, and no ASIO or CoreAudio
  device was opened: the host selection on Windows is the legacy output's
  code, copied; the rest of the cpal path is what ran on ALSA.
- **macOS was compiled nowhere**: its target needs Apple's SDK for
  CoreAudio's bindings. Its own lines are the host selection (the default
  host) and nothing else: the reader is the Unix one, the rest is shared
  with Windows. CI compiles it.
- The whole renderer was not run under Wine: there is no Windows build of a
  decoder bridge here.
- The cpal patch for the driver's position and latencies (§9).
- cpal's buffer size is the device's default.

## 28. Phase 6j — the flip (2026-10-11)

`orender render` is the host of §18–§27, on Linux, Windows and macOS. There
is no switch back: the regulation it replaced is not compiled anywhere.

### What went

- **The host.** `--sync-engine`, `ORENDER_SYNC_ENGINE` and the `sync-play`
  command (the host is `render`); the eleven modules of the old CLI host
  (its bootstrap, decoder thread, handler, live bridge and input, output and
  its runtime sync, writer lifecycle); `input-live`, a command that was
  declared and never implemented.
- **The output and input stages.** In `audio_output`: the adaptive runtime
  (the PI servo and its recovery states), the shared callback core, the
  PipeWire and cpal writers, the pacer, the resampler FIFO, the ring, the
  IIR of the servo's input. In `audio_input`: the PipeWire bridge capture
  and its client-node backend (`PwClientNode`), the pacer drain. What is
  left of the two crates is the sync output, the file sink, the device
  listing, the controls' state and the format pods of the sink.
- **The options.** One set of host options, twelve rows: the output's
  (`output_device`, `output_backend`, `output_file`, `output_file_format`,
  `output_sample_rate`, `latency_target`), the loop's (`loop_bandwidth_hz`,
  `source_clock`, `realign_threshold_ms`) and the input's (`input_mode`,
  `live_input_node`, `live_input_description`). The rows of the adaptive
  resampler (22 keys) and of the live input's shape (`backend`, `layout`, `clock_mode`,
  `channels`, `sample_rate`, `map`, `lfe_mode`) are gone, with the flags
  `render` generated from them.
- **The contract** (`CONTRACT_REVISION` 6 → 7). Every address under
  `/control/adaptive_resampling`, the live input's shape under
  `/control/input/live/`, and the states only the old regulation published:
  `latency_control`, `latency_smoothed`, `latency_downstream`,
  `latency_avail_input`, `latency_output_fifo`, `latency_resampler_pending`,
  `adaptive_resampling/{state,band}`. `/state/audio` has no
  `adaptiveResampling` block. `/state/latency` is the measured latency (it
  was the old controller's control latency when there was one).
- **Studio.** The auto-tune wizard (its state machine, detectors, runner and
  modal, with the quit guard that waited for a run), the adaptive
  controller's form and its commands, the band indicator, the deviation
  meter, the `ctrl`/`smoothed`/`path` readouts and markers, the input's
  clock mode, and 142 strings in each of the eight catalogues. The Latency
  section is the meter, the trace, the target, and in the advanced view the
  source clock, the loop bandwidth and the realign threshold. The policy
  that told a sync renderer from an older one (`sync_engine`,
  `adaptive_resampling`) is gone: a standalone renderer has this output.
  The plot's latency trace is the measured latency (it was fed by the
  smoothed one, which the new host never published, so it stayed empty).
- **The documents.** `PI_TUNING_PROCEDURE.md`; `docs/latency-regulation.md`
  is rewritten for this design.

### What stays readable

A config written for the old regulation loads. Its keys
(`enable_adaptive_resampling`, `adaptive_resampling_*`, and `backend`,
`layout`, `current_layout`, `clock_mode`, `channels`, `sample_rate`, `map`,
`lfe_mode` under `live_input`) still parse into `RenderConfig`, do nothing,
and are written back as they were by a Save. A run names the ones it found,
once (`RenderConfig::retired_keys`):

```
config: 5 key(s) are no longer used and are ignored (the output now holds an
end-to-end latency, `latency_target`, instead of tuning a resampler): …
```

`latency_target` keeps its key and changes meaning, as §16 says: it was the
level of the output buffer, it is the end-to-end latency. A value sized for
the buffer is raised when the stream needs more (§19) and the Studio says so.

A command line that still passes one of the removed flags is refused by the
argument parser, as any unknown flag is.

### Fixed on the way

- **The device callbacks were not all free of log lines.** The tripwire
  that scans them for locks and logging (`audio_output/tests/
  realtime_callbacks.rs`) watched the old stage; pointed at the new one
  (the PipeWire and cpal callbacks, the output core, the servo and its
  estimators, the ring, the resampler), it found a `log::warn!` in the cpal
  callback, for a cycle larger than the scratch buffer. It is a flag now,
  which the owner reads as "not playing".
- **A paced reader could read before it was told it was paced** (arm64 CI):
  the pacing is given to the thread before it starts.
- **Two cpal hosts enumerated at once crashed on Windows** (CI, access
  violation in the test binary): host access goes through one lock.

### Verified

- The gates: `fmt`, the clippy ratchet (234 → 204 warnings, baseline
  lowered), the renderer's suite (1439 tests) and the Studio's (531), the
  doc tables, the options schema against the Studio's strings (12 host
  options, 76 core), the catalogues' parity, the Studio's architecture
  ratchet (unchanged), the contract's fingerprint.
- Windows: the workspace type-checks for `x86_64-pc-windows-gnu`, and the
  named-pipe tests pass under Wine.
- Live, isolated (private sinks, private config, a free OSC port), on the
  flipped binary: mpv AC-3 at 44.1 kHz into the sink, 150 ms held within
  0.8 ms over 20 readings with no realign and nothing lost; the file and
  pipe scenarios of §22; a config carrying five retired keys plays and says
  so once.
- The Studio against that renderer: the window was captured (not driven):
  the Latency section and the input's summary are as described above.
- Nothing outside this repository names what was removed: the mpv fork,
  its packaging (`mpv-omniphony`), the bridge and the workspace's scripts
  were searched for the flags, the addresses and the config keys.

### Not done

- Nothing on Windows or macOS hardware (§27), by decision (§17).
- The Studio was not operated by hand after the removal: its tests pass and
  one capture was read.
- `output_channel_mapping: by_name` is still not positional on PipeWire
  (it was not before either).

## 29. Phase 7 — validation (2026-10-12)

What could be validated without the hardware that is not here, what a real
session on real hardware showed, and what is left for ears and for other
machines. Everything below is measured; nothing was judged by ear.

### A real session, read and observed

The renderer of the workflow was in use that morning (Firefox, linear PCM
into the sink; output to a Bluetooth headset, binaural). Its log was read,
and a passive client was put on its OSC port for two hours: it registers,
asks for the diagnostic metrics for itself (a per-client flag) and sets
nothing (`phase7/observe.py` in the test kit).

- 250 ms held for the two hours: latency error p99 0.002 ms, no realign, no
  underrun after the first.
- One excursion, −1.7 ms: a switch of binaural mode changed the render's
  own delay by 127 frames, and the loop steered it back in 20 s at up to
  450 ppm, with no realign. As §25 intends.
- The headset's sink reads +0.02 ppm against the renderer's clock: PipeWire
  drives a Bluetooth sink from the system clock and matches the radio's rate
  inside it. Nothing here exercised a foreign DAC clock.

### Found, and fixed

- **An output that is not there.** The configured device was not connected
  when the renderer started. PipeWire refused the stream ("defined target
  not found") and never linked it later; the ring filled, and every block
  after that was refused with a warning: 6551 lines in 2.5 minutes and 6.7
  million frames counted as lost for the rest of the run, until another
  device was picked by hand. Now an output that is not playing takes
  nothing (no event, no loss counted), its device is looked for every 3 s
  and the output is opened again when it is back after having been seen
  missing, and a discontinuity that repeats is written once per 5 s with a
  count. Live: started on a sink that does not exist, the sink created,
  destroyed under the stream, created again: said once each time, reopened
  by itself, 180 ms held within 0.03 ms, nothing lost.
- **A source clock the input cannot have** closed and reopened the stream
  for nothing (on the sink the clock is the renderer's whatever is asked).
  It is taken without a reopen, and the Studio shows the sink's clock
  instead of offering a choice.
- **A cycle the player misses** (soak, below). The graph skips a cycle the
  player was not there for, and what the player sends next comes one cycle
  later. The sink's capture counted bytes, so the carrier seemed to lose
  that time: the latency fell by a cycle (21.3 ms), was steered back over
  tens of seconds, and past the realign threshold ended in a realign. The
  capture counts the carrier's time now: the gap is part of the position,
  and it plays as silence of its length. Live, mpv stopped for 8 ms on
  TrueHD passthrough: before, −7 and −20 ms and a realign; after, within
  0.001 ms, 1024 frames filled, no realign.
- **The review of the cutover** (four findings, each reproduced first): a
  piped standard input never ended (a hangup was taken for nothing to
  read); a capture opened for a run lost what it had already queued (a file
  opened in place of a pipe: 100 bytes in, 0 out); a device-paced source
  with a target shorter than one device callback never played, and held the
  host on it; `output_sample_rate` from the config never reached the host,
  and the first Save erased it from the file.

### Formats, with a real player and real streams

Isolated (private null sinks, private config, a free port), 28 s each, the
error read from 8 s on (`run_matrix.sh`):

| Path | Stream | Latency error | Realigns |
|---|---|---|---|
| sink (`own`), mpv `--ao=pipewire` | TrueHD passthrough | ≤ 0.001 ms | 0 |
| sink | E-AC-3 passthrough | ≤ 0.001 ms | 0 |
| sink | linear PCM 7.1 | ≤ 0.001 ms | 0 |
| pipe (`follow`), the fork's mpv, timed writer | TrueHD | ≤ 0.022 ms | 0 |
| pipe, the fork's mpv, timed writer | E-AC-3 | ≤ 0.020 ms | 0 |

The pipe needs the fork's mpv (`--ao-pcm-timed`): the source then reads
−7.5 ppm, mpv's `CLOCK_MONOTONIC_RAW` against the renderer's
`CLOCK_MONOTONIC`. An upstream mpv writes untimed, and shows the start-up
transient of §15: 2 to 3 realigns in the first 2 s and the correction at
its 500 ppm clamp for up to 30 s.

### Two hours

TrueHD with a video track, a 31-minute file looped, through the sink and
through the pipe at once (`phase7/run_soak.sh`), release build:

| | sink (`own`) | pipe (`follow`) |
|---|---|---|
| Latency error, p99 / max | 0.38 ms / 6.6 ms | 0.58 ms / 0.99 ms |
| Realigns | 3 (the three loops) | 3 (the three loops) |
| mpv's own A/V sync | 0.000 s throughout, no frame dropped | 0.0001 s, no frame dropped |
| CPU (12 channels) | 2.2 % of a core | 2.4 % of a core |
| Memory | 66 → 67 MB | 54 → 54 MB |

- The file's end and restart is a stream that stops and starts: an underrun
  and a realign on either path, by design (§15, "what a pipe cannot avoid").
- The sink's 6.6 ms is the missed cycle above, from before its fix (the
  soak ran on the build of the flip). The real session, on the same code at
  the same moment, did not move: its player was not the one starved.
- **Not fixed: the audit flaps on TrueHD through a pipe.** After the third
  loop the in-flight count sat on the edge between two values one access
  unit apart (40 frames), and the audit took each move for a loss or a
  gain: 30 pairs of "40 frames made up" / "40 frames lost" in 27 minutes,
  each a 0.83 ms step of the count, steered out by the loop. Nothing was
  lost; the log and the two counters say otherwise. The audit's tolerance
  (8 frames) is below what a batching decoder's hold moves by. To settle
  before the pipe is used in a product: a tolerance of one access unit, or
  a longer confirmation.

### CPU on a wide layout

Release, Ryzen 9 9950X, TrueHD with objects through the pipe, 24 speakers
over five rings with the FIR crossover (`phase7/run_cpu.sh`): 3.6 % of one
core in all, of which the render thread 2.8 % and the device callback
(resampler included) 0.5 %. This is the development machine, not a target
box.

### Left

- **A foreign DAC clock over hours**: a USB or S/PDIF DAC, two hours of
  film. `observe.py` on the port of the renderer in use records it, and
  `report.py` gives the error, the two clocks, the counts and when they
  moved.
- **ASIO and CoreAudio**: nothing has been opened on Windows or macOS
  hardware. The code builds and its tests pass on the three CI platforms.
- **The target box at 24 channels.**
- **Listening.** The real session was listened to by its user as it ran;
  no verdict is recorded here.
- The audit on TrueHD through a pipe (above).

## 30. A burst carrier on the sink's linear PCM (2026-10-13)

Not a phase of this plan: the receiving end of
[iamf-transport-plan.md](../iamf-transport-plan.md), on this host.

- The capture's pump passes the sink's linear PCM through a gate
  (`audio_input::carrier`). PCM that holds IAMF bursts of the private IEC
  61937 type (16-bit words, one per float sample) is handed over as the
  words it carries, as an IEC 958 carrier with the capture's transport
  count: another stream of the same capture, which the host deframes and
  counts like any other. It is never rendered as audio.
- `render.live_input.carrier_channels` (option
  `live_input_carrier_channels`, in the staged `live_input` group) makes the
  sink a carrier sink: that many unpositioned channels in place of the 7.1
  map, a carrier and nothing else.
- The zeros between two bursts are not handed over: the chunk that follows
  says how much of the carrier idled (`skipped`), as after a cycle a player
  gave nothing for (§25). The source's clock is published on a burst's
  bytes only, so a carrier whose player stopped does not read as a source
  that keeps sending with nothing delivered; without that, the half second
  before the stream ends raised the floor to 500 ms.
- Ports of another node linked into the sink bring that node's driver: the
  sink's group, its timer driver included, then runs on it (§6.1's "driver
  merge"). The cycle stamps are that driver's, on the same monotonic clock,
  and the servo follows them as it follows its own: 45 s on a null sink's
  driver held the target with no realign.
- The count of an IAMF stream starts at the first burst that gives audio
  (`counts_from`): a receiver that missed the stream's descriptors drops
  the units before their next copy, which is not a decoder holding them.
  Counted from the first burst seen, they raised the floor to a second.
