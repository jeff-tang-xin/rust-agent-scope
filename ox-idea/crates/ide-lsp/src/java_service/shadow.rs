//! Shadow-compiler arbitration: compare javac's view with ECJ's and merge what
//! the Problems list finally shows.
//!
//! Two compilers never agree perfectly (annotation processors, source-root
//! conventions, incremental state). What matters is *how much* they disagree:
//! a module where javac and ECJ mostly agree is healthy, and a module where
//! one sees red on every line the other calls green is the signal we want —
//! that is the corruption detection this layer exists for.
//!
//! Only errors take part in the comparison. Warnings differ by design (javac
//! reports compile-time warnings, ECJ reports semantic ones) and are merged
//! for display only, never used as a liveness signal.

use crate::java_service::FileDiagnostics;
use ide_core::{Diagnostic, Severity};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One disagreement worth showing in the health report.
#[derive(Clone, Debug)]
pub struct SplitSample {
    pub path: PathBuf,
    /// 1-based, as the compiler reported it.
    pub line: u32,
    /// `None` when the other compiler said nothing on this line.
    pub javac: Option<String>,
    pub ecl: Option<String>,
}

impl SplitSample {
    fn describe(&self) -> String {
        let side = |label: &str, message: &Option<String>| match message {
            Some(message) => format!("{label}: {message}"),
            None => format!("{label}: (nothing)"),
        };
        format!(
            "{}:{} {} | {}",
            self.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            self.line,
            side("javac", &self.javac),
            side("ECJ", &self.ecl)
        )
    }
}

/// How javac and ECJ agree on errors, per file.
#[derive(Clone, Debug, Default)]
pub struct SplitReport {
    /// Files javac checked *and* ECJ published diagnostics for.
    pub files_compared: usize,
    /// Same file, same line, same severity class on both sides.
    pub matched: usize,
    /// javac reports an error where ECJ reports none.
    pub javac_only: usize,
    /// ECJ reports an error where javac reports none.
    pub ecl_only: usize,
    /// Same line, but one side calls it an error and the other a warning.
    pub severity_mismatch: usize,
    /// Fraction of compared errors the two compilers agree on (1.0 = perfect).
    pub agreement: f32,
    pub samples: Vec<SplitSample>,
}

impl SplitReport {
    fn total(&self) -> usize {
        self.matched + self.javac_only + self.ecl_only + self.severity_mismatch
    }

    fn note(&mut self, sample: SplitSample) {
        const MAX_SAMPLES: usize = 5;
        if self.samples.len() < MAX_SAMPLES {
            self.samples.push(sample);
        }
    }

    /// Human-readable one-liner for the health report and the log.
    pub fn summary(&self) -> String {
        if self.files_compared == 0 {
            return "no overlapping files to compare".to_string();
        }
        let mut text = format!(
            "{}/{} errors agree ({:.0}%) over {} file(s)",
            self.matched,
            self.total(),
            self.agreement * 100.0,
            self.files_compared
        );
        if self.javac_only > 0 {
            text.push_str(&format!("; javac-only {}", self.javac_only));
        }
        if self.ecl_only > 0 {
            text.push_str(&format!("; ECJ-only {}", self.ecl_only));
        }
        if self.severity_mismatch > 0 {
            text.push_str(&format!("; severity mismatch {}", self.severity_mismatch));
        }
        if !self.samples.is_empty() {
            text.push_str(" — ");
            text.push_str(&self.samples.iter().map(SplitSample::describe).collect::<Vec<_>>().join(" ; "));
        }
        text
    }
}

/// Errors of one file, keyed by their 0-based start line.
fn error_lines(items: &[Diagnostic]) -> HashMap<u32, Vec<&Diagnostic>> {
    let mut map: HashMap<u32, Vec<&Diagnostic>> = HashMap::new();
    for item in items.iter().filter(|item| item.severity == Severity::Error) {
        map.entry(item.range.start.line).or_default().push(item);
    }
    map
}

fn first_message(items: &[&Diagnostic]) -> Option<String> {
    items.first().map(|item| item.message.clone())
}

/// Compares the errors javac reports with the ones ECJ publishes.
///
/// `ecl` must carry every file javac checked, including files with no
/// diagnostics (an empty `items`): a file ECJ never published for is skipped
/// rather than counted as a disagreement, otherwise a still-warming-up jdtls
/// would look corrupt.
pub fn compare(javac: &[FileDiagnostics], ecl: &[FileDiagnostics]) -> SplitReport {
    let ecl_index: HashMap<&Path, &[Diagnostic]> =
        ecl.iter().map(|file| (file.path.as_path(), file.items.as_slice())).collect();
    let mut report = SplitReport::default();
    for file in javac {
        let Some(ecl_items) = ecl_index.get(file.path.as_path()) else {
            continue;
        };
        report.files_compared += 1;
        let javac_errors = error_lines(&file.items);
        let ecl_errors = error_lines(ecl_items);
        let javac_warnings = grouped(&file.items, Severity::Warning);
        let ecl_warnings = grouped(ecl_items, Severity::Warning);
        // One verdict per line, so nothing is counted twice: agree, split, or
        // "one side fatal where the other is merely noisy".
        for (line, items) in &javac_errors {
            if ecl_errors.contains_key(line) {
                report.matched += 1;
            } else if ecl_warnings.contains_key(line) {
                report.severity_mismatch += 1;
                report.note(SplitSample {
                    path: file.path.clone(),
                    line: line + 1,
                    javac: first_message(items),
                    ecl: first_message(&ecl_warnings[line]),
                });
            } else {
                report.javac_only += 1;
                report.note(SplitSample {
                    path: file.path.clone(),
                    line: line + 1,
                    javac: first_message(items),
                    ecl: None,
                });
            }
        }
        for (line, items) in &ecl_errors {
            if javac_errors.contains_key(line) {
                continue;
            }
            if javac_warnings.contains_key(line) {
                report.severity_mismatch += 1;
                report.note(SplitSample {
                    path: file.path.clone(),
                    line: line + 1,
                    javac: first_message(&javac_warnings[line]),
                    ecl: first_message(items),
                });
            } else {
                report.ecl_only += 1;
                report.note(SplitSample {
                    path: file.path.clone(),
                    line: line + 1,
                    javac: None,
                    ecl: first_message(items),
                });
            }
        }
    }
    let total = report.total();
    report.agreement = if total == 0 { 1.0 } else { report.matched as f32 / total as f32 };
    report
}

fn grouped(items: &[Diagnostic], severity: Severity) -> HashMap<u32, Vec<&Diagnostic>> {
    let mut map: HashMap<u32, Vec<&Diagnostic>> = HashMap::new();
    for item in items.iter().filter(|item| item.severity == severity) {
        map.entry(item.range.start.line).or_default().push(item);
    }
    map
}

/// A module is suspicious when most compared errors are disagreements.
///
/// One compiler being blind where the other sees an error is normal in small
/// doses (a stale classpath entry, an annotation processor, a source root that
/// only one side knows). Disagreeing on *most* errors is not normal, and that
/// is what feeds the health monitor's `Suspect` state.
pub fn is_suspect(report: &SplitReport) -> bool {
    report.files_compared > 0 && report.total() > 0 && report.agreement < 0.5
}

/// What the Problems list shows: javac owns errors, ECJ fills the gaps.
///
/// - Errors: javac's copy wins on the same line; an ECJ error javac does not
///   report is kept (it may know about a source root javac did not compile).
/// - Warnings: both sides contribute, deduplicated by line, javac first.
///
/// Files only one side knows survive untouched — a file ECJ publishes for but
/// javac never compiled keeps its ECJ diagnostics, and vice versa.
pub fn merge(javac: &[FileDiagnostics], ecl: &[FileDiagnostics]) -> Vec<FileDiagnostics> {
    let mut out: Vec<FileDiagnostics> = Vec::new();
    for file in javac {
        out.push(file.clone());
    }
    for file in ecl {
        match out.iter_mut().find(|known| known.path == file.path) {
            Some(known) => {
                for item in &file.items {
                    let clash = known.items.iter().any(|existing| {
                        existing.range.start.line == item.range.start.line
                            && severity_class(existing.severity) == severity_class(item.severity)
                    });
                    if !clash {
                        known.items.push(item.clone());
                    }
                }
                known.items.sort_by_key(|item| (item.range.start.line, item.range.start.col));
            }
            None => out.push(file.clone()),
        }
    }
    out.sort_by(|left, right| left.path.cmp(&right.path));
    out
}

/// Errors and warnings clash on the same line; info and hint do not.
fn severity_class(severity: Severity) -> u8 {
    match severity {
        Severity::Error => 0,
        Severity::Warning => 1,
        Severity::Info | Severity::Hint => 2,
    }
}

/// Errors javac reports on lines where ECJ reported no error: exactly the
/// gaps that jdtls misses.
///
/// This is what a *complementary* publication pushes as its own producer: the
/// Problems list shows the union of every producer, so publishing only the
/// lines ECJ stayed silent on fills the hole without duplicating anything.
/// Lines ECJ already calls an error are left to jdtls (its wording is the one
/// the user has been reading all along), and a line ECJ calls a warning while
/// javac calls it fatal *is* a gap worth surfacing.
pub fn javac_gaps(javac_files: &[FileDiagnostics], ecl: &[FileDiagnostics]) -> Vec<FileDiagnostics> {
    let ecl_errors: HashMap<&Path, std::collections::HashSet<u32>> = ecl
        .iter()
        .map(|file| {
            let lines =
                file.items.iter().filter(|item| item.severity == Severity::Error).map(|item| item.range.start.line);
            (file.path.as_path(), lines.collect())
        })
        .collect();
    let mut out = Vec::new();
    for file in javac_files {
        let Some(known) = ecl_errors.get(file.path.as_path()) else {
            // ECJ has no opinion on this file at all; publishing javac's view
            // would duplicate whatever ECJ says once it catches up.
            continue;
        };
        let items: Vec<Diagnostic> = file
            .items
            .iter()
            .filter(|item| item.severity == Severity::Error && !known.contains(&item.range.start.line))
            .cloned()
            .collect();
        if !items.is_empty() {
            out.push(FileDiagnostics { path: file.path.clone(), items });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ide_core::{Pos, Range};

    fn diag(line: u32, severity: Severity, message: &str) -> Diagnostic {
        Diagnostic {
            range: Range::point(Pos::new(line, 0)),
            severity,
            message: message.to_string(),
            source: None,
            code: None,
            unnecessary: false,
            deprecated: false,
            server: None,
        }
    }

    fn file(path: &str, items: Vec<Diagnostic>) -> FileDiagnostics {
        FileDiagnostics { path: PathBuf::from(path), items }
    }

    fn err(line: u32, message: &str) -> Diagnostic {
        diag(line, Severity::Error, message)
    }

    fn warn(line: u32, message: &str) -> Diagnostic {
        diag(line, Severity::Warning, message)
    }

    #[test]
    fn identical_errors_agree_completely() {
        let javac = vec![file("src/A.java", vec![err(3, "boom"), err(9, "bang")])];
        let ecl = vec![file("src/A.java", vec![err(3, "boom"), err(9, "bang")])];
        let report = compare(&javac, &ecl);
        assert_eq!(report.files_compared, 1);
        assert_eq!(report.matched, 2);
        assert_eq!(report.total(), 2);
        assert!((report.agreement - 1.0).abs() < f32::EPSILON);
        assert!(!is_suspect(&report));
    }

    #[test]
    fn ecj_errors_javac_does_not_see_are_a_split() {
        let javac = vec![file("src/A.java", vec![])];
        let ecl = vec![file("src/A.java", vec![err(3, "cannot resolve"), err(9, "cannot resolve")])];
        let report = compare(&javac, &ecl);
        assert_eq!(report.ecl_only, 2);
        assert_eq!(report.agreement, 0.0);
        assert!(is_suspect(&report), "{}", report.summary());
        assert_eq!(report.samples.len(), 2);
        assert!(report.samples[0].javac.is_none());
    }

    #[test]
    fn javac_errors_ecj_does_not_see_are_a_split() {
        let javac = vec![file("src/A.java", vec![err(3, "cannot find symbol")])];
        let ecl = vec![file("src/A.java", vec![])];
        let report = compare(&javac, &ecl);
        assert_eq!(report.javac_only, 1);
        assert!(is_suspect(&report));
        assert!(report.samples[0].ecl.is_none());
    }

    #[test]
    fn a_file_only_ecj_published_for_is_not_compared() {
        let javac = vec![file("src/A.java", vec![err(3, "boom")])];
        let ecl = vec![file("src/B.java", vec![err(3, "boom")])];
        let report = compare(&javac, &ecl);
        assert_eq!(report.files_compared, 0);
        assert_eq!(report.total(), 0);
        assert!(!is_suspect(&report), "jdtls warming up is not corruption");
        assert_eq!(report.summary(), "no overlapping files to compare");
    }

    #[test]
    fn mixed_agreement_below_half_is_suspect() {
        let javac = vec![file("src/A.java", vec![err(1, "x"), err(2, "y"), err(3, "z")])];
        let ecl = vec![file("src/A.java", vec![err(1, "x"), warn(2, "y"), err(4, "q")])];
        let report = compare(&javac, &ecl);
        assert_eq!(report.matched, 1);
        assert_eq!(report.javac_only, 1, "line 3 has no ECJ error");
        assert_eq!(report.ecl_only, 1, "line 4 has no javac error");
        assert_eq!(report.severity_mismatch, 1, "line 2: error on one side, warning on the other");
        assert_eq!(report.total(), 4);
        assert_eq!(report.agreement, 0.25);
        assert!(is_suspect(&report));
    }

    #[test]
    fn warnings_alone_never_make_a_module_suspect() {
        let javac = vec![file("src/A.java", vec![warn(3, "[rawtypes] List")])];
        let ecl = vec![file("src/A.java", vec![warn(3, "raw type")])];
        let report = compare(&javac, &ecl);
        assert_eq!(report.total(), 0);
        assert_eq!(report.agreement, 1.0);
        assert!(!is_suspect(&report));
    }

    #[test]
    fn merge_keeps_javac_errors_and_adds_ecl_only_lines() {
        let javac = vec![file("src/A.java", vec![err(3, "javac: cannot find symbol"), warn(8, "javac warning")])];
        let ecl = vec![file(
            "src/A.java",
            vec![err(3, "ECJ: cannot resolve"), err(11, "ECJ only"), warn(8, "ECJ duplicate warning")],
        )];
        let merged = merge(&javac, &ecl);
        assert_eq!(merged.len(), 1);
        let items = &merged[0].items;
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(items[0].message, "javac: cannot find symbol", "javac owns the clash");
        assert_eq!(items[1].message, "javac warning");
        assert_eq!(items[2].message, "ECJ only");
        // Sorted by position for a stable Problems list.
        assert_eq!(items[2].range.start.line, 11);
    }

    #[test]
    fn merge_keeps_files_each_side_alone_knows() {
        let javac = vec![file("src/A.java", vec![err(1, "javac")])];
        let ecl = vec![file("src/B.java", vec![err(1, "ecj")])];
        let merged = merge(&javac, &ecl);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].path, PathBuf::from("src/A.java"));
        assert_eq!(merged[1].path, PathBuf::from("src/B.java"));
    }

    #[test]
    fn javac_gaps_only_carry_lines_ecj_stayed_silent_on() {
        let javac = vec![file(
            "src/A.java",
            vec![
                err(1, "agreed"),
                err(5, "ecj missed this"),
                err(7, "ecj made this a warning"),
                warn(3, "javac warning"),
            ],
        )];
        let ecl = vec![file("src/A.java", vec![err(1, "agreed"), warn(7, "ecj says warning")])];
        let gaps = javac_gaps(&javac, &ecl);
        assert_eq!(gaps.len(), 1);
        let items = &gaps[0].items;
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0].range.start.line, 5);
        assert_eq!(items[1].range.start.line, 7);
        assert!(items.iter().all(|item| item.severity == Severity::Error), "warnings are never gaps");
    }

    #[test]
    fn javac_gaps_skip_files_jdtls_never_published() {
        let javac = vec![file("src/A.java", vec![err(3, "boom")])];
        let gaps = javac_gaps(&javac, &[]);
        assert!(gaps.is_empty(), "no ECJ opinion means no baseline to call it a gap");
    }
}
