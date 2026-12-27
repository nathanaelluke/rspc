use crate::mpd::{FromMpd, LineHandled, errors::MpdError};

#[derive(Default, Debug, Clone, Copy)]
pub struct Update {
    pub job_id: u32,
}

/// The song that was added to the queue.
#[derive(Default, Debug, Clone, Copy)]
pub struct Added {
    pub id: u32,
}

impl FromMpd for Added {
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError> {
        match key {
            "id" => self.id = value.parse()?,
            _ => return Ok(LineHandled::No { value }),
        }
        Ok(LineHandled::Yes)
    }
}

impl FromMpd for Update {
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError> {
        match key {
            "updating_db" => self.job_id = value.parse()?,
            _ => return Ok(LineHandled::No { value }),
        }
        Ok(LineHandled::Yes)
    }
}
