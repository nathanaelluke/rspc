use std::ffi::{OsStr, OsString};

/// The process environment. Tests see their own, empty one instead.
pub struct Env;

pub static ENV: Env = Env;

#[cfg(not(test))]
impl Env {
    pub fn var<K: AsRef<OsStr>>(&self, key: K) -> Result<String, std::env::VarError> {
        std::env::var(key)
    }

    pub fn var_os<K: AsRef<OsStr>>(&self, key: K) -> Option<OsString> {
        std::env::var_os(key)
    }
}

#[cfg(test)]
thread_local! {
    // Every test runs on its own thread, so tests cannot disturb each other
    static VARS: std::cell::RefCell<std::collections::HashMap<OsString, String>> =
        std::cell::RefCell::default();
}

#[cfg(test)]
impl Env {
    pub fn var<K: AsRef<OsStr>>(&self, key: K) -> Result<String, std::env::VarError> {
        VARS.with_borrow(|vars| vars.get(key.as_ref()).cloned())
            .ok_or(std::env::VarError::NotPresent)
    }

    pub fn var_os<K: AsRef<OsStr>>(&self, key: K) -> Option<OsString> {
        self.var(key).ok().map(OsString::from)
    }

    pub fn set(&self, key: &str, value: &str) {
        VARS.with_borrow_mut(|vars| vars.insert(key.into(), value.to_owned()));
    }
}
