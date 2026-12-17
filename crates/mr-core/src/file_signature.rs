use std::{fs::Metadata, path::Path, time::SystemTime};

/// Identity and change timestamps for files shared between processes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileSignature {
    modified: SystemTime,
    length: u64,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileSignature {
    pub fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(&std::fs::metadata(path).ok()?)
    }

    pub(crate) fn from_metadata(metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Some(Self {
            modified: metadata.modified().ok()?,
            length: metadata.len(),
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{self, File};

    #[test]
    fn a_replacement_with_the_same_length_and_mtime_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        let replacement = dir.path().join("replacement.json");
        fs::write(&config, b"old").unwrap();
        let before = FileSignature::read(&config).unwrap();
        fs::write(&replacement, b"new").unwrap();
        File::open(&replacement)
            .unwrap()
            .set_modified(before.modified)
            .unwrap();
        fs::rename(&replacement, &config).unwrap();
        let after = FileSignature::read(&config).unwrap();
        assert_eq!(before.modified, after.modified);
        assert_eq!(before.length, after.length);
        assert_ne!(before, after);
    }
}
