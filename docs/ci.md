# CI on the same machine

A GitHub Actions self-hosted runner on a collie host can make each job hold a build slot, ahead of
waiting agents, with no workflow change: the runner's job hooks take the slot for the job's worker
process and give it back.

```sh
# job-started.sh
export COLLIE_HOLDER=ci
/Users/<you>/.local/bin/collie dibs acquire build --wait --priority ci --pid "$PPID" \
  --name "$GITHUB_REPOSITORY#$GITHUB_RUN_NUMBER" || echo "collie: no build slot taken"
```

```sh
# job-completed.sh
COLLIE_HOLDER=ci /Users/<you>/.local/bin/collie dibs release --pid "$PPID" || true
```

In the runner's `.env`, then restart the runner service:

```dotenv
ACTIONS_RUNNER_HOOK_JOB_STARTED=/abs/path/job-started.sh
ACTIONS_RUNNER_HOOK_JOB_COMPLETED=/abs/path/job-completed.sh
```

- The slot belongs to `$PPID`, the job's worker: its process tree counts toward the limits, and the
  slot is freed within about 5 s of it exiting (a cancelled job included), even if the completed
  hook never runs.
- `|| …`: a failing hook can fail the job, and collie being down must never break CI; the job then
  runs without a slot. A job waiting for a slot when the daemon restarts carries on without one too;
  after an update it queues again, perhaps at another place.
- Absolute paths: the runner's `PATH` may lack `~/.local/bin`.
- The runner must run as your own macOS user, with the same `HOME` (and `COLLIE_STATE_DIR`, if set):
  the socket is per user and state dir, and another account would get a daemon and a queue of its
  own. `collie status` from a hook shows which one it reached.
- Keep the daemon out of the runner's reach: started from a job, it would be the job's child, and
  the runner kills what a job leaves behind — the daemon, and every process it runs. So `collie`
  doesn't start a daemon inside a job (`RUNNER_TRACKING_ID` set); run it as a LaunchAgent instead,
  in `~/Library/LaunchAgents/dev.collie.daemon.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.collie.daemon</string>
  <key>ProgramArguments</key>
  <array><string>/Users/you/.local/bin/collie</string><string>daemon</string><string>--foreground</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict>
</plist>
```

`launchctl load ~/Library/LaunchAgents/dev.collie.daemon.plist` starts it (stop a running daemon
first).
