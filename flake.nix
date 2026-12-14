{
  description = "super-linux — Minimal AI-native NixOS + native superd 500-agent runtime (x86_64 + Apple Silicon aarch64)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    microvm = {
      url = "github:astro/microvm.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, microvm, ... }:
    let
      supportedSystems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;

      mkSuperd = system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "superd";
          version = "0.4.0";
          src = ./superd;
          cargoLock.lockFile = ./superd/Cargo.lock;
        };

      mkSystem = system: extraModules:
        nixpkgs.lib.nixosSystem {
          inherit system;
          modules = [
            {
              nixpkgs.overlays = [
                (_final: _prev: {
                  superd = mkSuperd system;
                })
              ];
            }
            ./os/kernel.nix
            ./os/base.nix
          ] ++ extraModules;
        };
    in
    {
      packages = forAllSystems (system:
        let
          superdPkg = mkSuperd system;
        in
        {
          default = superdPkg;
          superd = superdPkg;
          vm = self.nixosConfigurations."super-linux-vm-${system}".config.microvm.declaredRunner;
          iso = self.nixosConfigurations."super-linux-iso-${system}".config.system.build.isoImage;
        });

      nixosConfigurations = {
        # Fast KVM microVM targets (`nix run .#vm`)
        super-linux-vm-x86_64-linux = mkSystem "x86_64-linux" [
          microvm.nixosModules.microvm
          ./os/microvm.nix
        ];
        super-linux-vm-aarch64-linux = mkSystem "aarch64-linux" [
          microvm.nixosModules.microvm
          ./os/microvm.nix
        ];

        # Bare-metal minimal ISO targets (`nix build .#iso`)
        super-linux-iso-x86_64-linux = mkSystem "x86_64-linux" [
          "${nixpkgs}/nixos/modules/installer/cd-dvd/installation-cd-minimal.nix"
          ./os/iso.nix
        ];
        super-linux-iso-aarch64-linux = mkSystem "aarch64-linux" [
          "${nixpkgs}/nixos/modules/installer/cd-dvd/installation-cd-minimal.nix"
          ./os/iso.nix
        ];

        # Bare-metal NVIDIA GPU + NVMe KV-cache compute appliance target
        super-linux-gpu-x86_64-linux = mkSystem "x86_64-linux" [
          "${nixpkgs}/nixos/modules/installer/cd-dvd/installation-cd-minimal.nix"
          ./os/iso.nix
          ./os/gpu.nix
        ];
      };

      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              rustc
              cargo
              rustfmt
              clippy
              rust-analyzer
              pkg-config
              btrfs-progs
              sccache
              qemu_kvm
            ];
          };
        });
    };
}
