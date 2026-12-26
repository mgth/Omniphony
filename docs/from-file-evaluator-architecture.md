# Gain tables from a file

How `orender generate-vbap` writes the gain tables of a configuration to a
file, and how a renderer starts from it (`--vbap-table`, or `vbap_table` in the
render section of the config). The code is `renderer/src/gain_tables.rs` and
`orender_engine/src/table_file.rs`.

## Why

A precomputed evaluation samples one gain table per crossover band when the
renderer starts, and again when a setting that shapes them changes. The tables
are a pure function of the settings. On a slow device, reading them can take
less time than computing them.

A file is worth having only where that is measured to be true. On a desktop
processor the default tables take a few milliseconds to compute, about as long
as they take to read.

## The rule

**A renderer with a file plays what it would play without it, to the bit** (for
a file made on another platform, see the end of the next section).

- The config stays the authority. The file changes no setting and has no say on
  the layout, the room or the bands, unless the renderer is told to run on the
  config the file carries (below).
- Each table is stored under the complete list of settings it was sampled
  with. When a band is built, the renderer works out the settings it is about
  to sample with, and takes the stored table only if they are the same.
  Otherwise it samples, as without a file, and says which settings differ.
- The file belongs to the evaluation layer. A gain backend computes gains at a
  position: it never holds a table and does not know that there is a file.

## What a table's settings are

`gain_tables/settings.rs` reads them off the build plan of the band:

- the evaluation mode and its grid, the object size and the size intervals;
- the room ratios: width, front, height, rear, lower and centre blend;
- the distance model, the distance diffuse, and the metric of each;
- the backend and all its parameters, those of both backends of a hybrid;
- for each speaker of the band: its name, its coordinates and whether it is
  spatialised.

What does not reach a table is left out: the crossover type and slope, the
sample rate, speaker gains, delays and correction filters, interpolation
between cells, and how an object's size is reduced to one number. The crossover
frequencies matter only through the speakers each band has.

The structs are taken apart without `..`, so a setting added to one of them
does not compile until it is recorded there or said to shape no gain. The tests
of that file change every parameter in turn and check that a table which
changes has other settings.

Numbers have to be equal to the bit, except coordinates, which may differ by
2e-6: they can be converted from angles, and the last bit of the trigonometry
is not the same on every platform. A file made on one machine for another gives
the gains of the machine that made it. The optional SAF panner computes other
gains than the built-in one, so the tables of a build with `saf_vbap` are not
taken by a build without it, nor the reverse.

## The file

`OEVL`, a format version, a checksum, a JSON header, then one zlib stream per
table with its object-size steps one after the other. It is untrusted input:
lengths are checked before anything is allocated for them, a table is only
inflated into the size the renderer computed for it, and a gain that is no
number is refused.

The settings say what a table was sampled with, not what the backends computed
from it. `GAIN_MODEL_REVISION` says that: raise it with any change that alters
the gains of a built-in backend, and older files are refused. The test
`pinned_gains` fails when such a change is made without it.

## The config the file carries

Beside its tables a file has the rendering settings they are for: the layout
with its gains and delays, the room, the crossover, the distance model, the
backend with its parameters and the grid. With `--vbap-table-config`, or
`vbap_table_config: true` in the config, a renderer runs on them in place of its
own: a device then needs the file and no copy of the config it was made with.
Flags still win over the file.

`gain_tables/file_config.rs` holds the list of the keys carried. It takes the
config apart field by field, so a new key does not compile until it is listed as
carried or as the device's own. A file can be given to someone else: no path,
port, output device, output latency or master level is in it, and one put there
by hand is ignored, with a line in the log.
Correction filters, HRTF and BRIR files are not in it either: `generate-vbap`
says so when the config uses some, and the renderer uses its own.

The settings are read with the types and bounds of a `config.yaml`, and refused
as a whole when a value is not known, the backend is not one of the renderer's
own, or the tables would not fit the budget of a build. `generate-vbap` makes the
same check: where it fails, the file has the tables alone.

A Save on such a renderer ties the changes made there to the config of that
file: they are not applied to a file made again from another config. See
[persistence-policy.md](persistence-policy.md), "The config of a gain table
file".

## When the file cannot be used

A table that does not match is never rendered.

| | `--vbap-table` | `vbap_table` in the config (`orender` and liborender) |
|---|---|---|
| missing or damaged file, other format version, other gain models | the run is refused | a warning, and the tables are computed |
| tables sampled with other settings | a warning with the settings that differ, and the tables are computed | the same |

To run on the config of a file that cannot be used, or that carries none, is
refused by `orender`, whether the flag or the key asks for it. liborender, and a
renderer that is already running, warn and use the config of the device.

A config key does not stop a host, because that host may be a player: refusing
to start would mean no sound at all.

`generate-vbap` refuses what makes no table: the `realtime` evaluation, and a
backend that is not one of the renderer's own (a script, a contributor's),
whose settings do not say what it computes.

## Live changes

No control is frozen while a file is active. A change of the room, a speaker,
the backend or a distance setting computes new tables, as without a file, and
going back to the settings of the file takes them from it again. A change of the
evaluation grid alone is always computed, on the gain model the band has. The
file is read when the renderer is built, when the profile changes, on a config
reload and on leaving standby, on the control thread; tables are looked up where
bands are built, never on the audio thread.

## An engine without backends

The file already holds what an engine with no gain backend compiled in would
need. That engine does not exist. It would take:

- the backends behind a cargo feature, and an evaluator that holds a table and
  no gain model;
- the settings of a table read from the config rather than from a backend's
  build plan;
- a refusal where today there is a warning, since nothing could compute the
  missing table;
- the controls that change a table frozen, and a way to tell the clients.
