# Binaural Headphone Output

The renderer has an independent **binaural output stage** for headphones: when
selected, the whole VBAP / crossover / speaker chain is bypassed and every
input channel (beds and objects) is rendered straight to 2-channel stereo
through an HRTF, with interaural time difference (ITD), shoebox early
reflections and live head tracking.

Per channel, per block:

```
position → rotate(head pose) → (azimuth, elevation, distance)
         → air-absorption low-pass (cutoff falls with distance)
         → per-ear ITD delay → per-ear HRIR convolution   (authored level, no 1/d)
         → + 6 first-order shoebox reflections (per-ear delay incl. the image's
             ITD + ILD pan, level relative to the direct: d_source / d_image,
             low-passed by the wall and by the air over the image path;
             the reflections of every source then high-passed at 150 Hz)
         → + shared late-reverb tail (stereo FDN, send ∝ distance)
         → mix into [L, R]
```

The direct path applies **no distance attenuation**: object and bed levels
are authored by the mixer (Atmos object gain) and are respected as such.
Distance is carried by the *cues* around the direct sound instead — the
reflections and the reverb send are expressed relative to it, so their ratio
to the direct sound falls with distance the way it does in a room, and the
air absorption dulls far sources.

The ITD is a fraction of a sample almost everywhere off the median plane.
The per-ear delay reads that fraction through a 12-tap Kaiser-windowed sinc
(flat within 0.1 dB to 18 kHz at 48 kHz), not by linear interpolation, which
low-passed the shadowed ear by 1 dB at 8 kHz and up to 6 dB at 16 kHz,
varying with direction (#891). The interpolator looks 5 samples ahead
(~0.1 ms at 48 kHz); the reflections keep their place behind the direct sound,
and a dry direct (`spatialize: false`) feed is delayed by the same 5 samples.
They are part of the 4 ms the HRTF paths are behind their input, the time the
LFE's low-pass takes (below), which is reported to the host with the rest of
the output latency. The kernels are tabulated at 1/256 sample and blended
between neighbours, so the output is continuous in the delay.

Measured cost: ~0.09 ms per 40-sample block for a 16-channel Atmos stream
(~11 % of the realtime budget), reflections included.

One exception: a bed mapped to a **`spatialize: false` speaker** (the LFE)
keeps its direct-routing intent. Sub-bass carries no usable direction, so the
channel skips the whole pipeline above and feeds **both ears alike**, dry —
no HRIR, no ITD, no reverb send, and head rotation has no effect on it.

Its level is the LFE's own (#891). The LFE channel is mixed 10 dB down, to
be played 10 dB up in its band. On loudspeakers the engine sends it out at
unity and the subwoofer's calibration (or the receiver's bass management)
adds those 10 dB; over headphones nothing comes after the engine, so the
binaural stage adds them itself. Each ear gets the LFE
**`binaural_lfe_gain_db` above the level a main channel's bass reaches it
with** — +10 dB by default, from −20 to +15 dB (`render.binaural_lfe_gain_db`
in the config, `/control/option binaural_lfe_gain_db` live). The reference is
the HRIR set's own bass (the RMS over the sphere of its kernels' DC gain), so
the balance holds whatever the set and its diffuse-field equalisation: the
embedded KEMAR set unequalised, whose bass sits 7 dB under the others', moves
its LFE with it. Measured from 20 to 40 Hz, the LFE sits at the asked level
over a source in front and at 30° (10.0 dB at the default, for every set
tried, equalised or not); above that the low-pass's slope takes it down,
−0.6 dB at 63 Hz.

Like a subwoofer, the feed is **low-passed at 120 Hz** (4th-order
Linkwitz-Riley: −0.5 dB at 60 Hz, −6 dB at 120 Hz, −24 dB per octave above),
before the gain: the +10 dB is the LFE band's, not a boost of whatever the
channel carries above it.

The filter plays the LFE late: by 3.8 ms at 20 Hz, 4.0 ms at 60 Hz, 4.2 ms at
100 Hz. A mix often has the same bass in the LFE and in the mains, and with the
LFE alone late the two partly cancel: in one film scene nearly 10 dB were lost
at 40–60 Hz. So **everything else waits for it**: the other channels are played
4.0 ms late too (193 samples at 48 kHz), which keeps the LFE within 2.5° of its
phase in the mix from 20 to 60 Hz, and within 7.5° up to 120 Hz. The wait is
the same whether or not the programme has an LFE, and is reported to the host
with the rest of the output latency. On the HRTF paths it comes after the
HRTFs, so a head turn is heard 4 ms later too; a BRIR room waits ahead of its
convolution, which follows the head without it.

Changing how the headphones are rendered (`direct` or `cascaded`, a BRIR room
or not) fades the old render out over 5 ms before the new one is taken up. The
new one starts from silence, so its latency is heard as a short gap before it
fades in.

That is a level a hot LFE can clip at: a full-scale LFE comes out some 10 dB
over full scale. The engine has no limiter; `auto_gain`
(off by default) lowers the master gain on the first clip, and the master
gain or this option give the headroom by hand.

Before #891 the LFE went to each ear at −3 dB of unity (#156), whatever the
set: 2 to 5 dB *under* one main channel's bass, and 4 dB over it only with
the embedded KEMAR set unequalised.

All that is the LFE's alone: the channel the LFE labels carry, or, in the
cascaded and BRIR renders, the speaker they map to. Any other bed on a
`spatialize: false` speaker (a "fixed bed" speaker, such as a centre kept
out of object panning) is direct too, but plays as before #891: both ears
alike, dry, **full band**, at −3 dB of unity each (constant power), and in
a BRIR room never through its LFE loudspeakers.

## Enabling it

Set the output mode in `~/.config/omniphony/config.yaml`:

```yaml
render:
  binaural:
    output_mode: binaural      # "speaker" (default) restores the VBAP path
    unit_scale_m: 1.0
    hrir_source: saf
    head_tracking:
      osc_address: /gamerotationvector
      format: auto
```

> **mpv host**: `ad_orender` fixes the channel count when the decoder
> initialises, so the binaural mode must be **active at boot** (in the config)
> — toggling it during playback changes the render but not the negotiated
> channel layout. Restart mpv after switching modes.

Everything below is also live-tunable from the **Binaural / Headphones** panel
in Studio and over OSC (addresses listed at the end).

Studio's 3D view follows the path that renders. On the direct path the
objects sit in the listener's cube — no room warp, `unit_scale_m` metres to
the unit, read off a guide on its edge — and the speaker layout is hidden,
since nothing feeds it (Display → *Speaker layout on headphones* keeps it as
a ghosted reference). With *Read positions on a sphere* on (see *Sphere
coordinates* below) the cube gives way to the listener's sphere, and every
source is drawn where it is heard: a sound in the room's front-left corner
at −30° on the sphere. Through the virtual room the user's room is drawn
with its speakers as wireframe cubes: the virtual speakers the cascade
convolves, metered. A measured room replaces the user's room: its
loudspeakers are wireframe cubes at their measured positions in metres,
in the room's own colour, inside the box the file states (`RoomCornerA`,
`RoomCornerB`) or, without one, a box around the loudspeakers. That box
is also the room the render pans in — the set's loudspeakers are placed
in it as fractions and the objects are warped into it, so an object is
panned among them in the room's own metric, not the user's room ratio
(#803); the room panel shows the measured room's dimensions, read-only,
and says when the box is an estimate rather than the file's. A set that
does not fit the speaker stage is flagged in the HRTF group and the view
stays on the layout that renders. A badge at the bottom left of the
view names the path and the set in force, and says *fallback* with the
reason when what renders is not what was asked for. On the two HRTF paths, while the early reflections
are on, the listening room they mirror sources in is drawn as a dashed box
around the listener, in metres at the distance scale, with its dimensions
— the room in use, grown to hold the scene when the configured one is
smaller.

## Configuration reference (`render.binaural`)

| Key | Default | Meaning |
|---|---|---|
| `output_mode` | `speaker` | `binaural` enables the headphone stage |
| `unit_scale_m` | `1.0` | metres per ADM unit — isotropic distance scale (the anisotropic `room_ratio` is deliberately not used here) |
| `head_radius_m` | `0.0875` | effective head radius (half the inter-ear distance) for the Woodworth ITD model; fit it to the listener (clamped 0.05–0.15) |
| `hrir_source` | `saf` | `saf`/`kemar` (embedded measured KEMAR), `synthetic` (analytic head shadow), `sofa` (personalised set, needs the `sofa` build feature), `brir` (a measured room, see *Room responses* below; same build feature) |
| `hrtf_sofa_path` | — | SOFA file used when `hrir_source: sofa`; kept while another source is selected, and reopened by a bare `sofa` |
| `brir_sofa_path` | — | SOFA room-response file used when `hrir_source: brir`; kept while another source is selected, and reopened by a bare `brir` |
| `brir_head_tracking` | — | keep every measured head orientation of the BRIR resident. Unset: follows head tracking (orientations are loaded while it is in use: `head_tracking.osc_address` set with the `osc` source, or the `nx` or `sony` source; a single one otherwise) |
| `brir_max_length_s` | `2.0` | longest response kept, seconds (`0` = whole responses) |
| `brir_tail_floor_db` | `60` | decibels below a response's total energy at which its tail is cut |
| `brir_room_level_db` | `0` | level of the room against the direct sound, decibels (−30 to +6): what each ear receives more than 2.7 ms after its direct sound is scaled by this much above 150 Hz, the bass kept. `0` plays the room as measured; see *Room level* under *Room responses* |
| `head_tracking.osc_address` | — | OSC address carrying the orientation (empty disables tracking) |
| `head_tracking.format` | `auto` | `auto` / `quat` / `rotvec` / `euler` |
| `head_tracking.source` | `osc` | `osc` (the address above), `nx` or `sony` (tracker hardware through the `omniphony-tracker` helper, which the engine starts while one of them is selected with the binaural output; OSC poses are then ignored). A value this build does not know is kept in the file until a source is chosen. Saved with the Save button, like every render setting |
| `head_tracking.sony_port` | `4243` | UDP port of the Sony Head Tracker app (`sony` source); a stored value out of [1, 65535] is brought into it |
| `reflections.enabled` | `false` | shoebox early reflections (externalization). They leave the bass to the direct sound: their sum goes through a 150 Hz high-pass, without which each reflection, a copy of the direct sound a few milliseconds late, carved comb notches into the bass (11 dB at 63 Hz in the default room) |
| `reflections.room_width_m` | `4.0` | room extent, x (clamped 1–20 m). The three extents are minimums: the room grows to contain the scene (see *Scale* below) |
| `reflections.room_depth_m` | `5.0` | room extent, y |
| `reflections.room_height_m` | `2.7` | room extent, z |
| `reflections.level` | `0.5` | per-reflection wall gain (0–1) |
| `reflections.wall_cutoff_hz` | `6000` | high-frequency cutoff of the walls (1000–20000; 20000 = none). Each reflection is low-passed here, combined with the air absorption over its own image path |
| `reverb.enabled` | `false` | late-reverb tail (stereo FDN) |
| `reverb.level` | `0.25` | reverb return level (0–1) |
| `reverb.rt60_s` | `0.35` | broadband decay time (s) — living-room-ish, not a hall |
| `reverb.predelay_ms` | `20` | gap between direct sound and tail start |
| `reverb.size` | `1.0` | scale on the network's delay lines (0.5–2): smaller is a denser, smaller-sounding room, larger a sparser, bigger one; the decay time stays `rt60_s` |
| `reverb.rt60_low_ratio` | `1.0` | decay time below ~250 Hz as a ratio of `rt60_s` (0.25–4): above 1 the bass lingers (hard walls), below 1 it dies first |
| `reverb.rt60_high_ratio` | `1.0` | decay time above ~4 kHz as a ratio of `rt60_s` (0.25–4): below 1 the treble dies first (air, soft furnishings), on top of the network's fixed wall damping |
| `air_absorption` | `true` | distance low-pass on the direct path (HF dies with distance — true outdoors too) |
| `diffuse_field_eq` | `true` | divide the HRIR set by its own diffuse-field response (third-octave smoothed, ±12 dB, 40 Hz–16 kHz) at build time: removes the measured head's tonal signature, keeps every interaural difference. The bass is equalised with the rest, within the ±12 dB bound and what a short kernel can hold: the built-in KEMAR set comes out flat from 40 Hz up, while a set measured with little bass (some SOFA files) keeps part of its roll-off. On by default: without it a measured set keeps the bass tilt its level normalisation gives it (KEMAR: about 8 dB under the 2–12 kHz average) |
| `sphere_coordinates` | `false` | read room coordinates on the listener's sphere rather than in the room cube: the room's corners are heard where a layout's speakers stand (see *Sphere coordinates* below). Direct path only |

## Sphere coordinates

An object's position is a point of the room: a cube, whose corners and wall
centres are where a layout's speakers stand (`L` is the front-left corner,
the top front pair the two upper front corners). The direct path reads the
direction straight off that point, and a cube's directions are not a
layout's: the front corners are at ±45° where `L`/`R` stand at ±30°, and a
top corner is 35° up where the top speakers stand at 45°. On speakers that
does not matter, since the object is panned between the speakers wherever
they really are. On headphones the direction is what is heard.

`sphere_coordinates: true` reads the position on the listener's sphere
instead, so that each place a speaker takes in the room is heard at that
speaker's nominal angle:

| Place in the room | Cube reading | Sphere reading |
|---|---|---|
| Front centre `(0, 1, 0)` | 0° | 0° |
| Front corners `(±1, 1, 0)` (`L`/`R`) | ±45° | ±30° |
| Side wall, front half `(±1, 0.5, 0)` (`Lw`/`Rw`) | ±63° | ±60° |
| Side walls `(±1, 0, 0)` (`Ls`/`Rs` of a 7.x) | ±90° | ±90° |
| Rear corners `(±1, −1, 0)` (`Lb`/`Rb`) | ±135° | ±135° |
| Top front corners `(±1, 1, 1)` | ±45°, 35° up | ±45°, 45° up |
| Top sides `(±1, 0, 1)` | ±90°, 45° up | ±90°, 45° up |
| Top rear corners `(±1, −1, 1)` | ±135°, 35° up | ±135°, 45° up |
| Ceiling centre `(0, 0, 1)` | overhead | overhead |

Between those places the reading is continuous:

- **Azimuth** runs linearly along each half-wall, between the front centre,
  the front corner, the side wall's centre, the rear corner and the rear
  centre. The front corner is at 30° at ear level and widens to 45° at the
  ceiling (and at the floor), linearly with the height.
- **Elevation** is the height over the horizontal reach `max(|x|, |y|)`
  rather than over the horizontal radius, so the whole ceiling edge is 45°
  up, corners included, and the ceiling is read from 45° to overhead.
- **Distance** is unchanged: the cues already measure it against the room's
  surface (see *Distance* under the usage tips), where every point of the
  surface is at one unit. A source keeps its bearing as it moves along a
  line through the listener.

It applies to every position the direct path renders: objects, the object
test, and fixed channels placed in the room (the Room placement, or a
cartesian Manual entry), which then agree with the objects around them. A
fixed channel placed by angle (the Sphere placement, the default on
headphones, or a polar Manual entry) stays on its angle: it is stored as the
room position the reading hears there, which also puts it on the room's
surface, at the same distance as every other speaker of the layout (as a
plain direction the cues read `C` at 1 unit and `L` at 0.87).

The virtual room and a room response (BRIR) are not affected: they pan
through the speaker stage, and keep the room model. Speaker output never
reads a direction off a position and is not affected either.

The anchors are the renderer's nominal angle table, the one the Sphere
placement uses (ITU-R BS.2051 where it names the position). They are
constants of `omniphony_geometry` (`SPHERE_FRONT_CORNER_DEG` and its
siblings, with `sphere_reading` and its inverse).

To compare the two readings by ear, play a speaker check that places one
sound at each speaker position of a 7.1.4 and switch the option while it
runs: the switch takes effect on the next block. In Studio it is *Read
positions on a sphere*, in the Distance group of the Binaural tab, shown
while the headphone mode is the direct one; the 3D view then draws the
listener's sphere in place of the cube, with every source where it is heard,
and the object list's polar readout, the channel editor's and its gizmo
follow the same reading (the cartesian columns stay the room position).

## Head tracking

`head_tracking.source` says where poses come from. `osc` (the default) is
described below. `nx` (Waves Nx Head Tracker) and `sony` (Sony's Head Tracker
app) are read by the `omniphony-tracker` helper, which the engine starts,
restarts and stops itself while one of them is selected with the binaural
output, and whose state it publishes as `binaural.tracking.helper`. Under
them OSC poses are ignored, and a recenter or calibration step is refused
(answered `not_applied`) until the helper has sent a pose. The helper is found where it is
installed (next to the executable, next to the engine library, the
folder of `$ORENDER_LIBRARY`, the per-user engine directory, then
`PATH`) or at the full path in the environment variable
`ORENDER_TRACKER_HELPER`; there is no setting for it (see the
[control contract](../docs/osc-control-contract.md#tracker-helper)).
Changing the source, the OSC
address under `osc` or the Sony port under `sony` returns the head to the
front unless the pose was set by hand.

Any app or device that sends an orientation over OSC works; the address and
format are free. The reference setup is the Android app **Sensors2OSC** with
the phone strapped to the headband:

1. In Sensors2OSC, enable the **Game Rotation Vector** sensor — *not* the
   plain Rotation Vector. The standard sensor fuses the magnetometer, whose
   filtering adds 20–50 ms of latency and drifts near magnets (headphone
   drivers qualify). Game Rotation Vector is gyro+accelerometer only and
   tracks with no perceptible lag.
2. Open the renderer's OSC port to the network: it listens on loopback
   only by default. Set `render.osc_bind: 0.0.0.0` in the config (or pass
   `--osc-bind 0.0.0.0`). A remote sender can then drive the live controls,
   head tracking included, but never the ones that touch files or the
   process (see `OSC_PROTOCOL.md`, *Listening address*).
3. Point the app at the renderer's OSC port (default `9000`) and set
   `head_tracking.osc_address: /gamerotationvector` (`format: auto` handles
   the 4/5-float quaternion payload).
4. If the renderer sees nothing while `tcpdump` does, check `osc_bind`, then
   the host firewall: incoming UDP on the OSC port must be allowed.
5. Put the headphones on, look at the screen, press **Recenter** (Studio
   panel or `/omniphony/control/head/recenter`). That direction becomes
   "front".
6. If the scene rotates the wrong way, toggle **Invert rotation**.
7. If it rotates about the wrong axis — the phone is strapped on in some
   other orientation than "screen up, top forward" — run the **axis
   calibration** (Studio button **Calibrate axes**, or
   `/omniphony/control/head/calibrate` with `front`, `left`, `up`): look
   straight ahead and press, turn your head to the **left** and press, look
   **up** and press. The turn gives the head's up axis in the sensor's frame,
   the nod its right axis, and the result is stored next to the recenter
   reference (`axes_quat`). `reset` forgets it. Three poses because a turn
   alone cannot tell which horizontal direction is ahead, and this way
   nothing is assumed about how the sensor is mounted.

`smoothing` (0–0.99, default 0.2) trades a little latency for pose stability.
It is a time constant, defined for a 30 Hz source: a 100 Hz tracker settles in
the same milliseconds for the same value, not three times slower;
with Game Rotation Vector you can usually lower it.

### Other sources

The setup above uses a phone, but any OSC orientation source works. For the
**Waves Nx Head Tracker** (Bluetooth LE, Linux/BlueZ) there is a small Rust
CLI — **[`nxosc`](https://github.com/mgth/nx-tracker-osc)** — that decodes the
tracker and emits the same `/gamerotationvector` feed, so it drops straight
into the steps above in place of Sensors2OSC:

```sh
nxosc run --profile omniphony --osc-address /gamerotationvector --osc-target 127.0.0.1:9000
```

Keep `head_tracking.osc_address: /gamerotationvector` and `format: auto`.
`nxosc` also has a `--profile scenerotator` mode to drive an IEM SceneRotator
directly instead.

## Room responses (BRIR)

A **binaural room impulse response** set is a measured listening room:
for each loudspeaker of a real array and each orientation of a dummy head,
the response at the two ears — propagation, interaural delay, early
reflections and tail included. Selecting one as the HRIR source
(`hrir_source: brir` + `brir_sofa_path`, or `brir:<path>` over OSC) renders
the programme through that room instead of the HRTF stage's synthetic one.

```yaml
render:
  binaural:
    output_mode: binaural
    hrir_source: brir
    brir_sofa_path: /path/to/room.sofa
```

How it renders:

- **The virtual-speaker path is implied, on the set's own loudspeakers.** A
  room response only knows its loudspeakers, so the programme is first mixed
  onto them as a virtual room (the cascaded mode, whatever `mode` says), then
  each one is convolved with the pair measured from it. The layout is the
  file's (#777), placed in the measured room (see *Enabling it*
  above), not the app's speaker layout: that one is kept but unused, and its
  per-speaker gain, mute, delay and bands do not apply. Each loudspeaker
  within 20° of a standard position takes that position's label, so a channel
  whose label matches is routed to it directly, without panning: a 7.1.4
  stream on a BRIR measured on a 7.1.4 array reaches the ears exactly as the
  measurement did.
- **Nothing else is added**: no ITD model, air absorption, reflections or
  reverb — they are in the measurement. The LFE keeps its direct feed to
  both ears, low-passed and at `binaural_lfe_gain_db` like the HRTF path's,
  referenced to unity (the set is normalised to unit direct-sound energy,
  the engine's scale for a loudspeaker): the mains carry their measured
  room's bass, modes and all, so in a BRIR room the LFE's balance with them
  is the room's. So is its timing: the direct feed is in step with the
  loudspeakers' direct sound, and where their own bass comes after it (it
  peaks 17 ms later at 40–80 Hz and 5 ms later at 60–120 Hz on System G) the
  two add up in one band and cancel in another. A 22.2 room plays the LFE
  through its measured LFE loudspeakers, low-passed and leveled the same way.
  Another direct bus (a fixed bed speaker) goes to both ears dry, at constant
  power.
- **Room level** (`brir_room_level_db`, default `0`): a measured listening
  room is wetter than the synthetic one. The direct-to-reverberant ratio of
  the centre loudspeaker, direct sound taken as the first 2.7 ms, is 4.4 dB
  in the IoSR listening room and 7.7 dB in BBC R&D's System G room, against
  16.8 dB for the HRTF stage's default reflections and 10.7 dB at their
  maximum. Most of that room is early reflections (2.7–50 ms; C50 is over
  20 dB in both), which colour dialogue and blur it (#891), so cutting the
  tail (`brir_tail_floor_db`) does not dry it. The room level scales, per
  ear, everything after the direct sound (a 1 ms crossfade 2.7 ms past its
  onset) above 150 Hz: the room is high-passed with a second-order
  Butterworth run forward and backward (zero phase, the Linkwitz-Riley
  magnitude) and that part is scaled, so the room's gain is real at every
  frequency and goes monotonically from unity in the bass to the set level
  over the octave or so around 150 Hz (at −6 dB, −0.75 dB at 100 Hz),
  without a notch. Zero phase because nothing else may turn: in the bass
  the direct sound and the room are one sum at the ear (a period of 100 Hz
  is longer than the direct-sound window), and the LFE is fed to both ears
  beside the convolved loudspeakers. A causal split puts an allpass phase on
  the room or on the whole response and changes that bass by several
  decibels at any level but zero; here a level a hair from zero is a hair
  from the measurement, and the response's bass and the direct sound's
  treble are as measured. The price is that the room's bass, smoothed by
  the backward pass, starts a few milliseconds early, inside the
  direct-sound window: shorter than a period at those frequencies, and some
  30 dB below the direct sound in the measured sets. The LFE's own
  level (`binaural_lfe_gain_db`) is untouched by it: the room level leaves
  the bass at unity, where the LFE and the mains' bass meet. The set
  keeps the normalisation of the measurement. −6 dB brings the centre's
  ratio to 9.5 dB (IoSR) and 13.1 dB (System G), −12 dB to 13.4 and
  17.5 dB. It is applied once, when
  the set loads: a change reloads it, and it costs nothing per sample.
- **Head tracking** selects, per loudspeaker, the response measured at the
  head orientation nearest to the tracked one (yaw and pitch; the sets
  measure yaw), blended over a few milliseconds. The first 19 ms of the
  response — the direct sound and the earliest reflections — turn at once;
  what lies further into the response is computed ahead on larger blocks
  and follows later, never later than it lies into the response (within
  19 ms for reflections up to 83 ms in, 83 ms up to 0.34 s, 0.34 s for the
  tail beyond). Without a tracking address only the orientation nearest
  straight ahead is loaded: the memory difference is the whole set versus
  one orientation of it (a 12-loudspeaker set at 2° steps over 360° and
  half a second of response is some 400 MB resident with tracking, a few MB
  without).
- **Latency**: the convolution adds 127 samples (2.6 ms at 48 kHz) to the
  wait for the LFE's low-pass (4.0 ms, as on the HRTF paths), both
  reported to the host with the crossover's for A/V sync. Only the head of
  a response is convolved on blocks that short; the tail runs on blocks of
  512, 2048 and 8192 samples placed late enough in the response to cost no
  latency, their work spread over the short blocks in between, so a long
  room costs little more than a short one (a 2 s response about 1.7 times a
  quarter-second one).
- **Conventions**: `MultiSpeakerBRIR` (loudspeakers × head orientations, the
  BBC and Huddersfield databases), and the one-loudspeaker conventions
  (`SingleRoomSRIR`, `SingleRoomDRIR`, or a `SimpleFreeFieldHRIR` carrying
  room-length responses as the ASH Toolset exports) where each measured
  source position becomes a loudspeaker. Every loudspeaker must have been
  measured at every kept orientation. Responses are resampled to the engine
  rate and normalised to unit mean direct-sound energy — the HRIR scale — so
  switching between an HRTF and a BRIR keeps the level.
- **While the file loads, or if it cannot be read**, the virtual room is
  binauralised by the HRTF stage on the embedded KEMAR set instead, and the
  load status (file, shape, or the error) is published to the control
  surface. A room already playing plays on while another one loads, and is
  given up if that one cannot be read: what is heard is what the status says.
- **What still applies**: the head tracking, the headphone ear gains and the
  BRIR options above. The diffuse-field EQ, head radius, update lattice,
  distance scale, air absorption, reflections and reverb shape the HRTF
  stage, which a room response bypasses; Studio does not show them for a
  room, and lists the room source under the virtual-room output mode only:
  choosing the direct headphone mode over a room brings the source back to
  KEMAR, and the room's file is kept (`brir_sofa_path`) for the next time
  the room is chosen. The state snapshot's `binaural.modeEffective` says
  which path renders.

### Where to get one

- **BBC R&D listening room** ([bbcrd-brirs](https://github.com/bbc/bbcrd-brirs),
  CC BY-SA 4.0): a Neumann KU100 in an ITU-R BS.1116 room, 32 loudspeakers
  covering every ITU-R BS.2051 layout, 180 head orientations at 2°, 48 kHz.
  One `MultiSpeakerBRIR` file per BS.2051 system at
  <https://data.bbcarp.org.uk/bbcrd-brirs/sofa/>: `bbcrdlr_systemG.sofa`
  (4+9+0: 0, ±30, ±45, ±90, ±135° at ear height, ±45 and ±110° at 40° up —
  every 7.1.4 position and more, 274 MB) is the one for a 7.1.4 or 9.1.4
  layout; `systemD` (4+5+0, 190 MB) for 5.1.4, `systemB` (0+5+0) for 5.1,
  `all_speakers` (674 MB) for anything else. Loaded with head tracking it
  holds about 280 MB of responses (0.33 s each after the tail cut), 1.6 MB
  without; the reader needs about 1.1 GB while parsing the file.
- **IoSR listening room** ([IoSR_ListeningRoom_BRIRs](https://github.com/IoSR-Surrey/IoSR_ListeningRoom_BRIRs),
  CC BY 4.0): 24 loudspeakers in the 22.2 positions, head orientations at
  2.5°, one 1.5 GB `MultiSpeakerBRIR`.
- **ASH Toolset** ([ASH-Toolset](https://github.com/ShanonPearce/ASH-Toolset),
  AGPL-3.0): exports a set for the directions you choose from its measured
  rooms, as `SimpleFreeFieldHRIR`/`GeneralFIR` carrying room-length
  responses — the per-direction shape above.
- The University of Salford's SBSBRIR (12 loudspeakers at ear height) and
  the Huddersfield 360° concert-hall set (one source on stage) are not
  layouts: the first has no height layer, the second one loudspeaker.

## Usage tips

- **The room is YOUR room, not the scene's.** The reflections and the reverb
  tail model the *listening* room — a constant, small, dry space, exactly like
  the room around a loudspeaker setup. The mix's own acoustics (outdoor
  ambience, cathedral reverb…) are in the content and pass through untouched;
  the brain factors the constant listening-room signature out, and
  externalization actually works best when that signature plausibly matches
  the room you are sitting in. So: keep RT60 short and the levels modest, and
  set the room dimensions roughly to your actual room.
- **Externalization / "inside the head" feeling**: driven by the
  direct-to-reverberant ratio. The late tail (`reverb.*`) does most of the
  work, the early reflections add the room's geometry. Adjust **Reverb
  level** and **Reflection level** by ear — too high colours dialogue and
  sounds echoey, too low collapses back into the head.
- **Tail character**: `reverb.size` sets how big the tail *sounds* at a
  given RT60 (denser and smaller below 1, sparser and larger above), and
  the two band ratios how it decays by band — a real room keeps its bass
  longer than its treble, so a bass ratio a little above 1 and a treble
  ratio below 1 (say 1.5 and 0.5) read as more natural than a flat decay.
  All three are live in the **Late reverb** block of the panel.
- **Distance**: past ~1 m the brain judges distance mostly from the
  direct/reverb ratio, not loudness. The direct sound keeps its authored
  level at any distance (there is no 1/d on it — the mixer set that level),
  so the renderer moves the ratio from the other side: the reverb send grows
  in proportion to the distance (unity at 1.5 m, capped at 6 m) and each
  early reflection is levelled relative to the direct sound
  (`d_source / d_image`), exactly as if the direct had fallen as 1/d and
  been brought back up. Raising `unit_scale_m` therefore makes far objects
  genuinely *sound* far without making them quieter. Air absorption adds
  the matching "far sounds dull" high-frequency roll-off (bypassed within
  3 m, ~14 kHz cutoff at 10 m, ~5 kHz at 30 m).
  These cues measure distance against the room cube's surface, not as a
  straight-line radius: every point of the surface is at 1 unit, so a
  layout's speakers, which sit on it, are equidistant as in a real room (a
  7.1.4's corners would otherwise be √2 and √3 farther than its centre and
  get up to 5 dB more reverb). Only sources inside or beyond the cube read
  as nearer or farther. Direction (HRIR and ITD) is unaffected.
- **Scale**: `unit_scale_m` sets how far "1 ADM unit" is in metres. At the
  default 1.0 the far wall of the mix is one metre from your nose — try 3–4
  for a room-sized stage. The reflection room grows on its own to contain
  the scene, with 0.35 m between the scene and every side wall and the
  ceiling: it is scaled *uniformly*, keeping its proportions, until the
  scene fits or its longest side reaches 20 m, and only then are the sides
  still too short raised one by one (the default 4 × 5 × 2.7 m holds the
  scene as it is at a scale of 1 and becomes 6.7 × 8.4 × 4.55 m at a scale
  of 3). Flooring each side on its own made a cube of most rooms, and a
  cube puts the side walls', floor's and ceiling's echoes on one delay. The
  dimensions you set are a minimum — a room smaller than the scene it holds
  has no physical reading. The listener is centred across the room, with
  their ears 1.2 m above the floor whatever the scale (lower in a room
  under 2.7 m high, never at mid-height): the room grows upwards, the floor
  bounce stays an early reflection, and the floor and ceiling echoes of a
  source at ear height do not coincide. The floor is not lowered for the
  bottom half of the scene, so a source more than about 1.15 m below the
  ears is lifted to the floor. Past the 20 m cap the image-source
  model pulls a source that sits outside the room back inside before
  mirroring it, which keeps the geometry valid but puts the reflections
  where the wall is, not where the object is.
- **ITD fit**: `head_radius_m` defaults to a KEMAR-ish 8.75 cm. If
  localisation feels smeared, measure ear-to-ear width and set half of it.
- **HRTF**: the embedded measured KEMAR (`saf`) is the best generic default —
  but generic HRTFs rarely deliver elevation: the up/down cues are spectral
  notches carved by *your* pinna, the most individual part of spatial
  hearing. If elevation feels flat or the image sits too high, go HRTF
  shopping: the **Browse…** button next to the HRTF select opens the
  sofacoustics.org database (HUTUBS has 96 measured subjects under
  `database/hutubs/` — try the `*_HRIRs_measured.sofa` files of a dozen
  subjects and keep the best match). A click downloads and activates the
  file live. `synthetic` is the no-measured-HRTF baseline (analytic head
  shadow, no pinna colouration) — useful as an A/B reference.
  SOFA support is compiled into liborender and `orender` by default (`sofa`
  feature of each).
- **Bass of a SOFA set**: most measured sets lose their bass in the data,
  because the measurement loudspeakers roll off (3D3A falls about 17 dB
  from 100 Hz down to 25 Hz, ARI 15 to 25 dB below 200 Hz), and the
  128-tap kernels (at 48 kHz) would spread that slope up to about 250 Hz:
  a high-pass on every source. When a set is loaded from a SOFA file, every
  response is therefore given one bass level below 150 Hz, the same for
  every direction and both ears (the set's mean over 150–300 Hz), and
  fades back to its own magnitude between 150 and 300 Hz. Above 300 Hz
  nothing changes. A set whose authors already extended the bass (3D3A's
  `*_HRIRs_lfc.sofa`) stays within about 2 dB of its data. A set short of
  bass well above 300 Hz (ARI) is only partly mended: the band its level
  is taken from is short too. This assumes the far field, where the bass
  of either ear is the same from every direction: a set measured closer
  than 0.5 m keeps its bass as measured, since a lateral source that near
  still has a level difference between the ears in the bass. The embedded
  KEMAR set is not touched; its bass is flat and the same in every
  direction.
- **Head-tracking reaction latency under mpv**: rendered audio waits in mpv's
  output queue, so rotation is only audible once that queue drains. Set
  `audio-buffer=0.05` in `mpv.conf` (default is 0.2 s) to cut the dominant
  term. The Studio 3D head has its own low-latency pose channel and is not
  affected by the audio buffer.
- The output is plain stereo FL/FR — no special player-side configuration
  beyond a stereo sink.

## HRTF data licensing

The SOFA *format* is an open AES standard; the *data* is not uniformly
licensed — sofacoustics.org aggregates databases that each keep their own
terms (HUTUBS is CC BY 4.0; some Aachen/ITA sets are CC BY-NC-SA; some files
carry no license at all). Accordingly:

- Omniphony never redistributes SOFA data: the browser downloads straight
  from sofacoustics.org to your machine, on demand, with a local cache (the
  app is just a user agent, like a web browser).
- Each file's embedded `GLOBAL:License` / `AuthorContact` / `Organization`
  attributes are read after download and shown in the browser (local list and
  post-download status); non-commercial or missing licenses are flagged in
  amber. A missing license legally means all rights reserved — contact the
  author before anything beyond private listening.
- The only bundled HRTF data is the embedded SAF KEMAR set (ISC license).
- If you redistribute downloaded files yourself, the file's own license
  applies to you — prefer CC BY / CC0 databases (e.g. HUTUBS).

## OSC control surface

| Address | Args | Meaning |
|---|---|---|
| `/omniphony/control/output_mode` | `s: speaker\|binaural` | select the output stage |
| `/omniphony/control/binaural/hrir_source` | `s: synthetic\|saf\|sofa:<path>\|brir:<path>` | HRIR set, or a room response (see *Room responses*); a bare `sofa` / `brir` reopens the file last named for it |
| `/omniphony/control/binaural/brir/head_tracking` | `s: auto` or `i\|f` (bool) | which head orientations of a BRIR stay resident: `auto` follows the tracking address, true = all, false = front only |
| `/omniphony/control/binaural/brir/max_length` | `f` (s) | longest response kept (0 = whole) |
| `/omniphony/control/binaural/brir/tail_floor` | `f` (dB) | tail cut, decibels below the response's total energy |
| `/omniphony/control/binaural/unit_scale` | `f` (m/unit) | distance scale |
| `/omniphony/control/binaural/head_radius` | `f` (m) | ITD head radius |
| `/omniphony/control/binaural/reflections/enabled` | `i\|f` (bool) | reflections on/off |
| `/omniphony/control/binaural/reflections/level` | `f` (0–1) | reflection gain |
| `/omniphony/control/binaural/reflections/room_width` | `f` (m) | room x |
| `/omniphony/control/binaural/reflections/room_depth` | `f` (m) | room y |
| `/omniphony/control/binaural/reflections/room_height` | `f` (m) | room z |
| `/omniphony/control/binaural/reflections/wall_cutoff` | `f` (Hz) | wall high-frequency cutoff |
| `/omniphony/control/binaural/reverb/enabled` | `i\|f` (bool) | late tail on/off |
| `/omniphony/control/binaural/reverb/level` | `f` (0–1) | reverb return level |
| `/omniphony/control/binaural/reverb/rt60` | `f` (s) | decay time |
| `/omniphony/control/binaural/reverb/predelay` | `f` (ms) | pre-delay |
| `/omniphony/control/binaural/reverb/size` | `f` (0.5–2) | delay-line length scale |
| `/omniphony/control/binaural/reverb/rt60_low_ratio` | `f` (0.25–4) | bass decay, as a ratio of RT60 |
| `/omniphony/control/binaural/reverb/rt60_high_ratio` | `f` (0.25–4) | treble decay, as a ratio of RT60 |
| `/omniphony/control/binaural/air_absorption` | `i\|f` (bool) | distance HF roll-off |
| `/omniphony/control/binaural/diffuse_field_eq` | `i\|f` (bool) | diffuse-field equalisation of the HRIR set |
| `/omniphony/control/binaural/sphere_coordinates` | `i\|f` (bool) | read room coordinates on the listener's sphere (direct path) |
| `/omniphony/control/head/orientation` | `fff` (euler) | set pose directly |
| `/omniphony/control/head/quat` | `ffff` | set pose directly |
| `/omniphony/control/head/recenter` | — | current orientation becomes "front" |
| `/omniphony/control/head/calibrate` | `s: front\|left\|up\|reset` | three-pose sensor axis calibration (`front` also recenters) |
| `/omniphony/control/head/tracking/address` | `s` | tracking OSC address ("" disables) |
| `/omniphony/control/head/tracking/format` | `s` | `auto\|quat\|rotvec\|euler` |
| `/omniphony/control/head/tracking/smoothing` | `f` (0–0.99) | pose smoothing |
| `/omniphony/control/head/tracking/invert` | `i` (bool) | mirror the rotation |
| `/omniphony/control/head/tracking/source` | `s` | `osc\|nx\|sony` |
| `/omniphony/control/head/tracking/sony_port` | `i` (1–65535) | Sony Head Tracker app port |

State broadcast: the `binaural` object inside `/omniphony/state/renderer`
(10 Hz when the pose moves) — including `reflections.roomEffectiveM`, the
listening room the reflections mirror sources in (the configured extents
grown to hold the scene, see *Scale* above), `brir.loaded.emittersM`,
`roomCornersM` and `roomType` (a resident set's loudspeakers in metres
around the listener, renderer frame, and its room when the file states
one), `brir.room` while the render pans onto those loudspeakers (the
measured room it pans in: `boxM`, `estimated` when the box is derived
from the loudspeakers rather than the file, and `ratio` in the shape of
`roomRatio`, `scaleM` being the metres to one unit),
`hrirEffective`, the set actually being convolved, and `hrirError`: when a SOFA file cannot be loaded the
renderer falls back to the embedded KEMAR set, and these two say so
(`hrirSource` keeps the request) — plus a dedicated lightweight
`/omniphony/state/head_pose` (`ffff` = w x y z, ~30 Hz) for low-latency pose
consumers such as the Studio 3D head.
