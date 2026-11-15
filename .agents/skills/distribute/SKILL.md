---
name: distribute
description: Package the locally installed Zed Dev app into a shareable macOS disk image.
---

# Distribute Zed Dev

Use `/Applications/Zed Dev.app` as the source. Read its embedded commit with `Contents/MacOS/zed --system-specs` and its architecture with `lipo -archs`. These values identify the artifact even when the checkout has moved on.

1. Verify the installed signature. Use `ditto` to copy the app into an empty temporary staging directory. Ad hoc sign only the staged copy with `codesign --force --deep --entitlements "$app/Contents/Resources/zed.entitlements" --sign - "$app"`, then verify its reported commit. Add an `Applications` symlink pointing to `/Applications` beside the app.
2. Create a compressed image outside the staging directory with `hdiutil create -volname "Zed Dev" -srcfolder "$stage" -format UDZO "$image"`. Run `hdiutil verify`, mount read-only with `-nobrowse -noautoopen`, verify the packaged app with `codesign --verify --deep --strict`, check for `Signature=adhoc`, and verify the shortcut. Eject the test volume before removing staging files.
3. Deliver the verified image in Downloads as `Zed-Dev-<first 10 commit characters>-<arch>.dmg`. Preserve any existing image if its content differs, using a unique filename. Report a clickable path, architecture and build SHA. On first launch the recipient may need System Settings → Privacy & Security → Open Anyway. External sharing requires a separate request.
