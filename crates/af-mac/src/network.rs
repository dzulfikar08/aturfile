//! Remote folders: SMB shares on other Macs (File Sharing), mounted by macOS
//! itself so every view and file operation works on them as on a local disk.
//!
//! - [`parse_address`]: what the user typed ("mac-mini", "100.64.0.2",
//!   "smb://mac-mini/Projects") as an `smb://` URL.
//! - [`mount`]: NetFS mounts the URL under `/Volumes`. macOS asks for the
//!   user name and password (with "Remember in Keychain") and, for an address
//!   without a share, which shares to mount. Blocks until done.
//! - [`unmount`]: disconnect a mounted share.
//! - [`discover`]: Macs advertising File Sharing on the local network
//!   (Bonjour `_smb._tcp`).
//! - [`remote_url`]: the server a mounted folder comes from.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A Mac sharing files on the local network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// The name it advertises ("Mac mini").
    pub name: String,
    /// `smb://Mac%20mini._smb._tcp.local`
    pub url: String,
}

/// The user cancelled the system's sign-in or share dialog.
pub fn is_cancelled(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::Interrupted
}

/// Turn what was typed into an `smb://` URL: a bare host or IP address
/// (optionally with `/share/folder`), `user@host`, or a full `smb://` URL.
/// Spaces and other characters in share and folder names are
/// percent-encoded; a trailing slash is dropped.
pub fn parse_address(input: &str) -> Result<String, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Type a server address, like mac-mini.local".into());
    }
    let rest = match s.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("smb") => rest,
        Some((scheme, _)) => {
            return Err(format!(
                "{scheme}:// isn't supported: use smb:// (File Sharing on the other Mac)"
            ));
        }
        None => s.strip_prefix("//").unwrap_or(s),
    };
    let rest = rest.trim_end_matches('/');
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host.is_empty() {
        return Err("The address needs a server name or IP address".into());
    }
    if authority.chars().any(|c| c.is_whitespace() || c == '\\') {
        return Err("Server names can't contain spaces: use the name from the other Mac's Sharing settings, or its IP address".into());
    }
    let mut url = format!("smb://{authority}");
    if let Some(path) = path {
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            url.push('/');
            url.push_str(&encode_segment(seg));
        }
    }
    Ok(url)
}

/// Percent-encode a share or folder name, leaving existing escapes alone.
fn encode_segment(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = String::new();
    for (i, &b) in bytes.iter().enumerate() {
        let escaped = b == b'%'
            && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
            && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit);
        if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b) || escaped {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The parts of an `smb://` URL that name a place: host (lower case,
/// without `user@`) and share (if any).
fn host_and_share(url: &str) -> (String, Option<String>) {
    let rest = url
        .split_once("://")
        .map_or(url, |(_, r)| r)
        .trim_start_matches('/');
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = decode(host).trim_end_matches('.').to_lowercase();
    let share = path
        .split('/')
        .find(|s| !s.is_empty())
        .map(|s| decode(s).to_lowercase());
    (host, share)
}

/// Whether the mounted share at `remote` (from [`remote_url`]) belongs to the
/// saved server `saved`: same host, and the same share when `saved` names one.
pub fn same_server(saved: &str, remote: &str) -> bool {
    let (h1, s1) = host_and_share(saved);
    let (h2, s2) = host_and_share(remote);
    h1 == h2 && (s1.is_none() || s1 == s2)
}

/// How a saved server reads in the sidebar: "Mac mini", "mac-mini.local",
/// "mac-mini.local/Projects".
pub fn server_label(url: &str) -> String {
    let rest = url
        .split_once("://")
        .map_or(url, |(_, r)| r)
        .trim_start_matches('/');
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = decode(host);
    let host = host
        .trim_end_matches('.')
        .strip_suffix("._smb._tcp.local")
        .unwrap_or(host.trim_end_matches('.'))
        .to_owned();
    let path: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(decode)
        .collect();
    if path.is_empty() {
        host
    } else {
        format!("{host}/{}", path.join("/"))
    }
}

/// The URL Bonjour-advertised Macs are reached by (what Finder uses too).
fn bonjour_url(name: &str) -> String {
    format!("smb://{}._smb._tcp.local", encode_segment(name))
}

/// Mount `url` (from [`parse_address`]) and return where its shares now are.
/// macOS shows its own sign-in and share dialogs. A share that is already
/// mounted is returned as it is. Cancelling gives an error that
/// [`is_cancelled`] recognises.
pub fn mount(url: &str) -> io::Result<Vec<PathBuf>> {
    match imp::mount(url) {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
            let found: Vec<PathBuf> = crate::volumes()
                .into_iter()
                .filter(|v| v.remote.as_deref().is_some_and(|r| same_server(url, r)))
                .map(|v| v.path)
                .collect();
            if found.is_empty() { Err(e) } else { Ok(found) }
        }
        other => other,
    }
}

/// Disconnect the share mounted at `path`.
pub fn unmount(path: &Path) -> io::Result<()> {
    imp::unmount(path)
}

/// Macs offering File Sharing on the local network, found within `wait`.
/// This Mac is left out. Empty where Bonjour isn't available.
pub fn discover(wait: Duration) -> Vec<Server> {
    let mut names = imp::browse("_smb._tcp", wait);
    let me = imp::computer_name().map(|n| n.to_lowercase());
    names.retain(|n| Some(n.to_lowercase()) != me);
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup();
    names
        .into_iter()
        .map(|name| Server {
            url: bonjour_url(&name),
            name,
        })
        .collect()
}

/// For a folder on a network share: the share as an `smb://` URL (with the
/// user name, without a password). `None` for local disks.
pub fn remote_url(path: &Path) -> Option<String> {
    let (fstype, from) = imp::mount_info(path)?;
    remote_from_mount(&fstype, &from)
}

/// `smbfs` + `//user@host/Share` -> `smb://user@host/Share`.
fn remote_from_mount(fstype: &str, from: &str) -> Option<String> {
    let scheme = match fstype {
        "smbfs" => "smb",
        "afpfs" => "afp",
        "nfs" => "nfs",
        "webdav" => return Some(from.to_owned()),
        _ => return None,
    };
    let rest = from.trim_start_matches('/');
    let rest = if fstype == "nfs" {
        // host:/export
        rest.replacen(":/", "/", 1)
    } else {
        rest.to_owned()
    };
    Some(format!("{scheme}://{rest}"))
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use objc2::rc::Retained;
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSArray, NSString, NSURL};

    #[link(name = "NetFS", kind = "framework")]
    unsafe extern "C" {
        fn NetFSMountURLSync(
            url: *const c_void,
            mountpath: *const c_void,
            user: *const c_void,
            passwd: *const c_void,
            open_options: *mut c_void,
            mount_options: *mut c_void,
            mountpoints: *mut *const c_void,
        ) -> c_int;
    }

    /// `userCanceledErr` from the Carbon days, still what NetAuth answers.
    const USER_CANCELED: c_int = -128;

    pub fn mount(url: &str) -> io::Result<Vec<PathBuf>> {
        let ns_url = NSURL::URLWithString(&NSString::from_str(url))
            .ok_or_else(|| io::Error::other(format!("{url} isn't a valid address")))?;
        let mut points: *const c_void = std::ptr::null();
        // SAFETY: the URL lives across the call; null options mean "defaults,
        // with UI"; `points` receives a +1 CFArray of CFStrings or stays null.
        let rc = unsafe {
            NetFSMountURLSync(
                Retained::as_ptr(&ns_url).cast(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut points,
            )
        };
        // Take ownership even on failure so nothing leaks.
        let points: Option<Retained<NSArray<NSString>>> = if points.is_null() {
            None
        } else {
            // SAFETY: NetFS hands back a retained CFArrayRef of CFStringRef,
            // toll-free bridged to NSArray<NSString>.
            unsafe { Retained::from_raw(points as *mut NSArray<NSString>) }
        };
        match rc {
            0 => {
                let paths: Vec<PathBuf> = points
                    .map(|a| a.iter().map(|s| PathBuf::from(s.to_string())).collect())
                    .unwrap_or_default();
                if paths.is_empty() {
                    Err(io::Error::other("the server mounted nothing"))
                } else {
                    Ok(paths)
                }
            }
            libc::ECANCELED | USER_CANCELED => {
                Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
            }
            libc::EAUTH => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the user name or password was not accepted",
            )),
            code if code > 0 => Err(io::Error::from_raw_os_error(code)),
            code => Err(io::Error::other(format!(
                "macOS couldn't connect (error {code})"
            ))),
        }
    }

    pub fn unmount(path: &Path) -> io::Result<()> {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        NSWorkspace::sharedWorkspace()
            .unmountAndEjectDeviceAtURL_error(&url)
            .map_err(|e| io::Error::other(e.localizedDescription().to_string()))
    }

    /// `(f_fstypename, f_mntfromname)` of the file system holding `path`.
    pub fn mount_info(path: &Path) -> Option<(String, String)> {
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: zeroed statfs is a valid out-parameter; `c` is NUL-terminated.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        // SAFETY: the kernel NUL-terminates both fixed-size fields.
        let fstype = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) };
        let from = unsafe { CStr::from_ptr(st.f_mntfromname.as_ptr()) };
        Some((
            fstype.to_string_lossy().into_owned(),
            from.to_string_lossy().into_owned(),
        ))
    }

    // ---- Bonjour (dns_sd, part of libSystem) --------------------------------

    type ServiceRef = *mut c_void;
    type BrowseReply = extern "C" fn(
        sd: ServiceRef,
        flags: u32,
        interface: u32,
        error: i32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        context: *mut c_void,
    );

    unsafe extern "C" {
        fn DNSServiceBrowse(
            sd: *mut ServiceRef,
            flags: u32,
            interface: u32,
            regtype: *const c_char,
            domain: *const c_char,
            callback: BrowseReply,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceRefSockFD(sd: ServiceRef) -> c_int;
        fn DNSServiceProcessResult(sd: ServiceRef) -> i32;
        fn DNSServiceRefDeallocate(sd: ServiceRef);
    }

    const FLAGS_ADD: u32 = 0x2;

    #[allow(clippy::too_many_arguments)] // the dns_sd callback's shape
    extern "C" fn on_browse(
        _sd: ServiceRef,
        flags: u32,
        _interface: u32,
        error: i32,
        name: *const c_char,
        _regtype: *const c_char,
        _domain: *const c_char,
        context: *mut c_void,
    ) {
        if error != 0 || flags & FLAGS_ADD == 0 || name.is_null() || context.is_null() {
            return;
        }
        // SAFETY: `context` is the `Vec<String>` owned by `browse`, alive
        // while results are processed; `name` is a NUL-terminated C string.
        let found = unsafe { &mut *(context as *mut Vec<String>) };
        let name = unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned();
        if !found.contains(&name) {
            found.push(name);
        }
    }

    pub fn browse(regtype: &str, wait: Duration) -> Vec<String> {
        let Ok(regtype) = CString::new(regtype) else {
            return Vec::new();
        };
        let mut found: Vec<String> = Vec::new();
        let mut sd: ServiceRef = std::ptr::null_mut();
        // SAFETY: `found` outlives `sd`, which is deallocated below before
        // `found` is returned; the callback only runs inside ProcessResult.
        let rc = unsafe {
            DNSServiceBrowse(
                &mut sd,
                0,
                0,
                regtype.as_ptr(),
                std::ptr::null(),
                on_browse,
                (&mut found as *mut Vec<String>).cast(),
            )
        };
        if rc != 0 || sd.is_null() {
            return Vec::new();
        }
        let fd = unsafe { DNSServiceRefSockFD(sd) };
        if fd < 0 {
            unsafe { DNSServiceRefDeallocate(sd) };
            return found;
        }
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = left.as_millis().min(i32::MAX as u128) as c_int;
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut pfd, 1, ms) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 {
                break;
            }
            if unsafe { DNSServiceProcessResult(sd) } != 0 {
                break;
            }
        }
        unsafe { DNSServiceRefDeallocate(sd) };
        found
    }

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCDynamicStoreCopyComputerName(
            store: *const c_void,
            encoding: *mut u32,
        ) -> *const c_void;
    }

    /// This Mac's name as Bonjour advertises it ("Allicia's MacBook Air").
    pub fn computer_name() -> Option<String> {
        // SAFETY: a null store means the default one; the result is a +1
        // CFStringRef (toll-free bridged to NSString) or null.
        let name =
            unsafe { SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut()) };
        if name.is_null() {
            return None;
        }
        let name: Option<Retained<NSString>> = unsafe { Retained::from_raw(name as *mut NSString) };
        name.map(|n| n.to_string())
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "remote folders are only on macOS",
        )
    }

    pub fn mount(_url: &str) -> io::Result<Vec<PathBuf>> {
        Err(unsupported())
    }

    pub fn unmount(_path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn mount_info(_path: &Path) -> Option<(String, String)> {
        None
    }

    pub fn browse(_regtype: &str, _wait: Duration) -> Vec<String> {
        Vec::new()
    }

    pub fn computer_name() -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_become_smb_urls() {
        let ok = |s: &str| parse_address(s).unwrap();
        assert_eq!(ok("mac-mini"), "smb://mac-mini");
        assert_eq!(ok("  mac-mini.local/ "), "smb://mac-mini.local");
        assert_eq!(ok("100.64.0.2"), "smb://100.64.0.2");
        assert_eq!(ok("//mac-mini/Projects"), "smb://mac-mini/Projects");
        assert_eq!(
            ok("SMB://dzul@mac-mini/Projects/"),
            "smb://dzul@mac-mini/Projects"
        );
        assert_eq!(
            ok("mac-mini/My Files/2026"),
            "smb://mac-mini/My%20Files/2026"
        );
        // Already escaped stays as it is.
        assert_eq!(ok("smb://mac-mini/My%20Files"), "smb://mac-mini/My%20Files");
        assert!(parse_address("").is_err());
        assert!(parse_address("afp://old-mac").is_err());
        assert!(parse_address("smb:///share").is_err());
        assert!(parse_address("Mac mini").is_err());
    }

    #[test]
    fn matches_saved_servers_to_mounts() {
        let remote = "smb://dzul@Mac-Mini.local/Projects";
        assert!(same_server("smb://mac-mini.local", remote));
        assert!(same_server("smb://mac-mini.local/projects", remote));
        assert!(!same_server("smb://mac-mini.local/Photos", remote));
        assert!(!same_server("smb://other.local", remote));
        let bonjour = bonjour_url("Mac mini");
        assert_eq!(bonjour, "smb://Mac%20mini._smb._tcp.local");
        assert!(same_server(
            &bonjour,
            "smb://dzul@Mac%20mini._smb._tcp.local/Projects"
        ));
    }

    #[test]
    fn labels_read_like_names() {
        assert_eq!(server_label("smb://Mac%20mini._smb._tcp.local"), "Mac mini");
        assert_eq!(
            server_label("smb://dzul@mac-mini.local/My%20Files"),
            "mac-mini.local/My Files"
        );
        assert_eq!(server_label("smb://100.64.0.2"), "100.64.0.2");
    }

    #[test]
    fn mount_sources_become_urls() {
        assert_eq!(
            remote_from_mount("smbfs", "//dzul@mac-mini.local/Projects").as_deref(),
            Some("smb://dzul@mac-mini.local/Projects")
        );
        assert_eq!(
            remote_from_mount("nfs", "nas:/export/media").as_deref(),
            Some("nfs://nas/export/media")
        );
        assert_eq!(remote_from_mount("apfs", "/dev/disk3s1"), None);
    }
}
