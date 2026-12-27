//! Two views: Cargo.lock covers every target, `cargo tree` the enabled features of this host and of each release.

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

/// The targets a release is built for.
fn released() -> Vec<String> {
    let file = include_str!("../../../rust-toolchain.toml");
    let file: toml::Table = file.parse().expect("toml");
    let targets = file["toolchain"]["targets"].as_array().expect("targets");
    targets.iter().map(|t| t.as_str().expect("a name").to_owned()).collect()
}

#[test]
fn every_release_target_is_static_named_for_rust_lld_built_and_packed() {
    let config = include_str!("../../../.cargo/config.toml").parse::<toml::Table>().expect("toml");
    let targets = released();
    assert!(targets.iter().any(|t| t.starts_with("x86_64")) && targets.iter().any(|t| t.starts_with("aarch64")));
    for t in &targets {
        assert!(t.ends_with("-linux-musl"), "{t} is not static");
        assert_eq!(config["target"][t]["linker"].as_str(), Some("rust-lld"), "{t}");
    }
    let script = include_str!("../../../scripts/build-release.sh");
    let after = |mark: &str| script.split(mark).skip(1).filter_map(|s| s.split_whitespace().next()).map(str::to_owned).collect();
    let built: BTreeSet<String> = after("--target ");
    assert_eq!(built, targets.iter().cloned().collect());
    let packed = script.lines().find_map(|l| l.strip_prefix("for arch in ")).expect("the loop that packs");
    assert_eq!(packed, "x86_64:amd64 aarch64:arm64; do");
}

#[test]
fn no_c_crypto_and_no_c_compiler_in_the_built_graph() {
    check_graph(None);
    for target in released() {
        check_graph(Some(&target));
    }
}

/// Normal, build and dev dependencies.
fn check_graph(target: Option<&str>) {
    let out = std::process::Command::new(env!("CARGO"))
        .args(["tree", "--workspace", "--locked", "--offline", "-e", "normal,build,dev", "--prefix", "none", "-f", "{p}"])
        .args(target.iter().flat_map(|t| ["--target", t]))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo tree");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let tree = String::from_utf8(out.stdout).expect("utf-8");
    let names: BTreeSet<&str> = tree.lines().filter_map(|l| l.split(' ').next()).collect();
    for expected in ["rustls-rustcrypto", "rustls-webpki", "rcgen", "lettre", "pgp", "jsonwebtoken", "html5ever"] {
        assert!(names.contains(expected), "cargo tree does not show {expected}");
    }
    // `pgp` writes user ids to `log`, which goes nowhere as long as nobody listens
    for listener in ["env_logger", "tracing-subscriber"] {
        assert!(!names.contains(listener), "{listener}");
    }
    assert_eq!(names.into_iter().filter(|n| banned(n)).collect::<Vec<_>>(), Vec::<&str>::new(), "{target:?}");
}

/// Its feature `tracing` writes the login to the log; versions before 0.11.26 have open advisories.
#[test]
fn lettre_is_recent_and_never_traces() {
    let out = std::process::Command::new(env!("CARGO"))
        .args(["tree", "--workspace", "--locked", "--offline", "-e", "normal,build,dev", "--target", "all"])
        .args(["--prefix", "none", "-f", "{p}|{f}"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo tree");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let tree = String::from_utf8(out.stdout).expect("utf-8");
    let found: BTreeSet<&str> = tree.lines().filter_map(|l| l.strip_prefix("lettre v")).collect();
    assert_eq!(found.len(), 1, "{found:?}");
    for line in found {
        let (version, features) = line.split_once('|').expect("version and features");
        let numbers: Vec<u32> = version.split('.').map(|n| n.trim().parse().expect("a number")).collect();
        assert!(numbers >= vec![0, 11, 26], "{version}");
        let features: BTreeSet<&str> = features.trim_end_matches(" (*)").split(',').collect();
        assert_eq!(features, BTreeSet::from(["builder", "smtp-transport", "tokio1"]));
    }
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
