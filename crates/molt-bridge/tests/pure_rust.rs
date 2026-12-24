//! Two views: Cargo.lock covers every target, `cargo tree` the enabled features of this host.

use std::collections::{BTreeMap, BTreeSet};

const BANNED: &[&str] = &[
    "ring", "cc", "cmake", "bindgen", "pkg-config", "vcpkg", "nasm-rs", "boring", "native-tls", "openssl", "aws-lc-rs",
];

/// `rustls-webpki` names ring by a weak feature, so it is locked without ever being built.
const LOCKED_ONLY: (&str, &str) = ("rustls-webpki", "ring");

fn banned(name: &str) -> bool {
    BANNED.contains(&name) || name.starts_with("openssl-") || name.starts_with("aws-lc-") || name.starts_with("boring-")
}

/// Banned packages the root reaches in the lock file. Versions of one name are merged.
fn offenders(lock: &str, root: &str) -> Vec<String> {
    let mut graph: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut name = "";
    for line in lock.lines() {
        if let Some(n) = line.strip_prefix("name = \"") {
            name = n.trim_end_matches('"');
            graph.entry(name).or_default();
        } else if let Some(dep) = line.strip_prefix(" \"") {
            let dep = dep.split(['"', ' ']).next().unwrap_or_default();
            if (name, dep) != LOCKED_ONLY {
                graph.entry(name).or_default().push(dep);
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut todo = vec![root];
    while let Some(n) = todo.pop() {
        if seen.insert(n) {
            todo.extend(graph.get(n).into_iter().flatten());
        }
    }
    seen.into_iter().filter(|n| banned(n)).map(str::to_owned).collect()
}

#[test]
fn no_c_crypto_and_no_c_compiler_in_the_lock_file() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    let lock = std::fs::read_to_string(path).expect("Cargo.lock");
    assert!(lock.contains("name = \"rustls-rustcrypto\""), "not the lock file of this workspace");
    assert_eq!(offenders(&lock, "molt-bridge"), Vec::<String>::new());
}

/// Normal, build and dev dependencies.
#[test]
fn no_c_crypto_and_no_c_compiler_in_the_built_graph() {
    let out = std::process::Command::new(env!("CARGO"))
        .args(["tree", "--workspace", "--locked", "--offline", "-e", "normal,build,dev", "--prefix", "none", "-f", "{p}"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo tree");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let tree = String::from_utf8(out.stdout).expect("utf-8");
    let names: BTreeSet<&str> = tree.lines().filter_map(|l| l.split(' ').next()).collect();
    for expected in ["rustls-rustcrypto", "rustls-webpki", "rcgen"] {
        assert!(names.contains(expected), "cargo tree does not show {expected}");
    }
    assert_eq!(names.into_iter().filter(|n| banned(n)).collect::<Vec<_>>(), Vec::<&str>::new());
}

#[test]
fn the_check_finds_an_offender() {
    let lock = "name = \"app\"\ndependencies = [\n \"a 1.0.0\",\n \"rustls-webpki\",\n]\n\
                name = \"a\"\ndependencies = [\n \"openssl-sys\",\n \"string\",\n]\n\
                name = \"rustls-webpki\"\ndependencies = [\n \"ring\",\n]\n\
                name = \"ring\"\ndependencies = [\n \"cc\",\n]\n";
    assert_eq!(offenders(lock, "app"), ["openssl-sys"]);
    let direct = lock.replace("\"string\"", "\"ring\"");
    assert_eq!(offenders(&direct, "app"), ["cc", "openssl-sys", "ring"]);
}
