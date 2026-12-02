{
  description = "perch Android app: Gradle-free APK build; Rust engine libperch_android.so (arm64-v8a) + thin Java shim";

  # Same nixpkgs pin as the reference app (flake.lock), so the SDK paths match.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  # aapt2/d8 ship only for x86_64-linux hosts.
  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        config = { allowUnfree = true; android_sdk.accept_license = true; };
      };
      sdkFor = extra: (pkgs.androidenv.composeAndroidPackages ({
        platformVersions = [ "35" ];
        includeNDK = false;
      } // extra)).androidsdk;
      sdk = sdkFor {
        buildToolsVersions = [ "35.0.0" ];
        includeEmulator = false;
        includeSystemImages = false;
      };
      root = "${sdk}/libexec/android-sdk";
      # Rust for aarch64-linux-android: nixpkgs' cross rustc (std for the target) and the NDK 27
      # clang wrapper (pkgsCross.aarch64-android-prebuilt) as the linker.
      cross = pkgs.pkgsCross.aarch64-android-prebuilt;
      rustcAndroid = cross.buildPackages.rustc;
      cargoAndroid = cross.buildPackages.cargo;
      ndkCc = cross.stdenv.cc;
      # Emulated Pixel for layout checks (Android 35 with Google APIs, x86_64 with KVM).
      emu = sdkFor {
        includeEmulator = true;
        includeSystemImages = true;
        systemImageTypes = [ "google_apis" ];
        abiVersions = [ "x86_64" ];
      };
      emuRoot = "${emu}/libexec/android-sdk";
    in
    {
      packages.${system} = {
        inherit sdk rustcAndroid cargoAndroid ndkCc;
      };
      devShells.${system} = {
        default = pkgs.mkShell {
          packages = [ sdk pkgs.jdk17 pkgs.zip pkgs.android-tools pkgs.python3 rustcAndroid cargoAndroid ndkCc ];
          ANDROID_HOME = root;
          BUILD_TOOLS = "${root}/build-tools/35.0.0";
          ANDROID_JAR = "${root}/platforms/android-35/android.jar";
          RUST_TARGET = "aarch64-linux-android";
          CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = "${ndkCc}/bin/${ndkCc.targetPrefix}cc";
          # 16 KB pages (Android 15+ devices may use them): page-align the .so's segments.
          CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS = "-C link-arg=-Wl,-z,max-page-size=16384";
          # ring's C/asm parts (cc-rs)
          CC_aarch64_linux_android = "${ndkCc}/bin/${ndkCc.targetPrefix}cc";
          AR_aarch64_linux_android = "${ndkCc}/bin/${ndkCc.targetPrefix}ar";
          # The wrapper links against API 35 stubs; build.sh checks every symbol the .so imports
          # against the NDK's API 33 stubs (minSdk 33).
          NDK_API33_LIBS = "${ndkCc.cc}/toolchain/sysroot/usr/lib/aarch64-linux-android/33";
        };
        emulator = pkgs.mkShell {
          packages = [ emu pkgs.android-tools ];
          ANDROID_HOME = emuRoot;
          ANDROID_SDK_ROOT = emuRoot;
        };
      };
    };
}
