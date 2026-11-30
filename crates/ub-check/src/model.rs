use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use ub_runtime::FileStamp;

/// Quality-gate checking directions supported by `ub-check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckDirection {
    Guard,
    Deps,
    Contract,
}

impl CheckDirection {
    pub const ALL: [Self; 3] = [Self::Guard, Self::Deps, Self::Contract];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Guard => "guard",
            Self::Deps => "deps",
            Self::Contract => "contract",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "guard" => Some(Self::Guard),
            "deps" => Some(Self::Deps),
            "contract" => Some(Self::Contract),
            _ => None,
        }
    }
}

/// Execution mode for a check run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RunMode {
    Incremental { base: Option<String> },
    Full,
}

/// Finding severity ordered from highest impact to lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

/// Single diagnostic produced by any `ub-check` direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub direction: CheckDirection,
    pub rule: String,
    pub severity: Severity,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<String>,
}

/// Per-direction scan tally and skip metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectionSummary {
    pub ran: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    pub files_scanned: usize,
    pub errors: usize,
    pub warnings: usize,
    pub infos: usize,
}

/// Top-level run summary attached to `CheckReport`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportSummary {
    pub total_errors: usize,
    pub total_warnings: usize,
    pub total_infos: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub elapsed_ms: u128,
    pub passed: bool,
    pub by_direction: BTreeMap<String, DirectionSummary>,
}

/// Versioned `v1` JSON report contract emitted by `ub-check --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub version: u32,
    pub tool: String,
    pub mode: RunMode,
    pub summary: ReportSummary,
    pub findings: Vec<Finding>,
}

impl CheckReport {
    pub fn new(mode: RunMode) -> Self {
        let mut by_direction = BTreeMap::new();
        for dir in CheckDirection::ALL {
            by_direction.insert(dir.as_str().to_string(), DirectionSummary::default());
        }
        Self {
            version: 1,
            tool: "ub-check".to_string(),
            mode,
            summary: ReportSummary {
                by_direction,
                ..ReportSummary::default()
            },
            findings: Vec::new(),
        }
    }

    pub fn compute_passed(&self, strict: bool) -> bool {
        self.summary.total_errors == 0 && (!strict || self.summary.total_warnings == 0)
    }

    /// Sort findings deterministically, tally per-direction counts, and set `passed`.
    pub fn finalize(&mut self, strict: bool, elapsed_ms: u128) {
        self.findings.sort_by(|a, b| {
            a.direction
                .cmp(&b.direction)
                .then_with(|| a.severity.cmp(&b.severity))
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.rule.cmp(&b.rule))
                .then_with(|| a.message.cmp(&b.message))
        });

        for summary in self.summary.by_direction.values_mut() {
            summary.errors = 0;
            summary.warnings = 0;
            summary.infos = 0;
        }
        let mut total_errors = 0usize;
        let mut total_warnings = 0usize;
        let mut total_infos = 0usize;

        for finding in &self.findings {
            let entry = self
                .summary
                .by_direction
                .entry(finding.direction.as_str().to_string())
                .or_default();
            match finding.severity {
                Severity::Error => {
                    entry.errors += 1;
                    total_errors += 1;
                }
                Severity::Warning => {
                    entry.warnings += 1;
                    total_warnings += 1;
                }
                Severity::Info => {
                    entry.infos += 1;
                    total_infos += 1;
                }
            }
        }

        self.summary.total_errors = total_errors;
        self.summary.total_warnings = total_warnings;
        self.summary.total_infos = total_infos;
        self.summary.elapsed_ms = elapsed_ms;
        self.summary.passed = self.compute_passed(strict);
    }
}

/// Unresolved import specifier extracted from a source file AST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawImport {
    pub specifier: String,
    pub line: usize,
    pub is_type_only: bool,
    pub is_mod_decl: bool,
}

/// Language-agnostic classification of an exported top-level symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Interface,
    Trait,
    TypeAlias,
    Const,
    Variable,
    Protocol,
    Module,
}

impl SymbolKind {
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Function => 0,
            Self::Method => 1,
            Self::Class => 2,
            Self::Struct => 3,
            Self::Enum => 4,
            Self::Interface => 5,
            Self::Trait => 6,
            Self::TypeAlias => 7,
            Self::Const => 8,
            Self::Variable => 9,
            Self::Protocol => 10,
            Self::Module => 11,
        }
    }

    pub fn from_u8(raw: u8) -> Option<Self> {
        Some(match raw {
            0 => Self::Function,
            1 => Self::Method,
            2 => Self::Class,
            3 => Self::Struct,
            4 => Self::Enum,
            5 => Self::Interface,
            6 => Self::Trait,
            7 => Self::TypeAlias,
            8 => Self::Const,
            9 => Self::Variable,
            10 => Self::Protocol,
            11 => Self::Module,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Class => "class",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::TypeAlias => "type",
            Self::Const => "const",
            Self::Variable => "var",
            Self::Protocol => "protocol",
            Self::Module => "module",
        }
    }
}

/// Exported declaration metadata stored in the shared repository index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedSymbol {
    pub name: String,
    pub kind: SymbolKind,
    pub line: usize,
    pub arity: Option<usize>,
    pub signature: String,
}

/// Cached per-file import and export metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    pub rel_posix: String,
    pub language: String,
    pub is_test: bool,
    pub stamp: FileStamp,
    pub raw_imports: Vec<RawImport>,
    pub exports: Vec<ExportedSymbol>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalize_tallies_and_strict_mode_work() {
        let mut report = CheckReport::new(RunMode::Incremental { base: None });
        report.findings.push(Finding {
            direction: CheckDirection::Guard,
            rule: "guard.broad_error_swallow".to_string(),
            severity: Severity::Warning,
            file: "src/a.ts".to_string(),
            line: 10,
            end_line: 10,
            message: "broad catch".to_string(),
            related: Vec::new(),
        });
        report.finalize(false, 12);
        assert!(report.summary.passed);
        assert_eq!(report.summary.total_warnings, 1);

        report.finalize(true, 12);
        assert!(!report.summary.passed);
    }
}
