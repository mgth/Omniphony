# Documentation

What each page is for. The contracts and design pages stay at the top of
`docs/`, where the code, the tests and the tooling cite them by path; what no
longer describes the code is under [`archive/`](archive/).

New pages are written in English.

## Guides: using Omniphony

| Page | For |
|---|---|
| [install/linux.md](install/linux.md), [install/windows.md](install/windows.md), [install/macos.md](install/macos.md) | From nothing to a film playing, per OS |
| [mpv-omniphony.md](mpv-omniphony.md) | The player: options, OSC, overlay |
| [placement.md](placement.md) | Where fixed channels go: Sphere, Room, Manual |
| [channel-render-modes.md](channel-render-modes.md) | How fixed-channel sources are processed |
| [phantom-extraction-methods.md](phantom-extraction-methods.md) | The phantom-extraction pre-stage and its two methods |
| [config-profiles.md](config-profiles.md) | Named configuration profiles |
| [output-correction.md](output-correction.md) | Per-output FIR room-correction filters |
| [object-curves.md](object-curves.md) | Playing slow object movements without the delivery grid's steps |
| [option-surface-parity.md](option-surface-parity.md) | Which option can be set from the CLI, Studio and mpv |

Building the engine from source: [`../omniphony-renderer/QUICKSTART.md`](../omniphony-renderer/QUICKSTART.md).

## Design: contracts and architecture

Contracts held by tests; change the page and the test together.

| Page | Contract or design |
|---|---|
| [osc-control-contract.md](osc-control-contract.md) | Every OSC control and state address |
| [control-transport.md](control-transport.md) | The reliable local transport between Studio and engine |
| [remote-control.md](remote-control.md) | Authenticated remote control of a headless engine |
| [measurement-protocol.md](measurement-protocol.md) | Measurement sessions: what a calibration companion may ask of the engine |
| [persistence-policy.md](persistence-policy.md) | What is saved when, and through what |
| [crypto-inventory.md](crypto-inventory.md) | Where cryptography is used, with what algorithms, and how one is replaced |
| [channel-object-contract.md](channel-object-contract.md) | One channel/object contract from bridge to host |
| [plugin-contract.md](plugin-contract.md) | Render-backend plugins |
| [multi-bridge.md](multi-bridge.md) | Several bridges in one host, one per codec family |
| [custom-render-backend-integration.md](custom-render-backend-integration.md) | Writing a render backend |
| [volumetric-backend.md](volumetric-backend.md) | The volumetric backend: VBAP with the object's depth |
| [live-options-registry.md](live-options-registry.md) | The declared registry of live options |
| [from-file-evaluator-architecture.md](from-file-evaluator-architecture.md) | Gain tables computed ahead of time and read from a file, with the config they are for |
| [latency-regulation.md](latency-regulation.md) | How the output is held at a latency target |
| [iamf-matroska-mapping.md](iamf-matroska-mapping.md) | Draft IAMF-in-Matroska codec mapping |
| [dsp-validation-report.md](dsp-validation-report.md), [superpowers/specs/](superpowers/specs/) | DSP validation harness: design and measurements |
| [studio-native-completion.md](studio-native-completion.md), [studio-native-acceptance.md](studio-native-acceptance.md), [studio-native-manual-validation.md](studio-native-manual-validation.md) | Native Studio acceptance plan, evidence and procedure |

Engine-side references live next to the code: the bridge ABI
([`BRIDGE_API.md`](../omniphony-renderer/BRIDGE_API.md)), the C ABI
([`ABI.md`](../omniphony-renderer/ABI.md)), OSC sessions
([`OSC_PROTOCOL.md`](../omniphony-renderer/OSC_PROTOCOL.md)) and binaural output
([`BINAURAL.md`](../omniphony-renderer/BINAURAL.md)).

## Plans and investigations

Dated work in progress, or finished work not yet moved to the archive. Each
page states its own status at the top; trust that line over this table.

| Page | Subject |
|---|---|
| [installer.md](installer.md) | One installer for player, engine and Studio |
| [iamf-matroska-plan.md](iamf-matroska-plan.md) | Implementing version 0.2 of the IAMF-in-Matroska mapping |
| [iamf-transport-plan.md](iamf-transport-plan.md) | IAMF beyond the in-process path: a private IEC 61937 encapsulation (burst format, receiver and sender as built; the step on the real audio link still open) and a raw OBU stream |
| [iamf-hdmi.md](iamf-hdmi.md) | IAMF over HDMI as AOMedia specifies it: burst framing, offline check and the steps left to live playback |
| [design/windows-shared-remote-identity.md](design/windows-shared-remote-identity.md) | Windows: one remote-control pairing for the renderer service and a player's engine (decided: the service relays to the engine) |
| [resampling-rework/](resampling-rework/) | The spikes of the resampling rework (its plan is archived; [latency-regulation.md](latency-regulation.md) describes what runs) |

## Process

| Page | For |
|---|---|
| [release-process.md](release-process.md) | Cutting and publishing a release |
| [`../CONTRIBUTING.md`](../CONTRIBUTING.md) | Building, testing and contributing |
| [`../AGENTS.md`](../AGENTS.md) | Rules for coding agents, and the review contract |

## Archive

[`archive/`](archive/) keeps plans, investigations and reports that describe
the code as it was: the audio-input plan, the PipeWire bridge investigation,
the runtime-control refactor plan, the DAC latency sawtooth report, the native
Studio's spike and phase plans, its core/UI boundary plan and the UI
specifications read from the web Studio before the port, the binaural view
plan, the resampling audit and rework plan, the DSP validation harness's
implementation plan, the Tauri/WebGL notes, and the early design notes written
in French (gain algorithm, crossover, ramp strategy, render backend and
evaluation refactors, Studio/orender state). They are not kept up to date;
read them for the reasoning, not as a description of the code.
