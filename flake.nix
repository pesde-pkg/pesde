{
  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
    systems.url = "github:nix-systems/default";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crate2nix = {
      url = "github:nix-community/crate2nix";
      inputs = {
        cachix.follows = "";
        crate2nix_stable.follows = "";
        flake-compat.follows = "";
        nix-test-runner.follows = "";
        nixpkgs.follows = "nixpkgs";
        nixpkgs_stable.follows = "";
      };
    };
  };
  outputs =
    {
      nixpkgs,
      systems,
      rust-overlay,
      crate2nix,
      ...
    }:
    let
      inherit (nixpkgs) lib;
    in
    {
      formatter = lib.genAttrs (import systems) (system: nixpkgs.legacyPackages.${system}.nixfmt-tree);
      packages = lib.genAttrs (import systems) (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};

          cargoShim = pkgs.writeShellScript "cargo-workspace-root-shim" ''
            printf '{"workspace_root":"%s"}' "$PWD"
          '';

          cargoNix = crate2nix.tools.${system}.appliedCargoNix {
            name = "pesde";
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./crates
              ];
            };
            manifestsOnly = true;
            crate2nixConfig = {
              baseConfig = "0.16";
              featureUnification = "package";
              # build breaks with this on
              applyCargoProfiles = false;
              toolchain = {
                file = ./rust-toolchain.toml;
                rustOverlay = rust-overlay;
              };
              localCrates = {
                env.SQLX_OFFLINE = "1";
                preConfigure = ''
                  export CARGO=${cargoShim}
                '';
              };
            };
          };

          pesde = cargoNix.workspaceMembers.pesde.build.overrideAttrs {
            env.CARGO_BIN_NAME = "pesde";
          };
          registry = cargoNix.workspaceMembers."pesde-registry".build;
        in
        {
          default = pesde;
          inherit pesde registry;
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          registry-image = pkgs.dockerTools.buildLayeredImage {
            name = "pesde-registry";
            tag = "latest";
            contents = [ pkgs.dockerTools.caCertificates ];
            config = {
              Entrypoint = [ (lib.getExe registry) ];
              Labels."org.opencontainers.image.source" = "https://github.com/pesde-pkg/pesde";
            };
          };
        }
      );
    };
}
