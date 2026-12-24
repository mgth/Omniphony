# Several bridges in one host, one bridge per codec family

A host loads every decoder bridge it is given and routes each stream to one
of them; harletty ships one bridge per codec family. This page is the
design: how bridges are loaded, what the ABI asks of each, how a stream is
routed, and where the evaluation grid comes from. It was accepted as an RFC
(#779) and built in the steps listed under "History".

Paths are under `omniphony-renderer/` unless stated.

## Why

A host used to load exactly one bridge library: `render.bridge_path` named
one file, auto-discovery stopped at the first `*_bridge.{so,dll,dylib}` it
found, and everything downstream held one `FormatBridgeBox`. A bridge
therefore had to decode every format a user might play, and harletty
shipped a single library with every codec family in it, although it already
built each family as its own crate.

The loader also had a latent bug: `BridgeLibRef::load_from_file` went
through abi_stable's `RootModule::load_from`, which caches the first root
module it loads for the whole process (`declare_root_module_statics!`), so a
later load of a different path returned the first module while the version
check read the new file's header. A CLI restart from a config whose
`bridge_path` changed, or mpv creating a second engine with another bridge,
kept decoding with the old bridge.

## Overview

1. **The host loads every configured bridge** and routes each stream to one
   of them. A `BridgeSet` in `orender_engine` owns the bridges and answers
   the rest of the host as a single bridge would. `Engine` holds it in a
   `LoadedBridge`, next to the loaded libraries (`BridgeLibs`); the CLI
   renderer (`orender render`) and liborender (mpv) both build theirs
   through `Engine::from_host`, and `FramePipeline` consumes the frames the
   set decodes.
2. **Each bridge says which packets it decodes** through a `probe` entry in
   its root module, and which `input_codec` names it answers to. Detection
   stays in the plugins: the host knows no sync word.
3. **harletty ships one bridge per codec family**: `harletty_dolby_bridge`,
   `harletty_dts_bridge`, `harletty_iamf_bridge`. The combined
   `harletty_bridge` library is no longer built.

### Loading

- Each library is opened with `lib_header_from_path(path)?.init_root_module()`
  (`load_bridge_library`), which checks the version and the layout as
  `load_from` does but keeps the root module in that library's own header,
  not in abi_stable's process-wide slot. The same file opened again is the
  same library, whose header returns the module it already holds; a
  different file is really loaded. The host keeps no map of its own.
- **Config**: `render.bridge_paths: [path, …]`. A `render.bridge_path` is
  read as a one-element list. Save writes one bridge as `bridge_path`, which
  every build reads, and several as `bridge_paths` (and no `bridge_path`).
  No key moved, so `CONFIG_SCHEMA_VERSION` did not change: an older build
  keeps `bridge_paths` through a save as an unknown key (`extra`) and
  auto-discovers its own bridge meanwhile. The list changes what the engine
  decodes, so it is saved only through Save, as `bridge_path` is
  (`docs/persistence-policy.md`).
- **CLI**: `--bridge-path` is repeatable. `ORENDER_BRIDGE_FILE` accepts a
  list in the platform's path-list syntax (`:` or `;`).
- **Auto-discovery** (no paths configured) loads **every** bridge in the first
  discovery folder that holds at least one **usable** bridge, sorted by file
  name. A candidate is usable when its header passes the version and layout
  check; the refused ones are reported with the others, and a folder that
  only holds refused candidates (a leftover 0.5 `libharletty_bridge` next to
  the executable) does not stop the search. It does not merge folders: a
  stale per-user bridge must not be added to the system ones. The folders and
  their order are unchanged.
- **The combined library's path**: a configured path (config, CLI,
  `ORENDER_BRIDGE_FILE`, mpv's `ad-orender-bridge-path`) whose file name is
  the combined harletty library of `bridge_api` 0.5 (`libharletty_bridge.so`,
  `harletty_bridge.dll`, `libharletty_bridge.dylib`) stands for the family
  libraries that replaced it (`CombinedFallback` in
  `orender_engine/src/bridge_loader.rs`): the host loads the
  `harletty_*_bridge` files found in the same folder, whether the old file
  is still there or not, in the old library's place in the load order, and
  logs the substitution. If that folder holds none, the host searches once,
  with a warning: as auto-discovery does (`ORENDER_BRIDGE_FILE`, then the
  discovery folders) for a path from the config, the CLI or mpv, and only
  the discovery folders for one from `ORENDER_BRIDGE_FILE`.
  For a path from the config, the CLI or mpv, the resolved list is
  recorded as unsaved state, so the next Save writes it in place of the old
  path; that includes what the fallback search found when the old path sits
  among other requested paths. When the combined library is all that was
  asked for and no family library is beside it, that is plain
  auto-discovery: the discovered bridges are never recorded, the old path
  is dropped as unsaved state, and the next Save removes it, so later
  starts auto-discover. Auto-discovery records nothing, and that includes
  what `ORENDER_BRIDGE_FILE` resolves, substituted or not.
  This is a transition rule, the only place where the host knows a plugin's
  file name. It was planned to go in the minor release after the one that
  shipped the family libraries; it stays until saved configs no longer name
  the old library, that is until such paths are rewritten on save or a
  release note retires them. Every other path keeps the strict rule: it
  must exist and load. On Windows, a path on a network share (a UNC or
  device path, or a mapped network drive: `sys::trust::is_network_path`),
  the combined library's included, is refused unread, before any
  substitution; a requested one stays in what a Save writes. Elsewhere no
  path is recognised as remote, so a mounted share is treated as a local
  folder.
- **Partial failure**: a bridge that fails to load (missing file, ABI
  mismatch) is reported in `/omniphony/state/render/bridges` and skipped,
  and a missing path stays in what a Save writes; `bridge_error` is set only
  when no bridge loads, as Studio reads it as "no decoder"; the host runs if at
  least one bridge loaded. A leftover `libharletty_bridge.so` from 0.5 in a
  discovery folder is therefore refused by the `bridge_api` version in its
  header and skipped, not fatal.
- **The same family twice**: when two loaded bridges both accept a packet, the
  one earlier in the list wins. This is the documented way to override one
  family with another bridge.

### ABI: `bridge_api` 0.6

The root module has two required entries for this, added in 0.6 (a layout
change, so a minor bump under the policy in `BRIDGE_API.md`, recorded in
`abi-baseline.txt`):

```rust
/// Where, if anywhere, a stream this bridge decodes starts in `data`.
/// Stateless: the host calls it before it creates or picks an instance.
/// For `Iec61937`, `data` is the burst payload and `data_type` the burst
/// type, and only `Claim` at 0 or `None` make sense. For `Raw`, `data` is a
/// window of undecided bytes, which may start mid-frame or end inside a
/// header (see Routing).
pub probe: extern "C" fn(data: RSlice<'_, u8>, transport: RInputTransport, data_type: u8) -> RProbe,

/// The `input_codec` names this bridge decodes ("truehd", "eac3", "dts", …),
/// lower case. The host routes a forced codec by this list.
pub input_codecs: extern "C" fn() -> RVec<RString>,
```

```rust
#[repr(C)]
pub struct RProbe {
    pub verdict: RProbeVerdict,
    /// Claim / Pending: the offset of the frame the stream starts with
    /// (not of its sync word). None: every byte before it is ruled out,
    /// the host need not show them to this bridge again.
    pub offset: u32,
    /// Pending only: how many bytes from `offset` the bridge needs before it
    /// can answer again (a header length, then a frame length once the
    /// header gives it). Must exceed what it was shown; the host does not
    /// call this bridge again until that many bytes are buffered.
    pub needed: u32,
}

#[repr(u8)]
pub enum RProbeVerdict {
    /// A validated stream start at `offset`, by the family's own criteria
    /// (table below), within that family's bounded probe length.
    Claim,
    /// A possible start at `offset` whose header is not complete yet.
    Pending,
    /// No possible start at or after `offset` in `data` so far.
    None,
}
```

The answer is still yes or no, not a confidence score; what it adds is
*where* and *not decidable yet*, which the host needs to route a byte stream
the same way whatever its read sizes.

**What a claim validates** is the family's business, but each family states
its criteria and the most bytes it ever needs from a start, so a stream with
a single header is always claimed within a known distance:

| Family | Claim when | At most |
|---|---|---|
| TrueHD | access-unit header, major sync, `major_sync_info` checksum, which follows the optional `extra_channel_meaning` extension (2 × (n + 1) bytes, n on 4 bits): `Pending` asks for the length the extension declares | 64 bytes |
| E-AC-3 / AC-3 | sync word, valid frame size and rate codes, frame CRC | one frame (4 KiB) |
| DTS core | sync word, valid header fields, the next frame's sync at the declared frame size (its header CRC is optional) | one frame + 4 bytes (16 KiB + 4) |
| DTS-HD substream with no core | substream sync word, header size and fields, header CRC (the frame itself can exceed the buffer) | the substream header (4 KiB) |
| IAMF | IA Sequence Header OBU: OBU header type 31, a well-formed LEB128 `obu_size` of at least the syntax it carries, the optional fields its header flags announce (the extension when `obu_extension_flag` is set: its LEB128 size and that many bytes, before the payload), then the `iamf` code and known primary and additional profiles. Nothing after these fields is required: `obu_size` may extend past them (IAMF 1.1 §3.2), and reserved OBUs may follow before the codec config (§3.3). `Pending` asks for the length the extension declares | 15 bytes without extension; with one, 1 + the two LEB128 fields (up to 8 bytes each) + the declared extension + 6, so at most 23 + `extension_header_size` |

IAMF has no CRC and need not repeat its sequence header, so its criteria are
the sequence header's own fields, not a second sync or the OBUs after it: an
OBU type, a 32-bit code and two constrained profile bytes at fixed places
make a chance match negligible, and the claim never waits on a declared size
or on a following OBU.

Each bound above is the format's own: the longest header its declared
lengths allow, computed from the stream (`Pending.needed`), not a fixed
cap. A candidate whose header has been read to its declared end and does not
validate is not that family's stream: the probe answers `None` past it.
The host's undecided buffer (`MAX_UNDECIDED_RAW`) is a separate, resource
limit: a candidate that declares more than the buffer holds (an IAMF
extension of tens of kilobytes) cannot be confirmed by probing and is
abandoned with a warning, which says nothing about the stream itself. Such a
stream still plays when its codec is named (`input_codec`, as a player does).

`input_codec`, which the host sends from mpv's codec name, is a documented
configure key in `BRIDGE_API.md`, with its accepted values.

`RVbapCartesianDefaults` carries `z_neg_size`, so a bridge's grid hint is
complete (before 0.6 the host filled in 0 below the floor); harletty sends
0, the value it always had in effect.

`FormatBridge` itself did not otherwise change in 0.6. A bridge built for
another minor of `bridge_api` is refused, as the policy requires.

### Routing: `BridgeSet`

```rust
pub struct BridgeSet {
    slots: Vec<Slot>,        // load order: each bridge's instance, probe and input_codecs
    active: usize,           // the bridge that took the last packet
    fed: bool,               // whether `active` took a packet since open or reset
    fed_iec: bool,           // whether that packet was an IEC 61937 burst
    raw: RawRoute,           // Undecided, Locked(bridge) or Probation(fallback)
    forced: Option<usize>,   // the bridge input_codec named, kept across resets
    iec_route: [u8; 256],    // burst type → bridge, unprobed or no bridge
    undecided: Undecided,    // the undecided raw bytes and each bridge's scan
    unrouted: Unrouted,      // bytes no bridge took, for the rate-limited warning
}
```

(Abridged from `orender_engine/src/bridge_set.rs`, which documents each
field.)

- **Raw transport**: raw input is a byte stream, not a packet stream: the
  CLI forwards each read as it comes, so a sync word or header can straddle
  two pushes, and a reader may hand over one byte at a time. With no route
  (and no forced bridge: an `input_codec` naming one makes it the route at
  once), the host keeps the undecided bytes in a bounded buffer
  (`MAX_UNDECIDED_RAW`, 64 KiB, allocated once at load) and routes by
  **stream start**, not by any occurrence of a sync word:
  - **The earliest start wins.** After each push, the host decides as soon as
    some bridge claims an offset `o` and every other bridge has either
    answered at a later offset or ruled out every byte up to `o` (its scan
    position, below, is past `o`); a `Pending` start at or before `o` holds
    the decision. Between claims at the same offset, load order decides.
    A sync word inside another stream's payload (an IAMF prefix can carry
    reserved OBUs whose bytes are arbitrary) lies after that stream's own
    start, so it loses whether it arrives in the same read or a later one.
    Since a probe only claims a validated header and keeps a start pending
    until it can validate it, the decision does not depend on how the bytes
    were split into reads.
  - **Replay**: the chosen bridge receives the buffered bytes from its
    claimed offset in one push, then the live ones. Bytes before it belong
    to no stream and are dropped. Each undecided push adds the bytes it
    drops (those every bridge ruled out, abandoned starts included, or the
    older half of a buffer that filled undecided) to the stream's count of
    input no bridge took, which also counts unclaimed IEC 61937 bursts and
    restarts at `reset`. A rate-limited warning reports it the first time in
    a stream, then whenever it exceeds twice the count last reported; the
    push that decides logs the bytes dropped within it plus those before the
    claimed start.
  - **Bounded work**: each bridge keeps a scan position. A `None` answer
    moves it to the returned offset, so the next probe sees only the new
    bytes plus the bridge's own overlap (at most its longest header). A
    `Pending` answer keeps it at the pending start and says how many bytes it
    `needed`; the host does not call that bridge again until they are
    buffered, so a candidate costs a few calls (header, then frame), each
    presenting at most the family's bound above, not one call per received
    byte. Bytes every bridge has ruled out leave the buffer at once. Each
    received byte is thus presented a bounded number of times per bridge,
    whatever the read size.
  - **Overflow**: only a pending start can hold the buffer. If it reaches
    the bound, pending starts are abandoned, earliest first, until a claim
    settles or room is freed (each bridge's scan position moves past its
    start), with a warning for each, and probing goes on. If the buffer is still full with nothing pending, its first
    half is dropped, counted with the dropped bytes above, and every bridge
    scans again. After a reset, a candidate at a push's first byte that
    reaches the bound is not a start: the held bytes, or that push, go to
    the fallback bridge, with a warning.

  The route then holds until `reset`, as a bridge's own codec lock does.
- **Resume after a seek**: `reset` (which a seek issues) resets the bridges
  but keeps the last route as the **fallback**, without locking it: until a
  bridge claims a start again, the stream is on probation. Each push
  is probed **at its first byte only**:
  - a `Claim` at offset 0 locks the route there: the fallback bridge itself
    (TrueHD at its next major sync) or another one (a new stream starting
    on the read that follows the reset, as the next file in a continuous
    pipe does);
  - `None` at 0: the push goes to the fallback bridge at once, and the next
    push is probed again;
  - `Pending` at 0: the push is **held**, with the next ones appended, until
    the candidate is decided (within its family's bound): `Claim` locks the
    route there and the held bytes go to that bridge; `None` sends the held
    bytes to the fallback bridge. Either way every byte is delivered once,
    in order, to one bridge.

  This is what harletty's combined router did on its own before the split:
  it sniffed only the start of a packet, sent a sync-less packet after a
  reset to IAMF while its sequence was still configured (temporal units
  carry no header to probe) and otherwise to TrueHD, and kept sniffing
  until a sync locked the codec. Probing only the first byte keeps a sync-like pattern inside the
  resumed stream's payload from pulling it to another bridge. A resumed IAMF
  stream stays on probation; the cost is one probe at the
  first byte of each push, bounded by the families' header checks. The
  fallback is cleared only when the host loads a new set or the input is
  closed; with no fallback (first stream), the undecided-buffer rule above
  applies.
- **End of raw input**: an empty raw packet says that the input ends
  (`BRIDGE_API.md`, "End of raw input"). It goes to the active bridge if the
  last packet that bridge took since it was opened or reset was raw, otherwise
  to no bridge. It is never probed, and neither moves nor locks a route. Bytes
  still held at that point, undecided or on probation, are not delivered: no
  bridge has claimed them.
- **IEC 61937**: the bridge for a burst type is found by probing once and
  cached in `iec_route`. When the type moves to a different bridge mid-stream
  (a live input switching from E-AC-3 to DTS), the old bridge is reset, the
  new one becomes active and the push result carries `did_reset`, so the host
  starts a new segment as it does for a bridge-internal reset. A burst type
  no bridge claims (AAC on a link that carried E-AC-3) moves no route and
  resets nothing: it is logged, rate-limited, and handed to the active bridge
  when the last packet it took since the set was opened or reset was a burst, so
  that it leaves its stream instead of finishing an old frame with the next
  stream's bytes (`BRIDGE_API.md`, "Bursts no bridge claims"); the push
  returns that bridge's answer. Null (0x00) and pause (0x03) bursts, gaps in
  the stream being played, are handed to no bridge, and neither is an
  unclaimed type when the active bridge took no packet yet, took raw bytes
  last, or was only named by `input_codec`.
- **A single bridge is not probed**: with one bridge loaded, every packet
  goes to it, whatever `probe` answers. Routing, buffering and probation
  only exist between several bridges, so a host with one bridge behaves as
  a single-bridge host did, including with a bridge whose probe only looks
  at offset 0.
- **One instance per bridge**, created at load and kept. Only the active one
  receives packets; the hot path adds one index lookup per packet, and the
  probe runs only while the route is undecided or on a burst-type change.
- **Per-stream answers** (`is_ready`, `has_objects`, `source_family`,
  `source_label`, `fixed_channel_poses`, `channel_tags`) come from the active
  bridge, and from the first bridge while idle.
- **Global answers**:
  - `source_families`: the union in load order, a family declared twice kept
    once (first wins);
  - `supported_drc_modes`: the union, for display only. It is not the list
    of values a bridge accepts: harletty also takes `Standard`, `Line`,
    `Heavy` and `RF`, which configs may hold. `set_drc_mode` is sent to
    every bridge, only when the setting changes (and once at load), and each
    bridge decides from the value; the mode is in force if at least one
    bridge accepts it, and the host warns only when none does;
  - `configure("log_level")` and `configure("presentation")` go to every
    bridge (each bridge library has its own log state); a family without
    presentations already accepts the default as a no-op;
  - `coordinate_format` is read before the renderer is built; the loaded
    bridges must agree, and the host refuses to start a set that does not
    (every bridge so far answers Cartesian).
- **Grid hints** (`vbap_cartesian_defaults`, `preferred_vbap_table_mode`) are
  per stream: they are read from the active bridge with its declaration, and
  the evaluation grid follows them unless the user forces one (next section).
- **More instances**: `LoadedBridge::open` (through `open_bridges` and
  `BridgeSet::open`) opens a fresh instance of every bridge from libraries
  already loaded (`BridgeLibs`), so a host that needs another set loads
  nothing again.

### Evaluation grid: follow the bridge, or forced

The VBAP gain table is sampled on a grid whose mode and size come from the
bridge's hints unless the user set them. With several bridges the hints can
differ from one stream to the next, so where the grid comes from is an
explicit setting:

- `render.evaluation_grid: bridge | custom`, **default `bridge`**
  (also when the key is absent). A registry option: it changes the render,
  so only Save writes it.
- **`bridge`**: the grid is the active bridge's hint, all of it: evaluation
  mode, Cartesian x / y / z+ / z− sizes, negative z. When a new stream's
  declaration carries hints that differ from the grid in force, the host
  starts an evaluation-only rebuild, the one a grid edit triggers
  (`osc/recompute.rs`, band worker at idle priority): the installed table
  keeps rendering until the new one is swapped in, so a codec switch never
  blocks or drops audio; the first frames of the new stream may render on
  the previous grid. Same hints, no rebuild. In this mode the grid cannot be
  edited: the grid controls answer `/state/control_error` ("the grid follows
  the bridge"), the CLI grid flags are refused with the same message, and
  Studio shows the values read-only, with the bridge they come from.
- **Which request wins**: a rebuild carries a **grid request** (grid source,
  mode, sizes, negative z) with a generation number. The host records the
  latest request; `osc/recompute.rs` checks it before publishing a topology,
  and the band worker checks it again before installing a table. A result
  whose request is no longer the latest is discarded, whatever its topology
  identity. So a switch to `custom` while bridge B's grid is still being
  built keeps table A in force and drops B's; A → B → A during B's build
  ends on A, with no rebuild if A is still installed.
- **`custom`**: the grid is the user's, fixed whatever the stream: no rebuild
  on a codec switch. Switching from `bridge` to `custom` starts from the grid
  in force, that is the installed table, not a pending one, so nothing moves
  until the user edits it. `vbap_allow_negative_z` is a registry option
  (live, Save), so a forced grid is complete.
- **Existing configs** (no `evaluation_grid` key) are migrated once, when
  the bridges are loaded. Their grid keys may be a deliberate choice or only
  the bridge's defaults that Save pinned: Save writes the sizes whenever
  Cartesian is in force, even with the mode on `auto`. The rule:
  - `render_evaluation_mode` set to a concrete mode (`realtime`,
    `precomputed_polar`, `precomputed_cartesian`) → `custom`, with the stored
    grid, **even if its values equal the bridge's hint**: a mode was chosen,
    so the grid was frozen on purpose;
  - mode absent or `auto`, and sizes absent or equal to the first loaded
    bridge's hint → `bridge`;
  - mode absent or `auto`, and any size different from the hint → `custom`;
  - `vbap_allow_negative_z` present and different from the hint → `custom`,
    whatever the mode and sizes (the engine has always honoured it over the
    bridge's), with that value kept in the custom grid.

  The one case the rule cannot tell apart is a mode left on `auto` with
  sizes set by hand to exactly the bridge's values: it is indistinguishable
  from what Save pins on its own and becomes `bridge`. This is deliberate,
  so that following the bridge is the default for the configs that never
  chose a grid. Otherwise the render and its memory cost do not change. The outcome is logged and marks the config
  dirty, so the user sees it and Save records it; nothing is written before.
  A config written by this build always carries the key, so the migration
  runs only once. Adding a key needs no schema bump.
- **`auto` has no place in `custom`**: entering `custom` (by the switch or by
  the migration) resolves `auto` to the mode in force, and Save writes that
  concrete mode. In `custom` the mode control offers the concrete modes the
  backend supports (`allowed_evaluation_modes`): `realtime`,
  `precomputed_polar`, `precomputed_cartesian`. In `realtime` there is no
  table, so the grid fields are inactive. A forced grid never depends on
  which bridge was active first or at the last restart. In `bridge` the mode
  is the bridge's.
- **State**: `/omniphony/state/renderer` carries `evaluationGrid` (`bridge`
  or `custom`) and `evaluationGridBridge` (the hint of the active bridge),
  next to the effective values. `/state/vbap/allow_negative_z` defaults to
  `false` when the rebuild parameters are unset, as the engine does.

- **Implementation details** (step 4b, #790), where the implementation
  settles what the above leaves open:
  - The grid requests live on the control (`renderer::evaluation_grid`,
    `RendererControl::request_live_grid`). A topology records the grid its
    plan was prepared on and the request generation it answers;
    `publish_topology_if_current` (the OSC recompute and the layout
    follower) refuses one a later request overtook, and the speaker stage
    neither asks for nor installs the bands of a topology that does not
    answer the latest request. A request whose grid is already in force, or
    is the grid of the topology a grid-only rebuild just replaced (A → B →
    A after B was published), puts that topology back instead of building:
    nothing is rebuilt, and a band set the stage still holds is reused.
  - A stream's hint travels with the bridge's declaration (read with it,
    from the active bridge) and is offered to the control by the frame
    pipeline once per change, lock-free (`try_lock`, retried on the next
    frame when busy). The OSC listener, or without one the renderer's
    layout follower (an offline render: the render thread), takes it.
  - In `bridge` the live mode is the bridge's concrete mode, not `auto`.
    A Save writes no grid key in `bridge` (`render_evaluation_mode`, the
    sizes and `vbap_allow_negative_z` stay out, so the next start reads
    the bridge again) and the whole grid in `custom`, sizes included
    whatever the mode.
  - `vbap_allow_negative_z` is in a group of its own (`negative_z`,
    topology effect): the panner keeps or clamps z, so a change rebuilds
    the gain models, not only the table. A grid request whose negative z
    differs does the same.
  - `evaluationGridBridge` also carries `bridgeIndex`, the hinting bridge's
    place among the loaded bridges of `render/bridges`, so Studio names the
    bridge the values come from.
  - Command line: a grid flag (`--render-evaluation-mode`,
    `--evaluation-cartesian-*`, `--[no-]vbap-allow-negative-z`, now
    generated from the registry like the other option flags) is refused
    when the file or `--evaluation-grid` says `bridge`; on a config without
    the key it forces the grid (`evaluation_grid: custom`), a grid given on
    the command line being a grid chosen.
  - An unknown value of the key reads as `bridge`, with a warning. A
    renderer built without a host's bridge hint (tests, tools) follows the
    bridge by default and has no hint.
  - A renderer that loaded no bridge (the standby runtime) cannot migrate a
    config: it refuses grid writes, and its Save keeps the grid keys as the
    file has them, key absent included, for the next start with a bridge.

### OSC and Studio

- State `/omniphony/state/render/bridges`, JSON: `requested`, the paths
  asked for, then `bridges`, each bridge loaded (`path`, `families`) and each
  one that failed (`path`, `error`). The `bridge_path` state stays, holding
  the first entry, for clients that only know it.
- Control `/omniphony/control/render/bridge_paths` (the full list);
  `render/bridge_path` sets a one-element list.
- Studio (`omniphony-studio-egui`), Renderer panel: a switch "Follow the
  bridge" above the grid fields; on, the fields are read-only and show the
  bridge's values.
- Studio, Input panel: lists the loaded bridges with their families and
  status, and edits the list (add with the file picker, remove, reorder).
  The panel only draws; the list lives in the core, per `ARCHITECTURE.md`.
  The bridge decoding the stream is outlined and tagged. No state carries it: Studio
  derives it from the playing stream's family (`fixedChannelProcessing`) as
  the first loaded bridge, in load order, that declares that family — the
  bridge the router picks when two claim a stream. Exact while the bridges
  declare disjoint families, as harletty's family plugins do; nothing is
  marked while idle, for the generic family, or for a family no bridge
  declares (the reference bridge's `pcm`).

### harletty-bridge

- `bridge-common` holds the `FamilyPipeline` trait and a generic
  `PluginBridge<F: FamilyPipeline>` implementing `FormatBridge` around one
  family. The plugin-level logic lives there once: the panic guard, reset on
  `AfterPush`, strict handling of an unsupported burst type, `log_level`,
  `input_codec` and `presentation`.
- Three thin plugin crates (`harletty-{dolby,dts,iamf}-bridge`, in
  `plugin-dolby/`, `plugin-dts/`, `plugin-iamf/`), each a cdylib exporting a
  root module with its family's `probe`, `input_codecs` and
  `source_families`:

  | Library | Family crate | Raw probe | IEC burst types |
  |---|---|---|---|
  | `harletty_dolby_bridge` | `bridge-family-dolby` | TrueHD major sync, E-AC-3/AC-3 sync | 0x01, 0x15, 0x16 |
  | `harletty_dts_bridge` | `bridge-family-dts` | DTS core / substream sync | 0x0B–0x0D, 0x11 |
  | `harletty_iamf_bridge` | `bridge-family-iamf` | IAMF sequence header | 0x1D, Omniphony's private IAMF carrier, not an IEC-assigned type (`docs/iamf-transport-plan.md`) |

- The combined router is gone. It stopped being a cdylib with the family
  plugins (harletty/harletty-bridge#136), left the release
  (harletty/harletty-bridge#137), and stayed an rlib for the bench, the fuzz
  target and the tests until those moved to the plugins: `bridge_bench` per
  plugin and the `push_packet` fuzz target in `bridge-testkit`
  (harletty/harletty-bridge#201), its tests into the plugin crates and
  `bridge-common` (harletty/harletty-bridge#202). Its crate and its CI
  feature-matrix steps were then removed (harletty/harletty-bridge#203).
- `release.yml` packages the three libraries in each platform archive. The
  IAMF library links libopus, which the Linux build takes from the system;
  Windows and macOS build it from source and link it statically.
- `check-crate-isolation.sh` checks each plugin's normal dependencies hold
  only its own family's decoders, so a shipped plugin library carries no
  other family's. Tests may cross families through dev-dependencies, as
  `plugin-iamf`'s `family_probes` test runs all three families' probes.

### Compatibility

- A 0.6 host refuses a 0.5 bridge, and the reverse, by the `bridge_api`
  version in its header.
- Configs with `render.bridge_path` keep working, including one that names
  the combined library (see Loading); a Save keeps one bridge as
  `bridge_path` and writes several as `bridge_paths`, which an older build
  keeps through its own saves.
- Packaging and install: the AUR `harletty-bridge` package installs the
  three libraries and removes the old `libharletty_bridge` on upgrade. The
  Linux and Windows installers install no bridge (`docs/installer.md`,
  decision C): they check the bridges installed apart (`orender
  check-bridges`), and the install pages (`docs/install/`) say how to put
  the three in place and delete the old library by hand.
- mpv hands its `ad-orender-bridge-path` string (or none) to liborender,
  which splits an explicit path as a path list, like
  `ORENDER_BRIDGE_FILE`.

### Tests

What the tests hold, by area:

- Loader: two different bridge files in one process return two different
  root modules (the regression test for the cache bug); the same file twice
  returns one.
- `BridgeSet` with in-process fake bridges (`BridgeLib{..}.leak_into_prefix()`,
  as `decode_queue.rs` does): routing by probe, by `input_codec`, by IEC burst
  type; a mid-stream burst-type switch resets the old bridge and reports
  `did_reset`; the first bridge wins on a double claim; a single loaded
  bridge receives every packet unprobed; family union;
  disagreeing coordinate formats are refused.
- Fragmented raw input: the opening header of each format split at every
  byte offset, one-byte pushes, and undecided bytes before the first start;
  the chosen bridge receives exactly the bytes from its start, in order. A
  stream whose payload holds another family's sync word (an IAMF prefix with
  a reserved OBU carrying an E-AC-3 frame) routes to its own bridge, fed in
  one block and byte by byte. Fragmentation combined with a seek reset.
  A pending start that reaches the bound is abandoned and probing goes on.
- Probe work budget: 1 MiB of undecidable bytes pushed one byte at a time,
  and the same with plausible candidates that stay `Pending` up to their
  family's bound and are then rejected; the bytes presented to each bridge's
  probe stay within a small constant times the input plus the bounds,
  counted by an instrumented fake bridge.
- Claim criteria: an ordinary IAMF sequence with a single sequence header is
  claimed within 15 bytes, and so are one whose sequence header declares an
  `obu_size` beyond its syntax (64, with 58 ignored bytes) and one where a
  reserved OBU follows it; one with `obu_extension_flag` set and a 16-byte
  extension before the `iamf` code is claimed at 25 bytes, and one with an
  empty extension and both LEB128 fields on 8 bytes at 23; each also
  fragmented at every offset; an extension larger than the host buffer is
  abandoned with the resource warning, not refused as another format; a TrueHD
  major sync with the longest `extra_channel_meaning` extension is claimed at
  64 bytes, fragmented at every offset up to its CRC; each family's real probe on its own corpus
  streams and on the other families' streams (no cross-claim).
- Seek: IAMF auto-detected (no forced codec) → `reset` → temporal units with
  no sequence header are decoded by the IAMF bridge; a TrueHD stream resumes
  on its next major sync; a different format's header after the reset moves
  the route. A → reset → B's opening header split at every offset ends on
  B, with every byte delivered once and in order; A → reset → A's
  continuation with a `Pending` false start at a push boundary goes back to
  A without loss.
- DRC: legacy aliases (`Standard`, `Line`, `Heavy`, `RF`) from an old config
  reach the Dolby bridge and take effect; a mode no bridge accepts warns.
- Combined-library path: a config pointing at `libharletty_bridge.so`, with
  and without the old file present, loads the family libraries beside it;
  a folder without them falls back to discovery, and discovery passes over
  a priority folder that still holds the old file alone; any other missing
  path still fails.
- Evaluation grid: in `bridge`, a stream switch to a bridge with other hints
  triggers one evaluation-only rebuild and none with the same hints; grid
  edits are refused; in `custom`, no rebuild on a switch and edits apply.
  During a rebuild: `bridge → custom` while B's grid is building keeps A
  installed and discards B; A → B → A ends on A. Migration: an old config
  with `auto` and default-equal sizes becomes `bridge`; one with
  `precomputed_polar`, `realtime`, a reduced grid, or `precomputed_cartesian`
  with sizes equal to bridge A's becomes `custom` and renders as before, also
  when a stream from bridge B with other hints follows; `auto` with an
  explicit `vbap_allow_negative_z` (`true` and `false`) becomes `custom` when
  it differs from the hint and `bridge` when it equals it; its first Save writes
  the key and a concrete mode. Save then restart with another bridge active
  first gives the same grid in `custom`.
- Discovery: all bridges of the first non-empty folder, none from later
  folders; a refused bridge is reported and skipped.
- Config: `bridge_path` read as a list; one bridge written as `bridge_path`,
  several as `bridge_paths`; `bridge_paths` wins when both are present.
- harletty: each shipped plugin's normal dependencies hold no other
  family's decoder (`check-crate-isolation.sh`); dev-dependencies may cross families for tests such as
  `plugin-iamf`'s `family_probes`.

### Verification

How the split was verified when it landed, and how a change to it is:

- **Bit-exactness**: harletty-bridge's `tools/host-baseline` decodes the
  baseline corpus of the step-1 split (one or more streams per family, raw
  and IEC 61937) through the host's own loader and `BridgeSet`. The corpus
  is a manifest named by `HARLETTY_BASELINE_CORPUS`, one
  `<family> <transport> <path>` line per stream, not part of the
  repository. The tool prints hashes per stream, and `compare.py` checks
  two runs against each other: the family plugins against the combined
  bridge they replaced, and small reads (`--read N`, raw streams only)
  against the default 64 KiB ones.
  `pcm_hash`, `frame_hash` and `description_hash` must match whatever the
  read size; `host_hash` depends on how the pushes are cut and is compared
  only between runs cut alike (`--per-push`). Any difference is a bug.
- **Hot path**: `bridge_bench_dolby`, `bridge_bench_dts` and
  `bridge_bench_iamf` (examples in each plugin, through `bridge-testkit`)
  time each plugin's decoding on its own, not the routing; no regression
  beyond the kit's noise floor. `host-baseline`'s `decode_ms` is the wall
  time of every push, decoding included; the routing's cost is the
  difference between a run with the three plugins and one with a single
  library, which is never probed.
- **Listening**: mpv on one stream per family, and the live S/PDIF input
  switching codec mid-stream.

## History

Built one step per pull request, each merged before the next built on it.

| # | Repo | Change | Pull request |
|---|---|---|---|
| 1 | Omniphony | Loader: load by path without abi_stable's process-wide cache; regression test. `bridge_api` stays 0.5. | #780 |
| 2 | Omniphony | `bridge_api` 0.6: `probe`, `input_codecs`; reference bridge; ABI baseline; `BRIDGE_API.md` (incl. `input_codec`). | #782 |
| 3 | Omniphony | `BridgeSet` in `orender_engine` (undecided-byte buffer, fallback route after a seek, DRC forwarding); Engine, CLI, live sink and `sync-play` hold it. | #784 |
| 4 | Omniphony | `render.bridge_paths`, discovery of every bridge, combined-library path substitution, repeatable flag, env list, OSC state and control, docs. | #785 |
| 4b | Omniphony | `render.evaluation_grid` (`bridge` / `custom`): grid requests with a generation, rebuild on a hint change, conservative migration, edits refused in `bridge`, negative z as an option, state, Studio switch. | #790 |
| 5 | harletty-bridge | `FamilyPipeline` and `PluginBridge` in `bridge-common`; the combined router built on them; output unchanged. | harletty/harletty-bridge#135 |
| 6 | harletty-bridge | Three plugin crates on `bridge_api` 0.6; bit-exactness through the host. | harletty/harletty-bridge#136 |
| 7 | harletty-bridge | Release, build scripts, CI matrix, isolation check per plugin; the combined cdylib leaves the release. | harletty/harletty-bridge#137 |
| 8 | Omniphony | Studio bridge list. | #788 |
| 9 | Omniphony | Packaging, installers, install pages. | #789 |
| 10 | harletty-bridge | The combined crate removed: bench and fuzz on the plugins, its tests in the plugins and `bridge-common`, then the crate and its CI steps. | harletty/harletty-bridge#201, #202, #203 |

What remains of the transition is the rule for a configured path naming the
combined library (Loading), which stays until such paths are rewritten on
save or a release note retires them.

## Decisions

1. **libopus on Windows and macOS**: built from source in `release.yml` and
   linked statically into the IAMF plugin, which keeps one file per plugin.
2. **Probe**: no confidence score. It answers where a validated stream
   start is, or that one is pending, or that there is none so far; the host
   routes to the earliest start, so a sync word inside another stream's
   payload never wins, whatever the read sizes.
3. **Evaluation grid**: follows the active bridge by default and is rebuilt
   when a stream brings other hints; a `custom` setting forces it (see
   "Evaluation grid").
