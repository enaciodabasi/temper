//! Parses ASan, LSan, UBSan and TSan reports from the files their `log_path` option writes (R21).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:ERROR|WARNING): (Address|Leak|Thread|Memory)Sanitizer: (.+?)(?: on address .*| \(pid=\d+\))?$",
    )
    .expect("valid regex")
});
static UBSAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(/.+?):(\d+):(\d+): runtime error: (.+)$").expect("valid regex")
});
static UBSAN_KIND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^SUMMARY: UndefinedBehaviorSanitizer: (\S+)").expect("valid regex")
});
static FRAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*#\d+ ").expect("valid regex"));
static LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" (/[^\s()]+?):(\d+)(?::(\d+))?(?:\s|$)").expect("valid regex"));
static ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" at 0x[0-9a-f]+").expect("valid regex"));

/// A source location from a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub path: PathBuf,
    pub line: u32,
    pub column: u32,
}

/// One sanitizer report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// `asan/heap-use-after-free`, `ubsan/signed-integer-overflow`, `tsan/data-race`, ...
    pub rule_id: String,
    pub message: String,
    /// The located frames of the report's first stack, innermost first.
    pub frames: Vec<Frame>,
}

impl Report {
    /// The first frame inside `source` (but not in `build`), or else the top frame marked
    /// external (`true`). `None` when the report has no located frame.
    pub fn location(&self, source: &Path, build: &Path) -> Option<(&Frame, bool)> {
        let inside = |f: &&Frame| f.path.starts_with(source) && !f.path.starts_with(build);
        match self.frames.iter().find(inside) {
            Some(frame) => Some((frame, false)),
            None => self.frames.first().map(|f| (f, true)),
        }
    }
}

fn frame(line: &str) -> Option<Frame> {
    let c = LOCATION.captures(line)?;
    let number = |i| c.get(i).map_or(0, |m| m.as_str().parse().unwrap_or(0));
    Some(Frame {
        path: c[1].into(),
        line: number(2),
        column: number(3),
    })
}

/// Every report in one sanitizer log file.
pub fn parse(text: &str) -> Vec<Report> {
    let lines: Vec<&str> = text.lines().collect();
    let mut reports = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let rest = &lines[i + 1..];
        let mut report = if let Some(c) = HEADER.captures(line) {
            let tool = match &c[1] {
                "Address" => "asan",
                "Leak" => "lsan",
                "Memory" => "msan",
                _ => "tsan",
            };
            let kind = c[2].replace(' ', "-");
            // The first detail line ("READ of size 4 at 0x... thread T0") without its address.
            let detail = rest
                .iter()
                .find(|l| !l.trim().is_empty())
                .map(|l| ADDRESS.replace_all(l.trim(), ""));
            let message = match detail {
                Some(d) if !FRAME.is_match(&d) => format!("{}: {}", &c[2], d.trim_end_matches(':')),
                _ => c[2].to_owned(),
            };
            Report {
                rule_id: format!("{tool}/{kind}"),
                message,
                frames: Vec::new(),
            }
        } else if let Some(c) = UBSAN.captures(line) {
            let kind = rest
                .iter()
                .find_map(|l| UBSAN_KIND.captures(l))
                .map(|k| k[1].to_owned())
                .or_else(|| ubsan_kind(&c[4]))
                .unwrap_or_else(|| "undefined-behavior".to_owned());
            let number = |i: usize| c[i].parse().unwrap_or(0);
            let at = Frame {
                path: c[1].into(),
                line: number(2),
                column: number(3),
            };
            Report {
                rule_id: format!("ubsan/{kind}"),
                message: c[4].to_owned(),
                frames: vec![at],
            }
        } else {
            continue;
        };
        // The first stack: frames from the first `#N` line up to the next non-frame line.
        let stack = rest
            .iter()
            .skip_while(|l| !FRAME.is_match(l))
            .take_while(|l| FRAME.is_match(l));
        let frames: Vec<_> = stack.filter_map(|l| frame(l)).collect();
        if !frames.is_empty() {
            report.frames = frames;
        }
        reports.push(report);
    }
    reports
}

/// Derives a kebab-case UBSan rule kind from the message prefix before `:` when GCC's libubsan
/// omits the `SUMMARY:` line (e.g. `signed integer overflow: ...` -> `signed-integer-overflow`).
fn ubsan_kind(message: &str) -> Option<String> {
    let prefix = message.split_once(':')?.0.trim();
    if !prefix.is_empty()
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == ' ' || c == '-')
    {
        Some(prefix.to_ascii_lowercase().replace(' ', "-"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<Report> {
        let path = format!(
            "{}/tests/fixtures/sanitizers/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        parse(&std::fs::read_to_string(path).unwrap())
    }

    fn summary(r: &Report) -> (&str, &str, String) {
        let (frame, external) = r
            .location(Path::new("/tmp/p"), Path::new("/tmp/p/build"))
            .unwrap();
        assert!(!external);
        let at = format!("{}:{}:{}", frame.path.display(), frame.line, frame.column);
        (r.rule_id.as_str(), r.message.as_str(), at)
    }

    // R21: each report gives its kind, message and first project frame.
    #[test]
    fn r21_parses_real_reports() {
        let asan = fixture("asan.log");
        assert_eq!(asan.len(), 1);
        assert_eq!(
            summary(&asan[0]),
            (
                "asan/heap-use-after-free",
                "heap-use-after-free: READ of size 4 thread T0",
                "/tmp/p/use_after_free_test.cpp:7:12".into()
            )
        );
        let ubsan = fixture("ubsan.log");
        assert_eq!(
            summary(&ubsan[0]),
            (
                "ubsan/signed-integer-overflow",
                "signed integer overflow: 2147483647 + 1 cannot be represented in type 'int'",
                "/tmp/p/helpers.cpp:4:34".into()
            )
        );
        let ubsan_gcc = fixture("ubsan-gcc.log");
        assert_eq!(ubsan_gcc.len(), 1);
        assert_eq!(
            summary(&ubsan_gcc[0]),
            (
                "ubsan/signed-integer-overflow",
                "signed integer overflow: 2147483647 + 1 cannot be represented in type 'int'",
                "/tmp/p/helpers.cpp:4:0".into()
            )
        );
        let tsan = fixture("tsan.log");
        assert_eq!(tsan.len(), 1);
        assert_eq!(
            summary(&tsan[0]),
            (
                "tsan/data-race",
                "data race: Write of size 4 by thread T2",
                "/tmp/p/helpers.cpp:8:9".into()
            )
        );
    }

    // R21 and the design's error handling: with no frame inside the project, the top frame is
    // used and marked external.
    #[test]
    fn r21_report_outside_the_project_is_external() {
        let tsan = fixture("tsan.log");
        let (frame, external) = tsan[0]
            .location(Path::new("/src"), Path::new("/src/build"))
            .unwrap();
        assert!(external);
        assert_eq!(
            (frame.path.to_str().unwrap(), frame.line),
            ("/tmp/p/helpers.cpp", 8)
        );
        // A frame in the build tree is not a project frame either.
        let (_, external) = tsan[0]
            .location(Path::new("/tmp"), Path::new("/tmp/p"))
            .unwrap();
        assert!(external);
    }

    // R21: LeakSanitizer reports get the `lsan/` prefix; unlocated frames are skipped.
    #[test]
    fn r21_parses_leak_reports() {
        let text = "==a.out==9==ERROR: LeakSanitizer: detected memory leaks\n\n\
                    Direct leak of 4 byte(s) in 1 object(s) allocated from:\n    \
                    #0 0x4a in operator new(unsigned long) (/b/a.out+0x12)\n    \
                    #1 0x4b in main /tmp/p/leak.cpp:3:14\n";
        let r = &parse(text)[0];
        assert_eq!(r.rule_id, "lsan/detected-memory-leaks");
        assert_eq!(
            r.message,
            "detected memory leaks: Direct leak of 4 byte(s) in 1 object(s) allocated from"
        );
        assert_eq!(
            r.frames,
            [Frame {
                path: "/tmp/p/leak.cpp".into(),
                line: 3,
                column: 14
            }]
        );
    }

    #[test]
    fn parses_msan_reports() {
        let text = "==msan_test==12==WARNING: MemorySanitizer: use-of-uninitialized-value\n    \
                    #0 0x55a in main /tmp/p/uninit_read.cpp:5:9\n";
        let r = &parse(text)[0];
        assert_eq!(r.rule_id, "msan/use-of-uninitialized-value");
        assert_eq!(
            r.frames,
            [Frame {
                path: "/tmp/p/uninit_read.cpp".into(),
                line: 5,
                column: 9
            }]
        );
    }
}
