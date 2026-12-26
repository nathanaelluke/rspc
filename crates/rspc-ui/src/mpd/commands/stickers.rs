use std::collections::HashMap;

use anyhow::{Context, anyhow};
use derive_more::IntoIterator;
use serde::Serialize;

use crate::mpd::{FromMpd, LineHandled, errors::MpdError};

#[derive(Debug, Default, Serialize, IntoIterator)]
pub struct Stickers(pub HashMap<String, String>);

#[derive(Debug, Default, Serialize, IntoIterator)]
pub struct StickersWithFile(pub Vec<StickerWithFile>);

#[derive(Debug, Serialize, Default, PartialEq, Eq, Clone)]
pub struct Sticker {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Serialize, Default)]
pub struct StickerWithFile {
    pub file: String,
    pub key: String,
    pub value: String,
}

fn split_sticker(sticker: &str) -> Result<(&str, &str), MpdError> {
    sticker
        .split_once('=')
        .ok_or_else(|| MpdError::Parse(format!("Invalid sticker value: {sticker}")))
}

impl FromMpd for Stickers {
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError> {
        if key != "sticker" {
            return Ok(LineHandled::No { value });
        }

        let (key, value) = split_sticker(&value)?;
        self.0.insert(key.to_string(), value.to_string());
        Ok(LineHandled::Yes)
    }
}

impl FromMpd for Sticker {
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError> {
        match key {
            "sticker" => {
                let (name, value) = split_sticker(&value)?;
                name.clone_into(&mut self.key);
                value.clone_into(&mut self.value);
            }
            _ => return Ok(LineHandled::No { value }),
        }
        Ok(LineHandled::Yes)
    }
}

impl FromMpd for StickersWithFile {
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError> {
        if key == "file" {
            self.0.push(StickerWithFile::default());
        }

        self.0
            .last_mut()
            .context(anyhow!(
                "No element in accumulator while parsing StickersWithFile. Key '{key}' Value :'{value}'"
            ))?
            .next_internal(key, value)
    }
}

impl FromMpd for StickerWithFile {
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError> {
        match key {
            "file" => {
                self.file = value;
            }
            "sticker" => {
                let (name, value) = split_sticker(&value)?;
                name.clone_into(&mut self.key);
                value.clone_into(&mut self.value);
            }
            _ => return Ok(LineHandled::No { value }),
        }
        Ok(LineHandled::Yes)
    }
}
