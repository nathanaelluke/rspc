use derive_more::IntoIterator;

use crate::mpd::{FromMpd, LineHandled, errors::MpdError};

#[derive(Debug, Default, IntoIterator)]
pub struct MpdList(pub Vec<String>);

impl FromMpd for MpdList {
    fn next_internal(&mut self, _key: &str, value: String) -> Result<LineHandled, MpdError> {
        self.0.push(value);
        Ok(LineHandled::Yes)
    }
}
