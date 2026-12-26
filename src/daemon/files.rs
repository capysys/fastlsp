//! Reads files of workspaces, which may be of any size and kind.

use std::fs::OpenOptions;
use std::io::{Error, ErrorKind, Read};
use std::path::Path;

use crate::daemon::root::{confine_path_to_workspace, leads_off_disk, off_disk_error};
use crate::error::{FastLspError, Result};

/// Largest file that is read. Hand-written code stays far below it, and an answer for a larger
/// file would hardly be of use.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Leading bytes searched for a NUL, which source code does not contain but nearly every binary
/// format does.
const BINARY_PROBE_BYTES: usize = 8192;

/// Reads a source file, which has to be UTF-8 text because LSP cannot transfer anything else.
pub fn read_source_text(path: &Path) -> Result<String> {
    let bytes = read_file(path, MAX_FILE_BYTES)?;
    if bytes.iter().take(BINARY_PROBE_BYTES).any(|byte| *byte == 0) {
        return Err(FastLspError::NotText(path.to_path_buf()));
    }
    String::from_utf8(bytes).map_err(|_| FastLspError::NotText(path.to_path_buf()))
}

/// Reads a text file unless `path` leads out of the directory `root`, for example with a link.
pub fn read_text_within(root: &Path, path: &Path) -> Result<String> {
    read_source_text(&confine_path_to_workspace(path, root)?)
}

/// Reads a file of at most `limit` bytes.
pub fn read_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let failed = |err| FastLspError::file_access(path, err);
    // It may have become a link since the caller looked at it. Open documents are read again and
    // again.
    if leads_off_disk(path, path) {
        return Err(off_disk_error(path));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Otherwise, opening a named pipe waits until somebody writes to it.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(failed)?;
    let metadata = file.metadata().map_err(failed)?;
    if !metadata.is_file() {
        let reason = Error::new(ErrorKind::InvalidInput, "not a regular file");
        return Err(failed(reason));
    }
    let too_large = || FastLspError::FileTooLarge {
        path: path.to_path_buf(),
        limit,
    };
    if metadata.len() > limit {
        return Err(too_large());
    }
    // The file may grow while it is read.
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or_default());
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn files_are_read_up_to_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.ts");
        fs::write(&path, "12345").unwrap();
        assert_eq!(read_file(&path, 5).unwrap(), b"12345");
        let err = read_file(&path, 4).unwrap_err();
        assert!(matches!(err, FastLspError::FileTooLarge { limit: 4, .. }));

        // Only its size is looked at, so that this takes neither time nor memory.
        let huge = fs::File::create(&path).unwrap();
        huge.set_len(MAX_FILE_BYTES + 1).unwrap();
        let message = read_source_text(&path).unwrap_err().to_string();
        assert!(
            message.starts_with("file is larger than 16 MiB: "),
            "{message}"
        );
        huge.set_len(MAX_FILE_BYTES).unwrap();
        assert!(matches!(
            read_source_text(&path).unwrap_err(),
            FastLspError::NotText(_)
        ));
    }

    #[test]
    fn only_regular_files_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read_file(tmp.path(), 5).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let pipe = tmp.path().join("pipe.ts");
            let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
            #[allow(unsafe_code, reason = "nothing else creates a named pipe")]
            // SAFETY: `name` is a NUL-terminated string that outlives the call.
            let created = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
            assert_eq!(created, 0);
            let message = read_source_text(&pipe).unwrap_err().to_string();
            assert!(message.ends_with("not a regular file"), "{message}");
        }
    }

    #[test]
    fn text_is_only_read_within_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.toml"), "a = 1").unwrap();
        fs::write(tmp.path().join("b.toml"), "b = 1").unwrap();
        assert_eq!(
            read_text_within(&root, &root.join("a.toml")).unwrap(),
            "a = 1"
        );
        let outside = read_text_within(&root, &tmp.path().join("b.toml"));
        assert!(matches!(outside, Err(FastLspError::SecurityPolicy(_))));
        let missing = read_text_within(&root, Path::new("c.toml"));
        assert!(matches!(missing, Err(FastLspError::FileNotFound(_))));
    }
}
