const CHARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

pub struct Volume;

impl Volume {
    pub fn get_str(value: u32) -> String {
        let bars = (value / 13).min(CHARS.len() as u32) as usize;
        format!("Volume: {:<7} {:>3}%", CHARS[..bars].concat(), value)
    }
}
