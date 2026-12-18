use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub const RAPHAEL_TRANSLATIONS_TOML_ENV: &str = "RAPHAEL_TRANSLATIONS_TOML";

pub fn translation_toml_path() -> PathBuf {
    std::env::var(RAPHAEL_TRANSLATIONS_TOML_ENV).map_or(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("translations.toml"),
        |path_string| Path::new(&path_string).to_path_buf(),
    )
}

pub fn open_translation_toml_file(write: bool) -> File {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(write)
        .open(translation_toml_path())
        .expect("Failed to open tranlstation TOML file!");
    if write {
        file.lock().unwrap();
    }
    file
}
