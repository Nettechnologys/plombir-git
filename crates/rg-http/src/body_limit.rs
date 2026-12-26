/// Return whether an Axum body error was caused by a declared request-body
/// ceiling. `RequestBodyLimitLayer` wraps `LengthLimitError`, so callers must
/// walk the source chain instead of matching only the outer error.
pub(crate) fn is_length_limit_error(
    error: &(dyn std::error::Error + Send + Sync + 'static),
) -> bool {
    std::iter::successors(Some(error as &(dyn std::error::Error + 'static)), |error| {
        error.source()
    })
    .any(|cause| cause.is::<http_body_util::LengthLimitError>())
}

/// Whether a request body failed because its client went quiet, which the
/// listener notices ([`crate::http_server`]) and reports the same way.
pub(crate) fn is_idle_error(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    std::iter::successors(Some(error as &(dyn std::error::Error + 'static)), |error| {
        error.source()
    })
    .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
    .any(|error| error.kind() == std::io::ErrorKind::TimedOut)
}
