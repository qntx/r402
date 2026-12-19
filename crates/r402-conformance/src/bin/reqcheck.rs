//! `reqcheck`: fails when an enforced in-scope requirement has neither a
//! linked test nor a waiver, when a `req:` id does not exist or is retired, or
//! when a waiver is wrong.

#![forbid(unsafe_code)]
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "command-line report"
)]
#![allow(
    unused_crate_dependencies,
    reason = "the binary uses the library, not every dependency directly"
)]

use std::path::Path;
use std::process::ExitCode;

use r402_conformance::reqcheck::{RetiredUse, check};

fn candidates(usage: &RetiredUse) -> String {
    if usage.candidates.is_empty() {
        return "none".to_owned();
    }
    usage
        .candidates
        .iter()
        .map(|candidate| {
            format!(
                "{} at {}:{}-{}",
                candidate.id, candidate.file, candidate.lines[0], candidate.lines[1]
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn main() -> ExitCode {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let report = match check(&root) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("reqcheck: {error}");
            return ExitCode::FAILURE;
        }
    };
    for id in &report.uncovered {
        println!("uncovered: {id} has neither a `/// req:` test nor a waiver");
    }
    for (id, link) in &report.unknown_links {
        println!(
            "unknown: {}:{} links {id}, which is not an in-scope requirement",
            link.path.display(),
            link.line
        );
    }
    for (id, link, usage) in &report.retired_links {
        println!(
            "retired: {}:{} links {id}, retired in {} as {}; replacement candidates by source range: {}",
            link.path.display(),
            link.line,
            usage.retired,
            usage.reason,
            candidates(usage)
        );
    }
    for (id, link) in &report.detached_links {
        println!(
            "detached: {}:{} links {id} but no #[test] follows",
            link.path.display(),
            link.line
        );
    }
    for (id, usage) in &report.retired_waivers {
        println!(
            "retired waiver {id}: retired in {} as {}; replacement candidates by source range: {}",
            usage.retired,
            usage.reason,
            candidates(usage)
        );
    }
    for (id, problem) in &report.bad_waivers {
        println!("waiver {id}: {problem}");
    }
    println!(
        "reqcheck: {} in scope, {} enforced: {} covered by tests, {} waived, {} uncovered ({} ids linked in total)",
        report.in_scope,
        report.enforced,
        report.enforced_covered,
        report.waived.len(),
        report.uncovered.len(),
        report.covered.len()
    );
    if report.passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
