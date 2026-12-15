//! Human-readable formatting for counts, durations, bytes and costs.

pub fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn empty_dash(s: &str) -> String {
    if s.is_empty() {
        "—".to_string()
    } else {
        s.to_string()
    }
}

pub fn fmt_int(v: u64) -> String {
    let s = v.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(' ');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

pub fn fmt_opt(v: Option<u64>) -> String {
    v.map(fmt_int).unwrap_or_else(|| "—".into())
}

/// Compact form used in table cells so large counts never get clipped.
pub fn fmt_compact(v: u64) -> String {
    let f = v as f64;
    if v >= 1_000_000_000 {
        format!("{:.2}B", f / 1_000_000_000.0)
    } else if v >= 1_000_000 {
        format!("{:.2}M", f / 1_000_000.0)
    } else if v >= 1_000 {
        format!("{:.1}K", f / 1_000.0)
    } else {
        v.to_string()
    }
}

pub fn fmt_compact_opt(v: Option<u64>) -> String {
    v.map(fmt_compact).unwrap_or_else(|| "—".into())
}

pub fn fmt_cost(cost: f64) -> String {
    if !cost.is_finite() {
        "—".to_string()
    } else if cost >= 1_000_000_000.0 {
        format!("{:.2}G", cost / 1_000_000_000.0)
    } else if cost >= 1_000_000.0 {
        format!("{:.2}M", cost / 1_000_000.0)
    } else if cost >= 1_000.0 {
        format!("{:.1}K", cost / 1_000.0)
    } else if cost >= 1.0 {
        format!("{cost:.2}")
    } else {
        format!("{cost:.3}")
    }
}

pub fn fmt_ms(ms: f64) -> String {
    if !ms.is_finite() {
        "—".into()
    } else if ms >= 60_000.0 {
        format!("{:.1} min", ms / 60_000.0)
    } else if ms >= 1_000.0 {
        format!("{:.2} s", ms / 1_000.0)
    } else if ms >= 10.0 {
        format!("{ms:.1} ms")
    } else if ms > 0.0 {
        format!("{ms:.2} ms")
    } else {
        "0 ms".into()
    }
}

/// Events per second, compact: `0`, `0.42`, `12.3`, `450`, `1.2K`.
pub fn fmt_rate(per_sec: f64) -> String {
    if !per_sec.is_finite() || per_sec <= 0.0 {
        "0".into()
    } else if per_sec >= 1_000.0 {
        fmt_compact(per_sec.round() as u64)
    } else if per_sec >= 100.0 {
        format!("{per_sec:.0}")
    } else if per_sec >= 10.0 {
        format!("{per_sec:.1}")
    } else {
        format!("{per_sec:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers() {
        assert_eq!(fmt_int(1234567), "1 234 567");
        assert_eq!(fmt_ms(0.0), "0 ms");
        assert_eq!(fmt_ms(2500.0), "2.50 s");
        assert_eq!(fmt_ms(f64::NAN), "—");
        assert_eq!(fmt_ms(f64::INFINITY), "—");
        assert_eq!(fmt_ms(f64::NEG_INFINITY), "—");
        assert_eq!(fmt_compact(999), "999");
        assert_eq!(fmt_compact(18_422), "18.4K");
        assert_eq!(fmt_compact(1_284_402), "1.28M");
        assert_eq!(fmt_compact(41_233_901), "41.23M");
        assert_eq!(fmt_compact(2_500_000_000), "2.50B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2_048), "2.0 KB");
        assert_eq!(fmt_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(fmt_bytes(1_500 * 1024 * 1024 * 1024), "1.46 TB");
        assert_eq!(fmt_rate(0.0), "0");
        assert_eq!(fmt_rate(0.4249), "0.42");
        assert_eq!(fmt_rate(12.34), "12.3");
        assert_eq!(fmt_rate(450.4), "450");
        assert_eq!(fmt_rate(18_422.0), "18.4K");
    }
}
