<p align="center">
  <img src="assets/rust-serve.gif" alt="RUST-SERVE" width="100%">
</p>

<h1 align="center">RUST-SERVE</h1>

<p align="center">
  <img src="assets/icons/rust-serve.png" alt="RUST-SERVE Icon" width="96">
</p>

<p align="center">
  <strong>One endpoint. Every local <code>llama.cpp</code> engine on Windows.</strong><br>
  Native Rust (<code>eframe</code>/<code>wgpu</code> + <code>axum</code>) control panel and single-active auto-swap router for <code>llama.cpp</code> builds and forks.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Platform-Windows-0078D6?style=flat-square" alt="Windows">
  <img src="https://img.shields.io/badge/Rust-2021-DEA584?style=flat-square&logo=rust&logoColor=white" alt="Rust">
  <img src="https://img.shields.io/badge/CUDA-12.x%20%2F%2013.x-76B900?style=flat-square&logo=nvidia&logoColor=white" alt="CUDA">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.1-red?style=flat-square" alt="License: MITNC-1.1"></a>
</p>

---

## Features

- **Single-active auto-swap router** — exposes one OpenAI-compatible endpoint (`http://127.0.0.1:8090/v1`), drains in-flight requests, stops the active engine, and swaps to the requested model automatically.
- **Multi-engine management** — manage official `llama.cpp` and forks (e.g. PrismML) from a single `engines.toml` catalog with first-run local discovery and built-in GitHub release updates (+ `cudart` DLL staging).
- **External engine routing (best-effort)** — optional `kind = "external"` presets for **ExLlamaV3 (TabbyAPI)**, **Maya**, **Basalt**, and **Strata**, scoped to start/stop lifecycle management (Win32 Job Object tree-kill, `.bat`/`.py` launchers) and `/v1/*` reverse-proxy routing through `:8090`.
- **Per-model custom args** — assign per-model or wildcard CLI flags, with multi-shard GGUF completeness checks before launch.
- **VRAM, RAM & process monitor** — live GPU/host memory readout, process list, and one-click server stop.
- **4 GiB host RAM working-set cap** — optional manual Win32 `SetProcessWorkingSetSizeEx` memory cap for managed `llama.cpp` processes (**Qwen4 + PLE only**; button is disabled otherwise).
- **Hardware gate** — optional `min_compute_cap` check via `nvidia-smi` for architecture-specific builds.
- **Native Windows GUI** — lightweight `eframe`/`wgpu` panel with zero browser or Electron overhead.

## Quick Start (Prebuilt)

### Prerequisites
- Windows 10/11 (x64) with an NVIDIA GPU (CUDA) — **no Rust toolchain required**

### Run
1. Extract the prebuilt release archive (containing `rust-serve.exe` and `engines.toml`).
2. Run `rust-serve.exe` and open **Engines → Install**:
   - **Download latest**: pick an engine destination folder and a `cudart` folder (can be shared across engines). Stages CUDA runtime DLLs into the `cudart` folder and copies them next to the engine exe; fails before install if no matching `cudart64_<major>.dll` is available.
   - **Use existing folder**: point directly to an already-extracted `llama.cpp` folder.
3. Point any OpenAI-compatible client to:

```text
http://127.0.0.1:8090/v1
```

4. *(Optional)* Verify the downloaded release archive against `SHA256SUMS.txt` (not required to run):

```powershell
Get-FileHash .\RUST-serve-vX.Y.Z-win-x64.zip -Algorithm SHA256
```

## Build from Source

### Prerequisites
- Windows 10/11 (x64) with an NVIDIA GPU (CUDA)
- [Rust toolchain](https://rustup.rs/) (MSVC target)

```powershell
git clone https://github.com/MSA545/RUST-serve.git
cd RUST-serve
cargo run --release
```

## Configuration (`engines.toml`)

`engines.toml` ships as a first-run template (`cmd = "CHANGE-ME"`, `enabled = false`). On startup, RUST-SERVE probes sibling directories for local `llama.cpp` builds and fills in paths automatically, or you can point `cmd` manually.

| Component | Default Port | Notes |
| --- | ---: | --- |
| Router | `8090` | OpenAI-compatible endpoint (`GET /v1/models`, `POST /v1/chat/completions`) |
| `llama-official` | `9931` | Official `ggml-org/llama.cpp` build |
| `llama-prismml` | `8091` | PrismML `llama.cpp` fork |

> **Note:** Do not run external `llama-server` scripts on the same ports concurrently while RUST-SERVE is managing engine lifecycles.

## External Engines & Disclaimer

RUST-SERVE is architected primarily for **`llama.cpp` and its forks**, where first-class features live (GGUF discovery, per-model custom CLI profiles, live `/slots` TPS telemetry, built-in GitHub release updates with `cudart` staging, and single-active auto-swap).

Support for external engines (**ExLlamaV3 / TabbyAPI**, **Maya**, **Basalt**, **Strata**) is intentionally scoped to **start/stop process control** and **`/v1/*` HTTP routing** only. Because these backends are outside the core `llama.cpp` target, engine-specific capabilities (model catalog scanning, automatic model swapping, custom-arg composition, slot telemetry, and in-app updates) are not implemented and behavior may remain limited or vary across upstream releases.

## Scope & Caveats

- **Supported endpoints**: `GET /v1/models` and `POST /v1/chat/completions` for managed `llama.cpp` engines, plus `/v1/*` passthrough when routing to an active external engine.
- **Update verification**: built-in GitHub updates stage archives into a sibling directory and validate file size, ZIP CRC32, and expected executable presence with rollback on failure (no SHA-256 digest verification).
- **Process lifecycle**: engines spawn with `CREATE_NO_WINDOW` (and Win32 Job Object `KILL_ON_JOB_CLOSE` cleanup); no system tray icon is used.
- **Tests**: run `cargo test` for unit and router integration coverage.
## Credits

Inspired by [ve3dy/serve-mode](https://github.com/ve3dy/serve-mode) (macOS / Apple silicon).

## License

Licensed under the **MIT + No Capture License (MITNC-1.1)** — see [LICENSE](LICENSE) for full terms.
