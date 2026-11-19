#!/bin/sh
xcrun devicectl device install app --device "$1" "$2" || exit 1
export DEVICECTL_CHILD_NSUnbufferedIO="${DEVICECTL_CHILD_NSUnbufferedIO:-YES}"
exec xcrun devicectl device process launch --console --terminate-existing --device "$1" "$3"
