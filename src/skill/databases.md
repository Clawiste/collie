# Databases

For schema, migration or query work, call dibs on a throwaway Postgres or Redis in Docker, and
use its URL. Each dib is its own fresh container on a free port, bound to 127.0.0.1.

```bash
# postgres:17; --image pgvector/pgvector:pg15 for another
collie dibs acquire postgres --json
# redis:7
collie dibs acquire redis --json
# the result's service.url, e.g. postgres://collie:collie@127.0.0.1:54320/collie or redis://127.0.0.1:63790
# --local: the database is on this machine's localhost
DATABASE_URL=<service.url> collie exec --local --name migrate -- diesel migration run
# deletes the container and its data
collie dibs release <id>
```

- The call returns once the database accepts connections. The first use of an image pulls it,
  which can take minutes: `--timeout MS` (default 120000) bounds the pull and then the start. On
  code `timeout` while pulling, the pull goes on: acquire again a little later.
- Code `no_docker`: Docker isn't running. Ask the user to start Docker Desktop; collie never starts
  it.
- They are dibs, not part of a `run`: they stay until you release them, your herdr pane closes,
  or their 2h TTL runs out (`collie dibs renew <id>`), and survive a daemon restart or
  `collie daemon stop`. Release them when done; their data is gone with the container.
- `--preferred` and `--wait` don't apply (`bad_request`); every acquire starts a new container.
