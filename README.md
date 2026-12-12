# socksoverrdp-rs

English | [简体中文](README.zh-CN.md)

A SOCKS4/4a/5 proxy over RDP Dynamic Virtual Channels, written in Rust.

Based on the design of [nccgroup/SocksOverRDP](https://github.com/nccgroup/SocksOverRDP).

## Additions

- Traffic shaping: token-bucket rate limiting, burst control, randomized chunk sizes, and inter-chunk jitter
- Clipboard sync: bidirectional plain-text clipboard synchronization over the existing DVC channel
- CLI configuration: tune rate, burst, chunk size, jitter, clipboard sync, and log verbosity via command-line flags

## Build

Requires Windows and a Rust toolchain:

```powershell
cargo build --release --workspace
```

Build artifacts are placed in `target\release\`:

- `socks_over_rdp_plugin.dll`: client-side RDP COM plugin
- `RdpSessionHelper.exe`: server-side binary run inside the remote RDP session

## Usage

### 1. Register the Client Plugin

Register the DLL on the machine initiating the RDP connection:

```powershell
# Current user (no admin required)
regsvr32 /n /i:user target\release\socks_over_rdp_plugin.dll

# System-wide (admin required)
regsvr32 target\release\socks_over_rdp_plugin.dll
```

To unregister:

```powershell
# Current user
regsvr32 /u /n /i:user target\release\socks_over_rdp_plugin.dll

# System-wide
regsvr32 /u target\release\socks_over_rdp_plugin.dll
```

Plugin settings are stored under `HKCU\SOFTWARE\Microsoft\Terminal Server Client\Default\AddIns\SocksOverRDP-Plugin`:

| Value | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | `REG_DWORD` | `1` | `1` to enable, `0` to disable |
| `clipboard` | `REG_DWORD` | `1` | `1` to enable clipboard sync, `0` to disable |
| `ip` | `REG_SZ` | `127.0.0.1` | Local listen address |
| `port` | `REG_SZ` | `1080` | Local listen port |

### 2. Start the Server

Connect to the target host with `mstsc.exe`, then run `RdpSessionHelper.exe` inside the remote session:

```powershell
# Default settings (512 KiB/s rate, 64 KiB burst, max 1400-byte chunks, 0-4 ms jitter)
.\RdpSessionHelper.exe -v

# Disable rate limiting and jitter
.\RdpSessionHelper.exe --rate 0 --chunk 0 --jitter 0

# Disable clipboard synchronization
.\RdpSessionHelper.exe --no-clipboard

# Show all options
.\RdpSessionHelper.exe --help
```

Once connected, point your local SOCKS4/4a/5 client to `127.0.0.1:1080`.
