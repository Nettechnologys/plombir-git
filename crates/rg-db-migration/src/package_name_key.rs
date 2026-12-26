//! Protocol-owned identity keys for package names.
//!
//! The registry keeps the name its publisher wrote. Whether another spelling is
//! the same package is the protocol's to say, and the answers differ, so no one
//! collation can hold them: Cargo and NuGet fold the case, PyPI the separators
//! as well, everybody else compares the name as it is. The key is stored beside
//! the name under a database UNIQUE constraint.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

/// What the column holds.
const MAX_KEY_CHARS: usize = 255;

/// The identity of the package `name` in a registry of `package_type`.
pub fn package_name_key(package_type: &str, name: &str) -> String {
    let key = match package_type {
        "cargo" | "nuget" => name.to_lowercase(),
        "pypi" => normalize_project_name(name),
        _ => name.to_owned(),
    };
    // Some letters are longer in lower case than in upper.
    if key.chars().count() <= MAX_KEY_CHARS {
        return key;
    }
    let mut digest = String::from("sha256:");
    for byte in Sha256::digest(key.as_bytes()) {
        write!(&mut digest, "{byte:02x}").expect("writing hex to a String cannot fail");
    }
    digest
}

/// Normalize a project name the way PEP 503 defines it: every run of `-`, `_`
/// or `.` collapses to a single `-`, and the result is lower-cased.
///
/// This is the spelling a client puts in the URL. pip, poetry and uv all
/// normalize before requesting, whatever case the project was published under,
/// so `Matrix_PyPI` is fetched as `matrix-pypi` — and a registry that only
/// answers to the stored spelling answers nothing at all.
pub fn normalize_project_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut in_separator = false;
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !in_separator {
                out.push('-');
                in_separator = true;
            }
        } else {
            out.extend(ch.to_lowercase());
            in_separator = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::package_name_key;

    #[test]
    fn each_protocol_has_its_own_rule() {
        for (package_type, name, key) in [
            ("cargo", "Demo_Lib", "demo_lib"),
            ("nuget", "Demo.Lib", "demo.lib"),
            ("pypi", "Demo_.Lib", "demo-lib"),
            ("npm", "JSONStream", "JSONStream"),
            ("rubygems", "RedCloth", "RedCloth"),
        ] {
            assert_eq!(package_name_key(package_type, name), key, "{package_type}");
        }
    }

    #[test]
    fn a_key_always_fits_its_column() {
        let name = "İ".repeat(255);
        let key = package_name_key("nuget", &name);
        assert!(key.chars().count() <= 255, "{key}");
        assert_ne!(key, package_name_key("nuget", &"İ".repeat(254)));
    }
}
