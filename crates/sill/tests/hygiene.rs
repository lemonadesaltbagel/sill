//! Repository hygiene guards that fail loudly if recurring agent mistakes creep back.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_hardcoded_developer_paths_in_crates() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    let self_file = Path::new(file!()).file_name().unwrap();

    // Split banned needles so this test file never trips itself.
    let banned = [
        concat!("E:/", "OSS"),
        concat!("E:\\", "OSS"),
        concat!("engrave", "-mcp"),
        concat!("C:\\", "Users\\"),
        concat!("C:/", "Users/"),
    ];
    let mut hits = Vec::new();
    for file in files {
        if file.file_name() == Some(self_file) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read rs file");
        for (line_no, line) in text.lines().enumerate() {
            for needle in banned {
                if line.contains(needle) {
                    hits.push(format!(
                        "{}:{}: contains hardcoded path fragment `{needle}`",
                        file.strip_prefix(&root).unwrap_or(&file).display(),
                        line_no + 1
                    ));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "hardcoded machine paths found:\n{}",
        hits.join("\n")
    );
}

#[test]
fn installer_supports_packaged_shill_zip_layout() {
    let root = repo_root();
    let package = std::fs::read_to_string(root.join("scripts/package-windows.ps1")).unwrap();
    let install = std::fs::read_to_string(root.join("scripts/install-windows.ps1")).unwrap();
    assert!(
        package.contains("Join-Path $Out 'shill'"),
        "package-windows.ps1 changed its output folder; update install-windows.ps1 too"
    );
    assert!(
        install.contains(r"shill\bash.exe"),
        "install-windows.ps1 must unpack shill\\bash.exe from shill-windows-x64.zip"
    );
    assert!(
        install.contains("shill.exe"),
        "install-windows.ps1 must link shill.exe"
    );
}
