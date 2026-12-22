//! Recovery categories independent of any wire protocol.
use std::{error, fmt};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Rejected,
    RetryableRead,
    /// A side effect may have committed. Reconcile before repeating it.
    UnknownWrite,
    Permanent,
}

/// Only static operation names may be displayed. Sources are retained for typed
/// inspection. Never print the full chain, as upstream errors can contain input.
pub struct Error {
    kind: Kind,
    operation: &'static str,
    source: Option<Box<dyn error::Error + Send + Sync>>,
}

impl Error {
    pub fn new(kind: Kind, operation: &'static str) -> Self {
        Self {
            kind,
            operation,
            source: None,
        }
    }

    pub fn with_source(mut self, cause: impl error::Error + Send + Sync + 'static) -> Self {
        self.source = Some(Box::new(cause));
        self
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({:?})", self.operation, self.kind)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        self.source.as_deref().map(|e| e as &dyn error::Error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn cause_is_inspectable_but_never_printed() {
        let error = Error::new(Kind::UnknownWrite, "publish")
            .with_source(std::io::Error::other("token=tenant-password"));
        assert_eq!(error.kind(), Kind::UnknownWrite);
        assert!(error.source().unwrap().is::<std::io::Error>());
        assert_eq!(
            format!("{error:?} {error}"),
            "publish (UnknownWrite) publish (UnknownWrite)"
        );
    }
}
