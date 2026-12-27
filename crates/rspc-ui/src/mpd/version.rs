use std::{fmt::Display, str::FromStr};

use super::errors::MpdError;

#[derive(Eq, PartialEq, Ord, PartialOrd, Debug, Clone, Copy)]
pub struct Version {
    pub major: u8,
    pub minor: u8,
    pub patch: u8,
}

impl Version {
    pub fn new(major: u8, minor: u8, patch: u8) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for Version {
    type Err = MpdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.trim().split('.');
        let mut number = |name| {
            Ok::<_, MpdError>(
                parts
                    .next()
                    .ok_or_else(|| {
                        MpdError::Parse(format!("Cannot parse {name} version from '{s}'"))
                    })?
                    .parse::<u8>()?,
            )
        };
        Ok(Self {
            major: number("major")?,
            minor: number("minor")?,
            patch: number("patch")?,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::mpd::version::Version;

    #[test]
    fn versions_are_ordered_by_their_most_significant_part() {
        for (older, newer) in [
            ("0.28.0", "1.23.0"),
            ("0.22.9", "0.23.0"),
            ("0.22.0", "0.22.1"),
        ] {
            assert!(older.parse::<Version>().unwrap() < newer.parse().unwrap());
        }
        assert!("0.23".parse::<Version>().is_err());
    }
}
