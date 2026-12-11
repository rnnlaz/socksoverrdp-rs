use std::ffi::c_void;
use std::io;
use std::mem;
use std::ptr;

use bytes::Bytes;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Foundation::DUPLICATE_SAME_ACCESS;
use windows::Win32::Foundation::DuplicateHandle;
use windows::Win32::Foundation::ERROR_IO_PENDING;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::ReadFile;
use windows::Win32::Storage::FileSystem::WriteFile;
use windows::Win32::System::IO::CancelIoEx;
use windows::Win32::System::IO::GetOverlappedResult;
use windows::Win32::System::IO::OVERLAPPED;
use windows::Win32::System::RemoteDesktop::CHANNEL_CHUNK_LENGTH;
use windows::Win32::System::RemoteDesktop::CHANNEL_PDU_HEADER;
use windows::Win32::System::RemoteDesktop::WTS_CHANNEL_OPTION_DYNAMIC;
use windows::Win32::System::RemoteDesktop::WTS_CURRENT_SESSION;
use windows::Win32::System::RemoteDesktop::WTSFreeMemory;
use windows::Win32::System::RemoteDesktop::WTSVirtualChannelClose;
use windows::Win32::System::RemoteDesktop::WTSVirtualChannelOpenEx;
use windows::Win32::System::RemoteDesktop::WTSVirtualChannelQuery;
use windows::Win32::System::RemoteDesktop::WTSVirtualFileHandle;
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::System::Threading::INFINITE;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::PSTR;

const DVC_PRIORITY_HIGH: u32 = 4;

#[derive(Debug)]
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct OwnedWtsChannel(HANDLE);

impl Drop for OwnedWtsChannel {
    fn drop(&mut self) {
        unsafe {
            let _ = WTSVirtualChannelClose(self.0);
        }
    }
}

struct OwnedWtsMemory(*mut c_void);

impl Drop for OwnedWtsMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WTSFreeMemory(self.0);
            }
        }
    }
}

fn create_event() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateEventW(None, false, false, None) }
        .map_err(|_| io::Error::last_os_error())?;
    Ok(OwnedHandle(handle))
}

/// Thin RAII wrapper around an opened RDP Dynamic Virtual Channel file handle.
#[derive(Debug)]
pub struct DynamicChannel {
    file_handle: OwnedHandle,
}

// The duplicated WTS file handle supports concurrent overlapped ReadFile and WriteFile calls.
unsafe impl Send for DynamicChannel {}
unsafe impl Sync for DynamicChannel {}

impl DynamicChannel {
    pub fn open() -> io::Result<Self> {
        let mut name_bytes = protocol::CHANNEL_NAME_CSTR.to_bytes_with_nul().to_vec();
        let raw_wts = unsafe {
            WTSVirtualChannelOpenEx(
                WTS_CURRENT_SESSION,
                PSTR(name_bytes.as_mut_ptr()),
                WTS_CHANNEL_OPTION_DYNAMIC | DVC_PRIORITY_HIGH,
            )
        }
        .map_err(|_| io::Error::last_os_error())?;
        let wts = OwnedWtsChannel(raw_wts);

        let mut file_handle_ptr: *mut c_void = ptr::null_mut();
        let mut bytes_returned: u32 = 0;
        unsafe {
            WTSVirtualChannelQuery(
                wts.0,
                WTSVirtualFileHandle,
                &mut file_handle_ptr,
                &mut bytes_returned,
            )
        }
        .map_err(|_| io::Error::last_os_error())?;
        let wts_mem = OwnedWtsMemory(file_handle_ptr);

        if bytes_returned as usize != mem::size_of::<HANDLE>() || wts_mem.0.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected WTSVirtualFileHandle size",
            ));
        }

        let wts_file_handle = unsafe { *(wts_mem.0 as *const HANDLE) };
        let mut dup_handle = HANDLE::default();
        unsafe {
            let proc = GetCurrentProcess();
            DuplicateHandle(
                proc,
                wts_file_handle,
                proc,
                &mut dup_handle,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .map_err(|_| io::Error::last_os_error())?;

        Ok(Self {
            file_handle: OwnedHandle(dup_handle),
        })
    }

    /// Reads one PDU from the virtual channel and returns the payload after `CHANNEL_PDU_HEADER`.
    pub fn read_pdu(&self) -> io::Result<Bytes> {
        let event = create_event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.raw(),
            ..Default::default()
        };

        let pdu_len = CHANNEL_CHUNK_LENGTH as usize + mem::size_of::<CHANNEL_PDU_HEADER>();
        let mut buf = vec![0u8; pdu_len];
        let mut bytes_read: u32 = 0;

        let res = unsafe {
            ReadFile(
                self.file_handle.raw(),
                Some(&mut buf),
                Some(&mut bytes_read),
                Some(&mut overlapped),
            )
        };

        if res.is_err() {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_IO_PENDING.0 as i32) {
                unsafe {
                    WaitForSingleObject(overlapped.hEvent, INFINITE);
                    GetOverlappedResult(
                        self.file_handle.raw(),
                        &overlapped,
                        &mut bytes_read,
                        false,
                    )
                    .map_err(|_| io::Error::last_os_error())?;
                }
            } else {
                return Err(err);
            }
        }

        let hdr_len = mem::size_of::<CHANNEL_PDU_HEADER>();
        let total = bytes_read as usize;
        if total <= hdr_len {
            return Ok(Bytes::new());
        }
        Ok(Bytes::copy_from_slice(&buf[hdr_len..total]))
    }

    /// Writes a single raw frame buffer to the virtual channel.
    pub fn write_raw(&self, data: &[u8]) -> io::Result<()> {
        let event = create_event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.raw(),
            ..Default::default()
        };
        let mut bytes_written: u32 = 0;

        let res = unsafe {
            WriteFile(
                self.file_handle.raw(),
                Some(data),
                Some(&mut bytes_written),
                Some(&mut overlapped),
            )
        };

        if res.is_err() {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_IO_PENDING.0 as i32) {
                unsafe {
                    WaitForSingleObject(overlapped.hEvent, INFINITE);
                    GetOverlappedResult(
                        self.file_handle.raw(),
                        &overlapped,
                        &mut bytes_written,
                        true,
                    )
                    .map_err(|_| io::Error::last_os_error())?;
                }
            } else {
                return Err(err);
            }
        }
        Ok(())
    }

    /// Cancels pending overlapped I/O operations on this channel so blocking readers/writers exit.
    pub fn cancel_io(&self) {
        unsafe {
            let _ = CancelIoEx(self.file_handle.raw(), None);
        }
    }
}
