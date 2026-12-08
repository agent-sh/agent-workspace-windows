// Bundles guide folders (Claude skills: SKILL.md plus references) into the binary when
// AW_BUNDLE_GUIDES points at a folder of skill folders. The double-click installer writes them
// next to the server, and guide_list / guide_read serve them to Claude.
use std::{env, fs, path::Path};

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.path());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            walk(root, &p, out);
        } else if p.extension().map(|x| x == "md").unwrap_or(false) {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            out.push((rel, fs::read_to_string(&p).unwrap()));
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=AW_BUNDLE_GUIDES");
    let mut files = vec![];
    if let Ok(dir) = env::var("AW_BUNDLE_GUIDES") {
        let root = Path::new(&dir);
        println!("cargo:rerun-if-changed={dir}");
        walk(root, root, &mut files);
    }
    let mut code = String::from("pub const BUNDLED_GUIDES: &[(&str, &str)] = &[\n");
    for (rel, body) in &files {
        code.push_str(&format!("    ({rel:?}, {body:?}),\n"));
    }
    code.push_str("];\n");
    // Optional setup profile for the double-click installer (who it is for, which apps,
    // which words): AW_SETUP_PROFILE = path to a JSON file. Defaults are neutral English.
    println!("cargo:rerun-if-env-changed=AW_SETUP_PROFILE");
    let profile = env::var("AW_SETUP_PROFILE").ok().map(|p| {
        println!("cargo:rerun-if-changed={p}");
        fs::read_to_string(&p).expect("AW_SETUP_PROFILE unreadable")
    });
    code.push_str(&format!("pub const SETUP_PROFILE: &str = {:?};\n", profile.unwrap_or_else(|| "{}".into())));
    fs::write(Path::new(&env::var("OUT_DIR").unwrap()).join("bundled_guides.rs"), code).unwrap();
}
