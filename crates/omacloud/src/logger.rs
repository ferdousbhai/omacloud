//! Lightweight `RUST_LOG`-compatible `log::Log` backend writing RFC-3339 UTC
//! lines to stderr without pulling in `env_logger` / `env_filter` / `regex`.

use std::io::Write as _;

use log::{LevelFilter, Log, Metadata, Record};

struct Logger {
    default: LevelFilter,
    modules: Vec<(String, LevelFilter)>,
}

fn parse_level(raw: &str) -> Option<LevelFilter> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" | "warning" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

fn parse_filter(spec: &str) -> Logger {
    let mut default = LevelFilter::Error;
    let mut modules: Vec<(String, LevelFilter)> = Vec::new();
    for raw in spec.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((target, lvl)) = part.split_once('=') {
            if let Some(level) = parse_level(lvl) {
                let target = target.trim().to_string();
                if target.is_empty() {
                    default = level;
                } else {
                    modules.push((target, level));
                }
            }
        } else if let Some(level) = parse_level(part) {
            default = level;
        } else {
            // Bare module name enables trace for that module (matching env_logger).
            modules.push((part.to_string(), LevelFilter::Trace));
        }
    }
    // Longest target first so the most specific module directive wins.
    modules.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    Logger { default, modules }
}

impl Logger {
    fn max_level(&self) -> LevelFilter {
        self.modules.iter().map(|(_, l)| *l).fold(self.default, std::cmp::max)
    }

    fn level_for(&self, target: &str) -> LevelFilter {
        for (prefix, level) in &self.modules {
            if target == prefix
                || target
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with("::"))
            {
                return *level;
            }
        }
        self.default
    }
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.level_for(metadata.target())
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let (y, mo, d, h, mi, s) = omacloud_core::http::utc_now_ymdhms();
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "[{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z {:<5} {}] {}",
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

/// Initialize global logging from `RUST_LOG`, falling back to `default_filter`.
pub fn init(default_filter: &str) {
    let spec = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_filter.to_string());
    let logger = parse_filter(&spec);
    let max = logger.max_level();
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_module_prefix_wins_on_boundary() {
        let l = parse_filter("info,rustic_core=warn,rustic_core::repo=debug");
        assert_eq!(l.level_for("omacloud"), LevelFilter::Info);
        assert_eq!(l.level_for("rustic_core"), LevelFilter::Warn);
        assert_eq!(l.level_for("rustic_core::pack"), LevelFilter::Warn);
        assert_eq!(l.level_for("rustic_core::repo::index"), LevelFilter::Debug);
        // Must not match partial crate names lacking `::`.
        assert_eq!(l.level_for("rustic_core_extra"), LevelFilter::Info);
    }
}
