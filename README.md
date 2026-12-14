<div align="center">
  <img src="assets/icon.svg" width="84" height="84" alt="super-linux logo">
  <h1>super-linux</h1>
  <p>
    <strong>An AI-native Micro-OS &amp; Rust runtime for running hundreds of coding agents in parallel.</strong><br>
    One Rust core &rarr; <strong>500 parallel agents in 24.6 MiB RAM</strong> natively on Linux, <em>and</em> a <strong>196 KB gzipped offline Browser Micro-OS</strong> (WASM + Cache API + OPFS).
  </p>
  <p>
    <img src="https://img.shields.io/badge/version-0.4.0-10b981?style=flat-square" alt="Version 0.4.0">
    <img src="https://img.shields.io/badge/rust-8_crates_%C2%B7_48_tests-f97316?style=flat-square" alt="Rust 8 crates">
    <img src="https://img.shields.io/badge/wasm-196_KB_gzipped-6366f1?style=flat-square" alt="WASM 196 KB gzipped">
    <img src="https://img.shields.io/badge/NixOS-x86__64_%7C_aarch64-3b82f6?style=flat-square" alt="NixOS x86_64 and aarch64">
    <img src="https://img.shields.io/badge/500_agents-24.6_MiB_RAM-0ea5e9?style=flat-square" alt="500 agents in 24.6 MiB RAM">
  </p>
</div>

---

## Why `super-linux`?

Running dozens or hundreds of parallel coding agents on a normal workstation hits four hard walls:

1. **Runtime bloat:** 500 Node/CLI agent processes consume ~125 GiB of RAM before writing a single line of code.
2. **Duplicate workspaces & language servers:** Every agent copies repos/`node_modules`/`target/` and spawns its own `tsserver` or `rust-analyzer`.
3. **Build storms:** Simultaneous `cargo test`, `npm test`, and `pytest` runs thrash CPU cores and swap until the machine freezes or OOM-kills.
4. **Heavy browser VMs vs. cloud sandboxes:** Cloud sandboxes cost per-minute with network latency, while emulated x86 browser VMs download 100+ MB and run 10x–30x slower.

**`super-linux` replaces per-agent OS, shell, workspace, and LSP bloat with shared zero-copy primitives**—compiling the same Rust core to both **native Linux (with NixOS)** and a **sub-200 KB WebAssembly Browser Micro-OS** cached offline in the browser.

---

## Measured Benchmarks

All numbers below were measured live on a **15 GiB RAM / 12-core Linux 7.2 Btrfs machine** (zero mocked shortcuts for filesystem, HTTP, or WASM ABI calls):

| Workload | Traditional Approach | `super-linux` v0.4 | Speedup / Savings |
| :--- | :--- | :--- | :--- |
| **Native 500 parallel agents** *(1,000 HTTP turns, 500 AST edits, 450 3-way same-file auto-merges, lazy `systemd-scope` exec)* | 500 Node/CLI procs: **~125 GiB RAM** *(instant OOM)* | **`890.9 ms` total**, **`24.6 MiB` peak RAM (`VmHWM`)** | **~5,000x less RAM** |
| **Spawn 500 isolated workspaces** | `git worktree` / `cp`: **50–150+ s** &amp; GBs of disk | **`0.49 ms`** (`super-vws` pure-RAM CoW) | **~100,000x faster** |
| **Browser-only 500 parallel agents** *(offline WASM tab, 482 3-way auto-merges)* | 100+ MB emulated x86 browser VM | **`196 KB` gzipped `.wasm`**, **`<50 ms` offline reload**, **`709 ms`** for 500 agents | **Zero cloud sandbox** |
| **100 tool ops** *(50 searches + 50 reads, pipelined)* | `bash` + `rg` / `sed`: **398.4 ms** (`3.98 ms/op`) | `superd` pipelined: **`2.89 ms`** (`0.029 ms/op`) | **138.0x faster** |
| **100 tool ops** *(sequential)* | `bash` + `rg` / `sed`: **398.4 ms** | `super-index` RAM trigram: **`5.72 ms`** (`0.057 ms/op`) | **69.7x faster** |
| **10 disk CoW workspaces** *(50 MiB / 205-file repo × 10 = 500 MiB)* | `cp`: **2,262.9 ms** (+500 MiB disk) | `super-cow` Btrfs `FICLONE`: **`105.3 ms`** (~8.4 ms warm/ws, ~0 B extra disk) | **21.5x faster** |

---

## Architecture

```mermaid
flowchart TB
    subgraph Core["Shared Rust Micro-OS Core"]
        VWS["super-vws\nO(1) RAM CoW Workspaces\n3-Way MVCC Auto-Merge"]
        IDX["super-index\nTrigram Inverted Index\nTree-sitter AST"]
        SWARM["super-swarm\n500-Agent Async Actors\nOpenAI/vLLM + Anthropic"]
    end

    subgraph Native["Native Linux Target (superd + NixOS)"]
        COW["super-cow\nBtrfs Snapshot / OverlayFS / FICLONE"]
        SBX["super-sandbox\nPSI + cgroups v2 + bubblewrap + killpg"]
        LSP["super-bridge\nPooled LSP Multiplexer + 15-tool MCP"]
        WEB["super-web\nAxum HTTP/WS Cockpit (:7070)"]
        NIX["NixOS Flake\nx86_64 + Apple Silicon aarch64\nKVM MicroVM · ISO · GPU/NVMe"]
    end

    subgraph Browser["Browser Micro-OS Target (web/)"]
        WASM["super_os.wasm\n196 KB gzipped · 0 external imports"]
        CACHE["Service Worker + Cache API\n<50 ms offline boot"]
        OPFS["OPFS Persistence\nRepos · Config · Snapshots"]
    end

    Core --> Native
    Core --> Browser
    Browser <-->|"Optional Native Turbo Burst\n(/api/rpc · /api/ws)"| WEB
```

### Repository Layout

```text
super-linux/
├── flake.nix                  # Declarative NixOS flake (x86_64 + aarch64): KVM microVM, bare-metal ISO, GPU appliance
├── os/
│   ├── kernel.nix             # Mainline Linux kernel + PSI, cgroups v2, inotify, zram & socket tuning
│   ├── base.nix               # Stripped headless NixOS (~150 MB idle, nix-ld, zramSwap, fuse-overlayfs, super-agents.slice)
│   ├── microvm.nix            # Sub-second KVM microVM sharing host /nix/store read-only + Btrfs state disk
│   ├── iso.nix                # Bootable minimal bare-metal ISO profile
│   └── gpu.nix                # Bare-metal NVIDIA/CUDA + pinned 2M hugepages + iommu=pt NVMe KV-cache profile
├── skills/
│   └── super-linux/SKILL.md   # Drop-in Agent Skill steering Claude Code / Codex / OpenCode / T3 Code onto superd
├── web/                       # Zero-bundler offline Browser Micro-OS PWA (Cache API + OPFS + super_os.wasm + cockpit UI)
└── superd/                    # Unified 8-crate Rust workspace (48 tests, Clippy -D warnings clean)
    └── crates/
        ├── super-wasm/        # 196 KB gzipped wasm32 Micro-OS kernel (CoW VFS, trigram, symbols, 3-way merge, micro-shell)
        ├── super-web/         # Axum HTTP/WebSocket bridge + static WASM server (`superd --web`)
        ├── super-vws/         # O(1) RAM CoW virtual workspaces + diffy 3-way MVCC auto-merge + lazy disk materialization
        ├── super-swarm/       # 500-agent native Rust actor engine + shared sccache/cargo/pnpm/uv/pip cache injection
        ├── super-index/       # Live in-memory trigram inverted index + RAM file cache + notify watcher + Tree-sitter AST
        ├── super-cow/         # Multi-backend CoW workspaces (Btrfs snapshot / OverlayFS / parallel FICLONE) + OCC
        ├── super-sandbox/     # Adaptive Linux PSI burst scheduler + systemd-run cgroups v2 + bubblewrap + killpg cleanup
        └── super-bridge/      # Shared pooled LSP multiplexer (with idle reaping) + 15-tool `superd-mcp` + `super_batch`
```

---

## Quickstart

### 1. Build & Launch `superd` + the Browser Micro-OS Cockpit

```bash
cd superd
cargo build --workspace --release
cd ..

./superd/target/release/superd \
  --socket /tmp/superd.sock \
  --state-dir ./.superd \
  --max-heavy-jobs 2 \
  --web 127.0.0.1:7070 \
  --web-dir ./web
```

Open **`http://127.0.0.1:7070`** in your browser:
* **Browser WASM (OPFS) Mode:** Permanently cached via Service Worker + Cache API (**<50 ms offline reload**), persists repos and OS config locally in **OPFS**, includes a built-in micro-shell (`ls`, `cat`, `rg`, `symbols`, `ws`, `status`), and lets you run a **1-click 50/200/500-agent benchmark** or a real LLM swarm directly in the tab.
* **Native `superd` Mode:** One toggle streams live Linux PSI/RAM telemetry over WebSockets and runs native 500-agent Linux swarms with Btrfs CoW, `cgroups v2`, `bubblewrap`, pooled LSPs, and shared build caches.

### 2. Plug Claude Code, OpenCode, Codex, or Pi into `superd` via MCP

With `superd` running, register `superd-mcp` (exposes 15 native tools including `super_batch`, `super_search`, `super_symbols`, `super_read_symbol`, `super_replace_symbol`, `super_ws_*`, `super_exec`, and `super_lsp_query`):

```bash
claude mcp add superd -- /path/to/super-linux/superd/target/release/superd-mcp --socket /tmp/superd.sock
```

Optionally copy [`skills/super-linux/SKILL.md`](skills/super-linux/SKILL.md) into your agent's skills directory so agents automatically batch exploration and route heavy builds through `superd`'s PSI/`cgroups v2` scheduler.

### 3. Drive `superd` Directly via `superctl`

```bash
./superd/target/release/superctl status
./superd/target/release/superctl ws create agent-1 /path/to/repo
./superd/target/release/superctl search agent-1 "fn main" --literal
./superd/target/release/superctl symbols agent-1 src/main.rs
./superd/target/release/superctl read-symbol agent-1 src/main.rs main
./superd/target/release/superctl replace-symbol agent-1 src/main.rs main --replacement 'fn main() { println!("fast"); }'
./superd/target/release/superctl exec agent-1 --heavy --sandbox -- cargo test
./superd/target/release/superctl ws conflicts agent-1
./superd/target/release/superctl ws commit agent-1
./superd/target/release/superctl ws destroy agent-1
```

### 4. Rebuild `web/super_os.wasm` (196 KB gzipped)

```bash
rustup target add wasm32-unknown-unknown
cd superd

CARGO_PROFILE_RELEASE_OPT_LEVEL=z \
CARGO_PROFILE_RELEASE_LTO=true \
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
CARGO_PROFILE_RELEASE_PANIC=abort \
CARGO_PROFILE_RELEASE_STRIP=true \
cargo build -p super-wasm --target wasm32-unknown-unknown --release

cp target/wasm32-unknown-unknown/release/super_wasm.wasm ../web/super_os.wasm
```

### 5. Boot `super-linux` as a Minimal NixOS MicroVM or Bare-Metal ISO

Supports both **`x86_64-linux`** (Linux KVM / bare metal) and **`aarch64-linux`** (Apple Silicon Mac VMs via Apple Virtualization.framework):

```bash
# Install Nix (one-time)
curl --proto '=https' --tlsv1.2 -sSf -L https://install.determinate.systems/nix | sh -s -- install

# Boot the headless super-linux microVM (~150 MB idle RAM, superd running on boot)
nix run .#vm

# Build a bootable bare-metal minimal ISO
nix build .#iso
```

---

## Testing

```bash
cd superd
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

---

## Roadmap

- [x] **v0.1:** Minimal NixOS flake (KVM microVM + bare-metal ISO), `nix-ld`, `zram`, `cgroups v2`, Btrfs `FICLONE` workspaces, Unix-socket DSL.
- [x] **v0.2:** Live in-memory trigram + Tree-sitter AST index (`super-index`), multi-backend CoW + OCC (`super-cow`), PSI + `systemd-scope` + `bubblewrap` + `killpg` (`super-sandbox`), pooled LSP + 15-tool `superd-mcp` (`super-bridge`).
- [x] **v0.3:** 500-agent pure-RAM CoW virtual workspaces + 3-way MVCC auto-merge + lazy disk materialization (`super-vws`), 500-agent native Rust actor engine + shared caches (`super-swarm`), multi-arch NixOS + GPU/NVMe profile (`os/gpu.nix`), `SKILL.md`.
- [x] **v0.4:** 196 KB gzipped WebAssembly Browser Micro-OS (`super-wasm`), HTTP/WebSocket cockpit (`super-web`), zero-bundler offline-cached OPFS PWA (`web/`).
- [ ] **v0.5:** Test-gated MVCC merge queue + automatic 1-turn conflict rebase + `superctl solve` (Best-of-N parallel solver).
- [ ] **v0.6:** `super-kv` — workspace-aware 4 KiB `O_DIRECT`/`io_uring` NVMe KV-cache prefix store (`MFlashKV`-style) + AST speculative token drafter for local GPU swarms.
