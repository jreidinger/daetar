use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};

use crate::security::SecurityError;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", format_io_error(.context, .path, .source))]
    Io {
        context: Cow<'static, str>,
        path: Option<PathBuf>,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Security(#[from] SecurityError),

    #[error("{}", format_header_error(.entry, .field, .reason))]
    Header {
        entry: PathBuf,
        field: &'static str,
        reason: String,
    },

    #[error("{}", format_pax_error(.entry, .reason))]
    Pax { entry: PathBuf, reason: String },

    #[error("archive error: {}", format_archive_error(.0))]
    Archive(#[source] io::Error),

    #[error("{what}")]
    Unsupported { what: String },

    #[error("Worker thread pool channel disconnected")]
    WorkerDisconnected,

    #[error("worker thread panicked: {0}")]
    WorkerPanic(String),

    #[error("{0}")]
    InvalidArgument(String),
}

fn format_io_error(context: &str, path: &Option<PathBuf>, source: &io::Error) -> String {
    match path {
        Some(p) => format!("{context} '{}': {source}", p.display()),
        None => format!("{context}: {source}"),
    }
}

fn format_header_error(entry: &Path, field: &str, reason: &str) -> String {
    if entry.as_os_str().is_empty() {
        format!("invalid {field} in tar header: {reason}")
    } else {
        format!(
            "invalid {field} in tar header of '{}': {reason}",
            entry.display()
        )
    }
}

fn format_pax_error(entry: &Path, reason: &str) -> String {
    if entry.as_os_str().is_empty() {
        format!("malformed PAX record: {reason}")
    } else {
        format!("malformed PAX record for '{}': {reason}", entry.display())
    }
}

pub(crate) fn format_archive_error(source: &io::Error) -> String {
    const MAX_LEN: usize = 200;
    let s = source.to_string();
    let mut out = String::with_capacity(s.len().min(MAX_LEN + 3));

    for c in s.chars() {
        if out.len() >= MAX_LEN {
            out.push_str("...");
            break;
        }
        // Retain printable ASCII graphic and space; replace control characters,
        // non-ASCII bytes, and replacement characters with '?'
        if c.is_ascii_graphic() || c == ' ' {
            out.push(c);
        } else {
            out.push('?');
        }
    }
    out
}

impl Error {
    /// Creates an `Io` error variant with context, optional path, and the source `io::Error`.
    pub fn io(
        context: impl Into<Cow<'static, str>>,
        path: Option<PathBuf>,
        source: io::Error,
    ) -> Self {
        Self::Io {
            context: context.into(),
            path,
            source,
        }
    }

    /// Attaches or replaces the path on an error if it is an `Io` variant.
    pub fn with_path(self, new_path: impl Into<PathBuf>) -> Self {
        match self {
            Self::Io {
                context,
                path: _,
                source,
            } => Self::Io {
                context,
                path: Some(new_path.into()),
                source,
            },
            other => other,
        }
    }

    /// Prefixes the context of an `Io` error variant while keeping the original `path` and `source`.
    /// Other error variants are returned unchanged.
    pub fn prefix_context(self, prefix: impl AsRef<str>) -> Self {
        match self {
            Self::Io {
                context,
                path,
                source,
            } => Self::Io {
                context: format!("{}: {context}", prefix.as_ref()).into(),
                path,
                source,
            },
            other => other,
        }
    }

    /// Returns the standard `io::ErrorKind` matching this error.
    pub fn kind(&self) -> io::ErrorKind {
        match self {
            Self::Io { source, .. } => source.kind(),
            Self::Security(_) => io::ErrorKind::PermissionDenied,
            Self::Header { .. } | Self::Pax { .. } => io::ErrorKind::InvalidData,
            Self::Archive(source) => match source.kind() {
                io::ErrorKind::Other => io::ErrorKind::InvalidData,
                k => k,
            },
            Self::Unsupported { .. } => io::ErrorKind::Unsupported,
            Self::WorkerDisconnected => io::ErrorKind::BrokenPipe,
            Self::WorkerPanic(_) => io::ErrorKind::Other,
            Self::InvalidArgument(_) => io::ErrorKind::InvalidInput,
        }
    }

    /// Returns the raw OS error number if this error was caused by an underlying OS error.
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io { source, .. } => source.raw_os_error(),
            Self::Archive(source) => source.raw_os_error(),
            _ => None,
        }
    }
}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        io::Error::new(err.kind(), err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_io_variant() {
        let os_err = io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error());
        let err = Error::io("create file", Some(PathBuf::from("a/b")), os_err);
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::NOENT.raw_os_error())
        );
        assert_eq!(
            err.to_string(),
            format!(
                "create file 'a/b': {}",
                io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error())
            )
        );

        let err_no_path = Error::io(
            "fchown",
            None,
            io::Error::from_raw_os_error(rustix::io::Errno::PERM.raw_os_error()),
        );
        assert_eq!(err_no_path.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            err_no_path.raw_os_error(),
            Some(rustix::io::Errno::PERM.raw_os_error())
        );
        assert_eq!(
            err_no_path.to_string(),
            format!(
                "fchown: {}",
                io::Error::from_raw_os_error(rustix::io::Errno::PERM.raw_os_error())
            )
        );

        let err_with_path = err_no_path.with_path(PathBuf::from("x/y"));
        assert_eq!(
            err_with_path.to_string(),
            format!(
                "fchown 'x/y': {}",
                io::Error::from_raw_os_error(rustix::io::Errno::PERM.raw_os_error())
            )
        );
    }

    #[test]
    fn test_security_variant() {
        let sec = SecurityError::PathTraversal(PathBuf::from("../../etc/passwd"));
        let err = Error::from(sec);
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(err.raw_os_error(), None);
        assert!(err.to_string().contains("Tar Slip detected"));
    }

    #[test]
    fn test_header_variant() {
        let err = Error::Header {
            entry: PathBuf::from("etc/passwd"),
            field: "uid",
            reason: "bad number".to_string(),
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.raw_os_error(), None);
        assert_eq!(
            err.to_string(),
            "invalid uid in tar header of 'etc/passwd': bad number"
        );

        let err_no_entry = Error::Header {
            entry: PathBuf::new(),
            field: "mtime",
            reason: "out of range".to_string(),
        };
        assert_eq!(
            err_no_entry.to_string(),
            "invalid mtime in tar header: out of range"
        );
    }

    #[test]
    fn test_pax_variant() {
        let err = Error::Pax {
            entry: PathBuf::from("foo.txt"),
            reason: "invalid mtime record".to_string(),
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.raw_os_error(), None);
        assert_eq!(
            err.to_string(),
            "malformed PAX record for 'foo.txt': invalid mtime record"
        );

        let err_no_entry = Error::Pax {
            entry: PathBuf::new(),
            reason: "bad length".to_string(),
        };
        assert_eq!(err_no_entry.to_string(), "malformed PAX record: bad length");
    }

    #[test]
    fn test_archive_variant() {
        let src = io::Error::new(io::ErrorKind::UnexpectedEof, "truncated");
        let err = Error::Archive(src);
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(err.raw_os_error(), None);
        assert_eq!(err.to_string(), "archive error: truncated");

        let custom = io::Error::other("tar failed");
        let err2 = Error::Archive(custom);
        assert_eq!(err2.kind(), io::ErrorKind::InvalidData);

        // Control characters and non-ASCII replacement
        let binary_err = io::Error::new(
            io::ErrorKind::InvalidData,
            "bad text: \x00\x1b[31mhello\n\tworld\u{fffd}!",
        );
        let safe_msg = format_archive_error(&binary_err);
        assert_eq!(safe_msg, "bad text: ??[31mhello??world?!");
        assert!(!safe_msg.chars().any(|c| c.is_control()));

        // Long text truncation (> 200 chars)
        let long_str = "a".repeat(250);
        let long_err = io::Error::new(io::ErrorKind::InvalidData, long_str);
        let truncated = format_archive_error(&long_err);
        assert_eq!(truncated.len(), 203);
        assert!(truncated.ends_with("..."));
        assert_eq!(&truncated[..200], &"a".repeat(200));

        // Error::Archive Display incorporates sanitization
        let err_display = Error::Archive(binary_err).to_string();
        assert_eq!(err_display, "archive error: bad text: ??[31mhello??world?!");
    }

    #[test]
    fn test_unsupported_variant() {
        let err = Error::Unsupported {
            what: "symlinks not supported on FAT".to_string(),
        };
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(err.raw_os_error(), None);
        assert_eq!(err.to_string(), "symlinks not supported on FAT");
    }

    #[test]
    fn test_worker_variants() {
        let disc = Error::WorkerDisconnected;
        assert_eq!(disc.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(disc.raw_os_error(), None);
        assert_eq!(disc.to_string(), "Worker thread pool channel disconnected");

        let panic = Error::WorkerPanic("thread panicked".to_string());
        assert_eq!(panic.kind(), io::ErrorKind::Other);
        assert_eq!(panic.raw_os_error(), None);
        assert_eq!(panic.to_string(), "worker thread panicked: thread panicked");
    }

    #[test]
    fn test_prefix_context() {
        let err = Error::io(
            "mkdir",
            Some(PathBuf::from("a/b")),
            io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error()),
        );
        let prefixed = err.prefix_context("step 1");
        assert_eq!(
            prefixed.to_string(),
            format!(
                "step 1: mkdir 'a/b': {}",
                io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error())
            )
        );
        assert_eq!(prefixed.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            prefixed.raw_os_error(),
            Some(rustix::io::Errno::ACCESS.raw_os_error())
        );

        let other = Error::InvalidArgument("arg".to_string());
        let other_prefixed = other.prefix_context("step 1");
        assert_eq!(other_prefixed.to_string(), "arg");
    }

    #[test]
    fn test_invalid_argument_variant() {
        let err = Error::InvalidArgument("bad arg".to_string());
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.raw_os_error(), None);
        assert_eq!(err.to_string(), "bad arg");
    }

    #[test]
    fn test_io_error_conversions() {
        let err = Error::InvalidArgument("bad limit".to_string());
        let io_err: io::Error = err.into();
        assert_eq!(io_err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(io_err.to_string(), "bad limit");

        let raw_io = io::Error::new(io::ErrorKind::UnexpectedEof, "short read");
        let arch_err = Error::Archive(raw_io);
        let converted: io::Error = arch_err.into();
        assert_eq!(converted.kind(), io::ErrorKind::UnexpectedEof);
    }
}
