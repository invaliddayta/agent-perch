{
  description = "Agent Perch — multi-agent orchestrator and dashboard (Rust backend/CLI + WASM UI + optional Android & GPU STT)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      # Each piece is built from its own sources only: a commit that touches just the UI rebuilds
      # just the web dist, one that touches just the server just the binaries, docs neither.
      fs = pkgs.lib.fileset;
      crate = c: ./crates + "/${c}";
      nativeCrates = [ "perch-types" "perch-glb" "perch-hw" "perch-core" "perch-spend" "perch-approvals" "perch-usage" "perch-stt" "perch-bridge" "perch-web" "perch-cli" "perch-android" ];
      wasmCrates = [ "perch-ui" "perch-term" "perch-settings" "perch-viewer" ];
      nativeSrc = fs.toSource {
        root = ./.;
        fileset = fs.difference
          (fs.unions ([ ./Cargo.toml ./Cargo.lock ] ++ map crate nativeCrates))
          (fs.unions (map (c: fs.maybeMissing (crate c + "/tests")) nativeCrates));
      };
      webSrc = fs.toSource {
        root = ./.;
        fileset = fs.unions ([ ./Cargo.toml ./web-static ./scripts/build-web.sh (crate "perch-types") (crate "perch-glb") ] ++ map crate wasmCrates);
      };
      # Build timestamp (seconds since epoch) of the deploy tree, in its BUILD_TS file: ready_node /
      # node sync refuse to replace a node's .perch/app/perch with an older build. Not compiled
      # in, or every commit would rebuild every binary.
      buildTs = toString (self.lastModified or 0);
      # `perch` (all of the CLI, web server, bridge). Pure Rust; optional local GPU STT runs
      # via the sibling `perch-stt-worker` (tinygrad).
      perchFor = p: p.rustPlatform.buildRustPackage {
        pname = "perch";
        version = "0.2.0";
        src = nativeSrc;
        cargoLock.lockFile = ./Cargo.lock;
        cargoBuildFlags = [ "-p" "perch-cli" ];
        doCheck = false;
      };
      perch = perchFor pkgs;
      # Static musl node binaries work independently of the node's loader and nixpkgs revision.
      # STT never runs on nodes, so these carry no Python/OpenCL closure.
      nodeFor = p: perchFor p;
      perchAarch64 = nodeFor pkgs.pkgsCross.aarch64-multiplatform.pkgsStatic;
      perchX86_64 = nodeFor pkgs.pkgsStatic;
      # Optional local Fluid Speech Pro 1.0 GPU STT worker (tinygrad).
      # Override DEV (e.g. CL, CUDA, NV, AMD, METAL) or PERCH_STT_DEVICE_FILTER at runtime.
      sttPython = pkgs.python3.withPackages (ps: [ ps.tinygrad ps.safetensors ps.numpy ps.scipy ]);
      sttLlvmLib = pkgs.llvmPackages_21.libllvm.lib;
      perchSttWorker = pkgs.stdenvNoCC.mkDerivation {
        pname = "perch-stt-worker";
        version = "0.2.0";
        src = ./stt-worker;
        dontBuild = true;
        installPhase = ''
          mkdir -p $out/lib/perch-stt-worker/stt_worker $out/bin
          cp *.py $out/lib/perch-stt-worker/stt_worker/
          cat > $out/bin/perch-stt-worker <<EOF
          #!/usr/bin/env bash
          set -euo pipefail
          export DEV="\''${DEV:-CL}"
          export OCL_ICD_VENDORS="\''${OCL_ICD_VENDORS:-${pkgs.mesa.opencl}/etc/OpenCL/vendors}"
          export LD_LIBRARY_PATH="${pkgs.ocl-icd}/lib:${sttLlvmLib}/lib\''${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}"
          export OPENBLAS_NUM_THREADS="\''${OPENBLAS_NUM_THREADS:-2}"
          export OMP_NUM_THREADS="\''${OMP_NUM_THREADS:-2}"
          export CACHEDB="\''${PERCH_STT_CACHE:-\''${XDG_CACHE_HOME:-\$HOME/.cache}/perch-stt/cl_tinygrad_cache.db}"
          export PYTHONPATH="$out/lib/perch-stt-worker"
          exec "${sttPython}/bin/python3" -m stt_worker.worker "\$@"
          EOF
          chmod 755 $out/bin/perch-stt-worker
        '';
      };
      # The browser UI: four wasm crates outside the workspace, each with its own Cargo.lock.
      vendor = crate: pkgs.rustPlatform.importCargoLock { lockFile = ./crates/${crate}/Cargo.lock; };
      webDist = { host ? "perch" }: pkgs.stdenv.mkDerivation {
        pname = "perch-web-dist";
        version = "0.2.0";
        src = webSrc;
        nativeBuildInputs = with pkgs; [ rustc cargo lld wasm-bindgen-cli binaryen ];
        PERCH_DIST_HOST = host;
        PERCH_CARGO_OFFLINE = "1";
        buildPhase = ''
          export HOME=$TMPDIR
          for c in ${toString wasmCrates}; do
            mkdir -p crates/$c/.cargo
            v=${"$"}(case $c in perch-ui) echo ${vendor "perch-ui"};; perch-term) echo ${vendor "perch-term"};; perch-settings) echo ${vendor "perch-settings"};; perch-viewer) echo ${vendor "perch-viewer"};; esac)
            printf '[source.crates-io]\nreplace-with = "vendored"\n[source.vendored]\ndirectory = "%s"\n' "$v" > crates/$c/.cargo/config.toml
          done
          bash scripts/build-web.sh $TMPDIR/dist
          cp -r $TMPDIR/dist $out
        '';
        installPhase = "true";
      };
    in {
      packages.${system} = rec {
        inherit perch;
        perch-stt-worker = perchSttWorker;
        perch-aarch64 = perchAarch64;
        perch-x86_64 = perchX86_64;
        web-dist = webDist { };
        # Lean deploy tree: host binary, web assets, pi extension shim, and node bootstrap.
        # Avoids cross-compiling static musl toolchains or pulling the Python/OpenCL STT closure
        # on a cold Nix store.
        default = pkgs.runCommand "perch-rust-0.2.0" { } ''
          mkdir -p $out/bin $out/pi-ext $out/scripts
          cp ${perch}/bin/perch $out/bin/perch
          install -m755 ${./scripts/node.sh} $out/scripts/node.sh
          cp -r ${web-dist} $out/web-dist
          cp ${./pi-ext/perch.ts} $out/pi-ext/perch.ts
          printf '%s\n' '${buildTs}' > $out/BUILD_TS
        '';
        # Full deploy bundle: adds optional GPU STT worker and static musl binaries for
        # cross-architecture remote nodes (x86_64 + aarch64).
        with-nodes = pkgs.runCommand "perch-rust-with-nodes-0.2.0" { } ''
          mkdir -p $out/bin $out/pi-ext $out/scripts
          cp ${perch}/bin/perch $out/bin/perch
          cp ${perchSttWorker}/bin/perch-stt-worker $out/bin/perch-stt-worker
          cp ${perchAarch64}/bin/perch $out/bin/perch-aarch64
          cp ${perchX86_64}/bin/perch $out/bin/perch-x86_64
          install -m755 ${./scripts/node.sh} $out/scripts/node.sh
          cp -r ${web-dist} $out/web-dist
          cp ${./pi-ext/perch.ts} $out/pi-ext/perch.ts
          printf '%s\n' '${buildTs}' > $out/BUILD_TS
        '';
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          rustc
          cargo
          rustfmt
          clippy
          wasm-bindgen-cli
          binaryen
          lld
          pkg-config
          openssl
          ffmpeg
          git
          rsync
          openssh
          tmux
        ];

        LD_LIBRARY_PATH = "${pkgs.openssl.out}/lib";
      };
    };
}
