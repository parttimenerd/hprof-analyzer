// build.rs — copy the four shared source files from ../../src/ to OUT_DIR,
// rewriting feature gates from hprof-analyzer's naming to hprof-redact's.
//
// hprof-analyzer uses:   any(feature = "native", feature = "redact-bin")
// hprof-redact uses:     feature = "archives"   (for zip+tar; NOT enabled by default)
//
// types.rs additionally has serde derives that must become cfg_attr.
// redact.rs has a large #[cfg(test)] block that is stripped (fixtures not available here).
// Module-level `//!` doc comments are converted to `//` (invalid inside include!()).

use std::{fs, path::PathBuf};

fn patch(text: &str) -> String {
    text.lines()
        .map(|l| {
            // `//!` module-level doc comments are invalid inside include!()-d content.
            if l.starts_with("//!") {
                format!("//{}", &l[3..])
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_cfg_test_block(text: &str) -> String {
    if let Some(pos) = text.rfind("\n#[cfg(test)]") {
        text[..pos].to_string()
    } else {
        text.to_string()
    }
}

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("src");

    for f in ["reader.rs", "source.rs", "types.rs", "redact.rs"] {
        println!("cargo:rerun-if-changed=../../src/{f}");
    }

    // reader.rs and source.rs: replace feature gate + strip //! doc comments
    for f in ["reader.rs", "source.rs"] {
        let text = fs::read_to_string(src.join(f)).unwrap();
        let text = text.replace(
            r#"any(feature = "native", feature = "redact-bin")"#,
            r#"feature = "archives""#,
        );
        fs::write(out.join(f), patch(&text)).unwrap();
    }

    // types.rs: replace unconditional serde derives with cfg_attr + strip //!
    {
        let text = fs::read_to_string(src.join("types.rs")).unwrap();
        let text = text.replace(
            "#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]",
            "#[derive(Debug, Clone, Copy, PartialEq, Eq)]\n#[cfg_attr(feature = \"serde\", derive(serde::Serialize, serde::Deserialize))]",
        );
        fs::write(out.join("types.rs"), patch(&text)).unwrap();
    }

    // redact.rs: feature gate + strip //! + strip test module (fixtures not in this crate)
    {
        let text = fs::read_to_string(src.join("redact.rs")).unwrap();
        let text = text.replace(
            r#"any(feature = "native", feature = "redact-bin")"#,
            r#"feature = "archives""#,
        );
        let text = strip_cfg_test_block(&text);
        fs::write(out.join("redact.rs"), patch(&text)).unwrap();
    }
}
