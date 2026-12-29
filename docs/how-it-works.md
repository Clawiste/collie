# How it works

- A single daemon per user listens on a Unix socket in the state dir and owns every process, lease
  and log. `collie` commands are thin clients that start it on first use.
- Each process runs in its own process group, so stop and timeouts take its whole tree down.
- Logs live in `~/Library/Caches/collie/logs` (macOS) or `$XDG_CACHE_HOME/collie/logs`, pruned after
  7 days or past 500 MB, except each target's latest run in a dir that still exists.
- Database dibs survive a daemon restart; processes don't. `collie daemon stop` stops everything it
  runs, for every holder.
- `collie daemon update` is no restart: the daemon becomes the new build in the same process, so its
  servers and apps run on (see [Updating](usage.md#updating)).
- The daemon can also listen on a port of this machine, for the Herdr desktop app; that is off until
  you turn it on (see [Following changes](events.md)).
