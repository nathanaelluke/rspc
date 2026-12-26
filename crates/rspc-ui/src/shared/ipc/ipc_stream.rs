use std::{collections::HashMap, io::Write, os::unix::net::UnixStream, time::Duration};

pub const IPC_RESPONSE_SUCCESS: &str = "ok";
pub const IPC_RESPONSE_ERROR: &str = "error: ";

/// Dropping a stream sends no reply, so whoever holds it must call
/// [`Self::success`] or [`Self::error`].
#[derive(Debug)]
pub(crate) struct IpcStream {
    inner: UnixStream,
    response: HashMap<String, serde_json::Value>,
}

impl IpcStream {
    pub fn error(mut self, error: &str) -> std::io::Result<()> {
        self.inner.set_write_timeout(Some(Duration::from_secs(1)))?;
        writeln!(self.inner, "{IPC_RESPONSE_ERROR}{error}")
    }

    pub fn success(mut self) -> std::io::Result<()> {
        self.inner.set_write_timeout(Some(Duration::from_secs(1)))?;
        if !self.response.is_empty() {
            writeln!(self.inner, "{}", serde_json::to_string(&self.response)?)?;
        }
        writeln!(self.inner, "{IPC_RESPONSE_SUCCESS}")
    }

    pub fn insert_response(
        &mut self,
        key: impl Into<String>,
        response: impl Into<serde_json::Value>,
    ) {
        self.response.insert(key.into(), response.into());
    }
}

impl From<UnixStream> for IpcStream {
    fn from(stream: UnixStream) -> Self {
        IpcStream {
            inner: stream,
            response: HashMap::new(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod test {
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader, Read},
        os::unix::net::UnixStream,
    };

    use serde_json::json;

    use crate::shared::ipc::ipc_stream::{IPC_RESPONSE_SUCCESS, IpcStream};

    #[test]
    fn prints_ok() {
        let mut stream = UnixStream::pair().expect("Failed to create UnixStream pair");
        let ipc_stream = IpcStream::from(stream.0);

        ipc_stream.success().unwrap();
        let mut buf = String::new();
        stream.1.read_to_string(&mut buf).unwrap();

        assert_eq!(buf.trim(), IPC_RESPONSE_SUCCESS);
    }

    #[test]
    fn prints_success_responses() {
        let stream = UnixStream::pair().expect("Failed to create UnixStream pair");
        let mut ipc_stream = IpcStream::from(stream.0);

        ipc_stream.insert_response("hi", "Hello");
        ipc_stream.insert_response("bye", "World");

        ipc_stream.success().unwrap();

        let mut buf = String::new();
        let mut reader = BufReader::new(stream.1);

        reader.read_line(&mut buf).unwrap();

        assert_eq!(
            serde_json::from_str::<HashMap<String, serde_json::Value>>(buf.trim()).unwrap(),
            HashMap::from([
                ("hi".to_owned(), json!("Hello")),
                ("bye".to_owned(), json!("World"))
            ])
        );

        buf.clear();
        reader.read_line(&mut buf).unwrap();
        assert_eq!(buf.trim(), IPC_RESPONSE_SUCCESS);
    }

    #[test]
    fn prints_error() {
        let stream = UnixStream::pair().expect("Failed to create UnixStream pair");
        let mut ipc_stream = IpcStream::from(stream.0);

        ipc_stream.insert_response("hi", "Hello");
        ipc_stream.insert_response("bye", "World");
        ipc_stream.error("An error occurred").unwrap();

        let mut buf = String::new();
        let mut reader = BufReader::new(stream.1);

        reader.read_line(&mut buf).unwrap();
        assert_eq!(buf.trim(), "error: An error occurred");
    }

    #[test]
    fn prints_error_without_data() {
        let stream = UnixStream::pair().expect("Failed to create UnixStream pair");
        let ipc_stream = IpcStream::from(stream.0);

        ipc_stream.error("An error occurred").unwrap();

        let mut buf = String::new();
        let mut reader = BufReader::new(stream.1);

        reader.read_line(&mut buf).unwrap();
        assert_eq!(buf.trim(), "error: An error occurred");
    }
}
