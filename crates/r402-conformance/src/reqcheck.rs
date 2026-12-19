//! Requirement coverage: which in-scope entries have a linked test or a
//! waiver, and which links or waivers are wrong.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Levels whose entries must be covered by a test or a waiver.
pub const ENFORCED_LEVELS: &[&str] = &[
    "MUST",
    "MUST NOT",
    "SHALL",
    "SHALL NOT",
    "REQUIRED",
    "REQUIRED (table)",
    "SHOULD",
    "SHOULD NOT",
    "RECOMMENDED",
    "implied",
];

/// One vendored requirement entry (the fields reqcheck reads).
#[derive(Clone, Debug, Deserialize)]
pub struct Requirement {
    /// The dossier id, e.g. `CORE-123`.
    pub id: String,
    /// The normative level as the dossier records it.
    pub level: String,
    /// The upstream sentence.
    pub quote: String,
}

/// The vendored requirements file.
#[derive(Clone, Debug, Deserialize)]
pub struct InScope {
    /// The in-scope entries.
    pub requirements: Vec<Requirement>,
}

/// A source range in the pinned upstream tree.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Source {
    /// The upstream path.
    pub file: String,
    /// The 1-based inclusive line range.
    pub lines: [usize; 2],
}

/// One live entry of the persistent requirement-ID registry.
#[derive(Clone, Debug, Deserialize)]
pub struct LiveId {
    /// The persistent id.
    pub id: String,
    /// The whitespace-normalised quote hash.
    pub quote_sha256: String,
    /// The upstream commit where the id entered.
    pub since: String,
    /// The positional dossier id at the current pin.
    pub dossier_id: String,
    /// The source range at the current pin.
    pub source: Source,
}

/// One retired entry of the persistent requirement-ID registry.
#[derive(Clone, Debug, Deserialize)]
pub struct RetiredId {
    /// The persistent id.
    pub id: String,
    /// The whitespace-normalised quote hash.
    pub quote_sha256: String,
    /// The upstream commit where the id retired.
    pub retired: String,
    /// Why the id retired.
    pub reason: String,
    /// The positional dossier id when the id retired.
    #[serde(default)]
    pub dossier_id: Option<String>,
    /// The source range when the id retired.
    #[serde(default)]
    pub source: Option<Source>,
}

/// The persistent requirement-ID registry.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct IdLock {
    /// Live entries.
    #[serde(default)]
    pub live: Vec<LiveId>,
    /// Retired entries.
    #[serde(default)]
    pub retired: Vec<RetiredId>,
}

/// One waiver from `waivers.toml`.
#[derive(Clone, Debug, Deserialize)]
pub struct Waiver {
    /// The waived id.
    pub id: String,
    /// Why no test covers it.
    pub reason: String,
    /// The date of the owner's decision.
    pub decided: String,
}

/// The waivers file.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Waivers {
    /// The waivers.
    #[serde(default)]
    pub waiver: Vec<Waiver>,
}

/// Why reqcheck could not run.
#[derive(Debug, thiserror::Error)]
pub enum ReqcheckError {
    /// A file could not be read.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// The requirements file is malformed.
    #[error("requirements/in-scope.json: {0}")]
    Requirements(#[from] serde_json::Error),
    /// The persistent-ID registry is malformed.
    #[error("requirements/ids.lock: {0}")]
    IdLock(serde_json::Error),
    /// The waivers file is malformed.
    #[error("waivers: {0}")]
    Waivers(#[from] toml::de::Error),
}

/// A `/// req:` line in the sources.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Link {
    /// The file.
    pub path: PathBuf,
    /// The 1-based line.
    pub line: usize,
    /// Whether a `#[test]` attribute follows it.
    pub on_test: bool,
}

/// A live requirement close to a retired requirement's last source range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacementCandidate {
    /// The live persistent id.
    pub id: String,
    /// The upstream path.
    pub file: String,
    /// The 1-based inclusive line range.
    pub lines: [usize; 2],
}

/// What the registry says about a retired citation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredUse {
    /// The upstream commit where the id retired.
    pub retired: String,
    /// Why the id retired.
    pub reason: String,
    /// Live requirements nearest to the retired source range.
    pub candidates: Vec<ReplacementCandidate>,
}

/// The outcome of a check.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// In-scope entries.
    pub in_scope: usize,
    /// Enforced in-scope entries.
    pub enforced: usize,
    /// Enforced in-scope entries with at least one linked test.
    pub enforced_covered: usize,
    /// Entries with at least one linked test.
    pub covered: BTreeSet<String>,
    /// Entries with a waiver.
    pub waived: BTreeSet<String>,
    /// Enforced entries with neither.
    pub uncovered: Vec<String>,
    /// `req:` ids that are neither live registry entries nor in-scope entries.
    pub unknown_links: Vec<(String, Link)>,
    /// `req:` ids retired in the registry.
    pub retired_links: Vec<(String, Link, RetiredUse)>,
    /// `req:` lines not attached to a test.
    pub detached_links: Vec<(String, Link)>,
    /// Waivers for ids retired in the registry.
    pub retired_waivers: Vec<(String, RetiredUse)>,
    /// Waivers for ids that are not live in-scope entries, or that also have a
    /// test, or that lack a reason or date.
    pub bad_waivers: Vec<(String, &'static str)>,
}

impl Report {
    /// Whether the check passed.
    #[must_use]
    pub const fn passed(&self) -> bool {
        self.uncovered.is_empty()
            && self.unknown_links.is_empty()
            && self.retired_links.is_empty()
            && self.detached_links.is_empty()
            && self.retired_waivers.is_empty()
            && self.bad_waivers.is_empty()
    }
}

fn read(path: &Path) -> Result<String, ReqcheckError> {
    std::fs::read_to_string(path).map_err(|source| ReqcheckError::Io {
        path: path.to_owned(),
        source,
    })
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ReqcheckError> {
    let entries = std::fs::read_dir(dir).map_err(|source| ReqcheckError::Io {
        path: dir.to_owned(),
        source,
    })?;
    for entry in entries {
        let path = entry
            .map_err(|source| ReqcheckError::Io {
                path: dir.to_owned(),
                source,
            })?
            .path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                rust_files(&path, out)?;
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// The `/// req: <ID>` lines of one source text.
#[must_use]
pub fn links_in(path: &Path, text: &str) -> Vec<(String, Link)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let Some(id) = line.trim().strip_prefix("/// req:").map(str::trim) else {
            continue;
        };
        let on_test = lines
            .iter()
            .skip(index + 1)
            .map(|l| l.trim())
            .take_while(|l| l.starts_with("///") || l.starts_with("#["))
            .any(|l| l == "#[test]" || l.starts_with("#[tokio::test"));
        for linked in id
            .split(',')
            .map(str::trim)
            .filter(|linked| !linked.is_empty())
        {
            found.push((
                linked.to_owned(),
                Link {
                    path: path.to_owned(),
                    line: index + 1,
                    on_test,
                },
            ));
        }
    }
    found
}

/// Runs the check for the workspace at `root`.
///
/// # Errors
///
/// A [`ReqcheckError`] when an input cannot be read or parsed.
pub fn check(root: &Path) -> Result<Report, ReqcheckError> {
    let here = root.join("crates/r402-conformance");
    let in_scope: InScope = serde_json::from_str(&read(&here.join("requirements/in-scope.json"))?)?;
    let id_lock: IdLock = serde_json::from_str(&read(&here.join("requirements/ids.lock"))?)
        .map_err(ReqcheckError::IdLock)?;
    let waivers: Waivers = toml::from_str(&read(&here.join("waivers.toml"))?)?;
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files)?;
    files.sort();
    let mut links: BTreeMap<String, Vec<Link>> = BTreeMap::new();
    for file in &files {
        for (id, link) in links_in(file.strip_prefix(root).unwrap_or(file), &read(file)?) {
            links.entry(id).or_default().push(link);
        }
    }
    Ok(evaluate(&in_scope, &id_lock, &waivers, &links))
}

const fn range_distance(a: [usize; 2], b: [usize; 2]) -> usize {
    if a[0] <= b[1] && b[0] <= a[1] {
        0
    } else if a[1] < b[0] {
        b[0] - a[1]
    } else {
        a[0] - b[1]
    }
}

fn replacement_candidates(
    retired: &RetiredId,
    live: &BTreeMap<&str, &LiveId>,
) -> Vec<ReplacementCandidate> {
    let Some(source) = &retired.source else {
        return Vec::new();
    };
    let mut same_file: Vec<&LiveId> = live
        .values()
        .copied()
        .filter(|entry| entry.source.file == source.file)
        .collect();
    same_file.sort_by(|a, b| {
        range_distance(a.source.lines, source.lines)
            .cmp(&range_distance(b.source.lines, source.lines))
            .then_with(|| a.id.cmp(&b.id))
    });
    same_file
        .into_iter()
        .take(3)
        .map(|entry| ReplacementCandidate {
            id: entry.id.clone(),
            file: entry.source.file.clone(),
            lines: entry.source.lines,
        })
        .collect()
}

fn retired_use(retired: &RetiredId, live: &BTreeMap<&str, &LiveId>) -> RetiredUse {
    RetiredUse {
        retired: retired.retired.clone(),
        reason: retired.reason.clone(),
        candidates: replacement_candidates(retired, live),
    }
}

/// Evaluates coverage from already loaded inputs.
#[must_use]
pub fn evaluate(
    in_scope: &InScope,
    id_lock: &IdLock,
    waivers: &Waivers,
    links: &BTreeMap<String, Vec<Link>>,
) -> Report {
    let ids: BTreeMap<&str, &Requirement> = in_scope
        .requirements
        .iter()
        .map(|r| (r.id.as_str(), r))
        .collect();
    let live_ids: BTreeMap<&str, &LiveId> = id_lock
        .live
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let retired_ids: BTreeMap<&str, &RetiredId> = id_lock
        .retired
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let mut report = Report {
        in_scope: ids.len(),
        ..Report::default()
    };
    for (id, found) in links {
        for link in found {
            if let Some(retired) = retired_ids.get(id.as_str()) {
                report.retired_links.push((
                    id.clone(),
                    link.clone(),
                    retired_use(retired, &live_ids),
                ));
            } else if !ids.contains_key(id.as_str()) || !live_ids.contains_key(id.as_str()) {
                report.unknown_links.push((id.clone(), link.clone()));
            } else if link.on_test {
                report.covered.insert(id.clone());
            } else {
                report.detached_links.push((id.clone(), link.clone()));
            }
        }
    }
    for waiver in &waivers.waiver {
        if let Some(retired) = retired_ids.get(waiver.id.as_str()) {
            report
                .retired_waivers
                .push((waiver.id.clone(), retired_use(retired, &live_ids)));
            continue;
        }
        let problem = if !ids.contains_key(waiver.id.as_str())
            || !live_ids.contains_key(waiver.id.as_str())
        {
            Some("waived id is not a live in-scope requirement")
        } else if report.covered.contains(&waiver.id) {
            Some("waived id also has a test; remove the waiver")
        } else if waiver.reason.trim().is_empty() || waiver.decided.trim().is_empty() {
            Some("waiver needs a reason and a decision date")
        } else if !report.waived.insert(waiver.id.clone()) {
            Some("duplicate waiver")
        } else {
            None
        };
        if let Some(problem) = problem {
            report.bad_waivers.push((waiver.id.clone(), problem));
        }
    }
    for requirement in ids.values() {
        if ENFORCED_LEVELS.contains(&requirement.level.as_str()) {
            report.enforced += 1;
            if report.covered.contains(&requirement.id) {
                report.enforced_covered += 1;
            } else if !report.waived.contains(&requirement.id) {
                report.uncovered.push(requirement.id.clone());
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::{
        IdLock, InScope, LiveId, Requirement, RetiredId, Source, Waiver, Waivers, evaluate,
        links_in,
    };

    fn requirement(id: &str, level: &str) -> Requirement {
        Requirement {
            id: id.to_owned(),
            level: level.to_owned(),
            quote: String::new(),
        }
    }

    fn live_id(id: &str, line: usize) -> LiveId {
        LiveId {
            id: id.to_owned(),
            quote_sha256: String::new(),
            since: "old".to_owned(),
            dossier_id: id.to_owned(),
            source: Source {
                file: "specs/test.md".to_owned(),
                lines: [line, line],
            },
        }
    }

    fn lock(live: Vec<LiveId>, retired: Vec<RetiredId>) -> IdLock {
        IdLock { live, retired }
    }

    #[test]
    fn finds_links_attached_to_tests() {
        let text = "/// req: CORE-001\n/// req: CORE-002\n#[test]\nfn a() {}\n/// req: CORE-003\nfn helper() {}\n/// req: CORE-004\n#[tokio::test(flavor = \"multi_thread\")]\nasync fn b() {}\n";
        let links = links_in(Path::new("x.rs"), text);
        let attached: Vec<(&str, bool)> = links
            .iter()
            .map(|(id, l)| (id.as_str(), l.on_test))
            .collect();
        assert_eq!(
            attached,
            [
                ("CORE-001", true),
                ("CORE-002", true),
                ("CORE-003", false),
                ("CORE-004", true),
            ]
        );
    }

    #[test]
    fn reports_uncovered_unknown_and_stale() {
        let in_scope = InScope {
            requirements: vec![
                requirement("CORE-001", "MUST"),
                requirement("CORE-002", "MAY"),
                requirement("CORE-003", "implied"),
                requirement("CORE-004", "REQUIRED (table)"),
            ],
        };
        let waiver = |id: &str| Waiver {
            id: id.to_owned(),
            reason: "later stage".to_owned(),
            decided: "2026-12-06".to_owned(),
        };
        let waivers = Waivers {
            waiver: vec![waiver("CORE-003"), waiver("CORE-001"), waiver("CORE-999")],
        };
        let mut links = BTreeMap::new();
        for (id, text) in [
            ("CORE-001", "/// req: CORE-001\n#[test]\n"),
            ("CORE-404", "/// req: CORE-404\n#[test]\n"),
        ] {
            links.insert(
                id.to_owned(),
                links_in(Path::new("t.rs"), text)
                    .into_iter()
                    .map(|(_, l)| l)
                    .collect(),
            );
        }
        let id_lock = lock(
            vec![
                live_id("CORE-001", 1),
                live_id("CORE-002", 2),
                live_id("CORE-003", 3),
                live_id("CORE-004", 4),
            ],
            Vec::new(),
        );
        let report = evaluate(&in_scope, &id_lock, &waivers, &links);
        assert_eq!(report.enforced, 3);
        assert_eq!(report.enforced_covered, 1);
        assert_eq!(report.uncovered, ["CORE-004"]);
        assert_eq!(report.unknown_links.len(), 1);
        let bad: Vec<&str> = report
            .bad_waivers
            .iter()
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(bad, ["CORE-001", "CORE-999"]);
        assert!(!report.passed());
    }

    #[test]
    fn reports_retired_annotations_and_waivers() {
        let in_scope = InScope {
            requirements: vec![requirement("CORE-001", "MAY")],
        };
        let retired = RetiredId {
            id: "CORE-009".to_owned(),
            quote_sha256: String::new(),
            retired: "new".to_owned(),
            reason: "text-changed".to_owned(),
            dossier_id: Some("CORE-009".to_owned()),
            source: Some(Source {
                file: "specs/test.md".to_owned(),
                lines: [4, 4],
            }),
        };
        let id_lock = lock(vec![live_id("CORE-001", 5)], vec![retired]);
        let waivers = Waivers {
            waiver: vec![Waiver {
                id: "CORE-009".to_owned(),
                reason: "old text".to_owned(),
                decided: "2026-12-18".to_owned(),
            }],
        };
        let mut links = BTreeMap::new();
        links.insert(
            "CORE-009".to_owned(),
            links_in(Path::new("t.rs"), "/// req: CORE-009\n#[test]\n")
                .into_iter()
                .map(|(_, link)| link)
                .collect(),
        );
        let report = evaluate(&in_scope, &id_lock, &waivers, &links);
        assert_eq!(report.retired_links.len(), 1);
        assert_eq!(report.retired_links[0].2.reason, "text-changed");
        assert_eq!(report.retired_links[0].2.candidates[0].id, "CORE-001");
        assert_eq!(report.retired_waivers.len(), 1);
        assert!(report.unknown_links.is_empty());
        assert!(report.bad_waivers.is_empty());
        assert!(!report.passed());
    }
}
