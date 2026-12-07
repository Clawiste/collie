#!/bin/sh
xcrun devicectl device install app --device "$1" "$2" || exit 1
export DEVICECTL_CHILD_NSUnbufferedIO="${DEVICECTL_CHILD_NSUnbufferedIO:-YES}"
udid=$1 bundle=$3
shift 3
exec xcrun devicectl device process launch --console --terminate-existing --device "$udid" \
  "$bundle" "$@"
