//! Reasons of Windows in words. The rest of a sentence, without paths and without technical names.

use std::io;

/// Why a file could not be read or written.
pub fn io_reason(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(39 | 112) => return "the disk is full".into(),
        Some(32 | 33) => return "another program is using the file".into(),
        Some(19) => return "the disk is write-protected".into(),
        Some(21 | 53 | 67 | 1167) => return "the drive is not connected".into(),
        _ => {}
    }
    match e.kind() {
        io::ErrorKind::PermissionDenied => "Windows did not allow it".into(),
        io::ErrorKind::NotFound => "the folder or its drive is missing".into(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory => {
            "there is a file where the folder should be".into()
        }
        io::ErrorKind::StorageFull => "the disk is full".into(),
        _ => match e.raw_os_error() {
            Some(n) => format!("Windows reports error {n}"),
            None => "the reason is not known".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_words_without_technical_detail() {
        for (code, words) in [
            (112, "the disk is full"),
            (32, "another program is using the file"),
            (5, "Windows did not allow it"),
            (3, "the folder or its drive is missing"),
            (1450, "Windows reports error 1450"),
        ] {
            assert_eq!(io_reason(&io::Error::from_raw_os_error(code)), words);
        }
        assert_eq!(io_reason(&io::Error::other("C:\\private\\path")), "the reason is not known");
    }
}
