# Send screenshots

Each device has eight scenes in English and Japanese. The mobile images fill the canvas edge to edge. The composer adds no text or device frame.

iPhone uses 1242 × 2688 pixels. To export at the original 1206 × 2622 resolution, run `./compose.swift "iPhone 6.3"`. iPad uses 2064 × 2752 pixels. Mac uses a native window and any attached sheet, centered on a 2880 × 1800 gradient in the app’s accent color.

Run these commands from this directory. The list shows the device, shot ID and both scene names in display order. The names are for review only.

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

The Swift verifier checks scene counts, matching IDs in both languages, distinct captures, canvas size and RGB opacity. It recomposes each export and compares the pixels. Inspect the native UI in both languages for legibility, missing content, open alerts and cropping. The older images in `Archive` are excluded.

## Mac windows

Build on the host. Use the shared Parallels VM named macOS for the running app, with the desktop signed in and available. The capture script waits for the VM lock, verifies the transferred app and helper, then launches a uniquely named Debug copy. It saves only the app's own windows and any required sheets. Set MAC_DERIVED_DATA to an absolute folder outside the checkout to customize the build location.

```sh
./capture-mac.sh en ja
./compose.swift Mac
./compose.swift --verify Mac
```

## Google Play

Use a free Pixel emulator with T3. Set ANDROID_SERIAL and AGENT_DEVICE from device_open. The Android SDK, Java 17 and the project's Gradle dependencies must be available locally. The script builds a separate Debug app from a copy, with no network, camera or storage permissions. The original project and the installed Send app are left alone. The QR code contains a fictional club name and cannot pair devices.

```sh
./capture-android.sh en ja
./compose.swift Android
./compose.swift --verify Android
```

Android uses the Pixel display at 1080 × 2424 pixels. Without a SCREENSHOT_ROOT override, Android input goes to ../Screenshots/Android/Store and output goes to ../Google Play Store/Screenshots. Each has en and ja subfolders. The default composition command handles only Apple platforms.

With Pillow installed, use `python3 "../Google Play Store/generate.py"` to regenerate the Play icon and feature graphic along with the Android set. The former font argument is ignored. Edge-to-edge screenshots need no external fonts.

## Shot list

### iPhone

| ID | English | 日本語 |
| --- | --- | --- |
| `01-devices` | Send to Devices Nearby | 近くのデバイスにすぐ送れる |
| `02-offer` | Choose What to Accept | 受け取るファイルを確認 |
| `03-transfer` | Track Each Transfer | 転送の進み具合を確認 |
| `04-pair` | Pair With a QR Code | QRコードでペアリング |
| `05-trusted` | Verify pairing codes | ペアリングコードを確認 |
| `06-outgoing` | Verify the sender | 送信元を確認 |
| `07-received` | Completed transfers | 転送完了 |
| `08-settings` | Transfer preferences | 転送の設定 |

### iPad

| ID | English | 日本語 |
| --- | --- | --- |
| `01-devices` | Send to Devices Nearby | 近くのデバイスにすぐ送れる |
| `02-offer` | Choose What to Accept | 受け取るファイルを確認 |
| `03-transfer` | Track Each Transfer | 転送の進み具合を確認 |
| `04-pair` | Pair With a QR Code | QRコードでペアリング |
| `05-trusted` | Verify pairing codes | ペアリングコードを確認 |
| `06-outgoing` | Verify the sender | 送信元を確認 |
| `07-received` | Completed transfers | 転送完了 |
| `08-settings` | Transfer preferences | 転送の設定 |

### Mac

| ID | English | 日本語 |
| --- | --- | --- |
| `01-devices` | Send to Devices Nearby | 近くのデバイスにすぐ送れる |
| `02-pair` | Compare pairing codes | コードで相手を確認 |
| `03-transfer` | Track Each Transfer | 転送の進み具合を確認 |
| `04-offer` | Incoming files | 受信するファイル |
| `05-trusted` | Pair with a QR code | QRコードでペアリング |
| `06-outgoing` | Verify the sender | 送信元を確認 |
| `07-received` | Completed transfers | 転送完了 |
| `08-settings` | Transfer preferences | 転送の設定 |

### Android

| ID | English | 日本語 |
| --- | --- | --- |
| `01-nearby` | Find nearby devices | 近くのデバイスを探す |
| `02-review` | Choose what to accept | 受け取るファイルを確認 |
| `03-transfer` | Track each transfer | 転送の進み具合を確認 |
| `04-code` | Pair with a QR code | QRコードでペアリング |
| `05-trusted` | Verify pairing codes | ペアリングコードを確認 |
| `06-outgoing` | Verify the recipient | 送信先を確認 |
| `07-received` | Completed transfers | 転送完了 |
| `08-settings` | Transfer preferences | 転送の設定 |
