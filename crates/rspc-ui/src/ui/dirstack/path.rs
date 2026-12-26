#[derive(Debug, Default, Clone, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub struct Path(Vec<String>);

impl Path {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn push(&mut self, segment: impl Into<String>) {
        self.0.push(segment.into());
    }

    pub fn pop(&mut self) -> Option<String> {
        self.0.pop()
    }

    pub fn join(&self, segment: impl Into<String>) -> Path {
        let mut res = self.0.clone();
        res.push(segment.into());
        Self(res)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[String] {
        self.0.as_slice()
    }

    pub fn current_dir(&self) -> Option<&str> {
        self.0.last().map(|s| s.as_str())
    }
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.join("/"))
    }
}

impl From<String> for Path {
    fn from(value: String) -> Self {
        Self(vec![value])
    }
}

impl From<&String> for Path {
    fn from(value: &String) -> Self {
        Self(vec![value.clone()])
    }
}

impl From<&str> for Path {
    fn from(value: &str) -> Self {
        Self(vec![value.to_owned()])
    }
}

impl From<Vec<String>> for Path {
    fn from(value: Vec<String>) -> Self {
        Self(value)
    }
}

impl From<&[&str]> for Path {
    fn from(value: &[&str]) -> Self {
        Self(value.iter().map(|&segment| segment.to_owned()).collect())
    }
}

impl<const N: usize> From<[&str; N]> for Path {
    fn from(value: [&str; N]) -> Self {
        Self::from(value.as_slice())
    }
}
