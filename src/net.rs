//! Netzwerk-Schnittstellen: Angabe per Name (eth0) oder IPv4-Adresse.
//! Container-IPs ändern sich bei jedem Neustart, Namen nicht.

use std::ffi::CStr;
use std::net::Ipv4Addr;

/// Alle IPv4-Adressen außer Loopback: (Name, Adresse)
pub fn ipv4_interfaces() -> Vec<(String, Ipv4Addr)> {
    let mut out = Vec::new();
    unsafe {
        let mut ifa: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifa) != 0 {
            return out;
        }
        let mut p = ifa;
        while !p.is_null() {
            let a = (*p).ifa_addr;
            if !a.is_null() && (*a).sa_family as i32 == libc::AF_INET {
                let sin = &*(a as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() {
                    let name = CStr::from_ptr((*p).ifa_name).to_string_lossy().into_owned();
                    out.push((name, ip));
                }
            }
            p = (*p).ifa_next;
        }
        libc::freeifaddrs(ifa);
    }
    out
}

/// "eth0" oder "172.20.0.5" → Adresse der Schnittstelle
pub fn resolve(spec: &str) -> Result<Ipv4Addr, String> {
    if let Ok(ip) = spec.parse::<Ipv4Addr>() {
        return Ok(ip);
    }
    ipv4_interfaces()
        .into_iter()
        .find(|(n, _)| n == spec)
        .map(|(_, ip)| ip)
        .ok_or_else(|| {
            let all: Vec<String> = ipv4_interfaces().iter().map(|(n, ip)| format!("{n}={ip}")).collect();
            format!("Schnittstelle {spec} nicht gefunden (vorhanden: {})", all.join(", "))
        })
}
