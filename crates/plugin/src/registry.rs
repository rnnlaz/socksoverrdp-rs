use std::ffi::OsStr;
use std::ffi::OsString;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::slice;

use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Foundation::S_OK;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::HKEY;
use windows::Win32::System::Registry::HKEY_CLASSES_ROOT;
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::System::Registry::KEY_READ;
use windows::Win32::System::Registry::KEY_WRITE;
use windows::Win32::System::Registry::REG_DWORD;
use windows::Win32::System::Registry::REG_OPTION_NON_VOLATILE;
use windows::Win32::System::Registry::REG_SZ;
use windows::Win32::System::Registry::REG_VALUE_TYPE;
use windows::Win32::System::Registry::RegCloseKey;
use windows::Win32::System::Registry::RegCreateKeyExW;
use windows::Win32::System::Registry::RegDeleteTreeW;
use windows::Win32::System::Registry::RegOpenKeyExW;
use windows::Win32::System::Registry::RegQueryValueExW;
use windows::Win32::System::Registry::RegSetValueExW;
use windows::core::HRESULT;
use windows::core::PCWSTR;

pub const CLSID_STR: &str = "{61715a27-63a8-4dc1-9857-83eb00fb60a3}";
pub const ADDIN_KEY_PATH: &str =
    "SOFTWARE\\Microsoft\\Terminal Server Client\\Default\\AddIns\\SocksOverRDP-Plugin";

struct OwnedRegKey(HKEY);

impl OwnedRegKey {
    fn open_read(root: HKEY, subkey: &str) -> Option<Self> {
        let wide = to_wide_null(subkey);
        let mut hkey = HKEY::default();
        let status =
            unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), Some(0), KEY_READ, &mut hkey) };
        (status == ERROR_SUCCESS).then_some(Self(hkey))
    }

    fn create_write(root: HKEY, subkey: &str) -> Result<Self, HRESULT> {
        let wide = to_wide_null(subkey);
        let mut hkey = HKEY::default();
        let status = unsafe {
            RegCreateKeyExW(
                root,
                PCWSTR(wide.as_ptr()),
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(Self(hkey))
        } else {
            Err(HRESULT::from_win32(status.0))
        }
    }

    fn raw(&self) -> HKEY {
        self.0
    }
}

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

#[derive(Debug, Clone)]
pub struct PluginSettings {
    pub enabled: bool,
    pub prompted: bool,
    pub clipboard: bool,
    pub ip: String,
    pub port: String,
}

impl Default for PluginSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            prompted: false,
            clipboard: true,
            ip: "127.0.0.1".to_owned(),
            port: "1080".to_owned(),
        }
    }
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn load_settings() -> Option<PluginSettings> {
    let key = OwnedRegKey::open_read(HKEY_CURRENT_USER, ADDIN_KEY_PATH)?;
    let mut settings = PluginSettings::default();

    if let Some(enabled) = query_dword(key.raw(), "enabled") {
        settings.enabled = enabled != 0;
    }
    if let Some(prompted) = query_dword(key.raw(), "prompted") {
        settings.prompted = prompted != 0;
    }
    if let Some(clipboard) = query_dword(key.raw(), "clipboard") {
        settings.clipboard = clipboard != 0;
    }
    if let Some(ip) = query_string(key.raw(), "ip")
        && ip.len() < 46
    {
        settings.ip = ip;
    }
    if let Some(port) = query_string(key.raw(), "port")
        && port.len() < 6
    {
        settings.port = port;
    }

    Some(settings)
}

pub fn mark_prompted() {
    let _ = set_reg_dword(HKEY_CURRENT_USER, ADDIN_KEY_PATH, "prompted", 1);
}

pub fn register_server(module: HMODULE, per_user: bool) -> HRESULT {
    let Some(dll_path) = module_file_path(module) else {
        return HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0);
    };

    let (clsid_root, clsid_prefix) = clsid_location(per_user);
    let clsid_key = format!("{clsid_prefix}\\{CLSID_STR}");
    let inproc_key = format!("{clsid_key}\\InprocServer32");

    let ops = [
        set_reg_sz(clsid_root, &clsid_key, None, "SocksOverRDP-Plugin Class"),
        set_reg_sz(clsid_root, &inproc_key, None, &dll_path),
        set_reg_sz(clsid_root, &inproc_key, Some("ThreadingModel"), "Free"),
        set_reg_sz(HKEY_CURRENT_USER, ADDIN_KEY_PATH, Some("Name"), CLSID_STR),
        set_reg_dword(HKEY_CURRENT_USER, ADDIN_KEY_PATH, "enabled", 1),
        set_reg_dword(HKEY_CURRENT_USER, ADDIN_KEY_PATH, "clipboard", 1),
        set_reg_sz(HKEY_CURRENT_USER, ADDIN_KEY_PATH, Some("ip"), "127.0.0.1"),
        set_reg_sz(HKEY_CURRENT_USER, ADDIN_KEY_PATH, Some("port"), "1080"),
    ];

    for res in ops {
        if let Err(hr) = res {
            return hr;
        }
    }
    S_OK
}

pub fn unregister_server(per_user: bool) -> HRESULT {
    let (clsid_root, clsid_prefix) = clsid_location(per_user);
    let clsid_key = to_wide_null(&format!("{clsid_prefix}\\{CLSID_STR}"));
    let addin_key = to_wide_null(ADDIN_KEY_PATH);

    unsafe {
        let _ = RegDeleteTreeW(clsid_root, PCWSTR(clsid_key.as_ptr()));
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(addin_key.as_ptr()));
    }
    S_OK
}

fn clsid_location(per_user: bool) -> (HKEY, &'static str) {
    if per_user {
        (HKEY_CURRENT_USER, "Software\\Classes\\CLSID")
    } else {
        (HKEY_CLASSES_ROOT, "CLSID")
    }
}

fn module_file_path(module: HMODULE) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    OsString::from_wide(&buf[..len]).into_string().ok()
}

fn query_dword(hkey: HKEY, name: &str) -> Option<u32> {
    let wname = to_wide_null(name);
    let mut value: u32 = 0;
    let mut size = mem::size_of::<u32>() as u32;
    let mut reg_type = REG_VALUE_TYPE::default();

    let status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut reg_type),
            Some((&mut value as *mut u32).cast::<u8>()),
            Some(&mut size),
        )
    };
    if status == ERROR_SUCCESS && reg_type == REG_DWORD {
        Some(value)
    } else {
        None
    }
}

fn query_string(hkey: HKEY, name: &str) -> Option<String> {
    let wname = to_wide_null(name);
    let mut buf = vec![0u16; 256];
    let mut size = (buf.len() * mem::size_of::<u16>()) as u32;
    let mut reg_type = REG_VALUE_TYPE::default();

    let status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr().cast::<u8>()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || reg_type != REG_SZ {
        return None;
    }

    let u16_len = (size as usize) / 2;
    let trimmed_len = buf[..u16_len]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(u16_len);
    OsString::from_wide(&buf[..trimmed_len]).into_string().ok()
}

fn set_reg_sz(
    root: HKEY,
    subkey: &str,
    value_name: Option<&str>,
    data: &str,
) -> Result<(), HRESULT> {
    let key = OwnedRegKey::create_write(root, subkey)?;
    let wname = value_name.map(to_wide_null);
    let name_ptr = match &wname {
        Some(v) => PCWSTR(v.as_ptr()),
        None => PCWSTR::null(),
    };
    let wdata = to_wide_null(data);
    let bytes = unsafe { slice::from_raw_parts(wdata.as_ptr().cast::<u8>(), wdata.len() * 2) };

    let status = unsafe { RegSetValueExW(key.raw(), name_ptr, Some(0), REG_SZ, Some(bytes)) };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(HRESULT::from_win32(status.0))
    }
}

fn set_reg_dword(root: HKEY, subkey: &str, value_name: &str, data: u32) -> Result<(), HRESULT> {
    let key = OwnedRegKey::create_write(root, subkey)?;
    let wname = to_wide_null(value_name);
    let bytes = data.to_le_bytes();

    let status = unsafe {
        RegSetValueExW(
            key.raw(),
            PCWSTR(wname.as_ptr()),
            Some(0),
            REG_DWORD,
            Some(&bytes),
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(HRESULT::from_win32(status.0))
    }
}
