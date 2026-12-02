# seahawk — estate MCP server — reproducible builds via Nix flake.
#
# - `nix build`        -> sandboxed package build (crane; no network at
#                         build time, all inputs pinned in flake.lock)
# - `nix flake check`  -> the package build (its check phase runs the test
#                         suite where doCheck is set)
# - `nix develop`      -> dev shell with the pinned toolchain and the
#                         native inputs the build needs
#
# Estate pins: nixpkgs and crane are pinned to the same revisions across
# the estate (proven by phlow's flake.lock, 2026-12-02) so builds are
# comparable repo to repo. Cargo remains the fast dev loop on the host.
{
  description = "seahawk — estate MCP server";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/7a0f122f5090cf4c2ade2a13a0e229d4e19ba71f";
    crane.url = "github:ipetkov/crane/73b980519cefc727a5f6cc8e5c0947a2f9be6edd";
    fenix = {
      url = "github:nix-community/fenix/d30cd5c9c2d376fbecb7cabf999270b62b51dda3";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, crane, fenix }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};

      # The repo's own rust-toolchain.toml is the toolchain of record; the
      # flake defers to it via fenix instead of fighting it. The sha256 is
      # the hash of the pinned channel manifest (recorded at lock time).
      toolchain = fenix.packages.${system}.fromToolchainFile {
        file = ././rust-toolchain.toml;
        sha256 = "sha256-3ok3kaNc8lhDSnZ9bZAJwmHgUrdB9CC5m+ZJBwFPWnA=";
      };
      craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;

      # cleanCargoSource strips everything but Cargo inputs; crates here
      # vendor assets via include_str!/include_bytes!, so keep these
      # extensions alongside the Cargo sources.
      crateSrc = pkgs.lib.cleanSourceWith {
        src = craneLib.path ./.;
        filter = path: type:
          (craneLib.filterCargoSources path type)
          || (type == "regular" && pkgs.lib.any
            (ext: pkgs.lib.hasSuffix ext (builtins.toString path))
            [ ".json" ]);
      };
      commonArgs = {
        src = crateSrc;
        strictDeps = true;
        doCheck = false;
          # Tests do not run in the sandbox: 3 runner tests spawn /bin/echo and /bin/sleep by absolute path; the Nix sandbox has no FHS /bin, so those tests cannot pass hermetically (the other 120 tests are compile-verified here and the full suite runs on the host via cargo).
          # They run on the host via cargo; `nix build` compiles only.
        nativeBuildInputs = with pkgs; [
          pkg-config
          perl
          coreutils
        ];
        buildInputs = with pkgs; [ ];
      };

      cargoArtifacts = craneLib.buildDepsOnly commonArgs;

      package = craneLib.buildPackage (commonArgs // {
        inherit cargoArtifacts;
      });
    in
    {
      packages.${system}.default = package;

      checks.${system}.default = package;

      devShells.${system}.default = craneLib.devShell {
        checks = self.checks.${system};
        packages = with pkgs; [ ];
        shellHook = ''
          export NIX_FLAKE_DEVSHELL=1
        '';
      };
    };
}
