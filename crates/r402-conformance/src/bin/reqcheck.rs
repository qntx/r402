//! `reqcheck`: fails when an enforced in-scope requirement has neither a
//! linked test nor a waiver, when a `req:` id does not exist, or when a
//! waiver is wrong.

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

use r402_conformance::reqcheck::check;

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
    for (id, link) in &report.detached_links {
        println!(
            "detached: {}:{} links {id} but no #[test] follows",
            link.path.display(),
            link.line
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
