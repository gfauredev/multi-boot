//! Windows API calls (stubs elsewhere, so the crate builds and tests on any
//! host).

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows_sys::Win32::Storage::Vhd::{
        ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME, ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY,
        ATTACH_VIRTUAL_DISK_PARAMETERS, ATTACH_VIRTUAL_DISK_VERSION_1, AttachVirtualDisk,
        GetVirtualDiskPhysicalPath, OPEN_VIRTUAL_DISK_FLAG_NONE, OPEN_VIRTUAL_DISK_PARAMETERS,
        OPEN_VIRTUAL_DISK_VERSION_1, OpenVirtualDisk, VIRTUAL_DISK_ACCESS_READ,
        VIRTUAL_STORAGE_TYPE, VIRTUAL_STORAGE_TYPE_DEVICE_ISO, VIRTUAL_STORAGE_TYPE_DEVICE_UNKNOWN,
        VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT, VIRTUAL_STORAGE_TYPE_VENDOR_UNKNOWN,
    };

    /// `UNICODE_STRING` (ntdef.h).
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    /// `OBJECT_ATTRIBUTES` (ntdef.h).
    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: HANDLE,
        object_name: *const UnicodeString,
        attributes: u32,
        security_descriptor: *const core::ffi::c_void,
        security_quality_of_service: *const core::ffi::c_void,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtCreateSymbolicLinkObject(
            handle: *mut HANDLE,
            access: u32,
            attributes: *const ObjectAttributes,
            target: *const UnicodeString,
        ) -> i32;
        fn RtlAdjustPrivilege(privilege: u32, enable: u8, thread: u8, was: *mut u8) -> i32;
    }

    const OBJ_PERMANENT: u32 = 0x10;
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    const SYMBOLIC_LINK_ALL_ACCESS: u32 = 0x000F_0001;
    const SE_CREATE_PERMANENT_PRIVILEGE: u32 = 16;

    /// The firmware boot device as Windows recorded it (an ARC path, e.g.
    /// `multi(0)disk(0)cdrom(0)`).
    pub fn firmware_boot_device() -> Option<String> {
        reg_string("SYSTEM\\CurrentControlSet\\Control", "FirmwareBootDevice")
    }

    /// A `REG_SZ` value under `HKLM\<key>`.
    pub fn reg_string(key: &str, name: &str) -> Option<String> {
        use windows_sys::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
        };
        let key = wide(key);
        let name = wide(name);
        let mut buf = [0u16; 260];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: NUL-terminated strings, buffer and size match.
        let st = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                core::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if st != 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    }

    /// Makes `\ArcName\<arc>` point to the NT device `target` (permanent
    /// until reboot), as the kernel does for the device it booted from.
    pub fn link_arc_name(arc: &str, target: &str) -> Result<(), String> {
        let mut was = 0u8;
        // SAFETY: plain values and a valid out pointer.
        let st = unsafe { RtlAdjustPrivilege(SE_CREATE_PERMANENT_PRIVILEGE, 1, 0, &mut was) };
        if st < 0 {
            return Err(format!(
                "SeCreatePermanentPrivilege: NTSTATUS {:#010x}",
                st as u32
            ));
        }
        let name: Vec<u16> = format!("\\ArcName\\{arc}").encode_utf16().collect();
        let dest: Vec<u16> = target.encode_utf16().collect();
        let name_bytes = name
            .len()
            .checked_mul(2)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or("ArcName too long")?;
        let dest_bytes = dest
            .len()
            .checked_mul(2)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or("target device name too long")?;
        let uname = UnicodeString {
            length: name_bytes,
            maximum_length: name_bytes,
            buffer: name.as_ptr(),
        };
        let udest = UnicodeString {
            length: dest_bytes,
            maximum_length: dest_bytes,
            buffer: dest.as_ptr(),
        };
        let oa = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root_directory: core::ptr::null_mut(),
            object_name: &uname,
            attributes: OBJ_PERMANENT | OBJ_CASE_INSENSITIVE,
            security_descriptor: core::ptr::null(),
            security_quality_of_service: core::ptr::null(),
        };
        let mut h: HANDLE = core::ptr::null_mut();
        // SAFETY: all pointers are valid for the call.
        let st =
            unsafe { NtCreateSymbolicLinkObject(&mut h, SYMBOLIC_LINK_ALL_ACCESS, &oa, &udest) };
        if st < 0 {
            return Err(format!(
                "NtCreateSymbolicLinkObject: NTSTATUS {:#010x}",
                st as u32
            ));
        }
        // SAFETY: h is the link's handle; the object is permanent.
        unsafe { CloseHandle(h) };
        Ok(())
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn drives() -> Vec<String> {
        // SAFETY: no arguments.
        let mask = unsafe { GetLogicalDrives() };
        (0..26u8)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| format!("{}:", (b'A' + i) as char))
            .collect()
    }

    pub fn describe_drives() -> String {
        drives()
            .iter()
            .map(|d| {
                let root = wide(&format!("{d}\\"));
                // SAFETY: NUL-terminated path.
                let t = unsafe { GetDriveTypeW(root.as_ptr()) };
                let kind = match t {
                    2 => "removable",
                    3 => "fixed",
                    4 => "network",
                    5 => "cdrom",
                    6 => "ramdisk",
                    _ => "other",
                };
                format!("{d} {kind}")
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn open(path: &[u16], ty: VIRTUAL_STORAGE_TYPE) -> Result<HANDLE, u32> {
        let params = OPEN_VIRTUAL_DISK_PARAMETERS {
            Version: OPEN_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        let mut h: HANDLE = core::ptr::null_mut();
        // SAFETY: valid pointers for the call's duration.
        let st = unsafe {
            OpenVirtualDisk(
                &ty,
                path.as_ptr(),
                VIRTUAL_DISK_ACCESS_READ,
                OPEN_VIRTUAL_DISK_FLAG_NONE,
                &params,
                &mut h,
            )
        };
        if st == 0 { Ok(h) } else { Err(st) }
    }

    /// Attaches an ISO file read-only until the next reboot; returns the
    /// device path (`\\.\CDROMn`).
    pub fn attach_iso(path: &str) -> Result<String, String> {
        let wpath = wide(path);
        let iso = VIRTUAL_STORAGE_TYPE {
            DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_ISO,
            VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
        };
        let auto = VIRTUAL_STORAGE_TYPE {
            DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_UNKNOWN,
            VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_UNKNOWN,
        };
        let h = open(&wpath, iso)
            .or_else(|_| open(&wpath, auto))
            .map_err(|e| format!("OpenVirtualDisk({path}): Windows error {e}"))?;
        let params = ATTACH_VIRTUAL_DISK_PARAMETERS {
            Version: ATTACH_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        // SAFETY: h is an open virtual disk handle; params outlives the call.
        let st = unsafe {
            AttachVirtualDisk(
                h,
                core::ptr::null_mut(),
                ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY | ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME,
                0,
                &params,
                core::ptr::null(),
            )
        };
        if st != 0 {
            // SAFETY: h came from OpenVirtualDisk.
            unsafe { CloseHandle(h) };
            return Err(format!("AttachVirtualDisk({path}): Windows error {st}"));
        }
        let mut buf = [0u16; 260];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: buffer and size match.
        let pst = unsafe { GetVirtualDiskPhysicalPath(h, &mut size, buf.as_mut_ptr()) };
        // SAFETY: h came from OpenVirtualDisk; a permanent attachment
        // survives closing it.
        unsafe { CloseHandle(h) };
        if pst != 0 {
            return Ok(String::from("(device path unknown)"));
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(String::from_utf16_lossy(&buf[..n]))
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn drives() -> Vec<String> {
        Vec::new()
    }
    pub fn describe_drives() -> String {
        String::from("(not Windows)")
    }
    pub fn attach_iso(path: &str) -> Result<String, String> {
        Err(format!("cannot attach {path}: not running on Windows"))
    }
    pub fn firmware_boot_device() -> Option<String> {
        None
    }
    pub fn reg_string(_key: &str, _name: &str) -> Option<String> {
        None
    }
    pub fn link_arc_name(arc: &str, _target: &str) -> Result<(), String> {
        Err(format!("cannot link {arc}: not running on Windows"))
    }
}

pub use imp::*;
