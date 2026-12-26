//! Paths in the state file. One that is not UTF-8 is written as a `file://` address with its bytes
//! escaped: serde refuses it, and with it everything else that was to be saved.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serializer};

fn write(path: &Path) -> std::borrow::Cow<'_, str> {
    #[cfg(unix)]
    if path.to_str().is_none() {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        return format!("file://{}", percent_encoding::percent_encode(bytes, percent_encoding::NON_ALPHANUMERIC))
            .into();
    }
    path.to_string_lossy()
}

fn read(text: String) -> PathBuf {
    #[cfg(unix)]
    if let Some(escaped) = text.strip_prefix("file://") {
        use std::os::unix::ffi::OsStringExt;
        return std::ffi::OsString::from_vec(percent_encoding::percent_decode_str(escaped).collect()).into();
    }
    text.into()
}

pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&write(path))
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
    String::deserialize(deserializer).map(read)
}

pub mod option {
    use super::*;

    pub fn serialize<S: Serializer>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error> {
        match path {
            Some(path) => serializer.serialize_some(&write(path)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<PathBuf>, D::Error> {
        Ok(Option::<String>::deserialize(deserializer)?.map(read))
    }
}
