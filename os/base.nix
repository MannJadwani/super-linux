{ pkgs, lib, ... }:

{
  system.stateVersion = "25.11";

  networking.hostName = lib.mkDefault "super-linux";

  # Strip desktop, documentation, audio, and printing bloat to keep idle RAM minimal (~150 MB)
  documentation.enable = false;
  documentation.man.enable = false;
  documentation.doc.enable = false;
  documentation.info.enable = false;
  documentation.nixos.enable = false;

  services.printing.enable = false;
  services.pipewire.enable = false;
  services.pulseaudio.enable = false;
  hardware.bluetooth.enable = false;
  programs.command-not-found.enable = false;

  # Compressed in-RAM swap (zram) prevents slow disk swap thrashing during build spikes
  zramSwap = {
    enable = true;
    algorithm = "zstd";
    memoryPercent = 50;
  };

  # Allow dynamically linked glibc binaries downloaded by agents (Bun, Claude Code, wheels, etc.)
  programs.nix-ld = {
    enable = true;
    libraries = with pkgs; [
      stdenv.cc.cc.lib
      zlib
      openssl
      curl
      libuv
      icu
      sqlite
    ];
  };

  # Core headless AI-agent runtime toolchain (shared read-only from /nix/store)
  environment.systemPackages = with pkgs; [
    superd
    git
    ripgrep
    fd
    jq
    tmux
    bubblewrap
    btrfs-progs
    fuse-overlayfs
    e2fsprogs
    sccache
    uv
    curl
    cacert
    htop
  ];

  # Enable Nix flakes & automatic store deduplication
  nix.settings = {
    experimental-features = [ "nix-command" "flakes" ];
    auto-optimise-store = true;
  };

  # Dedicated cgroup v2 slice for all agent tool/build workloads
  systemd.slices."super-agents" = {
    description = "Resource-controlled slice for parallel AI agent workloads";
    sliceConfig = {
      CPUAccounting = true;
      MemoryAccounting = true;
      IOAccounting = true;
      TasksAccounting = true;
      # Reserve ~15% headroom so the OS & superd daemon always stay responsive
      MemoryHigh = "80%";
      MemoryMax = "90%";
      CPUWeight = 80;
    };
  };

  # Native superd system daemon: CoW workspaces, zero-shell DSL tools, burst scheduler
  systemd.services.superd = {
    description = "super-linux AI-native agent system daemon";
    wantedBy = [ "multi-user.target" ];
    after = [ "local-fs.target" "network.target" ];
    serviceConfig = {
      ExecStart = "${pkgs.superd}/bin/superd --socket /run/superd/superd.sock --state-dir /var/lib/superd --max-heavy-jobs 2";
      RuntimeDirectory = "superd";
      RuntimeDirectoryMode = "0755";
      StateDirectory = "superd";
      StateDirectoryMode = "0755";
      Restart = "always";
      RestartSec = "1s";
      OOMScoreAdjust = -500; # Protect the coordinator daemon from OOM kills
    };
  };

  # Remote management over SSH
  services.openssh = {
    enable = true;
    settings = {
      PermitRootLogin = lib.mkDefault "yes";
      PasswordAuthentication = lib.mkDefault true;
    };
  };

  # Keep journald logs bounded in RAM
  services.journald.extraConfig = ''
    Storage=volatile
    RuntimeMaxUse=64M
  '';
}
