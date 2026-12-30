# Smooth object paths (`object_curves`)

An option, off by default, that takes out of the objects' movements the steps
that delivering them put in.

## What it does

A delivery format rounds an object's position to a coarse grid, 62 steps
across the room and 15 up it in the object streams this is for, and sends an
update when the rounded position changes. A slow movement then arrives as a
staircase: the object stands still, crosses one step in some 30 ms, and
stands still again.

With the option on, the engine finds the movements that were broken up this
way and plays each as a smooth path: of the paths that stay within half a
grid step of the one in the stream, the one that accelerates least.

It leaves alone, update for update:

- objects that stand still, tremble between two positions, jump, or go from
  stop to stop;
- positions that are not on the grid, which nobody rounded;
- an object that shares its audio channel with another one;
- every object, until it has been sent to two different places, once the stream
  gives channels to other objects, or states for an object's channel a level
  meant for a fixed one;
- decoded frames that would have more than eight updates of an object once
  redrawn, which is all the renderer holds at a time: very long ones, or ones
  with many short ramps;
- levels, and object sizes, but that one that is changing may be less than a
  millisecond off, and settle up to a quarter of a second late where an object
  that was being redrawn goes back to the stream's position;
- fixed channels.

It applies to objects with positions in the room, the ones that object-based
streams carry. A stream of fixed channels plays as without it.

## What it is not

It does not bring back the positions of the mix: those are lost, and the
smooth path is a guess that fits what is left. The option **departs from the
positions the stream states**, by up to half a step: 0.8 % of the room's
width, 3.3 % of its height. Where the stream changes an object's course, what
the object moves by in a millisecond comes on top. For the stream as it is,
leave it off.

## What was measured

On 112 objects of 14 real mixes, six minutes of each (10.4 object-hours), over
the stretches where objects move that way:

| | off | on | whole file redrawn offline |
|---|---|---|---|
| time spent standing still in the middle of a movement | 58 % | 25 % | 8 % |
| unevenness of the speed (change of speed over distance) | 1.21 | 0.71 | 0.55 |

The last column is what a tool that reads the whole file can do
(harlettizer's `--curves`): playing, the engine only knows the next half
second. Outside those stretches, objects were moved by more than a twentieth
of a step 2 % of the time.

On those mixes it costs less than 0.1 % of a desktop core. The worst case is
far from that, and it is capped, at about 15 % of a core and a few
milliseconds in one call. 32 objects made to move all the time took 7 % of a
core; with twice as many or more, those that there is nothing left for follow
the stream as it is until there is. A film mix, over the minute it was counted
in, took less than a hundredth of what is allowed. None of this was measured
on embedded hardware.

These are figures about paths, not about what is heard. Whether it can be
heard depends on the mix, the speakers and the room, and it may well not be.
Try it on a slow movement you know, and judge for yourself.

## Turning it on

In Studio with the advanced settings on, "Smooth object paths" in the
Renderer section, which also says what becomes of it; or
`render.object_curves: true` in `config.yaml`, `--object-curves` on the
command line, or `/omniphony/control/option object_curves 1` over OSC. Like
every option that changes what is heard, it is kept only by a Save.

It is followed from the next packet, in both directions. Turned on in the
middle of a film, the engine first fills its half second, and redraws from a
second later: until then the renderer may hold updates it was given before.
Turned off, an object that was being redrawn goes back to the stream's
position by the time it is where the stream was sending it, or over up to a
quarter of a second when that is sooner, without ever being further from it
than it was. The same holds wherever else the redrawing ends.

## Where it works

The engine has to know what comes next, so it holds half a second of decoded
audio back (none from a decoder that gives positions as angles, which the
option leaves alone). The sound stays in time with the picture: each block
keeps its timestamp and the player reads that much further ahead in the file.
So it needs a file, and a player that knows that audio can come back later.

| | |
|---|---|
| mpv-omniphony playing a file | once it asks for it (`look_ahead`, C ABI 0.13) |
| `orender render <file>` | yes |
| `orender` on a pipe, standard input or the PipeWire sink | no: what plays is live |
| another player that embeds the engine | once it asks for it |

`objectCurves` on `/omniphony/state/input` says what becomes of the option:

| Value | Meaning |
|---|---|
| `off` | The option is off |
| `unsupported` | On, but the player has not said that it can wait |
| `live_input` | On, but what plays is live |
| `idle` | On, with no movement to redraw in what plays now, or nothing playing for want of a bridge; always so for a stream whose positions are angles, and while the ramp mode is `off` or `interp` |
| `active` | On, and redrawing a movement now or in the last two seconds |

Changing the output device or its settings in the middle of a film opens it
again, as without the option, and what was read ahead plays there. Once the
file has been read to its end, such a change cuts what was left to play, as
without the option, and that is up to half a second more.

Where it cannot work the sound is the same as with the option off, bit for
bit.

## Next to other settings

- **DRC mode**: applied as the stream is decoded, so a change is heard half a
  second later while the option is on.
- **Object ramp mode** (`ramp_mode`): the paths are smoothest with `sample`,
  the default, which follows a ramp sample by sample; `frame` follows it from
  block to block. `off` and `interp` go by where a ramp ends and not by how long
  it is: nothing is redrawn in them, and nothing waits. Set to one of them while an
  object is redrawn, it first plays what the renderer already has, as far ahead
  as the stream dates its positions.
- **Mute static objects**: a redrawn object starts a little before the first
  step the stream sends, by half the time of a step at most, and settles after
  the last once it is clear that no other follows: up to about three times the
  time of a step, and some two seconds at most. It counts as moving for that
  time. With a hold under a tenth of a second, one that takes a second or so
  over a step may be cut in and out more often than without the option: it
  moves by too little at a time to count each time.
- **Source box**: an object is in it or not by where it is drawn, so it is
  muted or heard up to half a step sooner or later.

## How it works

`orender_engine::look_ahead` holds the packets, `orender_engine::object_curves`
rewrites the objects' updates in a packet just before it is rendered. The
renderer plays them as it plays any other. The method, and most of its
thresholds, are those of harlettizer's `--curves`.
