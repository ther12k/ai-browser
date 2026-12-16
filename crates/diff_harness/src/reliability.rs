//! Reliability/demo harness core (ADR-0119, Refs #155).
//!
//! Repeat-run recording with failure classification and
//! no hidden retry: the run function is invoked exactly
//! `runs` times, every outcome is recorded, and a mixed
//! pass/fail sequence is classified flaky and fails.
//! Artifacts are sanitized by construction — only
//! counts, classes, and bounded metrics, never paths,
//! page text, or credential material.
//!
//! Headed-browser and two-agent demo composition remain
//! #155 follow-ups blocked on headed proof (#135/#143);
//! this slice is the headless oracle repeat core.

use serde::Serialize;

use crate::oracle::OracleOutcome;

/// Failure classification for one repeat run. A run is
/// never retried silently: its class is recorded and
/// counts toward the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunClass {
    Pass,
    /// Oracle completed but assertions mismatched.
    Mismatch,
    /// Oracle skipped (no Chromium, not required).
    Skipped,
    /// Oracle errored (launch/required-missing/io).
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunRecord {
    pub run: usize,
    pub class: RunClass,
    pub fixture_count: usize,
    pub worst_case_delta_px: Option<f32>,
    pub semantic_mismatch_count: usize,
    pub network_case_count: usize,
    pub network_mismatch_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReliabilityReport {
    pub runs_requested: usize,
    pub runs_recorded: usize,
    pub pass_count: usize,
    pub mismatch_count: usize,
    pub skipped_count: usize,
    pub error_count: usize,
    /// True when pass and non-pass outcomes mix: the
    /// suite is flaky, which fails even if most runs pass.
    pub flaky: bool,
    pub verdict: String,
    pub records: Vec<RunRecord>,
}

impl ReliabilityReport {
    pub fn passed(&self) -> bool {
        self.verdict == "pass"
    }
}

fn classify(result: &Result<OracleOutcome, String>, run: usize) -> RunRecord {
    match result {
        Ok(outcome) => {
            let summary = outcome.summary();
            let class = match outcome {
                OracleOutcome::Skipped { .. } => RunClass::Skipped,
                OracleOutcome::Completed { .. } => {
                    if summary.passed() {
                        RunClass::Pass
                    } else if summary.fixtures.iter().any(|f| f.verdict == "error")
                        || summary.network_cases.iter().any(|c| c.verdict == "error")
                    {
                        // Child execution failure (launch/io)
                        // wrapped in a Completed summary is
                        // infrastructure Error, not an
                        // assertion Mismatch. Raw error text
                        // is never exported.
                        RunClass::Error
                    } else {
                        RunClass::Mismatch
                    }
                }
            };
            RunRecord {
                run,
                class,
                fixture_count: summary.fixture_count,
                worst_case_delta_px: summary.worst_case_delta_px,
                semantic_mismatch_count: summary.semantic_mismatch_count,
                network_case_count: summary.network_case_count,
                network_mismatch_count: summary.network_mismatch_count,
            }
        }
        Err(_) => RunRecord {
            run,
            class: RunClass::Error,
            fixture_count: 0,
            worst_case_delta_px: None,
            semantic_mismatch_count: 0,
            network_case_count: 0,
            network_mismatch_count: 0,
        },
    }
}

/// Run `run_fn` exactly `runs` times — no retry, no
/// early exit — and record every outcome. `runs == 0`
/// is a failing empty report, never a silent pass.
pub fn run_reliability<F>(runs: usize, mut run_fn: F) -> ReliabilityReport
where
    F: FnMut() -> Result<OracleOutcome, String>,
{
    let mut records = Vec::with_capacity(runs.min(1024));
    for run in 1..=runs {
        records.push(classify(&run_fn(), run));
    }
    let count = |class: RunClass| records.iter().filter(|r| r.class == class).count();
    let pass_count = count(RunClass::Pass);
    let flaky = pass_count > 0 && pass_count < records.len();
    let verdict = if runs > 0 && pass_count == runs {
        "pass"
    } else if runs > 0 && count(RunClass::Skipped) == runs {
        "skipped"
    } else {
        "fail"
    };
    ReliabilityReport {
        runs_requested: runs,
        runs_recorded: records.len(),
        pass_count,
        mismatch_count: count(RunClass::Mismatch),
        skipped_count: count(RunClass::Skipped),
        error_count: count(RunClass::Error),
        flaky,
        verdict: verdict.to_string(),
        records,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::{OracleSummary, ORACLE_THRESHOLD_PX};
    use std::cell::Cell;

    fn outcome(verdict: &str) -> OracleOutcome {
        let summary = OracleSummary {
            oracle: "chromium".to_string(),
            fixture_count: 16,
            threshold_px: ORACLE_THRESHOLD_PX,
            worst_case_delta_px: Some(1.0),
            mean_of_fixture_mean_per_side_delta_px: Some(0.1),
            excepted_count: 0,
            semantic_mismatch_count: 0,
            network_case_count: 11,
            network_mismatch_count: 0,
            verdict: verdict.to_string(),
            fixtures: Vec::new(),
            network_cases: Vec::new(),
        };
        if verdict == "skipped" {
            OracleOutcome::Skipped {
                reason: "no chromium".to_string(),
                summary,
            }
        } else {
            OracleOutcome::Completed { summary }
        }
    }

    #[test]
    fn all_pass_runs_pass_and_are_recorded() {
        let report = run_reliability(10, || Ok(outcome("pass")));
        assert!(report.passed());
        assert_eq!(report.runs_recorded, 10);
        assert_eq!(report.pass_count, 10);
        assert!(!report.flaky);
    }

    #[test]
    fn mixed_outcomes_are_flaky_and_fail_without_retry() {
        let calls = Cell::new(0);
        let report = run_reliability(4, || {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                Ok(outcome("fail"))
            } else {
                Ok(outcome("pass"))
            }
        });
        // Exactly the requested invocations: a failure is
        // recorded, never retried silently.
        assert_eq!(calls.get(), 4);
        assert!(report.flaky);
        assert_eq!(report.verdict, "fail");
        assert_eq!(report.mismatch_count, 1);
        assert_eq!(report.records[1].class, RunClass::Mismatch);
    }

    #[test]
    fn errors_and_skips_are_classified_not_retried() {
        let calls = Cell::new(0);
        let report = run_reliability(3, || {
            calls.set(calls.get() + 1);
            Err("launch failed /home/secret synthetic-pass".to_string())
        });
        assert_eq!(calls.get(), 3);
        assert_eq!(report.error_count, 3);
        assert_eq!(report.verdict, "fail");
        // Sanitized artifact: error text never recorded.
        let json = serde_json::to_string(&report).expect("serializes");
        assert!(!json.contains("synthetic-pass"));
        assert!(!json.contains("/home/"));

        let skipped = run_reliability(2, || Ok(outcome("skipped")));
        assert_eq!(skipped.verdict, "skipped");
        assert!(!skipped.passed());
    }

    #[test]
    fn child_execution_error_is_error_not_mismatch() {
        let mut completed = outcome("fail");
        if let OracleOutcome::Completed { summary } = &mut completed {
            summary
                .network_cases
                .push(crate::network_oracle::NetworkCaseScorecard {
                    case: "plain_document".to_string(),
                    expected_divergence: false,
                    ours_primary: Vec::new(),
                    ours_secondary: Vec::new(),
                    chromium_primary: Vec::new(),
                    chromium_secondary: Vec::new(),
                    verdict: "error".to_string(),
                    error: Some("launch failed synthetic-pass".to_string()),
                });
        }
        let report = run_reliability(1, || Ok(completed.clone()));
        assert_eq!(report.records[0].class, RunClass::Error);
        assert_eq!(report.error_count, 1);
        assert_eq!(report.mismatch_count, 0);
        let json = serde_json::to_string(&report).expect("serializes");
        assert!(!json.contains("synthetic-pass"));
    }

    #[test]
    fn fixture_child_execution_error_is_error_not_mismatch() {
        let mut completed = outcome("fail");
        if let OracleOutcome::Completed { summary } = &mut completed {
            summary.fixtures.push(crate::oracle::FixtureScorecard {
                fixture: "centered_card".to_string(),
                viewport_width: 1280,
                viewport_height: 720,
                elements: 0,
                threshold_px: ORACLE_THRESHOLD_PX,
                max_delta_px: None,
                mean_per_side_delta_px: None,
                worst: None,
                excepted: Vec::new(),
                semantic_elements: 0,
                semantic_mismatch_count: 0,
                semantic_mismatches: Vec::new(),
                pixel_screenshot_bytes: None,
                pixel_nonblank: None,
                font_verified: None,
                ssim: None,
                verdict: "error".to_string(),
                error: Some("launch failed synthetic-pass".to_string()),
            });
        }
        let report = run_reliability(1, || Ok(completed.clone()));
        assert_eq!(report.records[0].class, RunClass::Error);
        assert_eq!(report.mismatch_count, 0);
    }

    #[test]
    fn zero_runs_is_fail_never_silent_pass() {
        let report = run_reliability(0, || Ok(outcome("pass")));
        assert_eq!(report.verdict, "fail");
        assert_eq!(report.runs_recorded, 0);
    }
}
