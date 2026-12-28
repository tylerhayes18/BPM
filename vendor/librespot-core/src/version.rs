/// Client version reported to the service.
pub const VERSION_STRING: &str = "1.3.6.1921.g7086c071a617";

/// Build timestamp (informational only).
pub const BUILD_DATE: &str = "2026-01-01";

/// Short build identifier.
pub const SHA_SHORT: &str = "7086c071a617";

/// Build timestamp (informational only).
pub const COMMIT_DATE: &str = "2026-01-01";

/// Numeric client version.
pub const SEMVER: &str = "1.3.6.1921";

/// Build identifier.
pub const BUILD_ID: &str = "7086c071";

/// Protocol version number reported at login.
pub const SPOTIFY_VERSION: u64 = 130601921;

/// Full version string reported at login.
pub const SPOTIFY_SEMANTIC_VERSION: &str = "1.3.6.1921";

/// `property_set_id` related to the desktop build.
pub const SPOTIFY_PROPERTY_SET_ID: &str = "b4c7e4b5835079ed94391b2e65fca0fdba65eb50";

/// Protocol version of the mobile app.
pub const SPOTIFY_MOBILE_VERSION: &str = "8.9.82.620";

/// `property_set_id` related to mobile version 8.9.82.620
pub const SPOTIFY_MOBILE_PROPERTY_SET_ID: &str =
    "5ec87c2cc32e7c509703582cfaaa3c7ad253129d5701127c1f5eab5c9531736c";

/// General spirc version.
pub const SPOTIFY_SPIRC_VERSION: &str = "3.2.6";

/// Default user agent, used only if the dynamic one cannot be built.
pub const FALLBACK_USER_AGENT: &str = "Spotify/130601921 OSX_ARM64/0 (MacBookPro18,3)";

pub fn spotify_version() -> String {
    match crate::config::OS {
        "android" | "ios" => SPOTIFY_MOBILE_VERSION.to_owned(),
        _ => SPOTIFY_VERSION.to_string(),
    }
}

pub fn spotify_semantic_version() -> String {
    match crate::config::OS {
        "android" | "ios" => SPOTIFY_MOBILE_VERSION.to_owned(),
        _ => VERSION_STRING.to_owned(),
    }
}

/// Platform token reported in user agents.
pub fn platform_token() -> &'static str {
    "OSX_ARM64"
}

/// Hardware model identifier (`hw.model`), falling back to a common model.
pub fn hardware_model() -> String {
    sysctl_string("hw.model").unwrap_or_else(|| "MacBookPro18,3".to_string())
}

/// macOS product version as (major, minor, patch).
pub fn os_version_parts() -> (u32, u32, u32) {
    if let Some(v) = sysctl_string("kern.osproductversion") {
        let mut it = v.trim().split('.').map(|x| x.parse::<u32>().unwrap_or(0));
        let a = it.next().unwrap_or(0);
        let b = it.next().unwrap_or(0);
        let c = it.next().unwrap_or(0);
        if a > 0 {
            return (a, b, c);
        }
    }
    (14, 0, 0)
}

/// MAC address formatted `xx:xx:xx:xx:xx:xx`.
pub fn mac_address() -> Option<String> {
    None
}

pub fn sysctl_string(name: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        let cname = CString::new(name).ok()?;
        let mut buf = [0u8; 256];
        let mut len = buf.len();
        let rc = unsafe {
            sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && len > 0 {
            let end = buf[..len.min(buf.len())].iter().position(|b| *b == 0).unwrap_or(len.min(buf.len()));
            if let Ok(v) = std::str::from_utf8(&buf[..end]) {
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    let _ = name;
    None
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn sysctlbyname(
        name: *const std::ffi::c_char,
        oldp: *mut std::ffi::c_void,
        oldlenp: *mut usize,
        newp: *mut std::ffi::c_void,
        newlen: usize,
    ) -> i32;
}

/// CPU subtype of the host (e.g. 2 for arm64).
pub fn cpu_subtype() -> u32 {
    #[cfg(target_os = "macos")]
    {
        if let Some(v) = sysctl_string("hw.cpusubtype") {
            if let Ok(n) = v.trim().parse::<i64>() {
                return (n & 0xffffff) as u32;
            }
        }
    }
    2
}
