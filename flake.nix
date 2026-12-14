{
  description = "Experimental build system";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.flake-utils.url = "github:numtide/flake-utils";
  inputs.fenix = {
    url = "github:nix-community/fenix";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      fenix,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};

        deps = [
          pkgs.rustc
          pkgs.cargo
          pkgs.cargo-insta

          pkgs.go-task
          pkgs.rust-analyzer
          pkgs.gdb
          # Nightly rustfmt for unstable import options (see rustfmt.toml)
          fenix.packages.${system}.latest.rustfmt

        ];

      in
      {

        devShells.default = pkgs.mkShell {
          buildInputs = deps;
        };
      }
    );
}
