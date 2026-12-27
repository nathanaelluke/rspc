use std::collections::HashMap;

use super::theme::{Modifiers, StyleFile, properties::SongPropertyFile};
use crate::config::{
    tabs::{
        BordersFile, DirectionFile, PaneOrSplitFile, PaneTypeFile, SubPaneFile, VolumeTypeFile,
    },
    theme::{
        properties::{
            Alignment, PropertyFile, PropertyKindFile, PropertyKindFileOrText, ReplacementFile,
            StatusPropertyFile, TransformFile,
        },
        volume_slider::VolumeSliderConfigFile,
    },
};

pub fn bool<const V: bool>() -> bool {
    V
}

pub fn i32<const V: i32>() -> i32 {
    V
}

pub fn default_playing_label() -> String {
    "Playing".to_string()
}

pub fn default_paused_label() -> String {
    "Paused".to_string()
}

pub fn default_stopped_label() -> String {
    "Stopped".to_string()
}

pub fn default_on_label() -> String {
    "On".to_string()
}

pub fn default_off_label() -> String {
    "Off".to_string()
}

pub fn default_oneshot_label() -> String {
    "OS".to_string()
}

pub fn default_song_sort() -> Vec<SongPropertyFile> {
    vec![
        SongPropertyFile::Disc,
        SongPropertyFile::Track,
        SongPropertyFile::Artist,
        SongPropertyFile::Title,
    ]
}

pub fn playlist_symbol() -> String {
    "P".to_owned()
}

pub fn default_thousands_separator() -> String {
    ",".to_string()
}

pub fn rating_options() -> Vec<i32> {
    vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
}

pub fn components() -> HashMap<String, PaneOrSplitFile> {
    HashMap::from([
        (
            "state".to_string(),
            PaneOrSplitFile::Pane(PaneTypeFile::Property {
                align: Alignment::Left,
                scroll_speed: 0,
                wrap: false,
                vertical_align: super::album_art::VerticalAlignFile::Top,
                content: vec![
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
                                playing_label: default_playing_label(),
                                paused_label: default_paused_label(),
                                stopped_label: default_stopped_label(),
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
            }),
        ),
        (
            "elapsed_and_bitrate".to_string(),
            PaneOrSplitFile::Pane(PaneTypeFile::Property {
                align: Alignment::Left,
                scroll_speed: 0,
                wrap: false,
                vertical_align: super::album_art::VerticalAlignFile::Top,
                content: vec![
                    PropertyFile::property(PropertyKindFile::Status(StatusPropertyFile::Elapsed)),
                    PropertyFile::text(" / "),
                    PropertyFile::property(PropertyKindFile::Status(StatusPropertyFile::Duration)),
                    PropertyFile::new(PropertyKindFileOrText::Group(vec![
                        PropertyFile::text(" ("),
                        PropertyFile::property(PropertyKindFile::Status(
                            StatusPropertyFile::Bitrate,
                        )),
                        PropertyFile::text(" kbps)"),
                    ])),
                ],
            }),
        ),
        (
            "title".to_string(),
            PaneOrSplitFile::Pane(PaneTypeFile::Property {
                align: Alignment::Center,
                scroll_speed: 1,
                wrap: false,
                vertical_align: super::album_art::VerticalAlignFile::Top,
                content: vec![PropertyFile {
                    style: Some(StyleFile {
                        modifiers: Some(Modifiers::Bold),
                        ..Default::default()
                    }),
                    default: Some(Box::new(PropertyFile {
                        style: Some(StyleFile {
                            modifiers: Some(Modifiers::Bold),
                            ..Default::default()
                        }),
                        ..PropertyFile::text("No Song")
                    })),
                    ..PropertyFile::property(PropertyKindFile::Song(SongPropertyFile::Title))
                }],
            }),
        ),
        (
            "artist_and_album".to_string(),
            PaneOrSplitFile::Pane(PaneTypeFile::Property {
                align: Alignment::Center,
                scroll_speed: 1,
                wrap: false,
                vertical_align: super::album_art::VerticalAlignFile::Top,
                content: vec![
                    PropertyFile {
                        style: Some(StyleFile {
                            fg: Some("yellow".to_string()),
                            modifiers: Some(Modifiers::Bold),
                            ..Default::default()
                        }),
                        default: Some(Box::new(PropertyFile {
                            style: Some(StyleFile {
                                fg: Some("yellow".to_string()),
                                modifiers: Some(Modifiers::Bold),
                                ..Default::default()
                            }),
                            ..PropertyFile::text("Unknown")
                        })),
                        ..PropertyFile::property(PropertyKindFile::Song(SongPropertyFile::Artist))
                    },
                    PropertyFile::text(" - "),
                    PropertyFile {
                        default: Some(Box::new(PropertyFile::text("Unknown Album"))),
                        ..PropertyFile::property(PropertyKindFile::Song(SongPropertyFile::Album))
                    },
                ],
            }),
        ),
        (
            "volume".to_string(),
            PaneOrSplitFile::Split {
                direction: DirectionFile::Horizontal,
                borders: BordersFile::NONE,
                panes: vec![
                    SubPaneFile::new(
                        "1",
                        PaneOrSplitFile::Pane(PaneTypeFile::Property {
                            align: Alignment::Left,
                            scroll_speed: 0,
                            wrap: false,
                            vertical_align: super::album_art::VerticalAlignFile::Top,
                            content: vec![PropertyFile::new(PropertyKindFileOrText::Text(
                                String::new(),
                            ))],
                        }),
                    ),
                    SubPaneFile::new(
                        "100%",
                        PaneOrSplitFile::Pane(PaneTypeFile::Volume {
                            kind: VolumeTypeFile::Slider(VolumeSliderConfigFile {
                                symbols: crate::config::theme::volume_slider::Symbols {
                                    start: None,
                                    filled: "─".to_string(),
                                    thumb: "●".to_string(),
                                    track: "─".to_string(),
                                    end: None,
                                },
                                track_style: None,
                                filled_style: None,
                                thumb_style: None,
                            }),
                        }),
                    ),
                    SubPaneFile::new(
                        "3",
                        PaneOrSplitFile::Pane(PaneTypeFile::Property {
                            align: Alignment::Right,
                            scroll_speed: 0,
                            wrap: false,
                            vertical_align: super::album_art::VerticalAlignFile::Top,
                            content: vec![PropertyFile {
                                style: Some(StyleFile {
                                    fg: Some("blue".to_string()),
                                    ..Default::default()
                                }),
                                ..PropertyFile::property(PropertyKindFile::Status(
                                    StatusPropertyFile::Volume,
                                ))
                            }],
                        }),
                    ),
                    SubPaneFile::new(
                        "2",
                        PaneOrSplitFile::Pane(PaneTypeFile::Property {
                            align: Alignment::Left,
                            scroll_speed: 0,
                            wrap: false,
                            vertical_align: super::album_art::VerticalAlignFile::Top,
                            content: vec![PropertyFile {
                                style: Some(StyleFile {
                                    fg: Some("blue".to_string()),
                                    ..Default::default()
                                }),
                                ..PropertyFile::text("%")
                            }],
                        }),
                    ),
                ],
            },
        ),
        (
            "input_mode".to_string(),
            PaneOrSplitFile::Pane(PaneTypeFile::Property {
                align: Alignment::Center,
                scroll_speed: 0,
                wrap: false,
                vertical_align: super::album_art::VerticalAlignFile::Top,
                content: vec![PropertyFile::new(PropertyKindFileOrText::Transform(
                    TransformFile::Replace {
                        content: Box::new(PropertyFile::property(PropertyKindFile::Status(
                            StatusPropertyFile::InputMode(),
                        ))),
                        replacements: vec![
                            ReplacementFile {
                                r#match: "Normal".to_string(),
                                replace: PropertyFile {
                                    style: Some(StyleFile {
                                        fg: Some("black".to_string()),
                                        bg: Some("blue".to_string()),
                                        ..Default::default()
                                    }),
                                    ..PropertyFile::text(" NORMAL ")
                                },
                            },
                            ReplacementFile {
                                r#match: "Insert".to_string(),
                                replace: PropertyFile {
                                    style: Some(StyleFile {
                                        fg: Some("black".to_string()),
                                        bg: Some("green".to_string()),
                                        ..Default::default()
                                    }),
                                    ..PropertyFile::text(" INSERT ")
                                },
                            },
                        ],
                    },
                ))],
            }),
        ),
        (
            "states".to_string(),
            PaneOrSplitFile::Split {
                direction: DirectionFile::Horizontal,
                borders: BordersFile::NONE,
                panes: vec![
                    SubPaneFile::new("1", PaneOrSplitFile::Pane(PaneTypeFile::Empty())),
                    SubPaneFile::new(
                        "100%",
                        PaneOrSplitFile::Pane(PaneTypeFile::Property {
                            align: Alignment::Left,
                            scroll_speed: 0,
                            wrap: false,
                            vertical_align: super::album_art::VerticalAlignFile::Top,
                            content: vec![PropertyFile {
                                style: Some(StyleFile {
                                    fg: Some("blue".to_string()),
                                    ..Default::default()
                                }),
                                ..PropertyFile::property(PropertyKindFile::Status(
                                    StatusPropertyFile::InputBuffer(),
                                ))
                            }],
                        }),
                    ),
                    SubPaneFile::new(
                        "6",
                        PaneOrSplitFile::Pane(PaneTypeFile::Property {
                            align: Alignment::Right,
                            scroll_speed: 0,
                            wrap: false,
                            vertical_align: super::album_art::VerticalAlignFile::Top,
                            content: vec![
                                PropertyFile {
                                    style: Some(StyleFile {
                                        fg: Some("blue".to_string()),
                                        modifiers: Some(Modifiers::Bold),
                                        ..Default::default()
                                    }),
                                    ..PropertyFile::text("[")
                                },
                                PropertyFile::property(PropertyKindFile::Status(
                                    StatusPropertyFile::RepeatV2 {
                                        on_label: "z".to_string(),
                                        off_label: "z".to_string(),
                                        on_style: Some(StyleFile {
                                            fg: Some("yellow".to_string()),
                                            modifiers: Some(Modifiers::Bold),
                                            ..Default::default()
                                        }),
                                        off_style: Some(StyleFile {
                                            fg: Some("blue".to_string()),
                                            modifiers: Some(Modifiers::Dim),
                                            ..Default::default()
                                        }),
                                    },
                                )),
                                PropertyFile::property(PropertyKindFile::Status(
                                    StatusPropertyFile::RandomV2 {
                                        on_label: "x".to_string(),
                                        off_label: "x".to_string(),
                                        on_style: Some(StyleFile {
                                            fg: Some("yellow".to_string()),
                                            modifiers: Some(Modifiers::Bold),
                                            ..Default::default()
                                        }),
                                        off_style: Some(StyleFile {
                                            fg: Some("blue".to_string()),
                                            modifiers: Some(Modifiers::Dim),
                                            ..Default::default()
                                        }),
                                    },
                                )),
                                PropertyFile::property(PropertyKindFile::Status(
                                    StatusPropertyFile::ConsumeV2 {
                                        on_label: "c".to_string(),
                                        off_label: "c".to_string(),
                                        oneshot_label: "c".to_string(),
                                        on_style: Some(StyleFile {
                                            fg: Some("yellow".to_string()),
                                            modifiers: Some(Modifiers::Bold),
                                            ..Default::default()
                                        }),
                                        off_style: Some(StyleFile {
                                            fg: Some("blue".to_string()),
                                            modifiers: Some(Modifiers::Dim),
                                            ..Default::default()
                                        }),
                                        oneshot_style: Some(StyleFile {
                                            fg: Some("red".to_string()),
                                            modifiers: Some(Modifiers::Dim),
                                            ..Default::default()
                                        }),
                                    },
                                )),
                                PropertyFile::property(PropertyKindFile::Status(
                                    StatusPropertyFile::SingleV2 {
                                        on_label: "v".to_string(),
                                        off_label: "v".to_string(),
                                        oneshot_label: "v".to_string(),
                                        on_style: Some(StyleFile {
                                            fg: Some("yellow".to_string()),
                                            modifiers: Some(Modifiers::Bold),
                                            ..Default::default()
                                        }),
                                        off_style: Some(StyleFile {
                                            fg: Some("blue".to_string()),
                                            modifiers: Some(Modifiers::Dim),
                                            ..Default::default()
                                        }),
                                        oneshot_style: Some(StyleFile {
                                            fg: Some("red".to_string()),
                                            modifiers: Some(Modifiers::Bold),
                                            ..Default::default()
                                        }),
                                    },
                                )),
                                PropertyFile {
                                    style: Some(StyleFile {
                                        fg: Some("blue".to_string()),
                                        modifiers: Some(Modifiers::Bold),
                                        ..Default::default()
                                    }),
                                    ..PropertyFile::text("]")
                                },
                            ],
                        }),
                    ),
                ],
            },
        ),
        (
            "header_left".to_string(),
            PaneOrSplitFile::Split {
                direction: DirectionFile::Vertical,
                borders: BordersFile::NONE,
                panes: vec![
                    SubPaneFile::new("1", PaneOrSplitFile::Component("state".to_string())),
                    SubPaneFile::new(
                        "1",
                        PaneOrSplitFile::Component("elapsed_and_bitrate".to_string()),
                    ),
                ],
            },
        ),
        (
            "header_center".to_string(),
            PaneOrSplitFile::Split {
                direction: DirectionFile::Vertical,
                borders: BordersFile::NONE,
                panes: vec![
                    SubPaneFile::new("1", PaneOrSplitFile::Component("title".to_string())),
                    SubPaneFile::new(
                        "1",
                        PaneOrSplitFile::Component("artist_and_album".to_string()),
                    ),
                ],
            },
        ),
        (
            "header_right".to_string(),
            PaneOrSplitFile::Split {
                direction: DirectionFile::Vertical,
                borders: BordersFile::NONE,
                panes: vec![
                    SubPaneFile::new("1", PaneOrSplitFile::Component("volume".to_string())),
                    SubPaneFile::new("1", PaneOrSplitFile::Component("states".to_string())),
                ],
            },
        ),
        (
            "progress_bar".to_string(),
            PaneOrSplitFile::Split {
                direction: DirectionFile::Horizontal,
                borders: BordersFile::NONE,
                panes: vec![
                    SubPaneFile::new("1", PaneOrSplitFile::Pane(PaneTypeFile::Empty())),
                    SubPaneFile::new("100%", PaneOrSplitFile::Pane(PaneTypeFile::ProgressBar)),
                    SubPaneFile::new("1", PaneOrSplitFile::Pane(PaneTypeFile::Empty())),
                ],
            },
        ),
    ])
}
