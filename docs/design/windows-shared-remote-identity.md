# Windows: one pairing for the service and a player's engine (#1040)

Design note. Decision taken on 2026-12-19: **option C**. The renderer
service keeps the authenticated listener and relays to a player's
engine. Nothing is shared between accounts.

## The problem

On Windows, every engine uses `%ProgramData%\omniphony` as its config
directory: the renderer service (`NT SERVICE\omniphony-renderer`) and the
engine a player embeds (the user's account). The engine's TLS identity
(`remote-identity.pem`) and client registry (`remote-clients.json`) are
private to the account that made them (`sys::private_file`: protected DACL
`D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)`, and `open_private` refuses
another account's file). Only one of the two engines can therefore run the
authenticated listener. A remote Studio paired with one loses the engine
when the standby handover gives the control ports to the other, which
happens every time a player starts.

An identity per account is not a fix: the Studio pins one certificate per
address.

## Options considered

### A: share each file with the service and interactive users (rejected)

The engine would create both files with Modify for the service SID and for
`INTERACTIVE` (`S-1-5-4`), and accept any owner. This needs no installer
change. But every account that logs on interactively would read the
private key, and could pose as the engine to paired Studios on the
network. That reverses the owner-only promise of `SECURITY.md` and
`docs/crypto-inventory.md`.

### B: an administrator-made credentials folder (rejected)

The installer and Studio's "Install service" would create
`%ProgramData%\omniphony\remote-control\`, owned by the administrators,
with Modify for the service and for the installing account. The engine
would trust the folder rather than each file's owner. Exposure is limited
to the accounts an administrator names, but the key is still widened to a
second account. It also needs a folder protocol (checks, migration,
refusals) in the engine, the installer and Studio. The maintainer
preferred to widen nothing.

### C: the service keeps the listener and relays (chosen)

The key and the registry stay private to one account. When the service
yields the control ports to a player's engine, it keeps its authenticated
listener and relays each admitted session to that engine over loopback.
Loopback is already trusted. The rest of this note describes C.

## Design

### 1. A relayed session on the loopback stream

A client of the loopback stream transport may say, in its **first**
packet, that it carries a remote client's session:

```
/omniphony/relay/session <role: viewer|operator|admin> <name>
```

The engine's stream reader handles this before anything from that
connection is queued for dispatch, and answers it first with
`/omniphony/relay/session/ok <role> <session> <instance>`, `session`
being its number for the connection and `instance` a number random to
its process. From then on the connection has that
role, for good, exactly as if the client had been admitted by the
authenticated listener: the same `remote_policy::refusal`, the same
`allow_absolute`, the same measurement and head-tracking gates. These are
all keyed off `Peer::role()`. The packet is only honoured as the first
one. `local` is not a role it can name. A loopback client is already
`Role::Local`, so declaring a remote role can only lower its rights,
never raise them. No credential crosses the relay: the service has
already checked the token.

The relay forwards nothing until it has read that answer with the role it
asked for. An engine older than revision 15 does not know the address: it
answers nothing and would go on treating the connection as local, so the
relay ends the session instead.

A remote client therefore gets through the relay exactly what the player's
engine would give it directly, and no more. This is the engine's own
check, in the engine that acts.

### 2. The relay keeps its own checks

The relay checks every packet before forwarding it, the way the
dispatcher routes it:

- `/omniphony/control/*` messages go through `remote_policy::refusal`
  for the session's role, with the service's own `RendererControl`
  (same config directory, same stores);
- pairing addresses are refused (pairing is asked from the engine's
  machine);
- head-tracking packets and bundles are refused to a viewer;
- a guarded bundle (`/omniphony/control/guard`, #928) is checked control by
  control, as the engine dispatches it: the ones the role may not send are
  taken out and each refused, the others go on behind the guard, which only
  the player's engine can compare with its instance and profile. The guard
  goes on even alone, so a stale one is still said (with the refusals of
  what was taken out, which the engine alone would not add); a bundle that is not
  well formed is refused whole, as the engine refuses it. Any other bundle
  goes on only when all it holds may, and is dropped otherwise;
- an undecodable packet is not forwarded: it is answered as the engine
  answers one (`/omniphony/state/control_error "" undecodable <reason>`),
  at the engine's rate (one answer each 5 s, over every relayed session),
  its reason cut as the engine cuts its own (256 bytes, `…` included).

A refused packet is answered on the client's connection the way the
engine answers it (`/omniphony/state/control_error <addr> not_allowed
<reason>`), and is not forwarded. What passes is checked again by the
player's engine (section 1). The two checks intersect, so the relay can
only narrow what a client gets.

### 3. The authenticated listener outlives standby

Today the listener is part of the control listener's feeds. It stops at
standby and is bound again, with both files re-read, at every resume. In
C it belongs to the `OscSender` for its whole life: bound once, with one
`RemoteAuth`. A route says where an admitted session goes:

| State of the engine holding the listener | Route |
|---|---|
| listening (holds the control port) | local: served by this engine's dispatcher, as today |
| standby (a player holds the port) | relay to the engine holding it now, at `osc_rx_port` on its loopback address: the standby's own `osc_bind` when that is a loopback address, else the loopback address the yield request came from (the player asks from its own), `127.0.0.1` when it came from none |
| between the two, or shutting down | closed: admitted sessions are ended |

Every change of route ends every open remote session, local or relayed,
so that no session outlives the engine it was set up with. Clients
reconnect, as they do today at each handover, and are routed afresh. A
relayed session also ends when the player's engine closes its side (the
player quits), and when it cannot be connected (nobody holds the port).
Revoking a client ends its relayed sessions as well as its direct ones:
the relay sends `/omniphony/relay/session/revoked <session> <instance>`
on a new loopback connection of its own (only the engine with that
instance acts on it: session numbers count per process), so the revocation does not wait behind
what the session sent, and the player's engine drops what that session
sent and has not handled yet, as it does for a revoked client of its own.

Engine → client traffic is written straight to the TLS connection, with
no queue in between. A slow client therefore slows the loopback
connection, and the player's engine applies its own policy (drop
telemetry, end the session on state) as it would for a direct client. A
client that stops reading altogether is let go once a write to it has
waited 20 seconds, so it cannot hold the relay's threads and sockets.

The relay answers what it refuses itself in the order the client sent
it. It numbers each sync it passes on (an argument of its own, put first
and taken off the acknowledgement again; a sync so near the packet bound
that the number would push the acknowledgement past it goes on as the
number alone, and the relay keeps the client's bytes to rebuild the
acknowledgement) and, for a packet it refuses,
sends the engine a sync of its own instead: the refusal goes to the
client when that sync is acknowledged, after the engine's answers to
everything sent before. A client's own syncs come back with its own
arguments.

### 4. The player's engine and the relay

- The yield reply (`/omniphony/yield/resume_port <port>`) gains a second
  argument: the port the yielder keeps relaying remote control on
  (absent: none). Older engines read the first argument only.
- An engine that took the control port from a relaying yielder does not
  open an authenticated listener of its own. It could not bind the port,
  and on Windows it could not read the files anyway. That holds for an engine
  with a config directory, an identity and a port of its own too: it serves
  the standby's clients, and those paired with it cannot connect meanwhile.
- Pairing requests (`/omniphony/pair/{begin,list,revoke,withdraw}`) that reach
  that engine are forwarded to the yielder's standby socket, off the
  dispatcher thread, and its answer is sent back. Each client's requests
  are forwarded one after another, so its answers come in the order it
  asked; past four waiting, a request is refused, in that order too.
  The engine reads the yield reply for as long as it negotiates the port,
  so a standby slow to answer is still heard. `orender pair` and
  Studio's pairing panel work unchanged while a film plays. The answer
  carries the service's fingerprint and port, which are what the new
  client must pin and reach. If the yielder has gone meanwhile (the
  service was stopped), the forwarded request is answered with that,
  after two seconds at most.
- Two players may ask before the port is free: the standby advertises one
  resume port per handover, so whichever takes the control port reaches it.
- A player that takes the port between two owners (the one before it left,
  the standby has not bound it yet) asks nobody, and is told nothing. The
  standby cannot see who holds the port, only that it is held: while it is,
  it sends its yield reply to the control port, from its resume socket, at
  each probe (2 s) and as soon as a resume has failed. An engine without a
  pairing desk takes that as the answer to a yield request of its own; one
  that has a desk, or forwards already, ignores it. It is taken only from
  the socket it names, on `127.0.0.1`, so no remote client, and no program
  speaking for another's socket, redirects pairing. An engine that displaced
  another standby still resumes that one.
- Studio's pairing panel (#1075, which landed first and took contract
  revision 16; guarded bundles took 17, so this forwarding is revision 18) adds
  `/omniphony/pair/withdraw` and lets any pairing request end with
  `[instance i]`, the epoch of the engine it is meant for, which every
  other engine refuses. The forwarding engine handles them as follows,
  or Studio's pairing section would break while a film plays:
  - `withdraw` is a pairing request like the other three: forwarded by
    the engine, and by the relay only as a top-level message
    (`is_pairing` in `osc.rs`, `check_message` in `osc/relay.rs`).
  - The forwarding engine checks `instance` against its own epoch,
    which is the one the client read, and refuses a mismatch itself. It
    then forwards the request without that argument, since the service
    has an epoch of its own and would refuse it every time ("another
    engine"). It stamps its own epoch on the answer it passes back.

### 5. Windows: remote control is the service's

- An engine that is not the service (`!sys::windows::running_as_service()`)
  and finds the `omniphony-renderer` service installed never opens an
  authenticated listener of its own. Opening one would make credentials
  that diverge from the service's. Its pairing answer and its log say
  why, and what to do. Every reason starts "remote control on this machine
  is the renderer service's (omniphony-renderer), and needs it running",
  then:
  - service stopped when this engine started: close the player, start the
    service (from Studio, or `sc start omniphony-renderer`), open the player
    again; it starts only by hand unless its start type is Automatic;
  - service running, but it did not hand this engine the control port: ask
    again in a few seconds if another player has just closed (the service
    then says that it relays, section 4); otherwise its log says why (no
    `render.remote_control_port`, files it may not read, a control port held
    when it started): close the player, settle that, restart the service;
  - the service manager could not be asked: the log says why, and the
    engine stays off (fail closed).
- With no service installed, behaviour is today's: the player's engine
  owns its files.
- **Install** (installer `/SERVICE` and upgrades of a machine that has
  the service; Studio's "Install service"): an existing
  `remote-identity.pem` and `remote-clients.json` are handed to the
  service account by `orender hand-remote-files --to service`, which the
  installer and Studio's elevated install script run after the config
  grants. The protected DACL names `OWNER RIGHTS`, so the new owner gets
  full access and the previous one loses it. Pairings made with the
  player's engine are kept.
- **Removal** (Studio's "Uninstall service", the uninstaller): once the
  service has stopped (Studio waits up to 30 seconds, and skips the
  handover with a warning past that) and before it is deleted, `orender
  hand-remote-files --to me` hands the files to the account that removes
  the service, so its player's engine can read them again. If that cannot
  be done, the engine's refusal names the file, and says how to hand it
  over or to delete it and pair again.
- **Why in the engine, not `icacls /setowner`.** The config directory is
  writable by every user, so a check of the name followed by `icacls`
  on the name could be raced: a hard link to another file, or a link,
  swapped in between, would give that file to the service, or to the
  administrator removing it. `sys::private_file::hand_over` does it on one
  handle opened without following a link (`FILE_FLAG_OPEN_REPARSE_POINT`),
  shared for reading only, checked there (a regular file, one name), and
  sets the owner and the protected DACL together on that handle
  (`SetKernelObjectSecurity`), as the engine's reads already do. Its
  folder is held open meanwhile, shared for reading and writing but not
  for deleting, so it cannot be renamed; a folder that is a link, or whose
  resolved path is not the one asked for (a link further up), is refused.
  Only a file owned by SYSTEM, the administrators, the account running it
  or (handing back) the service is handed over, and only when its access is
  private already (a protected DACL that grants nobody but SYSTEM, the
  administrators and its owner), as the engine creates it: a file another
  user put there, or could have rewritten under its owner's name, is not
  made the service's. Naming the service's account as the owner takes the restore privilege, which
  the elevated caller enables. A failure is said, never fatal to the
  install or the removal. The window of Studio's elevated script closes
  with it, so the script says it by its exit code (2: done, but
  remote-control files are there and were not handed over), and Studio
  shows what to run.

### 6. Unix

The relay (sections 1–4) is platform-neutral, and runs wherever an
engine yields with remote control on. On Unix the two engines usually run
under one account and could share the files directly, but one code path
is simpler and is what the Linux CI exercises. Section 5 is Windows-only.
`sys::private_file` is unchanged on every platform.

## Every way the relay can be in or out of step

| Case | What happens | Covered by |
|---|---|---|
| Player starts (service yields) | Route becomes relay; open sessions end; reconnecting clients are relayed | PR 2 |
| Player stops (resume sent) | Route becomes local; relayed sessions end; reconnecting clients are served locally | PR 2 |
| Player crashes (no resume) | Relayed sessions end when the loopback connection drops; new ones fail to connect and end; the standby's port probe resumes the service | PR 2 |
| Resume while the port is still held | The service stands by again on the same resume socket: route stays relay, the relayed sessions and the ended ones kept for a revocation go on, pairing still forwarded | PR 2 |
| Standby gone, a pairing request on the player's engine | Refused at once (the resume port refuses); the gone standby is forgotten, so the player's next engine decides afresh | PR 2 |
| Revocation while the player's engine is busy | The word goes on its own connection before the revocation is answered; the relayed connection is shut down after it | PR 2 |
| Player's engine of revision 15 to 17 | It ignores the relay port in the yield reply and finds the authenticated port held: no pairing or revoking from its control port while it plays, but it takes the relayed sessions, so clients paired already keep control. It asks from `127.0.0.1`: bound to another loopback address while the standby listens on every address, it is relayed to where it does not listen, and the sessions end | PR 2 (documented) |
| Service stops while relaying | The listener closes with the process; a pairing request on the player's engine is answered that the standby could not be asked | PR 2 |
| Service stops, player then starts | The player has no yielder; on Windows with the service installed it opens no listener, and says the service was not running | PR 3 |
| The player's engine has its own config directory, with remote control on | When it took the control port from a relaying standby, or on Windows with the service installed, it opens no listener. Behind a standby, it serves the standby's clients, and its pairing requests go to the standby. Clients paired with it cannot connect meanwhile | PR 2 (documented) |
| Both engines at once: service plays, player has OSC off | The player never binds the ports, so there is no relay; remote clients control the service, as today | PR 2 (test) |
| Both engines at once: service started while a player holds the port | The service runs without a control port, as today (its log says so), until it is restarted with the player closed; the player says so (the service was not running when it started) | PR 3 (reason); starting in standby is a follow-up |
| Revocation while relaying | Forwarded to the service; its sweep ends the relayed sessions, and the player's engine drops what they queued | PR 2 |
| Pairing while relaying | Forwarded to the service's standby socket | PR 2 |
| A track change in the player (a successor engine in its process) | The successor keeps the relay and forwards as well | PR 2 |
| A relayed client stops reading | Let go after 20 seconds of a blocked write | PR 2 |
| A client revoked just after its relayed session ended | The engine is still told (15 s, the last 16 sessions of each client), unless the port changed hands since; only the engine that numbered the session acts on the word, which names its instance (session numbers count per process) | PR 1, PR 2 |
| Player A quits, player B takes the port before the service binds it again | B finds the port free and asks nothing: the service's resume fails and it stands by again relaying to A's address, and says there that it relays: B, on that address, serves the relayed sessions and forwards pairing from then on (section 4). With a service on every address and A and B on different loopback addresses, B hears nothing and the relayed sessions end until the next handover | PR 2 |
| Players A and B both ask for the port before it is free | Both are told the same resume port; the winner reaches the standby. A standby on every address relays to the address of the last to ask | PR 2 |
| Upgrade or install with files the player made | Handed to the service | PR 4 |
| Service removed | Files handed back to the removing account | PR 4 |
| Service removed by an administrator approving another user's prompt | The files go to that administrator; the user pairs again | PR 4 (documented) |
| A credential file of another user's in the config directory | Refused, left as it is; the service says why | PR 4 |
| A credential file other accounts have access to | Refused, left as it is: they may have written it | PR 4 |
| The config folder, or a folder above it, swapped for a link during the handover | Refused: the folder is held open, not deletable, and its resolved path must be the one asked for | PR 4 |
| Studio run from a folder users can write | Not run elevated; Studio names the command to run | PR 4 |
| Service removed by hand, its files left behind | Handed back: the service's SID is made from its name, existing or not | PR 4 |
| A path given with short (8.3) names | Not a link: both sides compared in their long form | PR 4 |
| A relay hello that is not the first packet, or on the authenticated listener | Ignored and not answered: the connection stays as it was | PR 1 |
| A first relay hello naming `local`, an unknown role or no name | The connection ends, unanswered | PR 1 |
| The player's engine is older than revision 15 | No answer to the hello: the relay ends the session, nothing forwarded; no remote control while it plays | PR 2 |

## Pull requests (stacked)

1. Engine: the relayed session (section 1), with tests that a relayed
   session's refusals are a direct session's, role by role. This note
   is included.
2. Engine: the listener outlives standby and relays; the yield reply
   names the relay, and the player's engine opens no listener behind it
   and forwards pairing (sections 2, 3 and 4), with end-to-end tests
   through two engines. Pairing and revoking keep working while a player
   plays from this change on.
3. Engine: the Windows "service installed" rule with its reasons
   (section 5).
4. `sys::private_file::hand_over` and `orender hand-remote-files`; the
   installer and Studio hand the files to the service at install and back
   at removal; docs (`remote-control.md`, `SECURITY.md`,
   `installer.md`, `crypto-inventory.md`).

The service's start type is not changed (Manual by default): the docs
say remote control needs it running. Changing it in the installer is
the maintainer's call.
