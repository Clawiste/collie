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
