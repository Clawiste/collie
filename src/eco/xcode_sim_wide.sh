#!/bin/sh
udid=$1 appearance=$2 location=$3 set=",$4,"
shift 4
failed() {
  case $set in
    *",$1,"*)
      echo "collie: error: couldn't set the simulator's $1 from the profile" >&2
      exit 1
      ;;
  esac
  echo "collie: warning: couldn't reset the simulator's $1" >&2
}
xcrun simctl bootstatus "$udid" -b || exit 1
xcrun simctl ui "$udid" appearance "$appearance" || failed appearance
if [ -n "$location" ]; then
  xcrun simctl location "$udid" set "$location"
else
  xcrun simctl location "$udid" clear
fi || failed location
exec "$@"
