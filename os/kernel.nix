{ pkgs, lib, ... }:

{
  # Latest mainline kernel for sched_ext, modern eBPF, io_uring, Btrfs, OverlayFS, Landlock
  boot.kernelPackages = lib.mkDefault pkgs.linuxPackages_latest;

  # Kernel parameters tuned for fast headless boot & modern cgroups v2
  boot.kernelParams = [
    "systemd.unified_cgroup_hierarchy=1"
    "psi=1" # Enable Pressure Stall Information (/proc/pressure/*) for superd burst control
  ];

  # Sysctl tuning for dozens of concurrent coding agents, watchers, and sockets
  boot.kernel.sysctl = {
    # File watchers & open descriptors (LSPs, build tools, parallel workspaces)
    "fs.inotify.max_user_watches" = 1048576;
    "fs.inotify.max_user_instances" = 8192;
    "fs.file-max" = 2097152;

    # Memory behavior tuned for zram + low-latency agent bursts
    "vm.swappiness" = 100;
    "vm.vfs_cache_pressure" = 50;
    "vm.dirty_background_ratio" = 5;
    "vm.dirty_ratio" = 15;

    # High-concurrency local sockets & API connections
    "net.core.somaxconn" = 4096;
    "net.ipv4.tcp_fastopen" = 3;

    # Allow unprivileged sandboxing (bubblewrap / user namespaces)
    "kernel.unprivileged_userns_clone" = 1;
  };
}
