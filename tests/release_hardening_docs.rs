//! Release-hardening docs must stay current and secret-free.

const ARCH: &str = include_str!("../docs/ARCHITECTURE.md");
const REPRO: &str = include_str!("../docs/REPRODUCIBILITY.md");
const SIGNING: &str = include_str!("../CODE_SIGNING.md");
const VERIFY: &str = include_str!("../.github/workflows/verify.yml");
const RELEASE: &str = include_str!("../.github/workflows/release.yml");

#[test]
fn architecture_is_current_and_not_plan() {
    assert!(ARCH.contains("PLAN.md"));
    assert!(ARCH.contains("not the spec"));
    assert!(ARCH.contains("%LOCALAPPDATA%\\RunDog\\usage"));
    assert!(ARCH.contains("%LOCALAPPDATA%\\SystemExe\\RunDog\\usage"));
    assert!(ARCH.contains("| Settings | `HKCU\\Software\\RunDog` |"));
    assert!(ARCH.contains("| Update cache | `%LOCALAPPDATA%\\RunDog\\updates` |"));
    assert!(
        ARCH.contains("HKCU\\Software\\SystemExe\\RunDog")
            && ARCH.contains("src/windows/legacy_identity.rs"),
        "the legacy settings migration and its owner must be documented"
    );
    assert!(!ARCH.contains("sk-"));
    assert!(!ARCH.contains("Bearer "));
}

#[test]
fn reproducibility_does_not_heavy_ci() {
    assert!(REPRO.contains("Cargo.lock"));
    assert!(REPRO.contains("rust-version"));
    assert!(REPRO.contains("Inno Setup"));
    assert!(REPRO.contains("cargo-deny"));
    assert!(REPRO.contains("deferred") || REPRO.contains("not in CI"));
    assert!(
        !VERIFY.contains("cargo-deny") && !RELEASE.contains("cargo-deny"),
        "do not add cargo-deny to CI in this phase"
    );
    assert!(
        !VERIFY.contains("verify-authenticode") && !RELEASE.contains("verify-authenticode"),
        "Authenticode gate must stay off CI until SignPath signs releases"
    );
}

const RUST_ACTION: &str = "dtolnay/rust-toolchain@";

/// The Rust versions a workflow installs, in order.
fn installed_rust(workflow: &str) -> Vec<&str> {
    workflow
        .split(RUST_ACTION)
        .skip(1)
        .map(|rest| rest.split_whitespace().next().unwrap_or_default())
        .collect()
}

fn is_exact_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Auto-update delivers what Release builds, so Release must use the compiler
/// that Verify tested, and a new Rust release must arrive through a commit.
#[test]
fn verify_and_release_install_one_fixed_rust_version() {
    let verify = installed_rust(VERIFY);
    assert_eq!(verify.len(), 1, "Verify installs Rust once: {verify:?}");
    assert!(
        is_exact_version(verify[0]),
        "`{}` moves without a commit; name a full version",
        verify[0]
    );
    assert_eq!(
        installed_rust(RELEASE),
        verify,
        "Release must build with the Rust version that Verify tested"
    );
    assert!(
        REPRO.contains(&format!("`{RUST_ACTION}{}`", verify[0])),
        "docs/REPRODUCIBILITY.md must name the pinned version"
    );
    for file in ["rust-toolchain.toml", "rust-toolchain"] {
        assert!(
            !std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(file)
                .exists(),
            "{file} would override the version the workflows install"
        );
    }
}

#[test]
fn signing_doc_states_post_signpath_verify() {
    assert!(
        SIGNING.contains("Get-AuthenticodeSignature")
            || REPRO.contains("Get-AuthenticodeSignature")
    );
    assert!(SIGNING.contains("pending SignPath") || SIGNING.contains("pending"));
}
