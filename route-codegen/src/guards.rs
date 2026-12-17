/// A guard always scopes to the physical app folder, not a raw URL prefix.
pub fn scope_for_file(path: &str) -> Option<&str> {
    let scope = if path == "guard.rs" {
        ""
    } else {
        path.strip_suffix("/guard.rs")?
    };
    (!scope
        .split('/')
        .any(|part| part.starts_with('_') || part.starts_with('.')))
    .then_some(scope)
}
pub fn contains(scope: &str, pattern: &str) -> bool {
    scope.is_empty()
        || scope == pattern
        || pattern
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[doc(hidden)]
pub const SOURCE: &[u8] = include_bytes!("guards.rs");
