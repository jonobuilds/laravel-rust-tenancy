//! Tripwires on the framework source that the package follows closely.
//!
//! `TenantUsers` wraps the framework's `UserProvider` and must forward every method to the inner
//! provider.
//!
//! `UserProvider` has methods with default bodies, two of them `#[doc(hidden)]`. If the framework
//! adds another defaulted method, `TenantUsers` still compiles but silently uses the default
//! instead of the inner provider's version. This test reads the trait from the framework's source
//! in the Cargo registry and compares its items with the snapshot below. When it fails, review
//! `TenantUsers` in `src/auth.rs`, forward or deliberately handle each new item, then update the
//! snapshot.
//!
//! `TenantBound` has a copy of the framework's rules for choosing the relationship that scopes a
//! nested route. The framework's functions are private, so the copy can't call them.

use std::path::PathBuf;
use std::process::Command;

/// The `UserProvider` items `TenantUsers` was reviewed against, in source order.
const REVIEWED: &[&str] = &[
    "type User",
    "fn find",
    "fn find_for_login",
    "fn find_by_email",
    "fn update_password",
    "fn update_remember_token",
    "fn update_two_factor",
    "fn mark_email_as_verified",
    "fn __id_column",
    "fn __resolve",
];

/// The source directory of the framework `package` this crate builds against.
fn crate_source(package: &str) -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata runs");
    assert!(output.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cargo metadata prints JSON");
    let manifest = metadata["packages"]
        .as_array()
        .expect("a package list")
        .iter()
        .find(|candidate| candidate["name"] == package)
        .and_then(|found| found["manifest_path"].as_str())
        .unwrap_or_else(|| panic!("{package} is a dependency"));
    PathBuf::from(manifest)
        .parent()
        .expect("a package directory")
        .join("src")
}

/// The items declared directly in `pub trait UserProvider`'s body: `fn`, `type` and `const`
/// names, skipping comments and anything nested in a default body.
fn user_provider_items(source: &str) -> Vec<String> {
    let start = source
        .find("pub trait UserProvider")
        .expect("`pub trait UserProvider` in the framework's auth module");
    let mut items = Vec::new();
    let mut depth = 0_usize;
    for line in source[start..].lines() {
        let code = line.split("//").next().unwrap_or_default().trim();
        if depth == 1 {
            let mut words = code
                .trim_start_matches("async ")
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .filter(|word| !word.is_empty());
            if let (Some(kind @ ("fn" | "type" | "const")), Some(name)) =
                (words.next(), words.next())
            {
                items.push(format!("{kind} {name}"));
            }
        }
        for character in code.chars() {
            match character {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return items;
                    }
                }
                _ => {}
            }
        }
    }
    items
}

#[test]
fn the_user_provider_trait_is_the_one_tenant_users_was_reviewed_against() {
    let path = crate_source("laravel-rust-http")
        .join("auth")
        .join("mod.rs");
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    let items = user_provider_items(&source);

    assert_eq!(
        items,
        REVIEWED,
        "\n\nThe framework's `UserProvider` trait ({}) changed.\n\
         Review `TenantUsers` in src/auth.rs: it must forward every method to the inner provider, \
         hidden and defaulted ones included, or a new default will silently replace the inner \
         provider's behaviour. Then update `REVIEWED` in tests/tripwire.rs.\n",
        path.display()
    );
}

#[test]
fn tenant_users_implements_every_reviewed_method() {
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/auth.rs"))
        .expect("src/auth.rs");
    let implementation = &source[source
        .find("impl<P> UserProvider for TenantUsers<P>")
        .expect("TenantUsers implements UserProvider")..];
    for item in REVIEWED {
        assert!(
            implementation.contains(&format!("{item}("))
                || implementation.contains(&format!("{item} =")),
            "TenantUsers doesn't implement `{item}`: forward it to the inner provider"
        );
    }
}

/// The body of the function that starts with `signature`, without comments or whitespace.
fn function(source: &str, signature: &str) -> String {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("no `{signature}`"));
    let body = &source[start..];
    let end = body.find("\n}").expect("the end of the function");
    body[body.find('{').expect("the function's body")..end]
        .lines()
        .map(|line| line.split("// ").next().unwrap_or_default())
        .collect::<String>()
        .split_whitespace()
        .collect()
}

/// `relationship` and `bound_model` in `src/binding.rs`, written as the framework writes them.
fn as_the_framework_writes_it(body: &str) -> String {
    body.replace("field_parents", "named")
        .replace("laravel::Error::msg(", "crate::error::fail(")
        // How rustfmt wraps a line, at the two crates' widths, adds and removes these.
        .replace(['{', '}', ','], "")
}

#[test]
fn tenant_bound_chooses_relationships_as_the_framework_does() {
    let path = crate_source("laravel-rust").join("model").join("route.rs");
    let framework = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    let package = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/binding.rs"))
        .expect("src/binding.rs");

    assert_eq!(
        as_the_framework_writes_it(&function(&package, "fn relationship(")),
        as_the_framework_writes_it(&function(&framework, "fn scope(")),
        "\n\nThe framework's rules for scoping a nested route ({}) changed. Copy them into \
         `relationship` in src/binding.rs, or `TenantBound` scopes a child through another \
         relationship than a plain model does.\n",
        path.display()
    );
}
