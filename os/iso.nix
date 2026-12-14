{ lib, ... }:

{
  # Bare-metal bootable minimal ISO profile — build with `nix build .#iso`
  isoImage.volumeID = lib.mkForce "SUPER_LINUX";
  isoImage.squashfsCompression = "zstd -Xcompression-level 6";

  # Allow passwordless root shell on local console for live testing/installation
  users.users.root.initialHashedPassword = "";
}
