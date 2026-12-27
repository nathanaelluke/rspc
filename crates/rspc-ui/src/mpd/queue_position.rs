#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QueuePosition {
    /// relative to the currently playing song; e.g. +0 moves to right after the
    /// current song
    RelativeAdd(usize),
    /// relative to the currently playing song; e.g. -0 moves to right before
    /// the current song
    RelativeSub(usize),
    Absolute(usize),
}

impl QueuePosition {
    #[must_use]
    pub fn as_mpd_str(&self) -> String {
        match self {
            QueuePosition::RelativeAdd(v) => format!("+{v}"),
            QueuePosition::RelativeSub(v) => format!("-{v}"),
            QueuePosition::Absolute(v) => format!("{v}"),
        }
    }

    /// Whether songs added one by one at this position end up in reverse order.
    #[must_use]
    pub fn reverses_additions(self) -> bool {
        matches!(self, Self::RelativeAdd(_) | Self::Absolute(_))
    }
}

impl std::str::FromStr for QueuePosition {
    type Err = anyhow::Error;

    fn from_str(v: &str) -> anyhow::Result<Self> {
        Ok(if let Some(offset) = v.strip_prefix('+') {
            Self::RelativeAdd(offset.parse()?)
        } else if let Some(offset) = v.strip_prefix('-') {
            Self::RelativeSub(offset.parse()?)
        } else {
            Self::Absolute(v.parse()?)
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn test_queue_position_fromstr() {
        assert_eq!(
            "+0".parse::<QueuePosition>().unwrap(),
            QueuePosition::RelativeAdd(0)
        );
        assert_eq!(
            "-0".parse::<QueuePosition>().unwrap(),
            QueuePosition::RelativeSub(0)
        );
        assert_eq!(
            "-15".parse::<QueuePosition>().unwrap(),
            QueuePosition::RelativeSub(15)
        );
        assert_eq!(
            "0".parse::<QueuePosition>().unwrap(),
            QueuePosition::Absolute(0)
        );
        assert_eq!(
            "15".parse::<QueuePosition>().unwrap(),
            QueuePosition::Absolute(15)
        );
    }
}
