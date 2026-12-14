---
name: super-linux
description: Use the super-linux native Rust daemon (superd / superd-mcp) for ultra-fast CoW workspaces, 0.03 ms in-memory trigram search, Tree-sitter AST symbol reads/edits, pooled LSP queries, and PSI/cgroups-throttled builds. Activate whenever super_* MCP tools or superctl are available.
---

# super-linux Agent Workflow

You are running with access to **`superd`** (`super_*` MCP tools or `superctl`), a native Linux system daemon designed to run dozens to hundreds of coding agents in parallel without overloading the host.

## Core Rules

1. **Batch exploration into one `super_batch` call**
   - Instead of making 5–10 separate `Grep`/`Read` turns, pipeline initial discovery in a single `super_batch` call combining `search`, `symbols`, and `read_symbol` ops.
   - Prefer `super_search` (in-memory trigram index, ~0.03 ms) over spawning `bash` / `rg` / `grep`.

2. **Use Tree-sitter AST tools before reading whole files**
   - Call `super_symbols` to inspect a file's functions/structs/classes first.
   - Call `super_read_symbol` to read only the exact symbol you need (saves context tokens).
   - Use `super_replace_symbol` for whole-function/struct/method rewrites instead of full-file reads + fragile string diffs.

3. **Always work inside your assigned CoW workspace**
   - Never mutate the shared base repo directly if you have an assigned workspace (`super_ws_create` / `super_ws_list`).
   - Before finishing, inspect `super_ws_diff` and commit via `super_ws_commit` (which automatically checks for conflicts with parallel agents and performs 3-way merges on non-overlapping edits).

4. **Route builds and tests through `super_exec` with `heavy: true`**
   - Always pass `heavy: true` for compilers, test suites, bundlers, and package installs (`cargo`, `npm`, `pnpm`, `pytest`, `tsc`, `go test`).
   - This lets `superd`'s Linux PSI + `cgroups v2` burst scheduler queue builds cleanly and reuse shared caches (`sccache`, `uv`, `pnpm`) so parallel agents never freeze or OOM the machine.
   - Pass `sandbox: true` when executing untrusted scripts or code to run inside a `bubblewrap` workspace jail.

5. **Use `super_lsp_query` for semantic navigation**
   - Query the shared pooled LSP (`textDocument/definition`, `textDocument/references`, `textDocument/hover`) instead of spawning a new language server inside your workspace.
