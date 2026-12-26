//! Checks the parts of the security model that live in this repository instead of the binary: the
//! dependencies, the workflows and `docs/SECURITY.md` itself.
//!
//! These files are not part of the published crate, and neither is this test.

use std::fs;
use std::path::{Path, PathBuf};

use toml_edit::DocumentMut;

fn read(path: impl AsRef<Path>) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()))
        .replace("\r\n", "\n")
}

/// Files below `dir` with the given extension, as paths with `/`.
fn files(dir: &str, extension: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![PathBuf::from(dir)];
    while let Some(dir) = pending.pop() {
        let absolute = Path::new(env!("CARGO_MANIFEST_DIR")).join(&dir);
        for entry in fs::read_dir(absolute).expect("read directory") {
            let entry = entry.expect("directory entry");
            let path = dir.join(entry.file_name());
            if entry.path().is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == extension) {
                found.push(path.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    assert!(!found.is_empty(), "no .{extension} files in {dir}");
    found
}

fn toml(path: &str) -> DocumentMut {
    read(path).parse().expect(path)
}

// --- Dependencies --------------------------------------------------------------

/// `cargo deny check` enforces the same list in CI, for all platforms.
#[test]
fn no_network_library_is_a_dependency() {
    let policy = toml("deny.toml");
    let banned: Vec<&str> = policy["bans"]["deny"]
        .as_array()
        .expect("list of banned crates")
        .iter()
        .map(|name| name.as_str().expect("name of a crate"))
        .collect();
    for name in [
        "curl",
        "hyper",
        "native-tls",
        "openssl",
        "quinn",
        "reqwest",
        "rustls",
        "tungstenite",
        "ureq",
    ] {
        assert!(banned.contains(&name), "{name} is not banned");
    }
    let lock = toml("Cargo.lock");
    let packages = lock["package"].as_array_of_tables().expect("packages");
    let used: Vec<&str> = packages
        .iter()
        .map(|package| package["name"].as_str().expect("name of a package"))
        .collect();
    assert!(used.contains(&"tokio"));
    for name in used {
        assert!(!banned.contains(&name), "{name} is banned");
    }
}

/// Without a library, only these ways remain to get to the network.
#[test]
fn only_update_and_dashboard_use_the_network() {
    for (word, allowed) in [
        ("\"curl\"", "src/update.rs"),
        ("TcpListener", "src/ui/mod.rs"),
        ("TcpStream", "src/ui/mod.rs"),
        ("UdpSocket", ""),
        ("ToSocketAddrs", ""),
        ("lookup_host", ""),
        ("AF_INET", ""),
        ("WinSock", ""),
        ("WinHttp", ""),
        ("WinInet", ""),
    ] {
        for file in files("src", "rs") {
            let used = read(&file).contains(word);
            assert_eq!(used, used && file == allowed, "{file} uses {word}");
        }
    }
    // The passive check is part of `doctor` and `ui`, which the user calls by name.
    for file in files("src", "rs") {
        let used = read(&file).contains("passive_latest_version(");
        let allowed = ["src/update.rs", "src/cli.rs", "src/ui/mod.rs"].contains(&file.as_str());
        assert!(!used || allowed, "{file} looks for updates");
    }
}

// --- Workflows -----------------------------------------------------------------

/// Tags and branches can be moved to other code, but a commit cannot.
#[test]
fn actions_are_pinned_to_commits() {
    let mut pinned = 0;
    for file in files(".github", "yml") {
        for line in read(&file).lines() {
            let line = line.trim_start().trim_start_matches("- ");
            let Some(action) = line.strip_prefix("uses:") else {
                continue;
            };
            let (_, version) = action.split_once('@').expect(line);
            let (commit, comment) = version.split_once(" # ").expect(line);
            assert_eq!(commit.len(), 40, "{file}: {line}");
            assert!(
                commit.chars().all(|c| c.is_ascii_hexdigit()),
                "{file}: {line}"
            );
            assert!(!comment.trim().is_empty(), "{file}: {line}");
            pinned += 1;
        }
    }
    assert!(pinned > 0);
}

/// Returns the lines of one job of a workflow.
fn job(workflow: &str, name: &str) -> String {
    let start = format!("\n  {name}:\n");
    let (_, rest) = workflow.split_once(&start).expect(name);
    rest.lines()
        .take_while(|line| line.is_empty() || line.starts_with("   "))
        .map(|line| format!("{line}\n"))
        .collect()
}

#[test]
fn dependencies_are_audited_in_a_job_of_their_own() {
    let ci = read(".github/workflows/ci.yml");
    assert!(job(&ci, "deny").contains("EmbarkStudios/cargo-deny-action@"));

    let audit = job(&ci, "audit");
    let command = audit
        .lines()
        .find_map(|line| line.split_once("run: cargo audit "))
        .expect("cargo audit")
        .1;
    assert!(command.starts_with("--deny warnings"));
    assert!(!audit.contains("continue-on-error"));
    // Both tools accept the same exceptions, and `deny.toml` gives the reason for each.
    let policy = toml("deny.toml");
    let mut documented: Vec<&str> = policy["advisories"]["ignore"]
        .as_array()
        .expect("list of exceptions")
        .iter()
        .map(|entry| {
            let entry = entry.as_inline_table().expect("exception");
            let reason = entry.get("reason").and_then(|reason| reason.as_str());
            assert!(reason.is_some_and(|reason| !reason.is_empty()));
            let id = entry.get("id").and_then(|id| id.as_str());
            id.expect("id")
        })
        .collect();
    let mut accepted: Vec<&str> = command.split(" --ignore ").skip(1).collect();
    documented.sort_unstable();
    accepted.sort_unstable();
    assert_eq!(accepted, documented);
}

#[test]
fn releases_are_attested_and_verified_before_they_are_published() {
    let workflow = read(".github/workflows/release.yml");
    let release = job(&workflow, "release");
    let position = |text: &str| {
        release
            .find(text)
            .unwrap_or_else(|| panic!("missing: {text}"))
    };
    let steps = [
        "sha256sum fastlsp-* > SHA256SUMS.txt",
        "uses: actions/attest-build-provenance@",
        "for file in dist/*; do",
        "gh attestation verify \"$file\"",
        "gh release create \"${GITHUB_REF_NAME}\" dist/*",
    ]
    .map(position);
    assert!(steps.is_sorted(), "{steps:?}");
    for subject in ["dist/fastlsp-*\n", "dist/SHA256SUMS.txt\n"] {
        position(subject);
    }
    for condition in ["--signer-workflow", "--source-ref"] {
        position(condition);
    }
    assert!(!release.contains("continue-on-error"));

    // Code of dependencies runs during the build, which therefore may not publish anything.
    let (before_jobs, _) = workflow.split_once("\njobs:\n").expect("jobs");
    assert!(before_jobs.contains("permissions:\n  contents: read\n"));
    assert_eq!(workflow.matches(": write").count(), 3);
    assert_eq!(release.matches(": write").count(), 3);
    assert!(!release.contains("cargo "));
}

// --- Documentation ---------------------------------------------------------------

/// Names of all tests. Suites with their own `main` list them as `("name", name)`.
fn tests() -> Vec<String> {
    let mut names = Vec::new();
    for file in [files("src", "rs"), files("tests", "rs")].concat() {
        let source = read(&file);
        let mut is_test = false;
        for line in source.lines().map(str::trim) {
            if line == "#[test]" || line.starts_with("#[tokio::test") {
                is_test = true;
            } else if !line.starts_with('#') && !line.starts_with("//") {
                let line = line.strip_prefix("async ").unwrap_or(line);
                let name = line
                    .strip_prefix("fn ")
                    .and_then(|rest| rest.split('(').next());
                if let Some(name) = name {
                    let listed = file.starts_with("tests/")
                        && source.contains("const TESTS:")
                        && source.contains(&format!("\"{name}\","));
                    if is_test || listed {
                        names.push(name.to_string());
                    }
                }
                is_test = false;
            }
        }
    }
    names
}

/// The part of a page between two headings, with the name of the first one.
fn sections(page: &str) -> Vec<(&str, &str)> {
    page.split("\n## ")
        .skip(1)
        .map(|section| section.split_once('\n').unwrap_or((section, "")))
        .collect()
}

#[test]
fn every_claim_names_a_test_that_proves_it() {
    let tests = tests();
    let page = read("docs/SECURITY.md");
    let mut claims = 0;
    for (section, text) in sections(&page) {
        let mut in_claims = false;
        for line in text.lines() {
            if !line.starts_with('|') {
                in_claims = false;
                continue;
            }
            let cells: Vec<&str> = line.trim_matches('|').split(" | ").map(str::trim).collect();
            if cells == ["Claim", "Proof"] {
                in_claims = true;
                continue;
            }
            assert!(in_claims, "{section}: a table without proofs: {line}");
            if line.starts_with("| ---") {
                continue;
            }
            let [claim, proof] = cells[..] else {
                panic!("{section}: {line}");
            };
            let named: Vec<&str> = proof.split('`').skip(1).step_by(2).collect();
            assert!(!named.is_empty(), "{section}: no proof for: {claim}");
            for name in named {
                assert!(tests.iter().any(|test| test == name), "no test {name}");
            }
            claims += 1;
        }
        // These two explain the page and its limits.
        if !["Scope", "Not covered"].contains(&section) {
            assert!(text.contains("| Claim | Proof |"), "no claims in {section}");
        }
    }
    assert!(claims > 0);
}

/// The policy only repeats what the security model proves, so each point links to it.
#[test]
fn security_policy_links_to_the_proofs() {
    let page = read("docs/SECURITY.md");
    let anchors: Vec<String> = sections(&page)
        .iter()
        .map(|(heading, _)| heading.to_lowercase().replace(' ', "-"))
        .collect();
    let policy = read("SECURITY.md");
    let sections = sections(&policy);
    let (_, summary) = sections
        .iter()
        .find(|(heading, _)| heading.starts_with("Threat Model"))
        .expect("threat model");
    let mut points = 0;
    for point in summary.lines().filter(|line| line.starts_with("- ")) {
        let (_, link) = point.split_once("(docs/SECURITY.md#").expect(point);
        let anchor = link.split(')').next().unwrap_or_default();
        assert!(anchors.iter().any(|a| a == anchor), "no section {anchor}");
        points += 1;
    }
    assert!(points > 0);
}
