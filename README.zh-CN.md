# socksoverrdp-rs

[English](README.md) | 简体中文

基于 RDP 动态虚拟通道（Dynamic Virtual Channel）的 SOCKS4/4a/5 代理，使用 Rust 实现。

原理参考 [nccgroup/SocksOverRDP](https://github.com/nccgroup/SocksOverRDP)。

## 附加功能

- 流量整形：支持令牌桶限速、突发控制、随机分片长度与发送抖动
- 剪切板同步：复用现有 DVC 通道实现双向纯文本实时同步
- 命令行配置：支持通过参数调整限速、突发、分片、抖动、剪切板开关及日志级别

## 构建

需要 Windows 环境与 Rust 工具链：

```powershell
cargo build --release --workspace
```

编译产物位于 `target\release\`：

- `socks_over_rdp_plugin.dll`：客户端 RDP COM 插件
- `RdpSessionHelper.exe`：远端 RDP 会话内运行的服务端程序

## 使用

### 1. 注册客户端插件

在发起 RDP 连接的本机上注册 DLL：

```powershell
# 当前用户注册（无需管理员权限）
regsvr32 /n /i:user target\release\socks_over_rdp_plugin.dll

# 系统级注册（需管理员权限）
regsvr32 target\release\socks_over_rdp_plugin.dll
```

卸载：

```powershell
# 当前用户卸载
regsvr32 /u /n /i:user target\release\socks_over_rdp_plugin.dll

# 系统级卸载
regsvr32 /u target\release\socks_over_rdp_plugin.dll
```

插件配置位于 `HKCU\SOFTWARE\Microsoft\Terminal Server Client\Default\AddIns\SocksOverRDP-Plugin`：

| 键名 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `enabled` | `REG_DWORD` | `1` | `1` 启用，`0` 禁用 |
| `clipboard` | `REG_DWORD` | `1` | `1` 启用剪切板同步，`0` 禁用 |
| `ip` | `REG_SZ` | `127.0.0.1` | 本地监听地址 |
| `port` | `REG_SZ` | `1080` | 本地监听端口 |

### 2. 启动服务端

通过 `mstsc.exe` 登录目标主机后，在远端会话中运行 `RdpSessionHelper.exe`：

```powershell
# 默认参数（512 KiB/s 限速、64 KiB 突发、最大 1400 字节分片、0~4ms 抖动）
.\RdpSessionHelper.exe -v

# 关闭限速与抖动
.\RdpSessionHelper.exe --rate 0 --chunk 0 --jitter 0

# 关闭剪切板同步
.\RdpSessionHelper.exe --no-clipboard

# 查看全部参数
.\RdpSessionHelper.exe --help
```

连接建立后，将本机工具的 SOCKS4/4a/5 代理指向 `127.0.0.1:1080` 即可。
