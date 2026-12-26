//! Detects TypeScript projects that are split into several configuration files.
//!
//! TypeScript servers assign a file to the nearest `tsconfig.json`. If that one only refers to
//! others, such as `tsconfig.spec.json` for the tests, references in their files can be missing.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::daemon::files::read_text_within;
use crate::daemon::root::{is_file_on_disk, Language};

const DEFAULT_CONFIG: &str = "tsconfig.json";

/// Names listed in a note. Any further ones are only counted.
const MAX_LISTED_CONFIGS: usize = 5;

/// Returns a note if the project of the TypeScript or JavaScript `file` consists of several
/// configuration files. Its `tsconfig.json` is searched up to `workspace_root`.
pub fn split_project_note(file: &Path, workspace_root: &Path) -> Option<String> {
    if !matches!(
        Language::from_path(file),
        Ok(Language::TypeScript | Language::JavaScript)
    ) {
        return None;
    }
    let project = file
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(workspace_root))
        .find(|dir| is_file_on_disk(&dir.join(DEFAULT_CONFIG)))?;
    let configs = secondary_configs(project, workspace_root);
    if configs.is_empty() {
        return None;
    }
    let mut listed = configs[..configs.len().min(MAX_LISTED_CONFIGS)].join(", ");
    if configs.len() > MAX_LISTED_CONFIGS {
        listed += &format!(", +{} more", configs.len() - MAX_LISTED_CONFIGS);
    }
    Some(format!(
        "{DEFAULT_CONFIG} uses project references / empty \"files\"; secondary configs \
         ({listed}) may hold additional references not indexed by the default TS project."
    ))
}

/// Returns the sorted names of the `tsconfig.*.json` files in `dir` that define projects of
/// their own, or none if `tsconfig.json` is an ordinary configuration.
fn secondary_configs(dir: &Path, workspace_root: &Path) -> Vec<String> {
    let read = |name: &str| parse_jsonc(&read_text_within(workspace_root, &dir.join(name)).ok()?);
    let Some(root) = read(DEFAULT_CONFIG) else {
        return Vec::new();
    };
    let list = |name: &str| root[name].as_array();
    let is_split = list("files").is_some_and(Vec::is_empty)
        || list("references").is_some_and(|r| !r.is_empty());
    if !is_split {
        return Vec::new();
    }

    let mut configs: BTreeSet<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            name != DEFAULT_CONFIG && name.starts_with("tsconfig.") && name.ends_with(".json")
        })
        .collect();
    // Shared settings that others extend do not select any files themselves.
    let siblings: Vec<Value> = configs.iter().filter_map(|name| read(name)).collect();
    for config in siblings.iter().chain([&root]) {
        let extended = &config["extends"];
        let several = extended.as_array().into_iter().flatten();
        for path in several.chain([extended]).filter_map(Value::as_str) {
            let name = path.strip_prefix("./").unwrap_or(path);
            configs.remove(name);
            configs.remove(&format!("{name}.json"));
        }
    }
    configs.into_iter().collect()
}

/// Parses JSON that may contain comments, trailing commas and a byte order mark.
fn parse_jsonc(text: &str) -> Option<Value> {
    let mut json = String::with_capacity(text.len());
    // Position of a comma in `json` that nothing but space has followed so far.
    let mut comma = None;
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('/', Some('/')) => {
                while chars.next_if(|&c| c != '\n').is_some() {}
                continue;
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = ' ';
                for c in chars.by_ref() {
                    if previous == '*' && c == '/' {
                        break;
                    }
                    previous = c;
                }
                json.push(' ');
                continue;
            }
            ('}' | ']', _) => {
                if let Some(at) = comma.take() {
                    json.remove(at);
                }
            }
            (',', _) => comma = Some(json.len()),
            _ if c.is_whitespace() => {}
            _ => comma = None,
        }
        json.push(c);
        if c == '"' {
            while let Some(c) = chars.next() {
                json.push(c);
                match c {
                    '\\' => json.extend(chars.next()),
                    '"' => break,
                    _ => {}
                }
            }
        }
    }
    serde_json::from_str(&json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn project(files: &[(&str, &str)]) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    fn note(dir: &TempDir, file: &str) -> Option<String> {
        split_project_note(&dir.path().join(file), dir.path())
    }

    #[test]
    fn solution_style_config_is_noted() {
        let dir = project(&[
            (
                "tsconfig.json",
                "\u{feff}{\n  // Only references.\n  \"files\": [],\n  \"references\": [\n    \
                 { \"path\": \"./tsconfig.build.json\", },\n  ],\n}\n",
            ),
            ("tsconfig.base.json", "{}"),
            (
                "tsconfig.build.json",
                r#"{ "extends": "./tsconfig.base.json" }"#,
            ),
            (
                "tsconfig.spec.json",
                r#"{ "extends": ["./tsconfig.base"] }"#,
            ),
            ("package.json", "{}"),
        ]);
        let expected =
            "tsconfig.json uses project references / empty \"files\"; secondary configs \
             (tsconfig.build.json, tsconfig.spec.json) may hold additional references not indexed \
             by the default TS project.";
        assert_eq!(note(&dir, "src/router.ts").as_deref(), Some(expected));
        assert_eq!(note(&dir, "src/router.jsx").as_deref(), Some(expected));
        assert_eq!(note(&dir, "src/router.py"), None);
    }

    #[test]
    fn either_property_is_enough() {
        for root in [
            r#"{ "files": [] }"#,
            r#"{ "include": ["src"], "references": [{ "path": "./tsconfig.test.json" }] }"#,
        ] {
            let dir = project(&[("tsconfig.json", root), ("tsconfig.test.json", "")]);
            let note = note(&dir, "a.ts").expect(root);
            assert!(note.contains("(tsconfig.test.json)"), "{note}");
        }
    }

    #[test]
    fn ordinary_configs_are_not_noted() {
        let sibling = ("tsconfig.spec.json", "{}");
        for files in [
            vec![("tsconfig.json", r#"{ "include": ["src"] }"#)],
            vec![("tsconfig.json", r#"{ "include": ["src"] }"#), sibling],
            vec![
                (
                    "tsconfig.json",
                    r#"{ "files": ["a.ts"], "references": [] }"#,
                ),
                sibling,
            ],
            vec![("tsconfig.json", r#"{ /* "files": [] */ }"#), sibling],
            vec![("tsconfig.json", "not JSON"), sibling],
            // There is nothing to name.
            vec![("tsconfig.json", r#"{ "files": [] }"#)],
            vec![sibling],
        ] {
            assert_eq!(note(&project(&files), "a.ts"), None, "{files:?}");
        }
    }

    #[test]
    fn nearest_config_decides() {
        let dir = project(&[
            ("tsconfig.json", r#"{ "files": [] }"#),
            ("tsconfig.spec.json", "{}"),
            ("packages/a/tsconfig.json", "{}"),
        ]);
        assert_eq!(note(&dir, "packages/a/src/main.ts"), None);
        assert!(note(&dir, "packages/b/main.ts").is_some());
        // Nothing outside of the workspace is read.
        let workspace = dir.path().join("packages");
        assert_eq!(
            split_project_note(&workspace.join("b/main.ts"), &workspace),
            None
        );
    }

    #[test]
    fn long_lists_are_shortened() {
        let names: Vec<String> = (0..8).map(|i| format!("tsconfig.{i}.json")).collect();
        let mut files = vec![("tsconfig.json", r#"{ "files": [] }"#)];
        files.extend(names.iter().map(|name| (name.as_str(), "{}")));
        let note = note(&project(&files), "a.ts").unwrap();
        assert!(note.contains("tsconfig.4.json, +3 more)"), "{note}");
    }

    #[test]
    fn jsonc_is_parsed_tolerantly() {
        for (text, expected) in [
            ("{ \"a\": [1, 2, ], }", json!({ "a": [1, 2] })),
            ("[1, // one\n /* two */ ]", json!([1])),
            (
                r#"{ "a//": "/* \" ,] */", }"#,
                json!({ "a//": "/* \" ,] */" }),
            ),
            ("/**/[\"é,\"] // end", json!(["é,"])),
        ] {
            assert_eq!(parse_jsonc(text), Some(expected), "{text}");
        }
        assert_eq!(parse_jsonc("{ \"a\": "), None);
    }
}
