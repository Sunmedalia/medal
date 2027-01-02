#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::io;
use std::path::Path;

pub use xattr_v1::{FileExt, SUPPORTED_PLATFORM, UnsupportedPlatformError, XAttrs};

/// Get an extended attribute for the specified file.
pub fn get<N, P>(path: P, name: N) -> io::Result<Option<Vec<u8>>>
where
    P: AsRef<Path>,
    N: AsRef<OsStr>,
{
    xattr_v1::get(path, name)
}

/// Set an extended attribute on the specified file.
pub fn set<N, P>(path: P, name: N, value: &[u8]) -> io::Result<()>
where
    P: AsRef<Path>,
    N: AsRef<OsStr>,
{
    xattr_v1::set(path, name, value)
}

/// Remove an extended attribute from the specified file.
pub fn remove<N, P>(path: P, name: N) -> io::Result<()>
where
    P: AsRef<Path>,
    N: AsRef<OsStr>,
{
    xattr_v1::remove(path, name)
}

/// List extended attributes attached to the specified file.
pub fn list<P>(path: P) -> io::Result<XAttrs>
where
    P: AsRef<Path>,
{
    xattr_v1::list(path)
}
