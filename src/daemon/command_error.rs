//! Errors that a client can tell apart by their number.
use std::borrow::Cow;

/// The numbers that MPD uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    Argument = 2,
    UnknownCommand = 5,
    NotFound = 50,
    /// MPD's code for "system", also used for everything else.
    Failed = 52,
}

#[derive(Debug)]
pub struct CommandError {
    code: Code,
    message: Cow<'static, str>,
}
impl CommandError {
    /// An argument that is missing, malformed or out of range.
    pub const fn argument(message: &'static str) -> Self {
        Self {
            code: Code::Argument,
            message: Cow::Borrowed(message),
        }
    }
    pub fn not_found(message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code: Code::NotFound,
            message: message.into(),
        }
    }
    pub fn unknown_command(name: &str) -> Self {
        Self {
            code: Code::UnknownCommand,
            message: format!("unknown command '{name}'").into(),
        }
    }
}
impl std::fmt::Display for CommandError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.message)
    }
}
impl std::error::Error for CommandError {}

pub fn code(error: &anyhow::Error) -> Code {
    if let Some(error) = error.downcast_ref::<CommandError>() {
        return error.code;
    }
    let is_number =
        error.is::<std::num::ParseIntError>() || error.is::<std::num::ParseFloatError>();
    if is_number {
        Code::Argument
    } else {
        Code::Failed
    }
}
