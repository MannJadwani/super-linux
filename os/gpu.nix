{ pkgs, lib, config, ... }:

{
  # Optional bare-metal NVIDIA GPU + NVMe KV-cache tier profile for super-linux.
  # Import this module on bare-metal GPU hosts to run continuous-batched local
  # coding subagents (vLLM / SGLang / llama.cpp) and NVMe-tiered KV caches (MFlashKV).

  hardware.graphics.enable = true;
  services.xserver.videoDrivers = [ "nvidia" ];

  hardware.nvidia = {
    modesetting.enable = true;
    open = lib.mkDefault true; # Supported on Turing / Ampere (RTX 3060+) / Ada / Blackwell
    nvidiaSettings = false;    # Headless compute appliance — no GUI control panel
    package = config.boot.kernelPackages.nvidiaPackages.stable;
  };

  # Kernel tuning for GPU + high-throughput NVMe KV-cache offloading (O_DIRECT / io_uring / DMA)
  boot.kernelParams = [
    "iommu=pt"             # Low-overhead passthrough IOMMU for NVMe/GPU DMA
    "default_hugepagesz=2M"
    "hugepagesz=2M"
    "hugepages=1024"       # 2 GiB pinned 2M hugepages for fast pinned host/KV buffers
  ];

  environment.systemPackages = with pkgs; [
    nvme-cli
    pciutils
    sccache
  ];
}
