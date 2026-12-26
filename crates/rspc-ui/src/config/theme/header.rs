use anyhow::Result;
use itertools::Itertools;
use serde::{Deserialize, Serialize};

use crate::config::{
    defaults,
    theme::{
        properties::{
            Property, PropertyFile, PropertyKind, PropertyKindFile, SongPropertyFile,
            StatusPropertyFile, WidgetPropertyFile,
        },
        style::{Modifiers, StyleFile},
    },
};

#[derive(Debug, Default, Clone)]
pub struct HeaderConfigRow {
    pub left: Vec<Property<PropertyKind>>,
    pub center: Vec<Property<PropertyKind>>,
    pub right: Vec<Property<PropertyKind>>,
}

#[derive(Debug, Default, Clone)]
pub struct HeaderConfig {
    pub rows: Vec<HeaderConfigRow>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeaderConfigRowFile {
    pub(super) left: Vec<PropertyFile<PropertyKindFile>>,
    pub(super) center: Vec<PropertyFile<PropertyKindFile>>,
    pub(super) right: Vec<PropertyFile<PropertyKindFile>>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeaderConfigFile {
    pub(super) rows: Vec<HeaderConfigRowFile>,
}

impl Default for HeaderConfigFile {
    fn default() -> Self {
        Self {
            rows: vec![
                HeaderConfigRowFile {
                    left: vec![
                        PropertyFile {
                            style: Some(StyleFile {
                                fg: Some("yellow".to_string()),
                                modifiers: Some(Modifiers::Bold),
                                ..Default::default()
                            }),
                            ..PropertyFile::text("[")
                        },
                        PropertyFile {
                            style: Some(StyleFile {
                                fg: Some("yellow".to_string()),
                                modifiers: Some(Modifiers::Bold),
                                ..Default::default()
                            }),
                            ..PropertyFile::property(PropertyKindFile::Status(
                                StatusPropertyFile::StateV2 {
                                    playing_label: defaults::default_playing_label(),
                                    paused_label: defaults::default_paused_label(),
                                    stopped_label: defaults::default_stopped_label(),
                                    playing_style: None,
                                    paused_style: None,
                                    stopped_style: None,
                                },
                            ))
                        },
                        PropertyFile {
                            style: Some(StyleFile {
                                fg: Some("yellow".to_string()),
                                modifiers: Some(Modifiers::Bold),
                                ..Default::default()
                            }),
                            ..PropertyFile::text("]")
                        },
                    ],
                    center: vec![PropertyFile {
                        default: Some(Box::new(PropertyFile {
                            style: Some(StyleFile {
                                modifiers: Some(Modifiers::Bold),
                                ..Default::default()
                            }),
                            ..PropertyFile::text("No Song")
                        })),
                        style: Some(StyleFile {
                            modifiers: Some(Modifiers::Bold),
                            ..Default::default()
                        }),
                        ..PropertyFile::property(PropertyKindFile::Song(SongPropertyFile::Title))
                    }],
                    right: vec![
                        PropertyFile {
                            style: Some(StyleFile {
                                fg: Some("blue".to_string()),
                                ..Default::default()
                            }),
                            ..PropertyFile::property(PropertyKindFile::Widget(
                                WidgetPropertyFile::ScanStatus,
                            ))
                        },
                        PropertyFile {
                            style: Some(StyleFile {
                                fg: Some("blue".to_string()),
                                ..Default::default()
                            }),
                            ..PropertyFile::property(PropertyKindFile::Widget(
                                WidgetPropertyFile::Volume,
                            ))
                        },
                    ],
                },
                HeaderConfigRowFile {
                    left: vec![
                        PropertyFile::property(PropertyKindFile::Status(
                            StatusPropertyFile::Elapsed,
                        )),
                        PropertyFile::text(" / "),
                        PropertyFile::property(PropertyKindFile::Status(
                            StatusPropertyFile::Duration,
                        )),
                        PropertyFile::text(" ("),
                        PropertyFile::property(PropertyKindFile::Status(
                            StatusPropertyFile::Bitrate,
                        )),
                        PropertyFile::text(" kbps)"),
                    ],
                    center: vec![
                        PropertyFile {
                            default: Some(Box::new(PropertyFile {
                                style: Some(StyleFile {
                                    fg: Some("yellow".to_string()),
                                    modifiers: Some(Modifiers::Bold),
                                    ..Default::default()
                                }),
                                ..PropertyFile::text("Unknown")
                            })),
                            style: Some(StyleFile {
                                fg: Some("yellow".to_string()),
                                modifiers: Some(Modifiers::Bold),
                                ..Default::default()
                            }),
                            ..PropertyFile::property(PropertyKindFile::Song(
                                SongPropertyFile::Artist,
                            ))
                        },
                        PropertyFile::text(" - "),
                        PropertyFile {
                            default: Some(Box::new(PropertyFile::text("Unknown Album"))),
                            ..PropertyFile::property(PropertyKindFile::Song(
                                SongPropertyFile::Album,
                            ))
                        },
                    ],
                    right: vec![PropertyFile {
                        style: Some(StyleFile {
                            fg: Some("dark_gray".to_string()),
                            ..Default::default()
                        }),
                        ..PropertyFile::property(PropertyKindFile::Widget(
                            WidgetPropertyFile::States {
                                active_style: Some(StyleFile {
                                    fg: Some("white".to_string()),
                                    modifiers: Some(Modifiers::Bold),
                                    ..Default::default()
                                }),
                                separator_style: Some(StyleFile {
                                    fg: Some("white".to_string()),
                                    ..Default::default()
                                }),
                            },
                        ))
                    }],
                },
            ],
        }
    }
}

impl TryFrom<HeaderConfigFile> for HeaderConfig {
    type Error = anyhow::Error;

    fn try_from(value: HeaderConfigFile) -> Result<Self, Self::Error> {
        let convert = |properties: Vec<PropertyFile<PropertyKindFile>>| {
            properties
                .into_iter()
                .map(Property::try_from)
                .collect::<Result<Vec<_>>>()
        };
        let rows = value
            .rows
            .into_iter()
            .map(|row| -> Result<_> {
                Ok(HeaderConfigRow {
                    left: convert(row.left)?,
                    center: convert(row.center)?,
                    right: convert(row.right)?,
                })
            })
            .try_collect()?;

        Ok(Self { rows })
    }
}
