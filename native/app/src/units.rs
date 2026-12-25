//! One localized formatter for every byte amount and transfer speed.
use launcher_core::tr;

const STEP: f64 = 1024.0;

fn scaled(value: f64, digits: [usize; 4]) -> String {
    let names: [&str; 4] = tr!(
        ["Б", "КБ", "МБ", "ГБ"],
        ["Б", "КБ", "МБ", "ГБ"],
        ["B", "KB", "MB", "GB"]
    );
    let mut value = value.max(0.0);
    let mut unit = 0;
    while value >= STEP && unit < names.len() - 1 {
        value /= STEP;
        unit += 1;
    }
    format!("{value:.*} {}", digits[unit], names[unit])
}

pub fn size(bytes: u64) -> String {
    scaled(bytes as f64, [0, 0, 1, 2])
}

pub fn pack_size(bytes: u64) -> String {
    if bytes == 0 {
        "—".into()
    } else {
        size(bytes)
    }
}

pub fn speed(bytes_per_sec: f64) -> String {
    per_second(&scaled(bytes_per_sec, [0, 1, 1, 2]))
}

/// Mirror probes report plain megabytes per second without a unit.
pub fn mirror_speed(megabytes: &str) -> String {
    per_second(&format!("{megabytes} {}", tr!("МБ", "МБ", "MB")))
}

fn per_second(amount: &str) -> String {
    format!("{amount}/{}", tr!("с", "с", "s"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn amounts_share_units_and_precision() {
        assert_eq!(super::size(0), "0 Б");
        assert_eq!(super::size(512), "512 Б");
        assert_eq!(super::size(2048), "2 КБ");
        assert_eq!(super::size(12 * 1024 * 1024), "12.0 МБ");
        assert_eq!(super::size(1_300_000_000), "1.21 ГБ");
        assert_eq!(super::pack_size(0), "—");
        assert_eq!(super::speed(1536.0), "1.5 КБ/с");
        assert_eq!(super::mirror_speed("12.4"), "12.4 МБ/с");
    }
}
