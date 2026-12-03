//! The pidfile identifies the server until it exits.

use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const FILE_SHARE_READ: u32 = 0x00000001;

pub struct PidFile {
    path: PathBuf,
    file: Arc<Mutex<Option<std::fs::File>>>,
    _cleanup: rapira_sapi::exit::CleanupGuard,
}

impl PidFile {
    pub fn write(path: &Path) -> io::Result<PidFile> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            // Read sharing lets tools inspect the PID while the owner blocks replacement and deletion.
            // https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew#parameters
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        if let Err(error) = writeln!(file, "{}", std::process::id()) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        let owned = path.to_path_buf();
        let file = Arc::new(Mutex::new(Some(file)));
        let cleanup_path = owned.clone();
        let cleanup_file = Arc::clone(&file);
        // Close the locked file handle before removal so forced exit can delete the pidfile.
        let cleanup = rapira_sapi::exit::register(move || {
            drop(
                cleanup_file
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take(),
            );
            let _ = std::fs::remove_file(&cleanup_path);
        });
        Ok(PidFile {
            path: owned,
            file,
            _cleanup: cleanup,
        })
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        drop(self.file.lock().unwrap_or_else(|e| e.into_inner()).take());
        let _ = std::fs::remove_file(&self.path);
    }
}
