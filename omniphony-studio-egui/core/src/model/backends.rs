//! The render backends a stock engine registers, for when it has not published
//! its own list (`availableBackends`) yet or at all.

/// `(id, label)` of every backend a stock `orender` registers, in the order it
/// publishes them: `BackendRegistry::builtin()`, then the scriptable backend,
/// with `hybrid` moved last (`hybrid_last`). The engine's published list always
/// wins over this one; it is only the fallback.
pub const BUILTIN_BACKENDS: &[(&str, &str)] = &[
    ("vbap", "VBAP"),
    ("volumetric", "Volumetric"),
    ("barycenter", "Barycenter"),
    ("experimental_distance", "Distance"),
    ("script", "Script"),
    ("hybrid", "Hybrid"),
];

/// The label of a built-in backend, or `None` for an id this table does not know.
pub fn builtin_backend_label(id: &str) -> Option<&'static str> {
    BUILTIN_BACKENDS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, label)| *label)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `(id, label)` a factory declares in its `impl PluginFactory for <name>`.
    fn factory_id_label(source: &str, factory: &str) -> (String, String) {
        let header = format!("impl PluginFactory for {factory} {{");
        let start = source
            .find(&header)
            .unwrap_or_else(|| panic!("no `{header}` in the renderer source"));
        let body = &source[start..];
        let returned = |method: &str| {
            let after = &body[body
                .find(&format!("fn {method}(&self) -> &'static str {{"))
                .unwrap_or_else(|| panic!("{factory} has no `{method}`"))..];
            let open = after.find('"').unwrap() + 1;
            let close = open + after[open..].find('"').unwrap();
            after[open..close].to_owned()
        };
        (returned("id"), returned("label"))
    }

    /// The fallback must name what a stock engine publishes. The Studio does not
    /// link the renderer (its build is far heavier than the Studio's), so this
    /// reads the registration code instead: the factories `builtin()` registers,
    /// in order, then the scriptable backend's, with `hybrid` moved last.
    #[test]
    fn builtin_backends_match_the_renderer_registry() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../omniphony-renderer");
        let registry = std::fs::read_to_string(format!("{root}/renderer/src/backend_registry.rs"))
            .expect("read backend_registry.rs");
        let script = std::fs::read_to_string(format!("{root}/script_backend/src/lib.rs"))
            .expect("read script_backend/src/lib.rs");

        let builtin = &registry[registry
            .find("pub fn builtin() -> Self {")
            .expect("BackendRegistry::builtin()")..];
        let builtin = &builtin[..builtin.find("\n    }").unwrap()];
        let mut expected: Vec<(String, String)> = builtin
            .split("registry.register(Box::new(")
            .skip(1)
            .map(|rest| factory_id_label(&registry, &rest[..rest.find(')').unwrap()]))
            .collect();
        assert!(
            expected.len() >= 4,
            "parsed too few factories: {expected:?}"
        );
        expected.push(factory_id_label(&script, "ScriptFactory"));
        expected.sort_by_key(|(id, _)| id == "hybrid");

        let table: Vec<(String, String)> = BUILTIN_BACKENDS
            .iter()
            .map(|(id, label)| (id.to_string(), label.to_string()))
            .collect();
        assert_eq!(table, expected);
    }

    #[test]
    fn label_of_a_known_and_an_unknown_id() {
        assert_eq!(builtin_backend_label("volumetric"), Some("Volumetric"));
        assert_eq!(builtin_backend_label("script"), Some("Script"));
        assert_eq!(builtin_backend_label("contrib"), None);
    }
}
