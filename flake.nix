{
  description = "Open remote consoles (VNC, OpenStack, OCI, serial) by name";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # Builds the dependencies in their own derivation, so CI caches and hosts
    # reuse them instead of recompiling every crate on each change.
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      crane,
    }:
    let
      packageFor = pkgs: pkgs.callPackage ./nix/package.nix { craneLib = crane.mkLib pkgs; };
      # The flake's own package is the default, so the modules need no overlay.
      withPackage =
        module:
        { lib, pkgs, ... }:
        {
          imports = [ module ];
          programs.console.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
      eachSystem = flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          console = packageFor pkgs;
        in
        {
          packages = {
            default = console;
            inherit console;
          };

          apps.default = {
            type = "app";
            program = "${console}/bin/console";
          };

          # The package build runs the unit tests.
          checks = {
            inherit console;
            # Evaluates a NixOS system with the module and checks the
            # generated configuration.
            nixos-module =
              let
                nixos = nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.console = {
                        enable = true;
                        settings = {
                          defaults.keymap = "de";
                          consoles.lab = {
                            type = "vnc";
                            port = 5901;
                          };
                        };
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "none";
                        fsType = "tmpfs";
                      };
                      system.stateVersion = "25.05";
                    }
                  ];
                };
                file = nixos.config.environment.etc."console/config.toml".source;
              in
              assert builtins.elem console nixos.config.environment.systemPackages;
              pkgs.runCommand "console-nixos-module-check" { } ''
                ${console}/bin/console --config ${file} ls > $out
                grep -q '^lab ' $out
              '';
          };

          formatter = pkgs.nixfmt;

          devShells.default = pkgs.mkShell {
            inputsFrom = [ console ];
            packages = with pkgs; [
              cargo
              rustc
              clippy
              rustfmt
              cargo-deny
              rust-analyzer
              nixfmt
              statix
              deadnix
              openssh
              # openh264 (the scrcpy H.264 decoder) is built from source.
              nasm
              scrcpy
            ];
          };
        }
      );
    in
    eachSystem
    // {
      # Expose both Linux architectures to Circus.
      hydraJobs = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (system: {
        packages = self.packages.${system};
        checks = self.checks.${system};
      });

      overlays.default = _final: prev: {
        console = packageFor prev;
      };

      nixosModules.default = {
        key = "github:pschmitt/console#nixosModules.default";
        imports = [ (withPackage ./nix/nixos.nix) ];
      };
      nixosModules.console = self.nixosModules.default;

      homeManagerModules.default = {
        key = "github:pschmitt/console#homeManagerModules.default";
        imports = [ (withPackage ./nix/home-manager.nix) ];
      };
      homeManagerModules.console = self.homeManagerModules.default;
    };
}
