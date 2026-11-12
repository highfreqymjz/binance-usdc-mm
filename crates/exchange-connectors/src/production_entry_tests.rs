//! Pins the injectable venue I/O to test builds, by reading the crate's own
//! source with every `#[cfg(test)]` item removed (what a non-test build
//! compiles):
//! - the only `Transport`, `ClockProbe` and `VenueIo` constructors left are
//!   the production ones, each with exactly one caller;
//! - nothing outside tests builds a custom resolver or trust root;
//! - the driver is constructed in one place, and credentials are read from
//!   the environment only by the production entries;
//! - `main` and `watchdog` start the service only through `daemon::run` and
//!   `daemon::run_claimed`.
//!
//! A source check, not a proof: it is as good as the item stripping below,
//! whose own behaviour is asserted first.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

const SRC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");

/// `source` without its `#[cfg(test)]` items, and the names of the modules
/// declared `#[cfg(test)] mod name;` in it.
fn strip_test_items(source: &str) -> (String, Vec<String>) {
    let lines: Vec<&str> = source.lines().collect();
    let mut kept = String::new();
    let mut test_modules = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let Some(rest) = trimmed.strip_prefix("#[cfg(test)]") else {
            kept.push_str(lines[i]);
            kept.push('\n');
            i += 1;
            continue;
        };
        // The item the attribute applies to: on the same line, or after
        // further attributes and doc comments.
        let mut item = rest.trim().to_owned();
        while item.is_empty() || item.starts_with("#[") || item.starts_with("///") {
            i += 1;
            item = lines[i].trim().to_owned();
        }
        if item.ends_with(';') && !item.contains('{') {
            if let Some(name) = item
                .strip_prefix("mod ")
                .or_else(|| item.strip_prefix("pub(crate) mod "))
            {
                test_modules.push(name.trim_end_matches(';').to_owned());
            }
            i += 1;
            continue;
        }
        let mut depth = 0i64;
        let mut opened = false;
        loop {
            for c in lines[i].chars() {
                match c {
                    '{' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            i += 1;
            if opened && depth == 0 {
                break;
            }
            assert!(i < lines.len(), "unterminated #[cfg(test)] item");
        }
    }
    (kept, test_modules)
}

/// Every library source file a non-test build compiles, stripped of its
/// test items, keyed by path relative to src/.
fn production_sources() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut queue = vec![(PathBuf::from(SRC).join("lib.rs"), true)];
    let mut seen = BTreeSet::new();
    while let Some((path, root)) = queue.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        let (kept, test_modules) = strip_test_items(&source);
        // Child module files: src/<name>.rs for lib.rs, else <stem>/<name>.rs.
        let dir = if root {
            PathBuf::from(SRC)
        } else {
            path.with_extension("")
        };
        for line in kept.lines() {
            let line = line.trim();
            let declared = ["pub mod ", "pub(crate) mod ", "mod "]
                .iter()
                .find_map(|p| line.strip_prefix(p))
                .and_then(|r| r.strip_suffix(';'));
            if let Some(name) = declared {
                assert!(!test_modules.iter().any(|t| t == name));
                for candidate in [
                    dir.join(format!("{name}.rs")),
                    dir.join(name).join("mod.rs"),
                ] {
                    if candidate.exists() {
                        queue.push((candidate, false));
                    }
                }
            }
        }
        let relative = path
            .strip_prefix(SRC)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        out.push((relative, kept));
    }
    out.sort();
    out
}
fn occurrences(sources: &[(String, String)], needle: &str) -> Vec<(String, usize)> {
    sources
        .iter()
        .filter_map(|(file, text)| {
            let count = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .map(|l| l.matches(needle).count())
                .sum::<usize>();
            (count > 0).then(|| (file.clone(), count))
        })
        .collect()
}
fn at(file: &str, count: usize) -> Vec<(String, usize)> {
    vec![(file.to_owned(), count)]
}

#[test]
fn stripping_removes_test_items_and_keeps_production_ones() {
    let source = "fn a() {}\n#[cfg(test)]\nmod b;\n#[cfg(test)]\n/// doc\n#[allow(x)]\nfn c() {\n    let s = \"{{}}\";\n    if true { }\n}\nfn d() {}\n#[cfg(test)] mod e;\nimpl F {\n    #[cfg(test)]\n    COUNTER.with(|c| c.set(1));\n    fn g() {}\n}\n";
    let (kept, modules) = strip_test_items(source);
    assert_eq!(kept, "fn a() {}\nfn d() {}\nimpl F {\n    fn g() {}\n}\n");
    assert_eq!(modules, ["b", "e"]);
    // The real tree: test-only modules are not scanned, production ones are.
    let files: Vec<_> = production_sources().into_iter().map(|(f, _)| f).collect();
    for file in [
        "rest.rs",
        "driver.rs",
        "daemon.rs",
        "stream.rs",
        "watchdog.rs",
        "auth.rs",
    ] {
        assert!(files.iter().any(|f| f == file), "{file} not scanned");
    }
    for file in [
        "venue_double.rs",
        "driver/link_tests.rs",
        "daemon/venue_io_tests.rs",
        "stream/session_link_tests.rs",
        "production_entry_tests.rs",
        "rest/loopback_writes.rs",
    ] {
        assert!(!files.iter().any(|f| f == file), "{file} scanned");
    }
}

#[test]
fn non_test_builds_have_only_the_production_venue_io() {
    let sources = production_sources();
    let none: Vec<(String, usize)> = vec![];
    // Constructors that build a custom resolver, trust root, clock or link
    // exist only in test builds.
    for needle in [
        "fn injected(",
        "fn scripted(",
        "Transport::injected(",
        "VenueIo::injected(",
        "ClockProbe::scripted(",
        "RootCerts",
        "with_parts(",
        "Resolver for",
        "venue_double",
        "FROM_ENV_CALLS",
    ] {
        assert_eq!(occurrences(&sources, needle), none, "{needle}");
    }
    // Each production constructor has its one production caller.
    assert_eq!(
        occurrences(&sources, "Transport::production("),
        at("rest.rs", 1)
    );
    // The one call, in `Client::new`.
    assert_eq!(occurrences(&sources, "::with_transport("), at("rest.rs", 1));
    assert_eq!(
        occurrences(&sources, "fn with_transport("),
        at("rest.rs", 1)
    );
    assert_eq!(
        occurrences(&sources, "ClockProbe::system()"),
        at("daemon.rs", 1)
    );
    assert_eq!(
        occurrences(&sources, "VenueIo::production()"),
        at("daemon.rs", 1)
    );
    assert_eq!(
        occurrences(&sources, "Driver::with_claim("),
        at("daemon.rs", 1)
    );
    // Credentials come from the environment only in the production entries
    // (`VenueIo::production`, `stream::run`), besides their definition.
    assert_eq!(
        occurrences(&sources, "Credentials::from_env("),
        vec![("daemon.rs".to_owned(), 1), ("stream.rs".to_owned(), 1)]
    );
    assert_eq!(occurrences(&sources, "fn from_env("), at("auth.rs", 1));
    // The proxy refusal still guards every client and socket.
    assert_eq!(
        occurrences(&sources, "reject_proxy_environment()?"),
        at("network.rs", 2)
    );
}

#[test]
fn main_and_watchdog_start_the_service_only_through_the_production_entries() {
    let main = std::fs::read_to_string(Path::new(SRC).join("main.rs")).unwrap();
    let (main, _) = strip_test_items(&main);
    let watchdog = std::fs::read_to_string(Path::new(SRC).join("watchdog.rs")).unwrap();
    let (watchdog, _) = strip_test_items(&watchdog);
    for (name, text) in [("main", &main), ("watchdog", &watchdog)] {
        for needle in [
            "run_stoppable",
            "run_with",
            "VenueIo",
            "with_claim",
            "::with_transport",
            "Transport::",
            "ClockProbe",
            "Link {",
        ] {
            assert!(!text.contains(needle), "{name} uses {needle}");
        }
    }
    let calls = |text: &str| -> Vec<String> {
        text.match_indices("daemon::run")
            .map(|(i, _)| {
                text[i..]
                    .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                    .next()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    };
    assert_eq!(calls(&main), ["daemon::run"]);
    assert_eq!(calls(&watchdog), ["daemon::run_claimed"]);
}
