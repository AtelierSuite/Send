# Send screenshots

Run these commands from this directory. The Swift composer lists the shot IDs and both localized headlines in display order.

```sh
./compose.swift --list
./compose.swift --check
```

Choose a free iPhone Pro simulator with T3 device_list and device_open. Set UDID to its identifier and AGENT_DEVICE to the exact command returned by device_open. The host XCTest suite uses that session to stage the native app, wait for localized controls and capture each display at full resolution. The Debug copy has its own bundle identifier and local fixtures.

```sh
export UDID="<simulator identifier>"
export AGENT_DEVICE="<absolute path from device_open>"
DEVICE=iPhone ./capture.sh en ja
./compose.swift iPhone
./compose.swift --verify iPhone
```

For iPad, use a portrait 13-inch iPad Pro. Export the matching UDID and AGENT_DEVICE again.

```sh
DEVICE=iPad SKIP_BUILD=1 ./capture.sh en ja
./compose.swift iPad
./compose.swift --verify iPad
```

Use SCREENSHOT_ROOT to direct raw captures and exports to a separate directory. Without it, Raw and the device folders here are used. Keep the same root for capture, composition and verification. Set ONLY to a comma-separated list of IDs for retakes. Use SKIP_BUILD=1 only with a current build. DERIVED_DATA must be outside the project.

Verification checks the exact ID sets in English and Japanese, distinct captures, one-line headlines, glyph bounds, canvas size, RGB opacity and the complete rendered output. Review the images together for content, localization and unexpected UI before using them.

## Mac windows

Build on the host. Use the shared Parallels VM named macOS for the running app, with the desktop signed in and available. The capture script waits for the VM lock, verifies the transferred app and helper, then launches a uniquely named Debug copy. It saves only the app's own windows and any required sheets. Set MAC_DERIVED_DATA to an absolute folder outside the checkout to customize the build location.

```sh
./capture-mac.sh en ja
./compose.swift Mac
./compose.swift --verify Mac
```

## Existing commands

Use the commands above for capture and composition. The Swift composer handles the Mac layout as well as the mobile layouts.

Archive holds earlier images. The composer ignores that folder.

## Google Play

Use a free Pixel emulator with T3. Set ANDROID_SERIAL and AGENT_DEVICE from device_open. The Android SDK, Java 17 and the project's Gradle dependencies must be available locally. The script builds a separate Debug app from a copy, with no network, camera or storage permissions. The original project and the installed Send app are left alone. The QR code contains a fictional club name and cannot pair devices.

```sh
./capture-android.sh en ja
./compose.swift Android
./compose.swift --verify Android
```

The Play Store set uses the existing 1440 × 2560 canvas and Roboto Flex from the emulator. Run `./capture-android.sh --font` to refresh the font without building. The cache lives under ANDROID_DERIVED_DATA, which defaults to /tmp/SendAndroidScreenshots. Without a SCREENSHOT_ROOT override, Android input goes to ../Screenshots/Android/Store and output goes to ../Google Play Store/Screenshots. Each has en and ja subfolders. The default composition command handles only Apple platforms.

With Pillow installed, use `python3 "../Google Play Store/generate.py"` to regenerate the Play icon and feature graphic along with the Android set. It accepts the existing optional Roboto Flex file argument.
