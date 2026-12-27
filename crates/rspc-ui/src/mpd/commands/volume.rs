use serde::Serialize;

use crate::mpd::{FromMpd, LineHandled, errors::MpdError};

#[derive(Debug, Serialize, Default, PartialEq, Clone, Copy)]
pub struct Volume(u32);

impl Bound for Volume {
    fn value(&self) -> &u32 {
        &self.0
    }
}

impl Volume {
    pub fn new(value: u32) -> Self {
        Self(value.min(100))
    }
}

pub trait Bound {
    fn value(&self) -> &u32;
}

impl FromMpd for Volume {
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError> {
        if key == "volume" {
            *self = Self::new(value.parse()?);
            Ok(LineHandled::Yes)
        } else {
            Ok(LineHandled::No { value })
        }
    }
}
