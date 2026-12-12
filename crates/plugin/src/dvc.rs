use std::slice;
use std::sync::Mutex;
use std::thread;

use bytes::Bytes;
use mux::ChannelIo;
use mux::ControlIo;
use mux::MuxConfig;
use tokio::net::TcpListener;
use tokio::runtime::Builder;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::sync::watch;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::Win32::System::RemoteDesktop::IWTSListenerCallback;
use windows::Win32::System::RemoteDesktop::IWTSListenerCallback_Impl;
use windows::Win32::System::RemoteDesktop::IWTSPlugin;
use windows::Win32::System::RemoteDesktop::IWTSPlugin_Impl;
use windows::Win32::System::RemoteDesktop::IWTSVirtualChannel;
use windows::Win32::System::RemoteDesktop::IWTSVirtualChannelCallback;
use windows::Win32::System::RemoteDesktop::IWTSVirtualChannelCallback_Impl;
use windows::Win32::System::RemoteDesktop::IWTSVirtualChannelManager;
use windows::Win32::UI::WindowsAndMessaging::MB_ICONWARNING;
use windows::Win32::UI::WindowsAndMessaging::MB_OK;
use windows::Win32::UI::WindowsAndMessaging::MessageBoxW;
use windows::core::BOOL;
use windows::core::BSTR;
use windows::core::Error;
use windows::core::OutRef;
use windows::core::PCSTR;
use windows::core::PCWSTR;
use windows::core::Ref;
use windows::core::Result;
use windows_core::implement;

use crate::ObjectGuard;
use crate::registry;
use crate::registry::PluginSettings;

const INBOUND_QUEUE_CAPACITY: usize = 1024;
const OUTBOUND_QUEUE_CAPACITY: usize = 256;
const CONTROL_QUEUE_CAPACITY: usize = 64;

fn debug_log(msg: &str) {
    let wide = registry::to_wide_null(&format!("[SocksOverRDP] {msg}\n"));
    unsafe {
        OutputDebugStringW(PCWSTR(wide.as_ptr()));
    }
}

/// Wrapper allowing an MTA `IWTSVirtualChannel` interface pointer to move onto a single writer task.
struct SendChannel(IWTSVirtualChannel);

// The plugin registers with ThreadingModel=Free (MTA), and all Write calls are serialized on one
// dedicated blocking task.
unsafe impl Send for SendChannel {}

struct SessionHandle {
    inbound_tx: mpsc::Sender<Bytes>,
    shutdown_tx: watch::Sender<bool>,
    runtime: Mutex<Option<Runtime>>,
}

impl SessionHandle {
    fn start(
        channel: IWTSVirtualChannel,
        bind_addr: String,
        clipboard_enabled: bool,
    ) -> Option<Self> {
        let runtime = match Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("socks-dvc")
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                debug_log(&format!("failed to create tokio runtime: {err}"));
                return None;
            }
        };

        let (inbound_tx, inbound_rx) = mpsc::channel::<Bytes>(INBOUND_QUEUE_CAPACITY);
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Bytes>(OUTBOUND_QUEUE_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let send_channel = SendChannel(channel);
        runtime.spawn_blocking(move || {
            let channel = send_channel;
            while let Some(frame) = outbound_rx.blocking_recv() {
                if let Err(err) = unsafe { channel.0.Write(&frame, None) } {
                    debug_log(&format!("channel Write failed: {err}"));
                    break;
                }
            }
        });

        let mux_shutdown = shutdown_rx.clone();
        runtime.spawn(async move {
            let listener = match TcpListener::bind(&bind_addr).await {
                Ok(l) => {
                    debug_log(&format!("listening on {bind_addr}"));
                    l
                }
                Err(err) => {
                    debug_log(&format!("failed to bind {bind_addr}: {err}"));
                    return;
                }
            };

            let (control, clipboard_task) = if clipboard_enabled {
                let (in_tx, in_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_CAPACITY);
                let (out_tx, out_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_CAPACITY);
                let task = clipboard::spawn_sync(in_rx, out_tx, mux_shutdown.clone());
                debug_log("clipboard synchronization enabled");
                (
                    Some(ControlIo {
                        inbound: in_tx,
                        outbound: out_rx,
                    }),
                    Some(task),
                )
            } else {
                (None, None)
            };

            let io = ChannelIo {
                inbound: inbound_rx,
                outbound: outbound_tx,
            };
            if let Err(err) =
                mux::run_client(listener, io, control, MuxConfig::default(), mux_shutdown).await
            {
                debug_log(&format!("client mux exited with error: {err}"));
            }
            if let Some(task) = clipboard_task {
                task.abort();
            }
        });

        Some(Self {
            inbound_tx,
            shutdown_tx,
            runtime: Mutex::new(Some(runtime)),
        })
    }

    fn push_inbound(&self, data: &[u8]) {
        let bytes = Bytes::copy_from_slice(data);
        if self.inbound_tx.try_send(bytes).is_err() {
            debug_log("inbound channel queue full or closed; dropping DVC chunk");
        }
    }

    fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut guard) = self.runtime.lock()
            && let Some(rt) = guard.take()
        {
            // Shut down the runtime off the COM callback thread to avoid blocking mstsc.
            thread::spawn(move || {
                rt.shutdown_background();
            });
        }
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[implement(IWTSPlugin)]
#[derive(Debug)]
pub(crate) struct SocksPlugin {
    _guard: ObjectGuard,
}

impl SocksPlugin {
    pub(crate) fn new() -> Self {
        Self {
            _guard: ObjectGuard::new(),
        }
    }
}

impl IWTSPlugin_Impl for SocksPlugin_Impl {
    fn Initialize(&self, pchannelmgr: Ref<'_, IWTSVirtualChannelManager>) -> Result<()> {
        let settings = registry::load_settings().unwrap_or_default();
        if !settings.enabled {
            debug_log("plugin disabled in registry");
            return Err(Error::from_hresult(E_FAIL));
        }

        if !settings.prompted {
            let msg = format!(
                "The SocksOverRDP plugin is enabled. When the server binary gets executed, it will listen on: {}:{}",
                settings.ip, settings.port
            );
            let wmsg = registry::to_wide_null(&msg);
            let wtitle = registry::to_wide_null("SocksOverRDP plugin is enabled");
            unsafe {
                MessageBoxW(
                    None,
                    PCWSTR(wmsg.as_ptr()),
                    PCWSTR(wtitle.as_ptr()),
                    MB_OK | MB_ICONWARNING,
                );
            }
            registry::mark_prompted();
        }

        let channel_mgr = pchannelmgr.ok()?;
        let callback: IWTSListenerCallback = SocksListenerCallback {
            settings,
            _guard: ObjectGuard::new(),
        }
        .into();
        let channel_name = PCSTR(protocol::CHANNEL_NAME_CSTR.as_ptr().cast::<u8>());
        unsafe {
            let _listener = channel_mgr.CreateListener(channel_name, 0, &callback)?;
        }
        Ok(())
    }

    fn Connected(&self) -> Result<()> {
        Ok(())
    }

    fn Disconnected(&self, _dwdisconnectcode: u32) -> Result<()> {
        Ok(())
    }

    fn Terminated(&self) -> Result<()> {
        Ok(())
    }
}

#[implement(IWTSListenerCallback)]
struct SocksListenerCallback {
    settings: PluginSettings,
    _guard: ObjectGuard,
}

impl IWTSListenerCallback_Impl for SocksListenerCallback_Impl {
    fn OnNewChannelConnection(
        &self,
        pchannel: Ref<'_, IWTSVirtualChannel>,
        _data: &BSTR,
        pbaccept: *mut BOOL,
        ppcallback: OutRef<'_, IWTSVirtualChannelCallback>,
    ) -> Result<()> {
        if !pbaccept.is_null() {
            unsafe {
                *pbaccept = BOOL(0);
            }
        }

        let channel = pchannel.ok()?.clone();
        let settings = registry::load_settings().unwrap_or_else(|| self.settings.clone());
        let bind_addr = format!("{}:{}", settings.ip, settings.port);

        let Some(session) = SessionHandle::start(channel, bind_addr, settings.clipboard) else {
            return Err(Error::from_hresult(E_FAIL));
        };

        let cb: IWTSVirtualChannelCallback = SocksChannelCallback {
            session,
            _guard: ObjectGuard::new(),
        }
        .into();
        let _ = ppcallback.write(Some(cb));
        if !pbaccept.is_null() {
            unsafe {
                *pbaccept = BOOL(1);
            }
        }
        Ok(())
    }
}

#[implement(IWTSVirtualChannelCallback)]
struct SocksChannelCallback {
    session: SessionHandle,
    _guard: ObjectGuard,
}

impl IWTSVirtualChannelCallback_Impl for SocksChannelCallback_Impl {
    fn OnDataReceived(&self, cbsize: u32, pbuffer: *const u8) -> Result<()> {
        if cbsize == 0 || pbuffer.is_null() {
            return Ok(());
        }

        let data = unsafe { slice::from_raw_parts(pbuffer, cbsize as usize) };
        self.session.push_inbound(data);
        Ok(())
    }

    fn OnClose(&self) -> Result<()> {
        self.session.shutdown();
        Ok(())
    }
}
