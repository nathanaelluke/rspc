pub(crate) trait StringExt {
    fn escape_regex_chars(&self) -> String;
    fn from_utf8_lossy_as_owned(v: Vec<u8>) -> String;
    fn trim_end_in_place(&mut self);
}

impl StringExt for String {
    fn escape_regex_chars(&self) -> String {
        let mut buf = String::with_capacity(self.len());
        for char in self.chars() {
            if is_regex_special_char(char) {
                buf.push('\\');
            }
            buf.push(char);
        }
        buf
    }

    fn from_utf8_lossy_as_owned(v: Vec<u8>) -> String {
        String::from_utf8(v)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
    }

    fn trim_end_in_place(&mut self) {
        self.truncate(str::trim_end(self).len());
    }
}

fn is_regex_special_char(c: char) -> bool {
    r"\.+*?()|[]{}^$#&-~".contains(c)
}
