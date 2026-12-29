//! The rule for texts: no middle dot as a separator, in anything the user
//! reads, and no row of spaces in its place either. Layout and wording carry the meaning instead.

use std::path::{Path, PathBuf};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs" || e == "slint") {
            out.push(path);
        }
    }
}

#[test]
fn no_middle_dot_separates_what_the_user_reads() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for dir in ["x783-app/ui", "x783-app/src", "x783-cloud/src", "x783-ble/src", "x783-onboarding/src", "x783-core/src"] {
        sources(&crates.join(dir), &mut files);
    }
    assert!(files.len() > 60, "{}", files.len());
    // Worded as in Python and compared with it. The interface shows none of them as they are
    let shared = ["connectivity.rs", "port_state.rs"];
    let mut found = Vec::new();
    for file in files.iter().filter(|f| !shared.iter().any(|s| f.ends_with(s))) {
        for (i, line) in std::fs::read_to_string(file).unwrap().lines().enumerate() {
            // Every second part lies between quotation marks. The columns of the diagnostics are padded by their format
            if line.split("//").next().unwrap_or_default().split('"').skip(1).step_by(2).any(|text| text.trim().contains("   ") || text == "   ") {
                found.push(format!("{}:{}: spaces as a separator: {}", file.display(), i + 1, line.trim()));
            }
            // The one place where a shared text is given its form for the interface
            if line.contains('\u{b7}') && !line.contains(r#".replace(" · ", ", ")"#) {
                found.push(format!("{}:{}: {}", file.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// Duties that a change of the interface must not lose: the app says that it is not UGREEN's, on the System page and at
/// the start of setup, names its author and licence, and Slint's own widget stands beside it (its royalty-free licence).
#[test]
fn unofficial_and_made_with_slint_are_shown() {
    let app = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ui = std::fs::read_to_string(app.join("ui/app.slint")).unwrap();
    let about = &ui[ui.find(r#"text: "About""#).expect("About on the System page")..];
    let about = &about[..about.len().min(1500)];
    assert!(about.contains("unofficial app. It is not made, endorsed or supported by UGREEN"));
    assert!(about.contains("Copyright (c) 2026 Bravecone. Released under the MIT License."));
    assert!(about.contains("AboutSlint {"));
    let setup = std::fs::read_to_string(app.join("src/setup/view.rs")).unwrap();
    assert!(setup.contains("This is an independent app, not made or supported by UGREEN."));
}
