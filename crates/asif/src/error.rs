use std::{fmt, io};

/// Errors produced by the `asif` crate.
#[derive(Debug)]
pub enum Error {
    /// Underlying I/O failure.
    Io(io::Error),
    /// The data does not start with the ASIF magic.
    NotAsif,
    /// A valid-looking image uses a feature this crate does not implement.
    Unsupported(String),
    /// The image is internally inconsistent.
    Corrupt(String),
    /// A new image cannot be created as requested.
    InvalidOptions(String),
    /// A write was attempted on a read-only image.
    ReadOnly,
    /// The image is locked by another process.
    Locked,
    /// An access lies outside the image.
    OutOfRange,
    /// An earlier failure left the image in an unusable state.
    Poisoned,
    /// The image is encrypted; it can only be opened with its keys, after unlocking it with a
    /// passphrase (see [`encrypted`](crate::encrypted)).
    Encrypted,
    /// No key entry of an encrypted image unwraps with the passphrase given.
    WrongPassphrase,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::NotAsif => f.write_str("not an ASIF image"),
            Error::Unsupported(m) => write!(f, "unsupported ASIF image: {m}"),
            Error::Corrupt(m) => write!(f, "corrupt ASIF image: {m}"),
            Error::InvalidOptions(m) => write!(f, "cannot create an ASIF image: {m}"),
            Error::ReadOnly => f.write_str("image is read-only"),
            Error::Locked => f.write_str("image is locked by another process"),
            Error::OutOfRange => f.write_str("access out of range"),
            Error::Poisoned => f.write_str("image is poisoned by an earlier failure"),
            Error::Encrypted => f.write_str("encrypted ASIF image; a passphrase is needed"),
            Error::WrongPassphrase => f.write_str("wrong passphrase"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn display_messages() {
        assert_eq!(Error::NotAsif.to_string(), "not an ASIF image");
        assert_eq!(
            Error::Corrupt("x".into()).to_string(),
            "corrupt ASIF image: x"
        );
        assert_eq!(
            Error::Unsupported("y".into()).to_string(),
            "unsupported ASIF image: y"
        );
        assert_eq!(
            Error::InvalidOptions("z".into()).to_string(),
            "cannot create an ASIF image: z"
        );
        assert_eq!(Error::ReadOnly.to_string(), "image is read-only");
        assert_eq!(
            Error::Locked.to_string(),
            "image is locked by another process"
        );
        assert_eq!(Error::OutOfRange.to_string(), "access out of range");
        assert_eq!(
            Error::Poisoned.to_string(),
            "image is poisoned by an earlier failure"
        );
        assert_eq!(
            Error::Encrypted.to_string(),
            "encrypted ASIF image; a passphrase is needed"
        );
        assert_eq!(Error::WrongPassphrase.to_string(), "wrong passphrase");
        let io = Error::Io(io::Error::other("boom"));
        assert_eq!(io.to_string(), "I/O error: boom");
    }

    #[test]
    fn io_error_converts_and_is_source() {
        let e: Error = io::Error::other("boom").into();
        assert!(matches!(e, Error::Io(_)));
        assert!(e.source().is_some());
        assert!(Error::NotAsif.source().is_none());
    }
}
