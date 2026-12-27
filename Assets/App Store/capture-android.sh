#!/bin/zsh
set -euo pipefail
HERE=${0:A:h}
export DEVICE=Android
export ANDROID_DERIVED_DATA=${ANDROID_DERIVED_DATA:-/tmp/SendAndroidScreenshots}
if [[ -n ${SCREENSHOT_ROOT:-} ]];then
    raw="$SCREENSHOT_ROOT/Raw/Android"
else
    raw="$HERE/../Screenshots/Android/Store"
fi
if [[ ${1:-} == --help ]]; then
    print "Use a free Pixel emulator with T3. Set ANDROID_SERIAL and AGENT_DEVICE from device_open."
    "$HERE/compose.swift" --list Android
    exit 0
fi
[[ ${ANDROID_SERIAL:-} == emulator-<-> && -x ${AGENT_DEVICE:-} ]] || { print -u2 "Missing T3 emulator session";exit 2; }
[[ $ANDROID_DERIVED_DATA == /* && ${ANDROID_DERIVED_DATA:A} != / &&
    ${ANDROID_DERIVED_DATA:A} != ${HERE:A:h:h} && ${ANDROID_DERIVED_DATA:A} != ${HERE:A:h:h}/* ]] || exit 2
sdk=${ANDROID_HOME:-"$HOME/Library/Android/sdk"}
adb="$sdk/platform-tools/adb"
id=com.tsubuzaki.AtelierScreenshots.Send
mkdir -p "$ANDROID_DERIVED_DATA"
font=$(mktemp "$ANDROID_DERIVED_DATA/Roboto.XXXXXX")
"$adb" -s "$ANDROID_SERIAL" pull /system/fonts/RobotoFlex-Regular.ttf "$font"
[[ -s "$font" ]] || exit 2
mv "$font" "$ANDROID_DERIVED_DATA/RobotoFlex-Regular.ttf"
[[ ${1:-} != --font ]] || exit 0
languages=("$@")
(( $# )) || languages=(en ja)
for lang in $languages;do
    [[ $lang == en || $lang == ja ]] || exit 2
done
if [[ ${SKIP_BUILD:-0} != 1 ]];then "$HERE/prepare-android.sh";fi
apk=$(<"$ANDROID_DERIVED_DATA/isolated-android-path")
[[ -s "$apk" && $apk == "$ANDROID_DERIVED_DATA"/Android.*/app/build/outputs/apk/debug/app-debug.apk ]] || exit 2
aapt=("$sdk"/build-tools/*/aapt2(.N))
permissions=$("$aapt[-1]" dump permissions "$apk")
[[ $permissions == "package: $id"$'\n'* && $permissions != *android.permission.* ]] || { print -u2 "Unexpected package permissions"; exit 2; }
installed=$("$adb" -s "$ANDROID_SERIAL" shell pm list packages "$id")
if [[ -n $installed ]];then
    previous=$("$adb" -s "$ANDROID_SERIAL" shell dumpsys package "$id")
    [[ $previous == *com.tsubuzaki.WoooshGo.CaptureActivity* && $previous == *DEBUGGABLE* ]] || exit 2
fi
"$adb" -s "$ANDROID_SERIAL" install -t -r "$apk"
export SCREENSHOT_IDS=$("$HERE/compose.swift" --list Android | cut -f2 | paste -sd, -)
DEVELOPER="$(xcode-select -p)/Platforms/MacOSX.platform/Developer"
for lang in $languages; do
    export SCREENSHOT_LANGUAGE=$lang
    export SCREENSHOT_DIR="$raw/$lang"
    DYLD_FRAMEWORK_PATH="$DEVELOPER/Library/Frameworks" DYLD_LIBRARY_PATH="$DEVELOPER/usr/lib" \
        xcrun swift -F "$DEVELOPER/Library/Frameworks" -I "$DEVELOPER/usr/lib" -L "$DEVELOPER/usr/lib" \
        -lXCTestSwiftSupport "$HERE/Capture/AppStoreScreenshots.swift"
done
