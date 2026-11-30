use boxlite::BoxliteError;
use pyo3::{exceptions::PyRuntimeError, prelude::*};

pyo3::import_exception!(boxlite.errors, OutboundPolicyError);

pub(crate) fn map_outbound_err(error: boxlite::net::OutboundPolicyError) -> PyErr {
    use boxlite::net::OutboundPolicyError as Error;
    match error {
        Error::Runtime(error) => map_err(error),
        Error::Request {
            effect,
            status,
            code,
            box_id,
            message,
        } => OutboundPolicyError::new_err((message, effect.as_str(), status, code, box_id)),
    }
}

pub(crate) fn outbound_policy(
    policy: &Bound<'_, pyo3::types::PyDict>,
) -> PyResult<boxlite::net::CompleteOutboundPolicy> {
    let json: String = policy
        .py()
        .import("json")?
        .call_method1("dumps", (policy,))?
        .extract()?;
    serde_json::from_str(&json)
        .map_err(|error| map_err(BoxliteError::InvalidArgument(error.to_string())))
}

pub(crate) fn json_dict(value: serde_json::Result<String>) -> PyResult<Py<PyAny>> {
    let json = value.map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
    Python::attach(|py| Ok(py.import("json")?.call_method1("loads", (json,))?.unbind()))
}

type Raise = fn(String) -> PyErr;

/// Imports each `boxlite.errors` class (lazily, on the first failure raised as
/// it) and keys it by its name, which is the name `BoxliteError::http()` gives
/// the class — so the grouping of variants into classes is decided there.
macro_rules! python_classes {
    ($($class:ident),+ $(,)?) => {
        mod classes {
            $(pyo3::import_exception!(boxlite.errors, $class);)+
        }

        const CLASSES: &[(&str, Raise)] =
            &[$((stringify!($class), classes::$class::new_err::<String>)),+];
    };
}

python_classes!(
    InvalidArgumentError,
    UnsupportedError,
    NotFoundError,
    InsufficientBalanceError,
    SessionReapedError,
    AlreadyExistsError,
    InvalidStateError,
    StoppedError,
    ImageError,
    ExecutionError,
    ResourceExhaustedError,
    NetworkError,
    UpstreamUnavailableError,
    EngineError,
    StorageError,
    DatabaseError,
    MetadataError,
    ConfigError,
    InternalError,
);

/// Raise a runtime failure as its `boxlite.errors` class, message unchanged.
pub(crate) fn map_err(err: BoxliteError) -> PyErr {
    let (_, class, _) = err.http();
    let message = err.to_string();
    match CLASSES.iter().find(|(name, _)| *name == class) {
        Some((_, raise)) => raise(message),
        None => PyRuntimeError::new_err(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of every variant. The match has no wildcard, so a new variant stops
    /// this compiling until it is listed here too.
    fn every_variant() -> Vec<BoxliteError> {
        let all = vec![
            BoxliteError::UnsupportedEngine,
            BoxliteError::Engine(String::new()),
            BoxliteError::Config(String::new()),
            BoxliteError::Storage(String::new()),
            BoxliteError::Image(String::new()),
            BoxliteError::Portal(String::new()),
            BoxliteError::Network(String::new()),
            BoxliteError::Rpc(String::new()),
            BoxliteError::RpcTransport(String::new()),
            BoxliteError::Internal(String::new()),
            BoxliteError::Execution(String::new()),
            BoxliteError::Unsupported(String::new()),
            BoxliteError::NotFound(String::new()),
            BoxliteError::AlreadyExists(String::new()),
            BoxliteError::InvalidState(String::new()),
            BoxliteError::Database(String::new()),
            BoxliteError::MetadataError(String::new()),
            BoxliteError::InvalidArgument(String::new()),
            BoxliteError::Stopped(String::new()),
            BoxliteError::ResourceExhausted(String::new()),
            BoxliteError::InsufficientBalance(String::new()),
            BoxliteError::SessionReaped(String::new()),
        ];
        for err in &all {
            match err {
                BoxliteError::UnsupportedEngine
                | BoxliteError::Engine(_)
                | BoxliteError::Config(_)
                | BoxliteError::Storage(_)
                | BoxliteError::Image(_)
                | BoxliteError::Portal(_)
                | BoxliteError::Network(_)
                | BoxliteError::Rpc(_)
                | BoxliteError::RpcTransport(_)
                | BoxliteError::Internal(_)
                | BoxliteError::Execution(_)
                | BoxliteError::Unsupported(_)
                | BoxliteError::NotFound(_)
                | BoxliteError::AlreadyExists(_)
                | BoxliteError::InvalidState(_)
                | BoxliteError::Database(_)
                | BoxliteError::MetadataError(_)
                | BoxliteError::InvalidArgument(_)
                | BoxliteError::Stopped(_)
                | BoxliteError::ResourceExhausted(_)
                | BoxliteError::InsufficientBalance(_)
                | BoxliteError::SessionReaped(_) => {}
            }
        }
        all
    }

    #[test]
    fn every_variant_is_raised_as_a_class_of_its_own() {
        for err in every_variant() {
            let (_, class, _) = err.http();
            assert!(
                CLASSES.iter().any(|(name, _)| *name == class),
                "{err:?} would be raised as a bare RuntimeError: no class for {class}"
            );
        }
    }

    /// `map_err` imports its classes from the `boxlite` package beside this
    /// crate, as the extension does from its installed package.
    fn put_the_package_on_the_import_path(py: Python<'_>) {
        let path = py.import("sys").unwrap().getattr("path").unwrap();
        let package_root = env!("CARGO_MANIFEST_DIR");
        if !path.contains(package_root).unwrap() {
            path.call_method1("insert", (0, package_root)).unwrap();
        }
    }

    /// Existing `except RuntimeError` handlers must keep catching every
    /// failure, and the text a caller logs must not change.
    #[test]
    fn every_variant_is_raised_as_its_class_with_the_message_unchanged() {
        Python::attach(|py| {
            put_the_package_on_the_import_path(py);
            for err in every_variant() {
                let (_, class, _) = err.http();
                let message = err.to_string();

                let raised = map_err(err);

                let raised_class = raised.get_type(py);
                assert_eq!(raised_class.module().unwrap(), "boxlite.errors");
                assert_eq!(raised_class.name().unwrap(), class);
                assert!(
                    raised.is_instance_of::<PyRuntimeError>(py),
                    "{class} is not a RuntimeError"
                );
                assert_eq!(raised.value(py).to_string(), message);
            }
        });
    }

    /// The Python classes are written out by hand in `errors.py`; this reads
    /// that file so a class missing there, or carrying another code, fails
    /// here rather than when a user first meets that failure.
    #[test]
    fn every_class_is_declared_in_python_with_its_code() {
        let source = include_str!("../boxlite/errors.py");
        for err in every_variant() {
            let (_, class, code) = err.http();
            let start = source
                .find(&format!("\nclass {class}(_NativeError):"))
                .unwrap_or_else(|| panic!("errors.py declares no {class}"));
            let body = &source[start + 1..];
            let body = &body[..body.find("\nclass ").unwrap_or(body.len())];
            assert!(
                body.contains(&format!("code = \"{code}\"")),
                "errors.py gives {class} another code than {code}"
            );
        }
    }
}
