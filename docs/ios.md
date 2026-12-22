# iOS

```sh
collie run "MyApp DEV"                          # own simulator, build, install, launch
collie wait --until launched --timeout 540000 "MyApp DEV"
collie run --build-only "MyApp DEV"             # compile only: generic simulator, no dibs
collie sims                                     # installed runtimes, device types, physical devices
collie sims set "MyApp DEV" --slim on           # store: slim simulators for this target
collie sims template "MyApp DEV"                # save your signed-in simulator as the starting point
collie exec --sim --name unit -- xcodebuild test … -destination id={udid}
```

Taps, typing and screenshots go through the Xcode MCP's `DeviceInteraction*` tools on the UDID
collie gave you.
