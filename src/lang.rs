//! Language registry: maps file extensions to a tree-sitter grammar and tags query.
//!
//! To add a language: add its grammar crate to Cargo.toml, then add an entry to `LANGS`.

use std::path::Path;
use std::sync::OnceLock;

use tree_sitter_tags::TagsConfiguration;

pub struct Lang {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    pub config: TagsConfiguration,
}

fn build() -> Vec<Lang> {
    vec![
        Lang {
            name: "go",
            extensions: &["go"],
            config: TagsConfiguration::new(
                tree_sitter_go::LANGUAGE.into(),
                tree_sitter_go::TAGS_QUERY,
                "",
            )
            .expect("go tags query"),
        },
        Lang {
            name: "rust",
            extensions: &["rs"],
            config: TagsConfiguration::new(
                tree_sitter_rust::LANGUAGE.into(),
                tree_sitter_rust::TAGS_QUERY,
                "",
            )
            .expect("rust tags query"),
        },
    ]
}

/// All supported languages. Built once; `TagsConfiguration` is `Sync`, so threads share it.
pub fn all() -> &'static [Lang] {
    static LANGS: OnceLock<Vec<Lang>> = OnceLock::new();
    LANGS.get_or_init(build)
}

pub fn for_path(path: &Path) -> Option<&'static Lang> {
    let ext = path.extension()?.to_str()?;
    all().iter().find(|l| l.extensions.contains(&ext))
}
