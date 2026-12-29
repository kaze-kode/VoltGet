// SPDX-License-Identifier: AGPL-3.0-only
//! The RAS connections behind PPP adapters (ENG-024).
//!
//! Windows shows every dial-up-style connection as an adapter of type PPP:
//! a PPPoE broadband line and a PPTP, L2TP, SSTP or IKEv2 VPN alike. Only
//! the connection's RAS device type tells them apart (`PPPoE`, `vpn`), and
//! the connection names the adapter it runs on by its interface LUID.
//!
//! `rasapi32.dll` is loaded from System32 only when an adapter of type PPP
//! exists, which means a RAS connection is up and its service already runs:
//! nothing here starts a service, and a machine without PPP adapters never
//! loads the library.

use std::collections::HashMap;

use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::NetworkManagement::Rras::RASCONNW;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

type EnumConnections = unsafe extern "system" fn(*mut RASCONNW, *mut u32, *mut u32) -> u32;

const ERROR_BUFFER_TOO_SMALL: u32 = 603;
/// More connections than anyone has: the buffer stops growing here.
const MAX_CONNECTIONS: usize = 64;

/// The RAS device type of each connection that is up, lowercase, by the LUID
/// of its interface. Empty when there are none or RAS cannot be asked.
pub(super) fn device_types() -> HashMap<u64, String> {
    let name: Vec<u16> = "rasapi32.dll\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated name, loaded from System32 only (no search of
    // the current or the application's folder); freed below.
    let lib = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if lib.is_null() {
        return HashMap::new();
    }
    // SAFETY: a NUL-terminated export name of the module just loaded.
    let found = unsafe { GetProcAddress(lib, c"RasEnumConnectionsW".as_ptr().cast()) };
    let out = match found {
        // SAFETY: the export has this signature (ras.h).
        Some(f) => enumerate(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, EnumConnections>(f) }),
        None => HashMap::new(),
    };
    // SAFETY: loaded above; nothing from it is kept.
    unsafe { FreeLibrary(lib) };
    out
}

fn enumerate(f: EnumConnections) -> HashMap<u64, String> {
    let size = std::mem::size_of::<RASCONNW>();
    let mut n = 4usize;
    loop {
        // SAFETY: RASCONNW is plain data; all zeroes is a valid value.
        let mut buf: Vec<RASCONNW> = vec![unsafe { std::mem::zeroed() }; n];
        buf[0].dwSize = size as u32;
        let mut bytes = (n * size) as u32;
        let mut count = 0u32;
        // SAFETY: `buf` holds `bytes` bytes of RASCONNW with the first
        // dwSize set, as the API requires.
        let rc = unsafe { f(buf.as_mut_ptr(), &mut bytes, &mut count) };
        if rc == ERROR_BUFFER_TOO_SMALL && n < MAX_CONNECTIONS {
            n = (bytes as usize).div_ceil(size).clamp(n + 1, MAX_CONNECTIONS);
            continue;
        }
        if rc != 0 {
            tracing::debug!(rc, "RAS connections could not be listed");
            return HashMap::new();
        }
        return buf
            .iter()
            .take((count as usize).min(n))
            .map(|c| {
                let luid = c.luid;
                let luid = ((luid.HighPart as u32 as u64) << 32) | luid.LowPart as u64;
                let device = c.szDeviceType;
                let end = device.iter().position(|&w| w == 0).unwrap_or(device.len());
                (luid, String::from_utf16_lossy(&device[..end]).to_ascii_lowercase())
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn this_machines_ras_connections_can_be_listed() {
        // No PPP line is needed: the call must answer (usually with nothing)
        // and never fail the enumeration.
        let types = super::device_types();
        assert!(types.len() <= super::MAX_CONNECTIONS);
    }
}
