use std::sync::OnceLock;

pub const OFF: u8 = 0;
pub const ERROR: u8 = 1;
pub const WARN: u8 = 2;
pub const INFO: u8 = 3;
pub const DEBUG: u8 = 4;
pub const TRACE: u8 = 5;

static MAX_LEVEL: OnceLock<u8> = OnceLock::new();

#[inline]
pub fn enabled(level: u8) -> bool {
    let max = *MAX_LEVEL.get_or_init(|| {
        std::env::var("RUST_LOG")
            .ok()
            .as_deref()
            .map(parse_rust_log)
            .unwrap_or(INFO)
    });
    level <= max
}

pub fn parse_rust_log(raw: &str) -> u8 {
    let mut matched_target: Option<u8> = None;
    let mut fallback: Option<u8> = None;

    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((target, level_str)) = part.split_once('=') {
            if let Some(level) = parse_level_word(level_str) {
                let target = target.trim();
                if target.eq_ignore_ascii_case("rpi_monitor")
                    || target.eq_ignore_ascii_case("rpi-monitor")
                {
                    matched_target = Some(level);
                } else {
                    fallback = Some(level);
                }
            }
        } else if let Some(level) = parse_level_word(part) {
            fallback = Some(level);
        }
    }

    matched_target.or(fallback).unwrap_or(INFO)
}

fn parse_level_word(s: &str) -> Option<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => Some(OFF),
        "error" => Some(ERROR),
        "warn" | "warning" => Some(WARN),
        "info" => Some(INFO),
        "debug" => Some(DEBUG),
        "trace" => Some(TRACE),
        _ => None,
    }
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::ERROR) {
            eprintln!("[ERROR] {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::WARN) {
            eprintln!("[WARN] {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::INFO) {
            eprintln!("[INFO] {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::DEBUG) {
            eprintln!("[DEBUG] {}", format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_target_directives() {
        assert_eq!(parse_rust_log("off"), OFF);
        assert_eq!(parse_rust_log("ERROR"), ERROR);
        assert_eq!(parse_rust_log("warn"), WARN);
        assert_eq!(parse_rust_log("info"), INFO);
        assert_eq!(parse_rust_log("debug"), DEBUG);
        assert_eq!(parse_rust_log("trace"), TRACE);
        assert_eq!(parse_rust_log("rpi_monitor=debug"), DEBUG);
        assert_eq!(parse_rust_log("warn,rpi_monitor=trace"), TRACE);
        assert_eq!(parse_rust_log("other=error"), ERROR);
        assert_eq!(parse_rust_log("invalid"), INFO);
        assert_eq!(parse_rust_log(""), INFO);
    }
}
