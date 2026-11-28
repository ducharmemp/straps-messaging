# Straps Android

The Android app imports an app-role pairing through the operating system document picker, confirms the HTTPS relay origin and pair identity, displays received text, and submits replies. Refresh and retry require a foreground button action. The app contains no remote command execution, service, notification permission, background polling, or automatic refresh.

## Private state

`WrappedState` encrypts the entire endpoint snapshot with an AndroidKeyStore AES-256-GCM key. The snapshot lives in `Context.noBackupFilesDir`. Each save calls `AtomicFile.startWrite`, writes ciphertext, synchronizes the file descriptor, calls `finishWrite`, checks the persisted ciphertext, and synchronizes the parent directory. The endpoint reserves encryption usage and saves retry ciphertext before network submission. One process-wide executor owns one endpoint client across Activity recreation. A storage failure closes the endpoint client.

Backup and device transfer exclude application state. The window blocks screenshots and recent-task previews. The app does not save the reply composer in Activity instance state. A pending pairing preview remains in process memory across Activity recreation; process death discards the preview. Pairing import cannot replace existing state. Clearing app data requires provisioning a fresh pair and revoking the old credentials; do not reimport an old pairing after state loss. Screen confirmation does not authenticate a pairing file. Obtain the file through a confidential authenticated channel and verify the origin and pair through that channel.

## Toolchain

The project pins JDK 17, Kotlin 2.0.21, Gradle 8.12.1 with the distribution SHA-256 checksum, Android Gradle Plugin 8.8.2, compile/target SDK 35, and build tools 35.0.0. Minimum Android version is API 26. The app compiles `../jvm/src/main/kotlin/straps/message/Codec.kt` and `Endpoint.kt`; it excludes the JVM command-line launchers.

From the workspace root, use an Android SDK whose licenses you have accepted yourself:

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
export JAVA_HOME="$(nix eval --raw "$ref#jdk17.outPath")"
export ANDROID_HOME=/path/to/your/android-sdk
(cd straps-message-protocol/android && nix shell "$ref#jdk17" -c ./gradlew --no-daemon :app:assembleDebug :app:assembleDebugAndroidTest)
```

The debug APK path is `app/build/outputs/apk/debug/app-debug.apk`. No release signing identity is included.

## Checks without SDK license acceptance

The alternate source-check build uses the Apache-licensed Android 15 framework artifact published by Robolectric. It compiles the production Android Kotlin sources and instrumentation Java source, then runs JVM pairing-document checks. It does not create an APK or execute Android framework, Activity, AtomicFile, or AndroidKeyStore code.

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
export JAVA_HOME="$(nix eval --raw "$ref#jdk17.outPath")"
(cd straps-message-protocol/android && nix shell "$ref#jdk17" -c ./gradlew --no-daemon -c compile.settings.gradle clean test)
```

Set `-Dcounterfactual=bytes`, `pair`, `origin`, `role`, `https`, `limit`, or `malformed` to invert each JVM check. Each invocation must fail at the named assertion. Run without the property afterwards and require a passing result.

## Disposable emulator instrumentation

After building both APKs, install them only on a fresh disposable emulator. Specify the emulator serial for every `adb` command; never use an attached physical device. Run:

```sh
adb -s emulator-5554 install app/build/outputs/apk/debug/app-debug.apk
adb -s emulator-5554 install app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk
adb -s emulator-5554 shell am instrument -w straps.message.android.test/straps.message.android.PrivateStateTest
```

Require `result=private state checks passed` and `INSTRUMENTATION_CODE: -1`. The instrumentation checks a fresh state file, wrapping, reload, absence of plaintext in ciphertext, and authentication failure after tampering. It deletes its disposable state afterwards. It has not run in the current environment because the SDK license remains unaccepted and no SDK or emulator is installed. The APK build attempt failed with `SDK location not found`; Nix SDK composition refused `android-sdk-license`. No license was accepted and no physical device was accessed.
