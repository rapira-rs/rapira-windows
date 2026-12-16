//! The pidfile identifies the server until it exits.

use std::fs::File;
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Weak};

use rapira_sapi::exit::{self, CleanupGuard};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

pub struct PidFile {
    file: Weak<File>,
    _cleanup: CleanupGuard,
}

impl PidFile {
    pub fn claim(path: &Path) -> io::Result<Self> {
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            // Let tools read the PID while the owner blocks replacement and deletion.
            // https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew#parameters
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular pidfile"));
        }
        file.set_len(0)?;

        // The hook must close the handle before deletion even if PHP exits during startup.
        let owner = Arc::new(file);
        let file = Arc::downgrade(&owner);
        let path = path.to_owned();
        let cleanup = exit::register(move || {
            drop(owner);
            let _ = std::fs::remove_file(path);
        });
        Ok(Self {
            file,
            _cleanup: cleanup,
        })
    }

    pub fn publish(&self) -> io::Result<()> {
        let file = self
            .file
            .upgrade()
            .expect("the server owns the pidfile until exit");
        let body = format!("{}\n", std::process::id());
        (&*file).write_all(body.as_bytes())
    }
}
