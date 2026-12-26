//! Do not enable if-addrs' link-local feature globally, as
//! mdns-sd uses the same dependency. Inspect the OS list here instead.
use super::{apple_kind, owns};
use std::ffi::{c_void, CStr};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;

struct List(*mut libc::ifaddrs);
impl Drop for List {
    fn drop(&mut self) {
        // SAFETY: this is the original successful getifaddrs result, owned once.
        unsafe { libc::freeifaddrs(self.0) }
    }
}

pub(super) fn owner(endpoint: (IpAddr, u32)) -> (u8, i64) {
    let mut head = ptr::null_mut();
    // SAFETY: getifaddrs fills head on success. The list guard outlives
    // all dereferences. Names are NUL-terminated. Check null, family and
    // length before each sockaddr cast. No borrowed pointer leaves here.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 || head.is_null() {
            return (0, -1);
        }
        let list = List(head);
        let mut next = list.0;
        let mut found = None;
        while let Some(item) = next.as_ref() {
            next = item.ifa_next;
            let addr = item.ifa_addr;
            if addr.is_null() || item.ifa_name.is_null() {
                continue;
            }
            let ip = match (*addr).sa_family as i32 {
                libc::AF_INET if usize::from((*addr).sa_len) >= size_of::<libc::sockaddr_in>() => {
                    let v4 = &*item.ifa_addr.cast::<libc::sockaddr_in>();
                    IpAddr::V4(Ipv4Addr::from(v4.sin_addr.s_addr.to_ne_bytes()))
                }
                libc::AF_INET6
                    if usize::from((*addr).sa_len) >= size_of::<libc::sockaddr_in6>() =>
                {
                    let v6 = &*item.ifa_addr.cast::<libc::sockaddr_in6>();
                    IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr))
                }
                _ => continue,
            };
            if !owns(endpoint, ip, Some(libc::if_nametoindex(item.ifa_name))) {
                continue;
            }
            if found.is_some() {
                return (0, -1);
            }
            let mask = item.ifa_netmask;
            let prefix = if matches!(ip, IpAddr::V4(_)) && !mask.is_null() {
                const _: () = assert!(size_of::<libc::sockaddr_in>() == 16);
                const _: () = assert!(std::mem::offset_of!(libc::sockaddr_in, sin_addr) == 4);
                // Only sa_len itself is guaranteed to exist for a zero-length mask.
                // Never form a sockaddr_in reference to a shortened allocation.
                let len = usize::from((*mask).sa_len).min(size_of::<libc::sockaddr_in>());
                super::apple_mask_prefix(std::slice::from_raw_parts(mask.cast::<u8>(), len))
            } else {
                0
            };
            found = Some((prefix, CStr::from_ptr(item.ifa_name)));
        }
        let Some((prefix, name)) = found else {
            return (0, -1);
        };
        let code = apple_kind(name.to_str().unwrap_or_default());
        (prefix, if code == 5 { lan_kind(name) } else { code })
    }
}

// SCNetworkConfiguration.h. Only query the hardware type of the matching
// BSD device. The fallback for an unresolved en device is generic LAN.
fn lan_kind(name: &CStr) -> i64 {
    type Ref = *const c_void;
    #[link(name = "SystemConfiguration", kind = "framework")]
    extern "C" {
        fn SCNetworkInterfaceCopyAll() -> Ref;
        fn SCNetworkInterfaceGetBSDName(interface: Ref) -> Ref;
        fn SCNetworkInterfaceGetInterfaceType(interface: Ref) -> Ref;
        static kSCNetworkInterfaceTypeIEEE80211: Ref;
        static kSCNetworkInterfaceTypeEthernet: Ref;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(value: Ref);
        fn CFArrayGetCount(array: Ref) -> isize;
        fn CFArrayGetValueAtIndex(array: Ref, index: isize) -> Ref;
        fn CFEqual(a: Ref, b: Ref) -> u8;
        fn CFStringCreateWithCString(allocator: Ref, s: *const libc::c_char, encoding: u32) -> Ref;
    }
    let mut code = 5;
    // SAFETY: the Copy and Create references are checked and released once.
    // All other references are borrowed from the live array or static.
    unsafe {
        let list = SCNetworkInterfaceCopyAll();
        if list.is_null() {
            return code;
        }
        let key = CFStringCreateWithCString(ptr::null(), name.as_ptr(), 0x08000100);
        if !key.is_null() {
            for i in 0..CFArrayGetCount(list) {
                let interface = CFArrayGetValueAtIndex(list, i);
                if interface.is_null() {
                    continue;
                }
                let bsd = SCNetworkInterfaceGetBSDName(interface);
                if bsd.is_null() || CFEqual(bsd, key) == 0 {
                    continue;
                }
                let kind = SCNetworkInterfaceGetInterfaceType(interface);
                if !kind.is_null() {
                    if CFEqual(kind, kSCNetworkInterfaceTypeIEEE80211) != 0 {
                        code = 2;
                    } else if CFEqual(kind, kSCNetworkInterfaceTypeEthernet) != 0 {
                        code = 1;
                    }
                }
                break;
            }
            CFRelease(key);
        }
        CFRelease(list);
    }
    code
}
