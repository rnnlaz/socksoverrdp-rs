mod dvc;
mod registry;

use std::ffi::c_void;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::CLASS_E_CLASSNOTAVAILABLE;
use windows::Win32::Foundation::CLASS_E_NOAGGREGATION;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Foundation::S_FALSE;
use windows::Win32::Foundation::S_OK;
use windows::Win32::System::Com::IClassFactory;
use windows::Win32::System::Com::IClassFactory_Impl;
use windows::Win32::System::RemoteDesktop::IWTSPlugin;
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::core::BOOL;
use windows::core::Error;
use windows::core::GUID;
use windows::core::HRESULT;
use windows::core::IUnknown;
use windows::core::Interface;
use windows::core::PCWSTR;
use windows::core::Ref;
use windows::core::Result;
use windows_core::implement;

use crate::dvc::SocksPlugin;

const CLSID_SOCKS_OVER_RDP: GUID = GUID::from_u128(0x61715a27_63a8_4dc1_9857_83eb00fb60a3);

static MODULE_HANDLE: AtomicIsize = AtomicIsize::new(0);
static SERVER_LOCKS: AtomicU32 = AtomicU32::new(0);
static ACTIVE_OBJECTS: AtomicU32 = AtomicU32::new(0);

/// Tracks live COM object instances so `DllCanUnloadNow` only reports `S_OK` when idle.
#[derive(Debug)]
pub(crate) struct ObjectGuard;

impl ObjectGuard {
    pub(crate) fn new() -> Self {
        ACTIVE_OBJECTS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ObjectGuard {
    fn drop(&mut self) {
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[implement(IClassFactory)]
struct PluginClassFactory;

impl IClassFactory_Impl for PluginClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<'_, IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(Error::from_hresult(E_POINTER));
        }
        unsafe {
            *ppvobject = std::ptr::null_mut();
        }
        if punkouter.is_some() {
            return Err(Error::from_hresult(CLASS_E_NOAGGREGATION));
        }

        let plugin: IWTSPlugin = SocksPlugin::new().into();
        let hr = unsafe { plugin.query(riid, ppvobject) };
        hr.ok()
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        if flock.as_bool() {
            SERVER_LOCKS.fetch_add(1, Ordering::SeqCst);
        } else {
            SERVER_LOCKS.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(module: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        MODULE_HANDLE.store(module.0 as isize, Ordering::SeqCst);
    }
    BOOL(1)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if SERVER_LOCKS.load(Ordering::SeqCst) == 0 && ACTIVE_OBJECTS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

/// Returns the COM class factory for `CLSID_SOCKS_OVER_RDP`.
///
/// # Safety
/// `rclsid`, `riid`, and `ppv` must be valid pointers per the COM `DllGetClassObject` contract.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || rclsid.is_null() || riid.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = std::ptr::null_mut();
    }
    if unsafe { *rclsid } != CLSID_SOCKS_OVER_RDP {
        return CLASS_E_CLASSNOTAVAILABLE;
    }

    let factory: IClassFactory = PluginClassFactory.into();
    unsafe { factory.query(riid, ppv) }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    let module = HMODULE(MODULE_HANDLE.load(Ordering::SeqCst) as *mut c_void);
    registry::register_server(module, false)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    registry::unregister_server(false)
}

/// Installs or uninstalls the plugin's registry entries, supporting `"user"` for HKCU.
///
/// # Safety
/// `cmd_line`, if non-null, must point to a valid null-terminated UTF-16 string.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllInstall(install: BOOL, cmd_line: PCWSTR) -> HRESULT {
    let per_user = if !cmd_line.is_null() {
        unsafe { cmd_line.to_string() }
            .map(|s| s.eq_ignore_ascii_case("user"))
            .unwrap_or(false)
    } else {
        false
    };

    if install.as_bool() {
        let module = HMODULE(MODULE_HANDLE.load(Ordering::SeqCst) as *mut c_void);
        let hr = registry::register_server(module, per_user);
        if hr.is_err() {
            let _ = registry::unregister_server(per_user);
        }
        hr
    } else {
        registry::unregister_server(per_user)
    }
}
