# RFC: authenticated remote control, for a headless engine

Status: **in progress**, for 0.8.0. It builds on the restrictions that ship in
0.8.0 with the security fixes, and is released with them (not before: see
`SECURITY.md`).

## Problem

Until 0.8.0 the control port listened on every interface and had no
authentication: whoever reached it drove the engine, files, native code and
process included. 0.8.0 closes that in two ways
(`OSC_PROTOCOL.md`, *Listening address*):

- the port listens on loopback by default (`render.osc_bind`);
- when a user opens it (`osc_bind: 0.0.0.0`), a sender on another machine
  gets the live controls only. `runtime_control/src/remote_policy.rs`
  refuses the rest: save, reload, profiles, restart, quit, HRTF upload,
  script upload, layout export, and anything that names a file.

That is the right default, and the wrong end state. The long-term target is
a headless engine on a dedicated machine. There, *every* client is remote:
saving, switching profile, loading an HRTF or a correction filter, editing
the Lua backend's script and restarting the engine all have to work from a
Studio on another machine.

The refusals answer two different questions with one rule:

1. **Who is asking?** The port cannot tell a Studio from any other host on
   the network, so "another machine" is treated as "anyone".
2. **What may be asked?** Some controls hand the engine a path on its own
   machine. Even from a known client, "read this path" and "write that
   file" are more than a control surface should offer.

This RFC answers them separately: an authenticated channel for the first,
content instead of paths for the second.

## Goals

- A paired client on another machine can do everything Studio does today on
  the engine's machine, except install native code.
- A client that is not paired gets nothing more than in 0.8.0.
- Clients do not all get the same rights: a phone sending head tracking is
  not an administrator.
- No path on the engine's file system is ever chosen by a remote client.
- The realtime path is untouched: this is control-plane work only.

## Non-goals

- Protecting the engine from other accounts on its own machine. Loopback
  stays trusted, as today; the target is a dedicated machine.
- Remote installation of bridges or of the engine itself. That is software
  deployment (packages, SSH), not control.
- A new control vocabulary. The OSC addresses stay; only who may send them,
  and through which channel, changes.

## Threat model

| Attacker | Wants | Answer |
|---|---|---|
| A host on the network, not paired | Drive the engine, read or write files, run code | Nothing beyond 0.8.0's remote set; the authenticated listener gives nothing before authentication |
| A passive listener on the network | Read tokens, replay controls | The authenticated channel is encrypted; tokens never cross UDP |
| An active man in the middle | Impersonate the engine at pairing or later | The client pins the engine's key at pairing, from a fingerprint obtained out of band |
| A paired low-privilege client (stolen phone) | Become administrator | Roles are enforced by the engine per connection; a client's token can be revoked |
| A paired administrator | Read or write arbitrary files, load native code | Controls take names in a managed store, never paths; bridge paths stay in `config.yaml` |

## What works today: a tunnel

Nothing has to be built for this. The engine stays on `127.0.0.1`; the
remote Studio reaches it through `ssh -L 9000:127.0.0.1:9000` (the stream
transport is TCP on the same port number) or a VPN interface. The engine
sees a loopback client and gives it everything.

It is the recommended setup for 0.8.0 and should be in its release notes.
Its limits are why this RFC goes further: it needs SSH or a VPN on both
ends, it cannot give a phone less than full rights, and every local process
on the engine's machine has the same rights.

## Proposal

### Part A: content, not paths

Most refused controls already take a *name*, resolved inside the config
directory, and are refused only because the sender is unknown:

| Control | Takes | Path-free today |
|---|---|---|
| `profile/switch`, `create`, `delete`, `rename` | profile name | yes |
| `save_config`, `reload_config` | nothing | yes |
| `binaural/hrtf_upload/*` | name + content, written to `hrtf/` | yes |
| `backend/file/put`, `get` | handle in `backend-files/<backend>/` | yes for a bare name (`backend_files::resolve`) |
| `layout/export` | optional name | yes |
| `restart`, `quit`, `yield_port`, `resume` | nothing | yes |

These need no redesign. Once Part B says who is asking, they open to the
right role as they are.

The ones that take a path need a store-based form:

| Control | Today | Proposed |
|---|---|---|
| `hrir_source` = `sofa:<path>`, `brir:<path>` | absolute path | `sofa:<name>`, `brir:<name>` in `hrtf/`; the upload already puts files there. BRIR gets the same upload. |
| `correctionFilter` in `config/speakers`, `config/layout` | path | name in a `filters/` store, with an upload control shaped like the HRTF one |
| `object_test/clip` | path | name in a `clips/` store, same upload |
| `output_file` | path, created and truncated | **0.8.0: local only, for every role.** Later: a file name only, inside a `render.output_dir` set in `config.yaml`, refused when that directory is not set |
| `Path` / `File` plugin parameters | absolute path or store handle | store handle only for a non-local client (`allow_absolute` is already per caller) |
| `render/bridge_path(s)`, `render/input_pipe` | path | **unchanged: local only, for every role.** Native code and the engine's input are configuration, not control |

One upload protocol serves all stores: `begin(store, name, bytes)`,
`chunk`, `end`, generalised from `binaural/hrtf_upload`. Each store has a
size cap and validates what it takes before it is selectable (a SOFA file
parses, a filter is a WAV of bounded length, a clip decodes). Names go
through `backend_files::sanitize_name`. A listing control per store lets a
remote Studio show what the engine has, in place of a file dialog.

Absolute paths stay accepted from a loopback client and from `config.yaml`,
so existing configs keep working.

**Which one a client sends.** The address does not tell a client whether a
path of its own means anything to the engine: through a tunnel an engine on
another machine is at `127.0.0.1`. The engine therefore writes a random
token to a file of its own and advertises both in its capabilities
(`locality: {path, token}`); a client that reads that token at that path
shares the engine's file system and sends paths, any other uploads. This
only spares an upload: what a sender may ask stays decided by the engine,
from the transport.

Part A is useful on its own: it shrinks the list of things only a local
client can do, and a remote Studio through a tunnel no longer needs the
file to exist on the engine's machine beforehand.

### Part B: an authenticated stream listener

The stream transport of `docs/control-transport.md` (OSC 1.0 framing over
TCP) stays loopback only and unauthenticated. A **second listener** carries
the same framing inside TLS 1.3, for other machines:

```yaml
render:
  remote_control_port: 9001     # 0, the default: no listener
  remote_control_bind: 0.0.0.0  # default
```

A non-zero `remote_control_port` turns the control server on too when
nothing else decides it (`render.osc`, the host); an explicit `osc: false`
leaves both off. Profile switches keep both settings and `osc_bind`: they
belong to the machine (`docs/config-profiles.md`).

Both are startup settings read from `config.yaml` only, like `osc_bind`:
no OSC control and no Studio widget writes them
(`docs/persistence-policy.md`).

**Engine identity.** On first enable the engine generates a key pair and a
self-signed certificate, kept in the directory of the config it runs
from (its `--config`, else the default one; so are the client registry and
the file stores: two engines with configs in different directories share
none of them) (`remote-identity.pem`, owner-only: mode 0600, or a protected DACL on
Windows). There is
no certificate authority: clients pin the certificate's fingerprint
(`sha384:<hex>`) at pairing and refuse any other afterwards. The algorithms,
and how one is replaced, are in [crypto-inventory.md](crypto-inventory.md).

**Pairing.** A new client is introduced from the engine's machine, where
trust already exists:

```
$ orender pair --name "living-room laptop" --role admin --host 192.168.1.20
pairing 'living-room laptop' as admin
code: 7Q4K-M2PX-9TRD
valid for: 10 min, once
port: 9001
certificate: sha384:3f9a…c2
link: omniphony://192.168.1.20:9001/?fp=sha384:3f9a…c2&code=7Q4K-M2PX-9TRD
```

`orender pair` talks to the running engine over loopback, at the address
and port its config gives (`render.osc_bind`, `render.osc_rx_port`: an
engine on `127.0.0.2` is asked there), or the ones `--bind` and `--port`
name for an engine started with other flags. On a headless
machine it is run over SSH, once per client; on a desktop, Studio does the
same (below). The client connects, checks the fingerprint, presents the code
and receives a long-term 256-bit token. The engine stores only a hash of
it, with the client's name and role, in `remote-clients.json` (owner-only,
written by pairing and revocation, never by Save: it holds credentials, not
render state, and is listed as such in the persistence policy's exceptions).

**Pairing from Studio.** A Studio connected to an engine on its own machine
shows a *Pair a device* section (both views): a name, a role, and which of
this machine's addresses goes into the link (the one the default route leaves
from is offered first, and an address the machine no longer has when the code
is asked is refused, the choices read again); then the code, the link with a
Copy button, its QR code for a phone or a tablet, and the time it has left;
and the paired clients, each with Revoke. A code for a paired name replaces
that device once used. A code can be withdrawn: Studio names it in
`/omniphony/pair/withdraw`, which takes back that code and nothing else, so a
device paired under the name, or one that used the code first, stays paired.
An engine before contract revision 16 has no `withdraw`: there a code lasts
until it is used or expires, and Studio says so. A withdrawal that finds the
code gone (used under a name already paired, replaced by a newer one, or
expired) says so too. Studio sends the requests `orender pair` sends, and
`withdraw`, over its own loopback connections, asks the list before each code,
on the connection that asks for it, and names the engine it pairs with: the
Windows service, a player's engine, or a renderer started on its own
(`service` in the `list` answer, and the engine's capabilities). Each request
that changes something names the engine instance the section showed
(`instance`); from revision 16 on, another instance that took the control port
since refuses it, an answer from another instance is dropped, and so is an
answer that does not say its instance (an older engine that took the port). A
code, a revocation or a withdrawal is asked on the connection whose list
answer proved that instance. An engine before revision 16 neither says its
instance nor checks it: there Studio has only the instance it heard last.
While the listener is off it shows what to set in `config.yaml` when the
config gives it no address, and the engine's reason when it failed to open or
when remote control is the Windows service's; it never writes that setting. The code and the link are held in Studio's memory
while they are valid, and never logged or saved
(`host::commands::pairing_desk`). *Copy* puts the link on the system
clipboard, where a clipboard manager may keep it: the code in it is worthless
once used, withdrawn or expired. On Windows the Start menu's *Omniphony - pair
a device* opens Studio on that section (`--pair-device`).

**One account per config directory.** The identity and the client registry
are private to the account that made them: an engine reads them only when
it runs as their owner. Running it as root or SYSTEM does not let it read
another account's, and handing the files to root does not share them: on
Unix only the owner can set their private mode again, which every read
does. On Windows a file owned by SYSTEM or the administrators is accepted
from an account allowed to change its access, and that read takes the
access back from every other account. An engine run by
another account from the same config directory keeps running, without the
authenticated listener: its log says `remote control: no authenticated
listener` with the file it could not read, and `orender pair` asked of it
answers the same reason. On Windows the renderer service and a player's
embedded engine both use `%ProgramData%\omniphony`: once the service is
installed, the files are the service's, and a player's engine opens no
listener (below); files a player's engine made before the service was
installed are its account's, and the service has no listener until they
are given to it. While a player plays, the service, standing
by, keeps its listener and relays its clients to the player's engine (*Standby
and the relay* below): remote control is the service's throughout.

**On Windows, remote control needs the renderer service running.** With the
service (`omniphony-renderer`) installed, an engine that is not the service
(a player's, or one Studio starts) never opens an authenticated listener of
its own, whatever its config says: it would make an identity and a registry
apart from the service's. Its answer to `orender pair` says why, as does its
log when its config asks for a listener: when it started, the service was not
running, or was running and did not hand it the control port. The second also
happens for a few seconds after another player has closed, until the service
says that it relays (*Standby and the relay* below); otherwise the service's
log says what is wrong (no `render.remote_control_port` in its config, files
it may not read, or a control port already held when it started).

Start or restart the service with the player closed, then open the player
again: a service that starts while a player holds the control port runs
without it, and does not try again when the player leaves. It is started from
Studio or with `sc start omniphony-renderer`, and starts only by hand unless
its start type is Automatic.

Installing the service (the installer, or Studio's *Install service*) hands
the engine's identity and paired clients in the shared config directory to it,
so clients paired before stay paired; removing it hands them back to the
account that removes it. `orender hand-remote-files --to service` (or `--to
me`), run as an administrator, does the same by hand. It refuses, and leaves
as it is, a link, a file with a second name, a file in a folder reached
through a link, a file of another user's (only SYSTEM's, the
administrators', the account running it, and, handing back, the service's are
handed over), and a file other accounts have access to, which they may have
written. Studio runs it only from an `orender.exe` under Program Files
that only administrators can change (the file and every folder up to Program
Files); run from elsewhere, it says what to run instead, as it does whenever
the files are there and were not handed over. Files of a service
that was removed some other way are still its account's, and can be handed
back. Handing back waits up to 30 seconds for the service to stop, and is
skipped, with a warning, when it does not. The administrator is the account
the files go back to: one who approves the prompt for another user (over the
shoulder) gets them, and that user pairs again.

Without the service installed, an engine opens the listener its config asks
for, as on every other system. There, an engine started with its own
`--config` in another directory (`OMNIPHONY_CONFIG_DIR` for an engine a
player embeds) has its own identity and its own clients, paired separately,
except when the engine it took the control port from stands by and relays: it
then opens no listener, whatever its config says, and serves the standby's
clients. Those paired with it cannot connect meanwhile, and `orender pair`
asked of it pairs with the standby.

**Standby and the relay.** An engine that yields the control port to a
player's embedded engine (`--osc-yield`, the standby handover) keeps its
authenticated listener, its identity and its client registry, and relays
the clients it admits to the engine holding the port, over loopback. The
relayed connection's first packet, `/omniphony/relay/session [role, name]`,
has that engine hold it to the client's role with its own checks, exactly
as if it had admitted the client itself; the relay sends nothing more until
the engine has answered that it did (an engine older than contract revision
15 does not, and the client is let go). No credential crosses the relay.
The relay also checks each packet itself before passing it on, so a client
gets no more than either check allows. Every change of hands (the player
takes the port, gives it back, or goes away) ends the open sessions, as the
handover always did, and the clients reconnect to whoever holds the port
then. Revoking a client ends its relayed sessions too: the relay tells the
engine on the port before the revocation is answered, and that engine drops
what they sent and it has not handled yet, however busy it is; so does a
relayed session that ended in the last 15 seconds, while the same engine
holds the port (the last 16 of each client: a client that reconnects
faster than that keeps only its latest 16 covered). Re-pairing a name ends its sessions the same way, even
when the new client leaves before it is admitted. The relay
answers what it refuses in the order the client sent it, after the engine's
answers to what came before, as the engine would (what it takes out of a
guarded bundle, after the engine's answers to the rest of it), and drops unanswered what
the engine would ignore; a client that stops reading for 20 seconds, or
leaves over 1024 answers (8 MiB at most) waiting, is let go. The TLS session ends at the
relay: the engine holding the loopback control port serves it, as it serves
every local program, so the trust boundary is this machine's loopback, as
for the control port itself.

The standby's yield reply names the port it keeps relaying on, so the
player's engine knows: it opens no authenticated listener of its own, even
when its config asks for one, and the pairing requests it is asked on its
control port (`orender pair`, Studio) go on to the standby, which answers
them with its own registry. Pairing, withdrawing a code and revoking
therefore work the same while a player plays: the player's engine checks
the instance a request names against its own (the one the client asked)
and puts its own on the answer. If the standby has gone meanwhile, the player's
engine says so; its remote clients went with it, and the engines the player
starts from then on decide afresh. A resume that finds the port still held
(one sent early, or by another program) leaves the standby standing by,
relaying, on the same resume port, and the sessions relayed to the player
go on. A player that took the port as another one left it, before the
standby could, asked nobody to yield and was told nothing: its own listener
finds the authenticated port held, or, on Windows with the service installed,
it opens none. While the port is held, the standby
therefore repeats its yield reply to the control port, every two seconds and
as soon as a resume has failed. An engine with no listener of its own takes
it as the answer to its own request, from then on forwards pairing, and
resumes the standby when it leaves; until that word comes (a resume that
fails takes five seconds) its pairing requests are refused with the reason.
It is only taken from the loopback socket it names. Two players that ask for
the port at once are told the same resume port, so whichever takes it
reaches the standby. A player whose engine predates contract revision 18 does not read
the relay port in the yield reply: it opens a listener of its own, which
finds the authenticated port held, so pairing and revoking from its control
port are off while it plays. From revision 15 on, it still takes the
relayed sessions, so clients paired already keep control of it, unless
its `osc_bind` is a loopback address other than `127.0.0.1` while the
standby's listens on every address; an engine older than revision 15 does
not, and remote control is off while it plays. The two engines' `osc_bind`
may differ (the service has a configuration of its own): a standby bound
to every address relays to the loopback address the player's engine asked
it from, which is the one that engine listens on. This is tested on Linux.
Whether Windows refuses a player's loopback address beside a service bound
to every address, which is what makes the player ask, is not yet checked.

`orender pair --list` and `orender pair --revoke <name>` manage clients;
revoking one also ends the connections it has open, and withdraws a code
still waiting for that name. The engine keeps up to 64 clients and 4 codes
waiting at once (a waiting code for a new name holds a client's place): past
either, a new code is refused when asked for, with the reason, rather than
issued and refused when used. A name whose code is waiting can always be given
a new one (it replaces the old); a name already paired needs no new place
among the 64, but still one of the 4 waiting codes. Failed codes and failed
tokens are rate limited per source address: five within any one minute,
then that address is refused for a minute. Failures further apart than that
never add up to a lockout.

**Session.** Each connection starts with one message,
`/omniphony/auth token`, answered by the client's role or by a close.
Nothing else is dispatched before it. From then on the connection is an
ordinary stream client: registration, state, telemetry, controls, request
ids, exactly as on the loopback stream.

**Roles.**

| Role | May send |
|---|---|
| `viewer` | registration, telemetry subscriptions, state refresh |
| `operator` | viewer + what a remote sender gets in 0.8.0: gains, positions, live options, head tracking |
| `admin` | operator + save, reload, profiles, uploads to the stores, store-named files, restart, quit |

No role may send `render/bridge_path(s)` or `render/input_pipe`. In 0.8.0
none may send `output_file` or `output_backend` either: they stay with a
client on the engine's machine (`local`). A file name inside a configured
`render.output_dir` for `admin` is the later extension Part A describes, not
something a pairing enables today.

`remote_policy` becomes a function of the role instead of a yes/no on the
source address: `refusal(msg, role)`, with loopback mapped to a `local`
role above `admin`, an authenticated connection to its own role, and a
plain UDP sender from another machine to `operator` (0.8.0's behaviour,
unchanged). The dispatcher's `src.is_loopback()` checks (`dispatch.rs`,
`measurement.rs`) all go through it. Its tests keep `OSC_PROTOCOL.md` in
step with the table, as they do today.

**UDP stays as it is.** `osc_bind: 0.0.0.0` keeps giving unauthenticated
senders the operator set, for existing head trackers and automation. A
user who has paired every client can leave `osc_bind` on loopback and have
no unauthenticated surface at all. That becomes the documented
recommendation.

**Persistence.** A remote `save_config` from an `admin` is the Save button
pressed from another machine: the policy is unchanged, only who may press
it.

**Restart.** `restart` never starts another process: the engine ends its
render pipeline and builds it again from `config.yaml` inside the process it
already is (`cmd_render`'s loop: the CLI, a systemd unit and the Windows
service alike; the engine a player embeds rebuilds inside the player). So a
remote administrator's `restart` stays under the account, the limits and the
supervision the engine was started with, and there is nothing for the
service manager to do. `quit` ends the process; under systemd
(`Restart=on-failure`) and under the Windows service a clean exit is not
restarted, so a remote `quit` leaves a headless engine down until someone
starts it on its machine. It stays an administrator's control for that
reason.

### Studio

- The target becomes `host:port` plus, for another machine, a stored
  pairing (fingerprint and token in Studio's prefs, owner-only file).
  A "Pair with an engine" dialog takes the pairing string.
- Which engines were paired (the name and port asked for, and the address
  each last resolved to) is kept in Studio's connection settings too, apart
  from the pairings: when the pairings cannot be read (a damaged file,
  another format), such an engine is held offline, never reached in the
  clear, under its name or its address, until it is paired again or its
  pairing is forgotten. Connecting to another engine lifts nothing.
- File pickers stay local to Studio. For an engine that does not share its
  file system the chosen file is uploaded to the matching store and
  referenced by name (`core/src/host/commands/engine_files.rs`: HRTF and
  BRIR sets, correction filters, test clips); otherwise the path is sent,
  as today. The name is the file's own, tagged with where it is on this
  machine (`correction-1a2b3c4d.wav`), so two local files of the same name
  stay two files in the store, and choosing the same file again replaces
  it. The tag follows the path, not the content: the same file picked from
  another folder (a moved cache, a dated copy) is a new entry, and the
  stores are not pruned yet; files uploaded before the tag keep their plain
  names. Whether the engine shares the file system is one decision for every
  picker (`engine_shares_files_now`): its local role, and its locality
  proof when it gives one, never a loopback address alone. The renderer
  panel's file parameters, the script editor and the bridge picker follow
  it too. Studio uploads only a file the user picks, never one a document
  names: an imported layout (which someone else may have written) is
  checked, before anything is submitted or selected, against the engine's
  filter store as it lists it then, and refused, naming every speaker and
  file, when any of its correction filters is a path or a name the store
  lacks (also for an engine on this machine that cannot read Studio's
  files, in a container say, though it would take a path from here), or
  when Studio is not an admin there. The scriptable backend's files keep their own editor
  and store.
- Studio shows the role it was paired with (the connection panel), but
  in 0.8.0 it does not yet disable the controls that role cannot send: they
  stay enabled, the engine refuses them with `not_allowed`, and Studio
  writes the refusal to its log, naming the control. Disabling them with
  the reason, from the role the engine reports, is planned.
- All of it lives in the core (`osc/`, `host/`), per
  `omniphony-studio-egui/ARCHITECTURE.md`; the TLS client adds no UI crate.

## Why TLS with a pinned certificate and a token

- **TLS 1.3 over the existing framing** keeps one vocabulary and one
  dispatcher, and every language a third-party client is written in has a
  TLS client. `rustls` with `aws-lc-rs` is the new dependency, on the
  control thread only. The key exchange is the hybrid post-quantum
  `X25519MLKEM768` when the client has it, so that a session recorded today
  stays private ([crypto-inventory.md](crypto-inventory.md)).
- **Pinning instead of a CA** suits a machine with no public name, and
  makes pairing the single moment where trust is established.
- **A bearer token instead of client certificates** keeps clients simple
  (a phone app, a script) and revocation a one-line edit. Inside a pinned
  TLS session it cannot be observed or replayed.

Alternatives considered:

| Alternative | Why not |
|---|---|
| Tunnel only (SSH, VPN) | Works today and stays supported. No roles, needs infrastructure on both ends, awkward for phones. |
| Noise (`snow`) instead of TLS | Smaller, but every client needs a Noise library and its framing; TLS is everywhere. Worth revisiting if `rustls` proves too heavy for an embedded target. |
| Mutual TLS | Same security as a token inside TLS, with certificate handling pushed onto every client. |
| A shared key with a MAC on each UDP datagram | No confidentiality, replay protection to design by hand, and the uploads need a reliable stream anyway. |
| A separate HTTPS/JSON admin API | A second vocabulary for save, profiles and uploads, to keep in step with the OSC one; the reason `control-transport.md` rejected JSON. |
| A password in `config.yaml` | One secret for all clients: no roles, no revocation, and it invites weak values. |

## Steps

Each is one PR and leaves the engine shippable.

1. **Release notes and docs for the tunnel** (0.8.0, no code).
2. **Role-shaped policy.** `remote_policy::refusal(msg, role)` with the
   three sources that exist today (`local`, UDP-remote = `operator`). No
   behaviour change; the tests are restated per role.
3. **Stores and the generic upload** (Part A): `filters/`, `clips/`, BRIR
   into `hrtf/`, listing controls, `render.output_dir`. Loopback only at
   this point, so nothing new is exposed.
4. **Studio uploads instead of sending paths** when its target is not
   loopback. Usable at once through a tunnel.
5. **The TLS listener, pairing and `remote-clients.json`**, with
   `orender pair`. Roles enforced through step 2's policy.
6. **Studio pairing dialog and role-aware UI.**
7. **Restart under a service manager**: checked, nothing to change (see
   *Restart* above).

Steps 2 to 4 need no cryptography and already make a tunnelled headless
engine fully usable. Steps 5 and 6 remove the need for the tunnel.

## Open questions

- **Head tracking latency.** Should a paired phone send head tracking over
  the TLS stream, or keep UDP for it? If UDP, an authenticated variant
  (a session key from the TLS connection, a MAC and a counter per
  datagram) could let `osc_bind` stay closed to everyone else.
- **Bridges on a headless machine.** Installing or switching a bridge stays
  out of the control surface here. Is a package or SSH step acceptable for
  the headless product, or does it need a signed-bundle mechanism of its
  own?
- **Discovery.** Should the engine announce the listener (mDNS) so Studio
  can list engines, with pairing still required? It reveals the engine's
  presence, nothing more.
- **Two accounts, one config directory.** Decided for #1040 (2026-12-19):
  nothing is shared between accounts. The service keeps the identity and
  `remote-clients.json`, and relays its clients to a player's engine while
  the player holds the control port (*Standby and the relay*). The options
  set aside are in `docs/design/windows-shared-remote-identity.md`.
- **Token lifetime.** Tokens do not expire in this draft; revocation is
  manual. An optional expiry per client is cheap to add.
