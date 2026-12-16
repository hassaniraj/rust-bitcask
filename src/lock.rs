use std::{fs::File, io, path::Path};

/// Holds an OS advisory lock for as long as the database handle is alive.
pub(crate) struct ProcessLock {
    file: File,
}

impl ProcessLock {
    pub(crate) fn new(file: File, exclusive: bool, lock_path: &Path) -> io::Result<Self> {
        platform::lock(&file, exclusive).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("database lock is held: {}", lock_path.display()),
                )
            } else {
                error
            }
        })?;
        Ok(Self { file })
    }
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        let _ = platform::unlock(&self.file);
    }
}

#[cfg(unix)]
mod platform {
    use std::{fs::File, io, os::fd::AsRawFd};

    const LOCK_SH: i32 = 1;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;

    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    pub(super) fn lock(file: &File, exclusive: bool) -> io::Result<()> {
        let operation = (if exclusive { LOCK_EX } else { LOCK_SH }) | LOCK_NB;
        // SAFETY: flock only observes the valid file descriptor for the duration of this call.
        let result = unsafe { flock(file.as_raw_fd(), operation) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn unlock(file: &File) -> io::Result<()> {
        // SAFETY: flock only observes the valid file descriptor for the duration of this call.
        let result = unsafe { flock(file.as_raw_fd(), LOCK_UN) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use std::{fs::File, io};

    pub(super) fn lock(_file: &File, _exclusive: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process locking is currently implemented for Unix platforms only",
        ))
    }

    pub(super) fn unlock(_file: &File) -> io::Result<()> {
        Ok(())
    }
}
