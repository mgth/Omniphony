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
| [from-file-evaluator-architecture.md](from-file-evaluator-architecture.md) | Serialized evaluation artifacts |
| [latency-regulation.md](latency-regulation.md) | How the output is held at a latency target |
| [iamf-matroska-mapping.md](iamf-matroska-mapping.md) | Draft IAMF-in-Matroska codec mapping |
| [iamf-transport-plan.md](iamf-transport-plan.md) | Proposal: raw OBU stream over the Raw transport and a private IEC 61937 encapsulation for IAMF |
| [dsp-validation-report.md](dsp-validation-report.md), [superpowers/](superpowers/) | DSP validation harness: design and measurements |
| [studio-egui-boundary-plan.md](studio-egui-boundary-plan.md) | The native Studio's core/UI boundary |
| [studio-native-ui-specs/](studio-native-ui-specs/) | The native Studio's UI, panel by panel |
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
| [binaural-view-plan.md](binaural-view-plan.md) | The Studio's 3D view in binaural mode |
| [iamf-matroska-plan.md](iamf-matroska-plan.md) | Implementing version 0.2 of the IAMF-in-Matroska mapping |
| [resampling-audit-2026-10.md](resampling-audit-2026-10.md), [resampling-rework-plan.md](resampling-rework-plan.md), [resampling-rework/](resampling-rework/) | The audit of the old latency regulation, the rework that replaced it, and its spikes |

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
Studio's spike and phase plans, the Tauri/WebGL notes, and the early design
notes written in French (gain algorithm, crossover, ramp strategy, render
backend and evaluation refactors, Studio/orender state). They are not kept up
to date; read them for the reasoning, not as a description of the code.
