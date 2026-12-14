{ lib, ... }:

{
  # MicroVM profile — boots directly on host /dev/kvm via `nix run .#vm`
  users.users.root.initialPassword = "super";

  # Auto-login on serial console for instant local iteration
  services.getty.autologinUser = lib.mkForce "root";

  microvm = {
    hypervisor = "qemu";
    vcpu = 4;
    mem = 2048; # 2 GiB guest RAM (OS uses ~150 MB idle; rest is for agents + zram)

    # Share host /nix/store read-only (zero duplication, instant boot)
    shares = [
      {
        tag = "ro-store";
        source = "/nix/store";
        mountPoint = "/nix/.ro-store";
        proto = "9p";
      }
    ];

    # Ephemeral writable state disk for CoW workspaces & /var/lib/superd
    volumes = [
      {
        image = "super-linux-state.img";
        mountPoint = "/var/lib/superd";
        size = 4096; # 4 GiB sparse image
        fsType = "btrfs";
      }
    ];

    # User-mode networking (outbound internet for LLM APIs & packages, zero host setup)
    interfaces = [
      {
        type = "user";
        id = "eth0";
        mac = "02:00:00:00:00:01";
      }
    ];
  };

  networking.useDHCP = true;
}
