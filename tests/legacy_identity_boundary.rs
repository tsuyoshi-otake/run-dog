//! The former publisher's names (registry key, mutex, data folder) are known
//! to one module only, so retiring legacy support stays a local change.

use std::{
    fs,
    path::{Path, PathBuf},
};

const LEGACY_PUBLISHER: &str = "systemexe";
const OWNER: &str = "src/windows/legacy_identity.rs";

fn rust_sources(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).expect("source directory") {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            rust_sources(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn only_the_legacy_identity_module_names_the_former_publisher() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = vec![root.join("build.rs")];
    rust_sources(&root.join("src"), &mut sources);

    let mut owners = Vec::new();
    for path in sources {
        let text = fs::read_to_string(&path).expect("source text");
        if text.to_ascii_lowercase().contains(LEGACY_PUBLISHER) {
            let relative = path.strip_prefix(root).expect("inside the crate");
            owners.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    assert_eq!(owners, [OWNER]);
}
