//! Parts of lists, request errors and the retry policy for idempotent reads.
use librespot_core::{Error, error::ErrorKind};
use reqwest::StatusCode;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    message: String,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "Spotify {}: {}", self.status.as_u16(), self.message)
    }
}
impl std::error::Error for ApiError {}
pub fn failure(status: StatusCode, message: impl Into<String>) -> anyhow::Error {
    ApiError {
        status,
        message: message.into(),
    }
    .into()
}
pub fn upstream(error: Error) -> anyhow::Error {
    let status = match error.kind {
        ErrorKind::ResourceExhausted => StatusCode::TOO_MANY_REQUESTS,
        ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        ErrorKind::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorKind::NotFound => StatusCode::NOT_FOUND,
        ErrorKind::InvalidArgument | ErrorKind::FailedPrecondition => StatusCode::BAD_REQUEST,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    failure(status, error.to_string())
}

/// A name as one segment of a path. Form encoding writes a space as "+", which
/// a path would take literally.
pub fn segment(name: &str) -> String {
    url::form_urlencoded::byte_serialize(name.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub offset: usize,
    pub limit: usize,
}
impl Window {
    pub fn select<T>(self, values: &[T]) -> &[T] {
        values
            .get(self.offset..self.offset.saturating_add(self.limit).min(values.len()))
            .unwrap_or(&[])
    }
}

pub async fn read<T, F, Fut>(mut operation: F) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Error>>,
{
    let mut retries = 0;
    loop {
        let result = operation().await;
        let transient = result
            .as_ref()
            .is_err_and(|error| matches!(error.kind, ErrorKind::Unavailable | ErrorKind::Internal));
        if !transient || retries == 2 {
            return result;
        }
        retries += 1;
        tokio::time::sleep(std::time::Duration::from_millis(200 * retries)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_end_with_the_list() {
        let window = |offset, limit| Window { offset, limit };
        assert_eq!(window(1, 1).select(&[1, 2, 3]), [2]);
        assert_eq!(window(1, 9).select(&[1, 2, 3]), [2, 3]);
        assert!(window(usize::MAX, 9).select(&[1, 2, 3]).is_empty());
    }
    #[tokio::test]
    async fn limits_and_authentication_failures_are_not_retried() {
        for kind in [
            ErrorKind::ResourceExhausted,
            ErrorKind::PermissionDenied,
            ErrorKind::Unauthenticated,
        ] {
            let mut count = 0;
            let _: Result<(), _> = read(|| {
                count += 1;
                std::future::ready(Err(Error::new(kind, std::io::Error::other("fixture"))))
            })
            .await;
            assert_eq!(count, 1);
        }
    }
    #[test]
    fn status_survives_an_error_context() {
        let error = failure(StatusCode::TOO_MANY_REQUESTS, "limited").context("library");
        assert_eq!(
            error.downcast_ref::<ApiError>().unwrap().status,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}
