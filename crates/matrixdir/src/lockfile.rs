use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::PathBuf;

pub struct LockFile {
    path: PathBuf,
}

impl LockFile {
    pub fn try_create(path: PathBuf) -> std::io::Result<Self> {
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let pid = std::process::id().to_string().into_bytes();
                    file.write_all(&pid)?;
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if stale_lock(&path) {
                        std::fs::remove_file(&path)?;
                        // retry
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn stale_lock(path: &PathBuf) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = String::new();
    if file.read_to_string(&mut buf).is_err() {
        return false;
    }
    let Ok(pid) = buf.trim().parse::<u32>() else {
        return false;
    };
    !std::path::Path::new(&format!("/proc/{pid}")).exists()
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
