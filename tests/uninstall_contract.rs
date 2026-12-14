//! Static uninstall contract. Does not run Inno or a live uninstall.

const ISS: &str = include_str!("../installer/RunDog.iss");
const CONTRACT: &str = include_str!("../docs/UNINSTALL.md");

const FORBIDDEN_ISS_NEEDLES: &[&str] = &[
    ".claude",
    ".codex",
    "claude_config",
    "codex_home",
    "credentials.json",
    "auth.json",
    "userprofile",
    "anthropic",
    "openai",
    "chatgpt",
];

#[test]
fn inno_script_never_mentions_provider_homes_or_credentials() {
    let lower = ISS.to_ascii_lowercase();
    for needle in FORBIDDEN_ISS_NEEDLES {
        assert!(
            !lower.contains(needle),
            "installer/RunDog.iss must not mention {needle}"
        );
    }
}

#[test]
fn inno_script_deletes_rundog_owned_paths_only() {
    assert!(
        ISS.contains("[UninstallDelete]"),
        "uninstall must declare RunDog cache deletion"
    );
    assert!(
        ISS.contains("{localappdata}\\RunDog"),
        "uninstall must delete the current RunDog usage subtree"
    );
    assert!(
        ISS.contains("Type: filesandordirs; Name: \"{localappdata}\\SystemExe\\RunDog\""),
        "uninstall must delete the legacy usage and update subtree"
    );
    assert!(
        ISS.contains("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
        "uninstall must clear the startup Run value"
    );
    for (key, why) in [
        ("Software\\RunDog", "current settings"),
        (
            "Software\\RunDog.migrating",
            "an interrupted migration's staging copy",
        ),
        (
            "Software\\SystemExe\\RunDog",
            "settings of 1.1.56 and earlier",
        ),
    ] {
        assert!(
            ISS.contains(&format!("RegDeleteKeyIncludingSubkeys(HKCU, '{key}');")),
            "uninstall must delete {why} ({key})"
        );
    }
    assert!(
        ISS.contains("CurUninstallStepChanged"),
        "uninstall must hook Inno uninstall for registry cleanup"
    );
    assert!(
        ISS.contains("RegDeleteValue"),
        "startup Run value must be deleted explicitly"
    );
    assert!(
        ISS.contains("RegDeleteKeyIncludingSubkeys"),
        "settings key must be deleted including subkeys"
    );
}

#[test]
fn inno_script_removes_the_former_publisher_parents_only_when_empty() {
    assert!(
        ISS.contains("RegDeleteKeyIfEmpty(HKCU, 'Software\\SystemExe');"),
        "the shared legacy registry parent goes only when nothing else is in it"
    );
    assert!(
        !ISS.contains("RegDeleteKeyIncludingSubkeys(HKCU, 'Software\\SystemExe');"),
        "other products may keep settings under the shared legacy parent"
    );
    assert!(
        !ISS.contains("Name: \"{localappdata}\\SystemExe\""),
        "other products may keep data under the shared legacy folder"
    );
    let post_uninstall = ISS
        .find("usPostUninstall")
        .expect("legacy folder cleanup runs after [UninstallDelete]");
    let remove_dir = ISS
        .find("RemoveDir(ExpandConstant('{localappdata}\\SystemExe'));")
        .expect("the shared legacy folder is removed when empty");
    assert!(
        post_uninstall < remove_dir,
        "RemoveDir must run in usPostUninstall, after the legacy data root is deleted"
    );
}

#[test]
fn contract_document_states_delete_preserve_and_live_test_boundary() {
    assert!(CONTRACT.contains("DELETE"));
    assert!(CONTRACT.contains("PRESERVE"));
    assert!(CONTRACT.contains("GitHub-hosted Windows"));
    assert!(CONTRACT.contains("must never run in a developer's live account"));
    assert!(CONTRACT.contains(".claude"));
    assert!(CONTRACT.contains(".codex"));
    assert!(CONTRACT.contains("%LOCALAPPDATA%\\RunDog\\usage"));
    assert!(CONTRACT.contains("%LOCALAPPDATA%\\RunDog\\diagnostics"));
    assert!(CONTRACT.contains("%LOCALAPPDATA%\\RunDog\\updates"));
    assert!(CONTRACT.contains("`HKCU\\Software\\RunDog` (including subkeys)"));
    assert!(CONTRACT.contains("`HKCU\\Software\\RunDog.migrating`"));
    assert!(CONTRACT.contains("`HKCU\\Software\\SystemExe\\RunDog` (including subkeys)"));
    assert!(CONTRACT.contains("%LOCALAPPDATA%\\SystemExe\\RunDog\\usage"));
    assert!(CONTRACT.contains("%LOCALAPPDATA%\\SystemExe\\RunDog\\updates"));
    assert!(CONTRACT.contains("Launch at startup"));
}
