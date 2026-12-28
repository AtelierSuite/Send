#!/bin/zsh
set -euo pipefail
HERE=${0:A:h}
PROJECT=${HERE:h:h}
DD=${ANDROID_DERIVED_DATA:-/tmp/SendAndroidScreenshots}
[[ $DD == /* && ${DD:A} != / && ${DD:A} != ${PROJECT:A} && ${DD:A} != ${PROJECT:A}/* ]] || exit 2
export JAVA_HOME=${JAVA_HOME:-$(/usr/libexec/java_home -v 17)}
export ANDROID_HOME=${ANDROID_HOME:-"$HOME/Library/Android/sdk"}
mkdir -p "$DD"
build=$(mktemp -d "$DD/Android.XXXXXX")
cd "$PROJECT/Android"
rsync -a --exclude=/app/build --exclude=/app/.cxx --exclude=.DS_Store app build.gradle.kts gradle gradle.properties gradlew settings.gradle.kts "$build/"
cd "$build"
mkdir -p app/src/debug/java
cp "$HERE/Capture/Android/CaptureActivity.kt" app/src/debug/java/
components=app/src/main/java/com/tsubuzaki/WoooshGo/ui/TransferComponents.kt
sed -i '' 's|secondsLeft / SAS_TIMEOUT_SECONDS|42 / SAS_TIMEOUT_SECONDS|;s/R.string.sas_expires_in, secondsLeft/R.string.sas_expires_in, 42/' "$components"
grep -q '42 / SAS_TIMEOUT_SECONDS' "$components"
grep -q 'sas_expires_in, 42' "$components"
cp "$HERE/Capture/Android/AndroidManifest.xml" app/src/main/AndroidManifest.xml
sed -i '' 's/applicationId = "com.tsubuzaki.WoooshGo"/applicationId = "com.tsubuzaki.AtelierScreenshots.Send"/' app/build.gradle.kts
grep -q 'applicationId = "com.tsubuzaki.AtelierScreenshots.Send"' app/build.gradle.kts
unset WOOOSH_UPLOAD_KEYSTORE WOOOSH_UPLOAD_KEYSTORE_PASSWORD WOOOSH_UPLOAD_KEY_ALIAS WOOOSH_UPLOAD_KEY_PASSWORD
./gradlew --no-daemon --offline --max-workers=3 :app:assembleDebug
apk="$build/app/build/outputs/apk/debug/app-debug.apk"
[[ -s $apk ]] || exit 1
print -r -- "$apk" > "$DD/isolated-android-path"
