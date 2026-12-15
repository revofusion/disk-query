use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// Zero-copy raw byte slice on Unix; UTF-8 bytes on Windows.
#[inline]
pub fn os_str_bytes(s: &OsStr) -> Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Cow::Borrowed(s.as_bytes())
    }
    #[cfg(not(unix))]
    {
        match s.to_str() {
            Some(v) => Cow::Borrowed(v.as_bytes()),
            None => Cow::Owned(s.to_string_lossy().into_owned().into_bytes()),
        }
    }
}

#[inline]
pub fn path_bytes(p: &Path) -> Cow<'_, [u8]> {
    os_str_bytes(p.as_os_str())
}

/// Convert stored index name bytes back into an OS-native `OsString`.
#[inline]
pub fn bytes_to_os_string(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(bytes).to_os_string()
    }
    #[cfg(not(unix))]
    {
        OsString::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Canonicalize a path while stripping Windows `\\?\` verbatim prefixes so index roots
/// look clean (`C:\Users\alice`, `\\server\share`) and match user queries seamlessly.
pub fn canonicalize_clean(path: &Path) -> PathBuf {
    let raw = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(s) = raw.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    raw
}

/// Homebrew formula whose keg holds `exe` (`<prefix>/Cellar/<formula>/<version>/bin/dq`), with
/// the version-independent `<prefix>/opt/<formula>/bin/dq` link that survives `brew upgrade`.
pub fn homebrew_keg(exe: &Path) -> Option<(String, PathBuf)> {
    let exe = exe.canonicalize().ok()?;
    let bin = exe.parent()?;
    let formula_dir = bin.parent()?.parent()?;
    let cellar = formula_dir.parent()?;
    if bin.file_name()? != "bin" || cellar.file_name()? != "Cellar" {
        return None;
    }
    let formula = formula_dir.file_name()?.to_string_lossy().into_owned();
    let opt = cellar.parent()?.join("opt").join(&formula).join("bin").join(exe.file_name()?);
    Some((formula, opt))
}

/// User home directory across macOS, Linux, and Windows.
pub fn home_dir() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("HOME") {
        if !h.is_empty() {
            return Some(PathBuf::from(h));
        }
    }
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("USERPROFILE") {
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        if let (Some(d), Some(p)) = (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
            let mut s = OsString::from(d);
            s.push(p);
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

/// Cross-platform check for whether stderr is attached to an interactive terminal.
#[inline]
pub fn stderr_is_tty() -> bool {
    std::io::stderr().is_terminal()
}
