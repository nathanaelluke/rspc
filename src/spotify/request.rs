//! Parts of lists, request errors and the retry policy for idempotent reads.
use librespot_core::{Error, error::ErrorKind};
use reqwest::StatusCode;

/// Why a request to Spotify failed.
#[derive(Debug)]
pub enum ApiError {
    /// Too many requests, now or a moment ago.
    Limited,
    /// Spotify refused it with this status.
    Status(StatusCode),
    /// Nothing at Spotify has this address.
    Missing,
    /// It may work later.
    Unreachable(String),
    Other(String),
}
impl ApiError {
    pub fn unreachable(reason: impl std::fmt::Display) -> Self {
        Self::Unreachable(reason.to_string())
    }
    pub fn other(reason: impl std::fmt::Display) -> Self {
        Self::Other(reason.to_string())
    }
    fn is_transient(&self) -> bool {
        match self {
            Self::Unreachable(_) => true,
            Self::Status(status) => status.is_server_error(),
            _ => false,
        }
    }
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limited => out.write_str("Spotify is limiting requests; try again in a moment"),
            Self::Status(status) => write!(out, "Spotify answered with HTTP {status}"),
            Self::Missing => out.write_str("Spotify has nothing there"),
            Self::Unreachable(reason) | Self::Other(reason) => out.write_str(reason),
        }
    }
}
impl std::error::Error for ApiError {}
impl From<StatusCode> for ApiError {
    fn from(status: StatusCode) -> Self {
        if status == StatusCode::TOO_MANY_REQUESTS {
            Self::Limited
        } else {
            Self::Status(status)
        }
    }
}
/// Errors of librespot's own connection.
impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        match error.kind {
            ErrorKind::ResourceExhausted => Self::Limited,
            ErrorKind::Unavailable | ErrorKind::Internal => Self::unreachable(error),
            _ => Self::other(error),
        }
    }
}
impl From<protobuf::Error> for ApiError {
    fn from(error: protobuf::Error) -> Self {
        Self::other(error)
    }
}
impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        Self::other(error)
    }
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

pub async fn read<T, F, Fut>(mut operation: F) -> Result<T, ApiError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ApiError>>,
{
    let mut retries = 0;
    loop {
        let result = operation().await;
        let transient = result.as_ref().is_err_and(ApiError::is_transient);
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
    async fn only_transient_errors_are_retried() {
        async fn attempts(error: fn() -> ApiError) -> u32 {
            let mut count = 0;
            let _: Result<(), _> = read(|| {
                count += 1;
                std::future::ready(Err(error()))
            })
            .await;
            count
        }
        let (limited, refused, missing) = tokio::join!(
            attempts(|| ApiError::Limited),
            attempts(|| StatusCode::FORBIDDEN.into()),
            attempts(|| ApiError::Missing),
        );
        assert_eq!((limited, refused, missing), (1, 1, 1));
        let (broken, unreachable) = tokio::join!(
            attempts(|| StatusCode::BAD_GATEWAY.into()),
            attempts(|| ApiError::unreachable("offline")),
        );
        assert_eq!((broken, unreachable), (3, 3));
    }
}
