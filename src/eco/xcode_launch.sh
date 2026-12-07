#!/bin/sh
[ "$5" = 1 ] && open "devices://device/open?id=$1"
for d in "$HOME"/Library/Caches/collie.*.*; do
  p=${d##*/collie.}
  p=${p%%.*}
  case $p in '' | *[!0-9]*) continue ;; esac
  [ -d "$d" ] && ! kill -0 "$p" 2>/dev/null && rm -rf "$d"
done
out=$(mktemp -d "$HOME/Library/Caches/collie.$$.XXXXXX") || exit 1
trap 'kill $log $tails 2>/dev/null; rm -rf "$out"' EXIT
trap 'exit 143' TERM INT
xcrun simctl spawn "$1" log stream --style ndjson --level debug --predicate "process == \"$4\"" &
log=$!
xcrun simctl install "$1" "$2" || exit 1
# As Xcode does: with stdout a file, print() would otherwise only show up when its buffer fills or
# the app exits.
export SIMCTL_CHILD_NSUnbufferedIO="${SIMCTL_CHILD_NSUnbufferedIO:-YES}"
# The first launch on a freshly slimmed device (simslim 0.13, iOS 27.0) takes ~6 s and often fails
# "did not return a process handle" (NSPOSIXErrorDomain 3) though the app did start; so does a
# relaunch that terminates that app. Asking again without terminating gets the running app's pid (or
# launches it, if it really didn't start).
udid=$1 bundle=$3
shift 5
launch() {
  terminate=$1
  shift
  xcrun simctl launch ${terminate:+"$terminate"} --stdout="$out/stdout" --stderr="$out/stderr" \
    "$udid" "$bundle" "$@"
}
if ! launched=$(launch --terminate-running-process "$@" 2>"$out/launch"); then
  cat "$out/launch" >&2
  grep -q "did not return a process handle" "$out/launch" || exit 1
  echo "collie: launch failed, retrying"
  sleep 1
  launched=$(launch "" "$@") || exit 1
fi
echo "$launched"
tail -F -n +1 "$out/stdout" 2>/dev/null &
tails=$!
tail -F -n +1 "$out/stderr" >&2 2>/dev/null &
tails="$tails $!"
while kill -0 "${launched##*: }" 2>/dev/null; do sleep 1; done
sleep 1
