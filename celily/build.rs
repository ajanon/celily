include!("src/cli_def.rs");

use std::ffi::OsStr;
use std::path::Path;
use std::{env, fs};

fn main() {
    let out_dir = env::var("OUT_DIR").unwrap();
    let out_path = Path::new(&out_dir);
    // The layout under the profile dir varies across cargo versions:
    // old: target/{profile}/build/{crate}-{hash}/out
    // new: target/{profile}/build/{crate}/{hash}/out
    // Walk up to the nearest "build" directory; its parent is the profile dir.
    let mut dir = out_path;
    while dir.file_name() != Some(OsStr::new("build")) {
        dir = match dir.parent() {
            Some(parent) => parent,
            None => panic!("OUT_DIR has no 'build' ancestor: {out_dir}"),
        };
    }
    let profile_dir = dir.parent().expect("the 'build' directory has no parent");

    for (shell, ext) in [
        (Shell::Bash, "bash"),
        (Shell::Zsh, "zsh"),
        (Shell::Fish, "fish"),
        (Shell::Elvish, "elv"),
    ] {
        let mut buf = Vec::new();
        generate_completions(shell, &mut buf);
        fs::write(profile_dir.join(format!("celily.{ext}")), &buf).unwrap();
    }
    println!("cargo:rerun-if-changed=src/cli_def.rs");
}
