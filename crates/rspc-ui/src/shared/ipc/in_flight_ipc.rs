use std::{
    io::{BufRead, BufReader},
    os::unix::net::UnixStream,
};

use thiserror::Error;

use super::ipc_stream::{IPC_RESPONSE_ERROR, IPC_RESPONSE_SUCCESS};
use crate::shared::string_util::StringExt;

#[derive(Debug, Error)]
pub(crate) enum IpcCommandError {
    #[error("error: socket error, {0}")]
    SocketError(#[from] std::io::Error),
    #[error("error: command failed, {0}")]
    CommandFailure(String),
}

pub(super) fn read_response(stream: &UnixStream) -> Result<Option<String>, IpcCommandError> {
    let mut read = BufReader::new(stream);
    let mut buf = String::new();

    read.read_line(&mut buf)?;
    if let Some(message) = buf.trim_start().strip_prefix(IPC_RESPONSE_ERROR) {
        return Err(IpcCommandError::CommandFailure(
            message.trim_end().to_owned(),
        ));
    }

    if buf.trim() == IPC_RESPONSE_SUCCESS {
        return Ok(None);
    }

    let mut line_buf = String::new();
    loop {
        line_buf.clear();
        let bytes = read.read_line(&mut line_buf)?;

        if bytes == 0 {
            return Err(IpcCommandError::SocketError(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "Unexpected end of IPC response, got '{}' so far",
                    buf.trim()
                ),
            )));
        }

        if line_buf.trim() == IPC_RESPONSE_SUCCESS {
            break;
        }

        buf.push_str(&line_buf);
    }

    buf.trim_end_in_place();
    Ok(Some(buf))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod test {
    use std::{io::Write, os::unix::net::UnixStream};

    use super::read_response;

    #[test]
    fn reads_ok() {
        let (stream, mut other) = UnixStream::pair().unwrap();

        other.write_all(b"ok\n").unwrap();

        let response = read_response(&stream);
        assert_eq!(response.unwrap(), None);
    }

    #[test]
    fn reads_an_error() {
        let (stream, mut other) = UnixStream::pair().unwrap();

        other.write_all(b"error: invalid key\n").unwrap();

        let response = read_response(&stream);
        assert_eq!(
            response.map_err(|err| err.to_string()),
            Err("error: command failed, invalid key".to_string())
        );
    }

    #[test]
    fn error_like_data_is_not_a_failure_prefix() {
        let (stream, mut other) = UnixStream::pair().unwrap();
        other.write_all("erroré\nok\n".as_bytes()).unwrap();
        assert_eq!(read_response(&stream).unwrap().as_deref(), Some("erroré"));
    }

    #[test]
    fn read_single_response() {
        let (stream, mut other) = UnixStream::pair().unwrap();

        other.write_all(b"first line response\n").unwrap();
        other.write_all(b"ok\n").unwrap();

        let response = read_response(&stream);
        assert_eq!(response.unwrap(), Some("first line response".to_string()));
    }

    #[test]
    fn read_multi_response() {
        let (stream, mut other) = UnixStream::pair().unwrap();

        other.write_all(b"first line response\n").unwrap();
        other.write_all(b"second line response\n").unwrap();
        other.write_all(b"third line response\n").unwrap();
        other.write_all(b"ok\n").unwrap();

        let response = read_response(&stream);
        assert_eq!(
            response.unwrap(),
            Some("first line response\nsecond line response\nthird line response".to_string())
        );
    }

    #[test]
    fn read_multi_response_with_no_ok_ack() {
        let (stream, mut other) = UnixStream::pair().unwrap();

        other.write_all(b"first line response\n").unwrap();
        other.write_all(b"second line response\n").unwrap();
        other.write_all(b"third line response\n").unwrap();
        other.shutdown(std::net::Shutdown::Both).unwrap();

        let response = read_response(&stream);

        assert_eq!(
            response.map_err(|err| err.to_string()),
            Err("error: socket error, Unexpected end of IPC response, got 'first line response\nsecond line response\nthird line response' so far"
                .to_string())
        );
    }

    #[test]
    fn read_response_with_timeout() {
        let (stream, _other) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_millis(10)))
            .unwrap();

        let response = read_response(&stream);
        assert!(response.map_err(|err| err.to_string()).is_err_and(|err| {
            err.starts_with("error: socket error, Resource temporarily unavailable")
        }));
    }
}
