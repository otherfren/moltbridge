//! Cargo.lock covers every target, feature and dev-dependency of the workspace.

const BANNED: &[&str] = &[
    "ring", "cc", "cmake", "bindgen", "pkg-config", "vcpkg", "nasm-rs", "boring", "native-tls", "openssl", "aws-lc-rs",
];

fn offenders(lock: &str) -> Vec<&str> {
    lock.lines()
        .filter_map(|l| l.strip_prefix("name = \"")?.strip_suffix('"'))
        .filter(|n| BANNED.contains(n) || n.starts_with("openssl-") || n.starts_with("aws-lc-") || n.starts_with("boring-"))
        .collect()
}

#[test]
fn no_c_crypto_and_no_c_compiler_in_the_graph() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    let lock = std::fs::read_to_string(path).expect("Cargo.lock");
    assert!(lock.contains("name = \"chacha20poly1305\""), "not the lock file of this workspace");
    assert_eq!(offenders(&lock), Vec::<&str>::new());
}

#[test]
fn the_check_finds_an_offender() {
    let lock = "name = \"ring\"\nname = \"cc\"\nname = \"openssl-sys\"\nname = \"aws-lc-sys\"\nname = \"string\"\n";
    assert_eq!(offenders(lock), ["ring", "cc", "openssl-sys", "aws-lc-sys"]);
}
