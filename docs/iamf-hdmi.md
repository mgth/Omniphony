# IAMF over HDMI — integration status

Status: **offline only**. The framing is built and tested against itself. No
independent burst, receiver or HDMI link has confirmed it, and nothing here
is reachable from the player or the renderer.

[The AOMedia burst specification v1.0.0](https://aomediacodec.github.io/iamf-hdmi/v1.0.0.html)
defines an extended IEC 61937 preamble. The `spdif::iamf::hdmi` module
implements its timing, capacity and aligned preamble checks. The
`iamf_hdmi` example exercises a candidate packing offline. The live player,
bridge, carrier detector and `orender wrap-iec61937` still use the
[private 0x1D transport](iamf-transport-plan.md). Keep trial files away from
PCM playback.

## Try a short standalone sequence

From `omniphony-renderer/`, run the check in memory or supply a new file to
save the test periods. The example reads the entire input into memory.

```sh
cargo test --locked -p spdif --all-targets
cargo run --locked -p spdif --example iamf_hdmi -- input.iamf
cargo run --locked -p spdif --example iamf_hdmi -- input.iamf output.trial
```

All codec configurations must resolve to 48 kHz and 960 samples per frame
(§1.2). For lossless encoding with FFmpeg, pass `-frame_size 960` and a
48 kHz source.
Re-encode a 4096-sample FLAC stream before testing it. Changing a container
timestamp cannot change the coded frame size. The current timing reader
knows Opus, FLAC and LPCM. It rejects unknown rates, including AAC.

The check assumes one complete temporal unit per burst. It chooses one mode
for the whole file using the largest unit plus all descriptors, so even a
seek to that unit can start with a fresh configuration. It rejects peaks
above 61,420 bytes. It does not implement overlap across periods. The actual
peak printed by the tool can be smaller than the sizing peak. Descriptors
open the first period and recur as redundant copies every 50 units. As in
the private sender, the trial omits temporal delimiters. These are local
packing choices to verify against an independent sender.

## Wire contract and unresolved fields

[Table 1](https://aomediacodec.github.io/iamf-hdmi/images/table-1-fields-of-burst-info.png)
and [Table 3](https://aomediacodec.github.io/iamf-hdmi/images/table-3-maximum-burst-length-values.png)
give these values for a 20 ms period. Capacity excludes six 16-bit preamble
words and four words of spacing. IEC 60958 frame counts describe the logical
link. Physical HDMI channel packing and device negotiation come later.

| Mode | Pc, stream 0 | IEC 60958 frames | Payload bytes |
|---|---|---:|---:|
| Normal | 0x001F | 960 | 3,820 |
| HBR ×2 | 0x011F | 1,920 | 7,660 |
| HBR ×4 | 0x051F | 3,840 | 15,340 |
| HBR ×8 | 0x091F | 7,680 | 30,700 |
| HBR ×16 | 0x0D1F | 15,360 | 61,420 |

- **Pe** — §2.2 and Table 1 give 3 for both modes. §3.3.2 gives 1 for
  HBR. The trial follows Table 1 and rejects 1. Confirm with AOMedia before
  enabling live HBR. Accepting both could misidentify another extended type.
  On 2026-12-26, v1.0.0 (2026-02-23) was still the only published version,
  and its [repository](https://github.com/AOMediaCodec/iamf-hdmi) held no
  erratum, issue or later draft on this point.
- **Pd** — [IEC 61937-1:2021, Figure 4](https://webstore.iec.ch/en/publication/62828)
  includes Pe and Pf in the length. The length unit depends on the type.
  The AOMedia text does not explicitly settle it. Table 3 counts in bits,
  but its values from HBR ×4 up do not fit the 16-bit Pd as bit counts,
  while every one fits as a byte count. The library passes Pd through unchanged. Only the example assumes bytes, so Pd is the OBU byte
  count plus four, excluding pad and stuffing. Check this against
  [IEC 61937-2](https://webstore.iec.ch/en/publication/112261) or an independent
  vector with an odd payload and a known next preamble.
- **Word order** — the example uses little-endian preamble words, Pf zero,
  unmodified OBU bytes and zero stuffing. Verify payload word order and the
  handling of the last odd byte on a captured link. The example compares
  each decoded period with the exact descriptor and unit slices it wrote.
  This checks internal consistency only.

## Steps to live playback

1. Obtain independent normal and HBR bursts with the corresponding IA
   sequence. Check Pe, Pd, packing, descriptor repetition, delimiter handling
   and gaps. Verify object streams separately since the AOMedia burst
   specification references IAMF 1.1.0.
2. In `spdif::parser`, retain the absolute Pa offset while waiting for all
   12 bytes across arbitrary input splits. Dispatch on the extended type
   and validated mode. Preserve the private eight-byte path. Bound lengths
   before buffering and test bad Pe, truncated payloads, pauses, resets and
   recovery. Keep the two formats distinguishable through bridge dispatch.
3. In the bridge, hand complete units to the existing IAMF decoder. Compare
   decoded audio and object timing with the raw path, including mid-stream
   joins, seeks, trims and loss of a descriptor copy. The host float detector
   must handle a preamble spanning several PCM frames, including stereo.
4. Add explicit player opt-in and encoder timing checks. Negotiate a fixed
   carrier mode before playback. Reject oversize units without silently
   switching formats. Verify bit-exact transmission on a real link, then
   measure pause timing (§3.2), receive and decode latency (§3.3.3) and A/V
   sync before changing defaults.
