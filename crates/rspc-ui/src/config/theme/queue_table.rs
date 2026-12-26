use std::num::{ParseFloatError, ParseIntError};

use anyhow::{Result, bail};
use itertools::Itertools;
use ratatui::layout::Constraint;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use thiserror::Error;

use super::{
    StyleFile,
    properties::{
        Alignment, Property, PropertyFile, PropertyKindFileOrText, PropertyKindOrText,
        SongProperty, SongPropertyFile,
    },
    style::ToConfigOr,
};

#[derive(Debug, Clone, Copy)]
pub enum PercentOrLength {
    Percent(u16),
    Length(u16),
    Ratio(f64),
}

impl PercentOrLength {
    pub fn into_constraint(self, parent_size: u16) -> Constraint {
        match self {
            PercentOrLength::Percent(val) => Constraint::Percentage(val),
            PercentOrLength::Length(val) => Constraint::Length(val),
            PercentOrLength::Ratio(val) => {
                Constraint::Length((f64::from(parent_size) * val).round() as u16)
            }
        }
    }
}

#[derive(Error, Debug)]
pub enum ParseSizeError {
    #[error("Invalid size format: '{0}'")]
    ParseIntError(#[from] ParseIntError),
    #[error("Invalid size format: '{0}'")]
    ParseFloatError(#[from] ParseFloatError),
}

impl std::str::FromStr for PercentOrLength {
    type Err = ParseSizeError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s.ends_with('r') {
            Ok(PercentOrLength::Ratio(s.trim_end_matches('r').parse()?))
        } else if s.ends_with('%') {
            Ok(PercentOrLength::Percent(s.trim_end_matches('%').parse()?))
        } else {
            Ok(PercentOrLength::Length(s.parse()?))
        }
    }
}

#[skip_serializing_none]
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SongTableColumnFile {
    /// Property to display in the column
    pub(super) prop: PropertyFile<SongPropertyFile>,
    /// Label to display in the column header
    /// If not set, the property name will be used
    pub(super) label: Option<String>,
    pub(super) label_prop: Option<PropertyFile<SongPropertyFile>>,
    /// Width of the column in percent
    pub(super) width_percent: Option<u16>,
    pub(super) width: Option<String>,
    /// Text alignment of the text in the column
    pub(super) alignment: Option<Alignment>,
}

#[derive(Debug, Clone)]
pub struct SongTableColumn {
    pub prop: Property<SongProperty>,
    pub label: Property<SongProperty>,
    pub width: PercentOrLength,
    pub alignment: Alignment,
}

#[derive(Debug)]
pub(super) struct QueueTableColumns(pub Vec<SongTableColumn>);

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct QueueTableColumnsFile(pub Vec<SongTableColumnFile>);

impl Default for QueueTableColumnsFile {
    fn default() -> Self {
        QueueTableColumnsFile(vec![
            SongTableColumnFile {
                prop: PropertyFile {
                    default: Some(Box::new(PropertyFile::text("Unknown"))),
                    ..PropertyFile::property(SongPropertyFile::Artist)
                },
                label: None,
                label_prop: Some(PropertyFile::text("Artist")),
                width_percent: None,
                width: Some("20%".to_string()),
                alignment: None,
            },
            SongTableColumnFile {
                prop: PropertyFile {
                    default: Some(Box::new(PropertyFile::text("Unknown"))),
                    ..PropertyFile::property(SongPropertyFile::Title)
                },
                label: None,
                label_prop: Some(PropertyFile::text("Title")),
                width_percent: None,
                width: Some("35%".to_string()),
                alignment: None,
            },
            SongTableColumnFile {
                prop: PropertyFile {
                    default: Some(Box::new(PropertyFile {
                        style: Some(StyleFile {
                            fg: Some("white".to_string()),
                            ..Default::default()
                        }),
                        ..PropertyFile::text("Unknown Album")
                    })),
                    style: Some(StyleFile {
                        fg: Some("white".to_string()),
                        ..Default::default()
                    }),
                    ..PropertyFile::property(SongPropertyFile::Album)
                },
                label: None,
                label_prop: Some(PropertyFile::text("Album")),
                width_percent: None,
                width: Some("30%".to_string()),
                alignment: None,
            },
            SongTableColumnFile {
                prop: PropertyFile {
                    default: Some(Box::new(PropertyFile::text("-"))),
                    ..PropertyFile::property(SongPropertyFile::Duration)
                },
                label: None,
                label_prop: Some(PropertyFile::text("Duration")),
                width_percent: None,
                width: Some("15%".to_string()),
                alignment: Some(Alignment::Right),
            },
        ])
    }
}

impl TryFrom<QueueTableColumnsFile> for QueueTableColumns {
    type Error = anyhow::Error;

    fn try_from(value: QueueTableColumnsFile) -> Result<Self, Self::Error> {
        Ok(QueueTableColumns(
            value
                .0
                .into_iter()
                .map(|v| -> Result<_> {
                    let prop: Property<SongProperty> = v.prop.convert()?;

                    let text = |label: String| Property {
                        kind: PropertyKindOrText::Text(label),
                        default: None,
                        style: None,
                    };

                    let label = match (v.label, v.label_prop) {
                        (_, Some(label)) => label.convert_text_group_only()?,
                        (Some(label), None) => text(label),
                        (None, None) => match &prop.kind {
                            PropertyKindOrText::Property(prop) => text(prop.to_string()),
                            _ => text(String::new()),
                        },
                    };

                    let width = match (v.width, v.width_percent) {
                        (Some(width), _) => match width.parse() {
                            Ok(PercentOrLength::Ratio(_)) => {
                                bail!("song_table_format cannot contain ratio widths.")
                            }
                            Ok(width) => width,
                            Err(err) => bail!("Invalid width format: '{width}'. Error: {err}"),
                        },
                        (None, Some(percent)) => PercentOrLength::Percent(percent),
                        (None, None) => {
                            bail!("Invalid width config. Song table column width must be specified")
                        }
                    };

                    Ok(SongTableColumn {
                        prop,
                        label,
                        width,
                        alignment: v.alignment.unwrap_or(Alignment::Left),
                    })
                })
                .try_collect()?,
        ))
    }
}

impl PropertyFile<SongPropertyFile> {
    fn convert_text_group_only(self) -> Result<Property<SongProperty>> {
        Ok(Property {
            kind: match self.kind {
                PropertyKindFileOrText::Transform(_) => {
                    bail!("Transforms are not supported in the label")
                }
                PropertyKindFileOrText::Sticker(_) => {
                    bail!("Stickers are not supported in the label")
                }
                PropertyKindFileOrText::Property(_) => {
                    bail!("Properties are not supported in the label")
                }
                PropertyKindFileOrText::Text(value) => PropertyKindOrText::Text(value),
                PropertyKindFileOrText::Group(group) => {
                    let res: Vec<_> = group
                        .into_iter()
                        .map(|p| -> Result<Property<SongProperty>> { p.convert_text_group_only() })
                        .try_collect()?;
                    PropertyKindOrText::Group(res)
                }
            },
            style: Some(self.style.to_config_or(None, None)?),
            default: self
                .default
                .map(|v| -> Result<_> { Ok(Box::new((*v).convert_text_group_only()?)) })
                .transpose()?,
        })
    }
}
