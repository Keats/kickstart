{
  description = "A scaffolding tool to get new projects up and running quickly";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixos-unstable";
  };

  outputs = {
    self,
    nixpkgs,
    ...
  }: let
    systems = import ./nix/package-systems.nix;
    eachSystem = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
  in {
    devShells = eachSystem (pkgs: {
      default = pkgs.mkShell {
        packages =
          (with pkgs; [
            rustc
            cargo
            rustfmt
          ])
          ++ [
            self.packages.${pkgs.stdenv.hostPlatform.system}.default
          ];
      };
    });

    packages = eachSystem (pkgs: rec {
      kickstart = pkgs.callPackage ./nix/package.nix {};

      default = kickstart;
    });
  };
}
