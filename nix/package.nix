{
  clippy,
  git,
  lib,
  rustPlatform,
  rustfmt,
  tzdata,
  ...
}: let
  manifest = fromTOML (builtins.readFile ../Cargo.toml);

  bin = (builtins.elemAt manifest.bin 0).name;
in
  rustPlatform.buildRustPackage {
    inherit (manifest.package) version;

    pname = manifest.package.name;

    src = ../.;

    cargoLock.lockFile = ../Cargo.lock;
    cargoBuildFlags = ["--bin" bin "--features" "cli"];

    nativeCheckInputs = [
      git
      clippy
      rustfmt
    ];

    checkPhase = ''
      export TZDIR=${tzdata}/share/zoneinfo

      cargo fmt -- --check
      cargo clippy --workspace --all-targets --all-features -- -D warnings      
      cargo test --features "internal-nix" 
    '';

    meta = {
      inherit (manifest.package) description;

      homepage = "https://github.com/Keats/kickstart";
      license = lib.licenses.mit;
      mainProgram = bin;
      platforms = import ./package-systems.nix;
    };
  }
