# Dibs

```sh
collie dibs acquire port --json
collie dibs acquire postgres --json            # result has service.url
collie dibs list
collie dibs renew <id>
collie dibs release <id>
```

## Who owns what

Every request carries a **holder**:

- In herdr, your pane. Closing it stops and releases everything you started.
- In Claude Code, your session (`claude:<session id>`), shared by its subagents.
- Otherwise the calling shell. Outside herdr, `COLLIE_HOLDER` overrides the session or shell.

Dibs last until released or their 2h TTL, and a build dib until its process exits; processes run
until stopped. `--take` stops another holder's process and takes the target over, so use it only on
purpose.

`release` and `renew` refuse a dib that someone else holds, with code `held`, unless you add
`--take`:

```text
error: dibs 3 (port 3001) is held by w1:p2 (claude); pass --take to release it anyway
```

Releasing it then also stops their process that uses it. `release --pid` needs no `--take`, and the
pane releases and renews whatever you select.

Outside herdr and Claude Code, collie knows you by the shell that calls it. A dib you got in another
terminal then counts as someone else's, and so can one that a script got in `$(…)`, which is a shell
of its own. Set `COLLIE_HOLDER` once, and they are all yours:

```sh
export COLLIE_HOLDER=my-script
id=$(collie dibs acquire port --json | jq .id)
collie dibs release "$id"
```
