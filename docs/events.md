# Following changes

A program that shows what collie runs, such as the mod for the Herdr desktop app, doesn't have to
ask for `collie status` again and again. It asks for what changed since its last message, in one of
two ways that send the same messages:

- `collie events` prints one message and exits. It works anywhere, also over `ssh`.
- A port on this machine keeps one connection open and sends each message as it comes. It is off
  until you turn it on.

## `collie events`

```bash
collie events                                         # everything there is now
collie events --since "$cursor" --logs "$run"         # what changed since, and that run's log
```

Without `--since` it answers at once. With it, it waits up to `--timeout` (20 s) for a change, and
prints a message without changes when none came. `--logs` can be repeated; records are held for up
to `--group` (500 ms), so a busy log comes in a few large messages. It never starts a daemon:
without one it fails with the code `unavailable`.

A log you begin to follow starts at its last `--tail` records (200). From then on the cursor holds
your place in it, and no record is left out, however far you fall behind. To jump to the end
instead, drop the log for one message: ask without it, then with it again.

## Messages

Each is one line of JSON, in ASCII only (`\u017e` for `ž`), of at most 256 KB:

```json
{"protocol":1,"cursor":"…","reset":false,"more":false,"processes":[],"records":[]}
```

| Key | Holds |
| --- | --- |
| `protocol` | the version of these messages, `1` |
| `cursor` | where this message ends: the next `--since` |
| `reset` | `true`: forget the processes, `leases`, `queue` and `builds` you had, they come again; keep the logs |
| `more` | `true`: more is waiting; ask again at once, with `--group 0s` so the rest isn't held |
| `processes` | each process that is new or changed, as in `collie status --json` |
| `gone` | the ids of processes no longer in `status` |
| `leases`, `queue`, `builds` | each as in `status`, whole, when it changed |
| `records` | new log records, each with its `process`; `cut` when its line was too long to send |

A key without news is left out. A cursor from before the daemon restarted or was updated gives
`reset`, never an error, so a reader only ever keeps the last cursor. Each log you still follow goes
on from its place in that cursor: no record comes twice. Over the port there is nothing to ask for:
after `more` the next message comes by itself.

## The port

Turn it on in `~/.config/collie/config.toml`; it opens within 5 seconds, without a restart:

```toml
[desktop]
enabled = true
```

The daemon then listens on `127.0.0.1`, on a free port, and writes the port and a token to
`desktop.json` in its state dir (`~/.local/state/collie`), which only you can read. Both are new
each time the daemon starts or is updated. Whoever has the token can do what the `collie` command
can, except stop or update the daemon. `enabled = false` closes every connection and deletes the
file; while the config has a mistake in it, the port stays as it was. At most 32 connections are
served at once; the next one waits until one of them closes.

The first line you send is the hello, with the token and, to go on from an earlier connection, its
cursor:

```json
{"protocol":1,"token":"…","since":"…","logs":["cargo test-17"],"log_group_ms":500,"tail":200}
```

Messages follow as things change. After 20 s without one comes a message without changes, so silence
for longer means the connection is dead. A refused hello gets one `error`, whose code is `protocol`
(the `protocol` beside it is the daemon's), `bad_token` or `bad_request`, and the connection closes.

Requests go over the same connection and are answered by `id`, between the messages:

```json
{"id":7,"method":"history","params":{"cwd":"/work/app","holder":"me"}}
{"id":7,"result":{"runs":[]}}
```

- A request is one line of at most 256 KB. One that is longer, or isn't a JSON object, gets an
  `error` whose `id` is null, and the connection goes on.
- `follow` with `{"logs":[…]}` replaces the runs whose logs you get. A run you followed already goes
  on from where it was.
- The methods are those of collie's own socket, except `daemon.stop`, `daemon.update` and the ones
  that stream (`subscribe`, and `logs` with `follow`): the messages take their place.
- `run`, `build` and `exec` take the terminal to show with the process as `"terminal":"…"` in their
  `params`. The CLI fills it in from `HC_TERMINAL_ID`; over the port you pass it yourself.
- `lease.release` and `lease.renew` of a dib that another `holder` has are refused with code `held`,
  unless their `params` have `"take":true`.
- `run`, `build`, `exec` and dibs on a simulator or a database also take `"within":"…"`, the id of
  the run they are asked for from. The CLI fills it in from `COLLIE_RUN`, which collie sets in every
  command it runs. While an update waits for that run, the request isn't held.
- While an update waits, `run`, `build`, `exec` and dibs on a simulator or a database can stay
  unanswered until it is over or cancelled, unless `within` names a run it waits for.
- Keep your side open until the answer came. Closing it ends the connection.
- A daemon that stops or is updated closes the connection, sometimes before you hear that its runs
  ended.
- An answer longer than 256 KB comes in several lines, `{"id":7,"part":"…","more":true}`, whose
  parts together are the answer's JSON.
- An `error` holds a `code` and a `message`, as from the CLI with `--json`. When the daemon refused
  the request because it moves to another build, `resend` beside it holds the `params` to change
  before you send it again once you are connected.
