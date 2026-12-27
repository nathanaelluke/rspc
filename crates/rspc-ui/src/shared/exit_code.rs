use std::ops::BitOrAssign;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ExitCode(u8);

impl BitOrAssign for ExitCode {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl From<u8> for ExitCode {
    fn from(value: u8) -> Self {
        ExitCode(value)
    }
}

impl From<ExitCode> for i32 {
    fn from(value: ExitCode) -> Self {
        value.0 as i32
    }
}

#[cfg(test)]
mod test {
    use super::ExitCode;

    #[test]
    fn failures_accumulate() {
        let mut code = ExitCode::from(1);
        code |= ExitCode::from(0);
        assert_eq!(code, ExitCode::from(1));
        code |= ExitCode::from(2);
        assert_eq!(code, ExitCode::from(3));
    }
}
