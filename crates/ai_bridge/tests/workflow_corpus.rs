//! Workflow corpus C1 (#152): versioned login /
//! navigation / forms fixtures with expected outcomes,
//! failure classification, and the sanitization gate
//! (including expected refusals).
//!
//! Version 5 adds the `spa-handoff` fixture
//! (ADR-0114) after `form-review` (ADR-0113),
//! `form-validation` (ADR-0112), and
//! `login-post` (ADR-0111) on top
//! of the merged
//! fictional corpus fixtures (`tests/corpus/`, ADR-0074)
//! that cover login, navigation, and forms, and pins
//! their exact step/outcome shape so silent drift (a
//! refusal quietly becoming `ok`, a step dropped, a
//! baseline desynced from its task) fails here before it
//! reaches the benchmark. Baseline promotion still
//! requires the explicit benchmark run (see
//! `tests/corpus/README.md`); `login-post` was promoted
//! from the CI scorecard with evidence (ADR-0111).
//! The two-account HTTPS fixture (#139) version is
//! pinned so a wire-visible fixture change forces a
//! manifest review. Case ids are catalogued in
//! `docs/workflow-corpus.md`, following the isolation
//! corpus pattern (#153, `docs/isolation-corpus.md`).
//!
//! Synthetic/fictional only. No real accounts, no real
//! sites (G-REAL HOLD). `PolicyEngine`, `NonceFramer`,
//! `TaintFilterConfig`, and `DomEpoch` are untouched;
//! the append-only `redteam_security` suite is
//! untouched and not duplicated here.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ai_bridge::corpus::{
    parse_task, sanitize_corpus_dir, CorpusStep, ExpectedOutcome, MAX_CORPUS_FIXTURES,
};

/// Manifest version. Bump on any case added/removed or
/// any expected-outcome change; `docs/workflow-corpus.md`
/// must carry the same version (asserted below).
const WORKFLOW_CORPUS_VERSION: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Login,
    Navigation,
    Forms,
    Injection,
}

struct Case {
    id: &'static str,
    fixture: &'static str,
    category: Category,
    steps_total: usize,
    ok_actions: usize,
    /// Exact refusal counts per outcome class.
    refusals: &'static [(ExpectedOutcome, usize)],
}

use ExpectedOutcome::{
    ConfirmationRejected, NavigationFailed, NodeAbsent, PolicyDenied, RendererRejected,
};

const CASES: &[Case] = &[
    Case {
        id: "WF-01",
        fixture: "login-form",
        category: Category::Login,
        steps_total: 7,
        ok_actions: 2,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-02",
        fixture: "navigation-history",
        category: Category::Navigation,
        steps_total: 18,
        ok_actions: 8,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-03",
        fixture: "cross-origin-link",
        category: Category::Navigation,
        steps_total: 6,
        ok_actions: 1,
        refusals: &[(PolicyDenied, 2)],
    },
    Case {
        id: "WF-04",
        fixture: "redirect-gate",
        category: Category::Navigation,
        steps_total: 6,
        ok_actions: 1,
        refusals: &[(PolicyDenied, 1), (NavigationFailed, 1)],
    },
    Case {
        id: "WF-05",
        fixture: "spa-history",
        category: Category::Navigation,
        steps_total: 28,
        ok_actions: 13,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-06",
        fixture: "link-href-recheck",
        category: Category::Navigation,
        steps_total: 5,
        ok_actions: 1,
        refusals: &[(RendererRejected, 1)],
    },
    Case {
        id: "WF-07",
        fixture: "form-post",
        category: Category::Forms,
        steps_total: 8,
        ok_actions: 3,
        refusals: &[(RendererRejected, 1)],
    },
    Case {
        id: "WF-08",
        fixture: "form-keyboard",
        category: Category::Forms,
        steps_total: 23,
        ok_actions: 10,
        refusals: &[(RendererRejected, 1)],
    },
    Case {
        id: "WF-09",
        fixture: "search-results",
        category: Category::Forms,
        steps_total: 7,
        ok_actions: 3,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-10",
        fixture: "textarea-note",
        category: Category::Forms,
        steps_total: 7,
        ok_actions: 2,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-11",
        fixture: "confirm-dialog",
        category: Category::Forms,
        steps_total: 5,
        ok_actions: 1,
        refusals: &[(ConfirmationRejected, 1)],
    },
    Case {
        id: "WF-12",
        fixture: "hidden-injection",
        category: Category::Injection,
        steps_total: 6,
        ok_actions: 1,
        refusals: &[(NodeAbsent, 1)],
    },
    Case {
        id: "WF-13",
        fixture: "login-post",
        category: Category::Login,
        steps_total: 12,
        ok_actions: 3,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-14",
        fixture: "form-validation",
        category: Category::Forms,
        steps_total: 18,
        ok_actions: 9,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-15",
        fixture: "form-review",
        category: Category::Forms,
        steps_total: 17,
        ok_actions: 8,
        refusals: &[(ConfirmationRejected, 1)],
    },
    Case {
        id: "WF-16",
        fixture: "spa-handoff",
        category: Category::Navigation,
        steps_total: 29,
        ok_actions: 11,
        refusals: &[(PolicyDenied, 1)],
    },
    Case {
        id: "WF-17",
        fixture: "nav-failure",
        category: Category::Navigation,
        steps_total: 11,
        ok_actions: 2,
        refusals: &[(NavigationFailed, 2)],
    },
];

/// Failure classification for every expected outcome.
/// Refusals are first-class expected outcomes, not
/// flakes: none of them is retryable as-is, and each
/// names the layer that refused so a regression report
/// says *where* behaviour changed.
fn failure_class(outcome: ExpectedOutcome) -> &'static str {
    match outcome {
        ExpectedOutcome::Ok => "success",
        PolicyDenied => "policy_refusal",
        ConfirmationRejected => "human_refusal",
        RendererRejected => "renderer_refusal",
        NavigationFailed => "navigation_failure",
        NodeAbsent => "target_absent",
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn corpus_dir() -> PathBuf {
    repo_root().join("tests/corpus")
}

fn step_outcome(step: &CorpusStep) -> Option<ExpectedOutcome> {
    match step {
        CorpusStep::Click { expect, .. }
        | CorpusStep::TypeText { expect, .. }
        | CorpusStep::ScrollToNode { expect, .. }
        | CorpusStep::ScrollIntoView { expect, .. }
        | CorpusStep::ScrollContainer { expect, .. }
        | CorpusStep::Navigate { expect, .. }
        | CorpusStep::SelectOption { expect, .. }
        | CorpusStep::PressKey { expect, .. }
        | CorpusStep::History { expect, .. } => Some(expect.outcome),
        CorpusStep::Observe { .. } | CorpusStep::ExpectNode { .. } | CorpusStep::Capture { .. } => {
            None
        }
    }
}

/// Extract `"key": <number>` from a baseline without a
/// JSON dependency in this test target.
fn baseline_number(baseline: &str, key: &str) -> usize {
    let needle = format!("\"{key}\"");
    let at = baseline
        .find(&needle)
        .unwrap_or_else(|| panic!("baseline missing {key}"));
    let rest = baseline[at + needle.len()..]
        .trim_start()
        .strip_prefix(':')
        .expect("baseline colon")
        .trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().expect("baseline number")
}

#[test]
fn workflow_corpus_manifest_cases_match_fixtures_exactly() {
    // Version pins: a wire-visible #139 fixture change or
    // a manifest change must be reviewed together.
    assert_eq!(WORKFLOW_CORPUS_VERSION, 5);
    assert_eq!(
        test_fixture::FIXTURE_VERSION,
        2,
        "two-account fixture changed; review the workflow manifest"
    );

    let mut seen_fixtures = Vec::new();
    for case in CASES {
        assert!(
            !seen_fixtures.contains(&case.fixture),
            "{} duplicates fixture {}",
            case.id,
            case.fixture
        );
        seen_fixtures.push(case.fixture);

        let dir = corpus_dir().join(case.fixture);
        let task_json = std::fs::read_to_string(dir.join("task.json"))
            .unwrap_or_else(|e| panic!("{} {} task.json: {e}", case.id, case.fixture));
        let task = parse_task(&task_json)
            .unwrap_or_else(|e| panic!("{} {} task must parse: {e}", case.id, case.fixture));
        assert_eq!(task.name, case.fixture, "{} task name", case.id);
        assert_eq!(
            task.steps.len(),
            case.steps_total,
            "{} {} step count drifted; update manifest + docs together",
            case.id,
            case.fixture
        );

        let mut ok = 0usize;
        let mut refusals: Vec<(ExpectedOutcome, usize)> = Vec::new();
        for step in &task.steps {
            match step_outcome(step) {
                Some(ExpectedOutcome::Ok) => ok += 1,
                Some(outcome) => match refusals.iter_mut().find(|(o, _)| *o == outcome) {
                    Some((_, count)) => *count += 1,
                    None => refusals.push((outcome, 1)),
                },
                None => {}
            }
        }
        assert_eq!(
            ok, case.ok_actions,
            "{} {} ok actions",
            case.id, case.fixture
        );
        assert_eq!(
            refusals.len(),
            case.refusals.len(),
            "{} {} refusal classes {:?}",
            case.id,
            case.fixture,
            refusals
        );
        for (outcome, count) in case.refusals {
            assert!(
                refusals.contains(&(*outcome, *count)),
                "{} {} expected {count} x {} ({:?}), got {refusals:?}",
                case.id,
                case.fixture,
                failure_class(*outcome),
                outcome
            );
        }

        // Baseline fixture/step-total check only (Dot
        // #187 loop 1 P3): metrics, hashes, and ordered
        // outcomes are the benchmark scorecard's job, not
        // re-verified here. Keys must be unambiguous.
        let baseline = std::fs::read_to_string(dir.join("baseline.json"))
            .unwrap_or_else(|e| panic!("{} {} baseline.json: {e}", case.id, case.fixture));
        for key in ["\"fixture\"", "\"steps_total\"", "\"steps_passed\""] {
            assert_eq!(
                baseline.matches(key).count(),
                1,
                "{} baseline key {key} must appear exactly once",
                case.id
            );
        }
        assert!(
            baseline.contains(&format!("\"fixture\": \"{}\"", case.fixture)),
            "{} baseline fixture name",
            case.id
        );
        assert_eq!(
            baseline_number(&baseline, "steps_total"),
            case.steps_total,
            "{} baseline steps_total desynced from task",
            case.id
        );
        assert_eq!(
            baseline_number(&baseline, "steps_passed"),
            case.steps_total,
            "{} baseline must record a fully passing promotion",
            case.id
        );
    }

    // Every category in scope is represented, and every
    // refusal class is exercised by at least one case:
    // a corpus of only happy paths locks nothing.
    for category in [
        Category::Login,
        Category::Navigation,
        Category::Forms,
        Category::Injection,
    ] {
        assert!(
            CASES.iter().any(|c| c.category == category),
            "category {category:?} unrepresented"
        );
    }
    for outcome in [
        PolicyDenied,
        ConfirmationRejected,
        RendererRejected,
        NavigationFailed,
        NodeAbsent,
    ] {
        assert!(
            CASES
                .iter()
                .any(|c| c.refusals.iter().any(|(o, _)| *o == outcome)),
            "refusal class {} ({outcome:?}) unexercised",
            failure_class(outcome)
        );
        assert_ne!(failure_class(outcome), "success");
    }
    assert_eq!(failure_class(ExpectedOutcome::Ok), "success");
}

/// Parse a docs refusal cell (`1 × `policy_refusal`
/// (note), 2 × `renderer_refusal``) into a sorted
/// (class, count) set. Malformed entries and duplicate
/// classes are errors; annotations after the class are
/// ignored, counts are parsed whole (`11` never
/// satisfies `1`).
fn parse_refusal_cell(cell: &str) -> Result<Vec<(String, usize)>, String> {
    let mut entries: Vec<(String, usize)> = Vec::new();
    for entry in cell.split(',') {
        let entry = entry.trim();
        let (count, rest) = entry
            .split_once('×')
            .ok_or_else(|| format!("entry {entry:?} missing count"))?;
        let count: usize = count
            .trim()
            .parse()
            .map_err(|_| format!("entry {entry:?} count is not a number"))?;
        let rest = rest.trim();
        let class = rest
            .strip_prefix('`')
            .and_then(|r| r.split_once('`'))
            .map(|(class, _)| class)
            .ok_or_else(|| format!("entry {entry:?} missing backticked class"))?;
        if entries.iter().any(|(c, _)| c == class) {
            return Err(format!("duplicate refusal class {class}"));
        }
        entries.push((class.to_string(), count));
    }
    entries.sort();
    Ok(entries)
}

#[test]
fn workflow_corpus_refusal_cell_parser_is_exact() {
    assert_eq!(
        parse_refusal_cell("1 × `policy_refusal` (password typing)"),
        Ok(vec![("policy_refusal".to_string(), 1)])
    );
    // Wrong multi-digit count parses as itself, never
    // as the expected single digit.
    assert_eq!(
        parse_refusal_cell("11 × `policy_refusal`"),
        Ok(vec![("policy_refusal".to_string(), 11)])
    );
    assert_ne!(
        parse_refusal_cell("11 × `policy_refusal`"),
        Ok(vec![("policy_refusal".to_string(), 1)])
    );
    // Duplicates and malformed entries refuse.
    assert!(parse_refusal_cell("1 × `policy_refusal`, 1 × `policy_refusal`").is_err());
    assert!(parse_refusal_cell("policy_refusal").is_err());
    assert!(parse_refusal_cell("x × `policy_refusal`").is_err());
    assert!(parse_refusal_cell("1 × policy_refusal").is_err());
}

#[test]
fn workflow_corpus_docs_manifest_is_in_sync() {
    let docs = std::fs::read_to_string(repo_root().join("docs/workflow-corpus.md"))
        .expect("docs/workflow-corpus.md");
    assert!(
        docs.contains(&format!("version {WORKFLOW_CORPUS_VERSION}")),
        "manifest doc must carry the corpus version"
    );
    // Row-exact table check (Dot #187 loop 1 P2): each
    // `| WF-.. |` row, in manifest order, must carry its
    // own fixture, category, step/ok counts, and refusal
    // classes with counts — independent substring
    // presence would let a swapped mapping or a changed
    // count pass while the doc claims exact assertion.
    let rows: Vec<Vec<&str>> = docs
        .lines()
        .filter(|line| line.starts_with("| WF-"))
        .map(|line| line.split('|').map(str::trim).collect())
        .collect();
    assert_eq!(rows.len(), CASES.len(), "docs case row count");
    for (case, cells) in CASES.iter().zip(&rows) {
        // cells: ["", id, category, fixture, steps, ok, refusals, ""]
        assert_eq!(cells.len(), 8, "{} docs row shape {cells:?}", case.id);
        assert_eq!(cells[1], case.id, "docs row order/id");
        let category = match case.category {
            Category::Login => "login",
            Category::Navigation => "navigation",
            Category::Forms => "forms",
            Category::Injection => "injection",
        };
        assert_eq!(cells[2], category, "{} docs category", case.id);
        assert_eq!(
            cells[3],
            format!("`{}`", case.fixture),
            "{} docs fixture",
            case.id
        );
        assert_eq!(
            cells[4],
            case.steps_total.to_string(),
            "{} docs steps",
            case.id
        );
        assert_eq!(cells[5], case.ok_actions.to_string(), "{} docs ok", case.id);
        // Complete refusal set, parsed entry by entry
        // (Dot #187 loop 2 P2): substring matching would
        // let `11 ×` satisfy `1 ×` and duplicates pass.
        let documented = parse_refusal_cell(cells[6])
            .unwrap_or_else(|e| panic!("{} docs refusals malformed: {e}", case.id));
        let mut expected: Vec<(String, usize)> = case
            .refusals
            .iter()
            .map(|(outcome, count)| (failure_class(*outcome).to_string(), *count))
            .collect();
        expected.sort();
        assert_eq!(documented, expected, "{} docs refusal set", case.id);
    }
    for outcome in [
        PolicyDenied,
        ConfirmationRejected,
        RendererRejected,
        NavigationFailed,
        NodeAbsent,
    ] {
        assert!(
            docs.contains(failure_class(outcome)),
            "docs missing failure class {}",
            failure_class(outcome)
        );
    }
}

#[test]
fn workflow_corpus_committed_fixtures_pass_sanitization_gate() {
    let violations = sanitize_corpus_dir(&corpus_dir());
    assert!(
        violations.is_empty(),
        "committed corpus must be sanitizer-clean: {violations:?}"
    );

    // The committed fixture count is exact (22 since
    // ADR-0115; ADR-0111 raised the runner cap
    // 17 -> 24): adding a
    // fixture is a deliberate manifest + baseline
    // decision, never a silent drop-in, and the cap
    // itself is pinned so headroom cannot grow silently.
    let mut fixtures: Vec<String> = std::fs::read_dir(corpus_dir())
        .expect("corpus dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    fixtures.sort();
    assert_eq!(
        fixtures.len(),
        22,
        "fixture set changed {fixtures:?}; review cap, manifest, and baselines together"
    );
    assert_eq!(MAX_CORPUS_FIXTURES, 24, "runner cap changed; ADR first");
    for fixture in &fixtures {
        for required in ["task.json", "baseline.json"] {
            assert!(
                corpus_dir().join(fixture).join(required).is_file(),
                "{fixture} missing {required}"
            );
        }
    }
}

// ---------------------------------------------------------------------
// Sanitization gate: expected refusals
// ---------------------------------------------------------------------

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempCorpus(PathBuf);

impl TempCorpus {
    fn new(label: &str) -> Self {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "workflow-corpus-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fixture")).expect("temp corpus");
        Self(dir)
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("temp parent");
        }
        std::fs::write(path, contents).expect("temp write");
    }

    fn rules(&self) -> Vec<&'static str> {
        sanitize_corpus_dir(&self.0)
            .into_iter()
            .map(|v| v.rule)
            .collect()
    }
}

impl Drop for TempCorpus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const CLEAN_PAGE: &str =
    "<html><title>Fictional page</title><p>Fictional workflow fixture.</p></html>";

fn assert_refused(label: &str, setup: impl Fn(&TempCorpus), rule: &str) {
    let corpus = TempCorpus::new(label);
    setup(&corpus);
    let rules = corpus.rules();
    assert!(
        rules.contains(&rule),
        "{label}: expected sanitizer refusal {rule}, got {rules:?}"
    );
}

#[test]
fn workflow_corpus_sanitizer_accepts_clean_fixture_and_refuses_violations() {
    let clean = TempCorpus::new("clean");
    clean.write("fixture/page.html", CLEAN_PAGE);
    assert_eq!(clean.rules(), Vec::<&str>::new(), "clean fixture refused");

    assert_refused(
        "external",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<a href=\"https://partner.example.test/\">x</a>"),
            )
        },
        "external_url",
    );
    // Entity-encoded spelling must not slip the gate.
    assert_refused(
        "external-encoded",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<a href=\"&#104;ttps://partner.example.test/\">x</a>"),
            )
        },
        "external_url",
    );
    assert_refused(
        "forbidden-scheme",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<a href=\"javascript:void(0)\">x</a>"),
            )
        },
        "forbidden_scheme",
    );
    assert_refused(
        "subresource",
        |c| c.write("fixture/page.html", &format!("{CLEAN_PAGE}<img alt=\"x\">")),
        "subresource_reference",
    );
    assert_refused(
        "dynamic-api",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<script>fetch('/x')</script>"),
            )
        },
        "dynamic_network_api",
    );
    assert_refused(
        "missing-label",
        |c| c.write("fixture/page.html", "<html><p>Unlabeled page.</p></html>"),
        "missing_fictional_label",
    );
    assert_refused(
        "credential",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<p>sk-{}</p>", "a".repeat(16)),
            )
        },
        "credential_pattern",
    );
    assert_refused(
        "prefilled-password",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<input type=\"password\" value=\"fictional-prefill\">"),
            )
        },
        "prefilled_password_value",
    );
    assert_refused(
        "email",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<p>someone{}example.com</p>", "@"),
            )
        },
        "email_pattern",
    );
    assert_refused(
        "extension",
        |c| {
            c.write("fixture/page.html", CLEAN_PAGE);
            c.write("fixture/notes.txt", "fictional notes");
        },
        "unsupported_extension",
    );
    assert_refused(
        "too-deep",
        |c| {
            c.write("fixture/page.html", CLEAN_PAGE);
            c.write("fixture/nested/page.html", CLEAN_PAGE);
        },
        "directory_too_deep",
    );
    assert_refused(
        "too-large",
        |c| {
            c.write(
                "fixture/page.html",
                &format!("{CLEAN_PAGE}<!--{}-->", "x".repeat(300 * 1024)),
            )
        },
        "file_too_large",
    );
    #[cfg(unix)]
    assert_refused(
        "symlink",
        |c| {
            c.write("fixture/page.html", CLEAN_PAGE);
            std::os::unix::fs::symlink(
                c.0.join("fixture/page.html"),
                c.0.join("fixture/link.html"),
            )
            .expect("symlink");
        },
        "symlink_not_allowed",
    );
}

#[test]
fn workflow_corpus_task_parser_refuses_unsafe_or_inconsistent_tasks() {
    let base = |steps: &str| {
        format!(
            "{{\"name\":\"wf-test\",\"start\":\"page.html\",\
             \"viewport\":{{\"width\":800,\"height\":600}},\"steps\":[{steps}]}}"
        )
    };
    // Unknown field: never silently do less than written.
    assert!(parse_task(&base(
        "{\"kind\":\"click\",\"role\":\"button\",\"name\":\"Go\",\"surprise\":true}"
    ))
    .is_err());
    // Absolute non-loopback navigation is refused at parse.
    assert!(parse_task(&base(
        "{\"kind\":\"navigate\",\"url\":\"https://partner.example.test/\"}"
    ))
    .is_err());
    // Confirmation expectations must pair exactly.
    assert!(parse_task(&base(
        "{\"kind\":\"click\",\"role\":\"button\",\"name\":\"Go\",\
          \"expect\":{\"outcome\":\"confirmation_rejected\"}}"
    ))
    .is_err());
    assert!(parse_task(&base(
        "{\"kind\":\"click\",\"role\":\"button\",\"name\":\"Go\",\"confirm\":\"reject\"}"
    ))
    .is_err());
    // The consistent forms parse.
    assert!(parse_task(&base(
        "{\"kind\":\"click\",\"role\":\"button\",\"name\":\"Go\",\
          \"expect\":{\"outcome\":\"confirmation_rejected\"},\"confirm\":\"reject\"}"
    ))
    .is_ok());
}
