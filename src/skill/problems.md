# Problems

`collie problems` lists this worktree's build warnings, errors and lint (from its targets' builds,
not `exec` runs) and its `TODO`/`FIXME`/`HACK` comments, one per line in the compiler's shape
(`path:line:col: warning: …  [target]`). It's display only: it never fails, and whether a warning
matters is the project's call, not collie's.

```bash
# only what this branch added: on lines added since it left the default branch
collie problems --new
# scan the TODOs again (otherwise again only after a target's run ends)
collie problems --rescan
# items with their sources (target, run, log cursor), totals, the base branch
collie problems --json
```

- Another worktree, a submodule or a separate clone inside this folder has a list of its own: run
  `collie problems` in it. Outside git, the list has the runs of every folder below.
- A file's warnings stay until it's rebuilt: an incremental Xcode build doesn't repeat the warnings
  of files it didn't compile, so a no-op build doesn't clear them. A warning that went away because
  another file changed stays until its own file changes.
- A build that failed with no error on a file (a signing error, a crashed compiler, only
  `** BUILD FAILED **`) is one error item without a path, `error: <its first error line>  [target]`,
  until the target's next run. On a branch it counts as new.
- `new` compares with `origin/HEAD` (else `main`/`master`), uncommitted edits included.
- An untracked file is invisible to both `new` and the TODO scan until you `git add` it.
