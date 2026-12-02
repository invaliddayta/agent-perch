#!/usr/bin/env bash
# A headless emulated Pixel 9 Pro (1280x2856, density 480 = ~427x952 dp, punch-hole cutout,
# gesture navigation) for layout checks of the app. Runs inside the flake's emulator shell (KVM).
#
#   android/emulator.sh start            boot it (AVD in ~/.cache/perch-avd), install build/perch.apk
#   android/emulator.sh shot NAME        screenshot to build/shots/NAME.png
#   android/emulator.sh adb ARGS...      adb against the emulator
#   android/emulator.sh hosts NAME       resolve NAME to the host's loopback (10.0.2.2) in the emulator
#   android/emulator.sh stop             shut it down and delete the screenshots
# EMU_APK=FILE installs FILE at start instead of build/perch.apk (e.g. the old app, to test an update);
# `hosts` needs EMU_FLAGS=-writable-system at start. Test perch with a real certificate on 127.0.0.1:
# PERCH_HOST=127.0.0.1 PERCH_PORT=4331 PERCH_PUBLIC_URL=https://NAME:4331/ and a copy of ~/.perch/tls.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
if [ -z "${ANDROID_SDK_ROOT:-}" ]; then
	exec nix develop --no-write-lock-file "$here#emulator" -c "$0" "$@"
fi
export ANDROID_AVD_HOME=${ANDROID_AVD_HOME:-$HOME/.cache/perch-avd}
export ANDROID_EMULATOR_HOME=$ANDROID_AVD_HOME ANDROID_USER_HOME=$ANDROID_AVD_HOME
PORT=5584
SERIAL=emulator-$PORT
A() { adb -s "$SERIAL" "$@"; }
image=$(ls -d "$ANDROID_SDK_ROOT"/system-images/android-35/google_apis/x86_64)

case ${1:-} in
start)
	mkdir -p "$ANDROID_AVD_HOME/pixel9pro.avd"
	cat >"$ANDROID_AVD_HOME/pixel9pro.ini" <<EOF
avd.ini.encoding=UTF-8
path=$ANDROID_AVD_HOME/pixel9pro.avd
target=android-35
EOF
	cat >"$ANDROID_AVD_HOME/pixel9pro.avd/config.ini" <<EOF
image.sysdir.1=${image#"$ANDROID_SDK_ROOT"/}/
abi.type=x86_64
hw.cpu.arch=x86_64
hw.cpu.ncore=4
hw.ramSize=4096
hw.lcd.width=1280
hw.lcd.height=2856
hw.lcd.density=480
hw.keyboard=no
hw.gpu.enabled=yes
hw.gpu.mode=swiftshader_indirect
disk.dataPartition.size=4G
EOF
	# shellcheck disable=SC2086
	nohup emulator -avd pixel9pro -port $PORT ${EMU_FLAGS:-} -no-window -no-audio -no-boot-anim -no-snapshot -wipe-data \
		>"$ANDROID_AVD_HOME/emulator.log" 2>&1 &
	A wait-for-device
	until [ "$(A shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; do sleep 2; done
	# Punch-hole camera like the Pixel's, gesture navigation.
	A shell cmd overlay enable com.android.internal.display.cutout.emulation.hole >/dev/null 2>&1 ||
		A shell cmd overlay enable com.android.internal.display.cutout.emulation.corner >/dev/null 2>&1 || true
	A shell cmd overlay enable com.android.internal.systemui.navbar.gestural >/dev/null 2>&1 || true
	A shell settings put global window_animation_scale 0
	A shell settings put global transition_animation_scale 0
	A install -r -g "${EMU_APK:-$here/build/perch.apk}" >/dev/null
	echo "booted $SERIAL; $(A shell wm size | tr -d '\r') $(A shell wm density | tr -d '\r' | head -1)"
	;;
shot)
	mkdir -p "$here/build/shots"
	A exec-out screencap -p >"$here/build/shots/${2:?name}.png"
	echo "$here/build/shots/$2.png"
	;;
adb) shift; A "$@" ;;
hosts)
	A root >/dev/null; A wait-for-device
	if ! A remount 2>&1 | grep -qi "remount succeeded"; then # the first time: verity off, reboot
		A reboot; A wait-for-device
		until [ "$(A shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; do sleep 2; done
		A root >/dev/null; A wait-for-device; A remount >/dev/null
	fi
	A shell "grep -q ' ${2:?name}\$' /system/etc/hosts || echo '10.0.2.2 $2' >>/system/etc/hosts"
	A shell ping -c1 -W2 "$2" | head -1
	;;
stop) A emu kill >/dev/null 2>&1 || true; rm -rf "$here/build/shots" ;;
*) sed -n 2,9p "$0"; exit 2 ;;
esac
